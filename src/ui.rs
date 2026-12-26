//! The full-screen interface. It holds no safety logic of its own: the only
//! way it changes the disk is through `hold::{hold_item, restore, purge}`.

use crate::config::{self, Config};
use crate::fuzzy;
use crate::hold::{self, Entry, Outcome};
use crate::scan::{Group, Node, Report, ScanOptions, scan};
use crate::{Ctx, Item, Tier, display_path, human_size};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Overview,
    Confirm,
    Result,
    Held,
    ConfirmPurge,
    ConfirmDryOff,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    Rescan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Tier(Tier),
    /// Index into `report.groups`.
    Group(usize),
    /// (group index, item index).
    Item(usize, usize),
    OtherHeader,
    Other { path: PathBuf, bytes: u64, depth: usize, has_children: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultKind {
    Held,
    WouldHold,
    Refused,
    Failed,
}

#[derive(Debug, Clone)]
pub struct ResultLine {
    pub path: PathBuf,
    pub bytes: u64,
    pub kind: ResultKind,
    pub detail: String,
}

/// A permanent delete running on its own thread, so the screen keeps drawing.
struct Purge {
    /// One result per item, in the order they were asked for.
    rx: mpsc::Receiver<hold::PurgeResult>,
    /// (where it came from, size) of each item, in the same order.
    items: Vec<(String, u64)>,
    done: Vec<hold::PurgeResult>,
    /// Files and folders deleted so far, counted by the deleting thread.
    removed: Arc<AtomicU64>,
    started: Instant,
}

/// A move into holding running on its own thread. Each item is checked
/// again before it moves, which adds up over a long list.
struct Moving {
    rx: mpsc::Receiver<ResultLine>,
    items: Vec<Item>,
    done: Vec<ResultLine>,
    dry: bool,
    started: Instant,
}

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// A mark that turns while work is going on, so the screen is never still.
fn spinner(since: Instant) -> &'static str {
    SPIN[(since.elapsed().as_millis() / 100) as usize % SPIN.len()]
}

/// Time taken so far, as minutes:seconds.
fn clock(since: Instant) -> String {
    let secs = since.elapsed().as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

pub struct App {
    pub ctx: Ctx,
    pub cfg: Config,
    /// Started with `--dry-run`: cannot be turned off this session.
    pub dry_run_forced: bool,
    pub report: Option<Report>,
    pub scanning: bool,
    pub screen: Screen,
    pub cursor: usize,
    pub selected: BTreeSet<PathBuf>,
    pub results: Vec<ResultLine>,
    pub held: Vec<Entry>,
    pub held_cursor: usize,
    pub message: Option<String>,
    /// What has been typed into the search box.
    pub query: String,
    /// The search box has the keyboard: letters are text, not commands.
    pub typing: bool,
    /// Where the cursor was before the search began.
    cursor_before: usize,
    expanded: HashSet<(Tier, &'static str)>,
    expanded_other: HashSet<PathBuf>,
    /// Something on disk changed since the last scan.
    changed: bool,
    scroll: usize,
    scroll_held: usize,
    confirm_scroll: usize,
    rescan_pending: bool,
    purge: Option<Purge>,
    moving: Option<Moving>,
    /// When the scan that is running (or last ran) began.
    pub scan_started: Instant,
}

impl App {
    pub fn new(ctx: Ctx, cfg: Config, dry_run_forced: bool) -> App {
        App {
            ctx,
            cfg,
            dry_run_forced,
            report: None,
            scanning: false,
            screen: Screen::Overview,
            cursor: 0,
            selected: BTreeSet::new(),
            results: Vec::new(),
            held: Vec::new(),
            held_cursor: 0,
            message: None,
            query: String::new(),
            typing: false,
            cursor_before: 0,
            expanded: HashSet::new(),
            expanded_other: HashSet::new(),
            changed: false,
            scroll: 0,
            scroll_held: 0,
            confirm_scroll: 0,
            rescan_pending: false,
            purge: None,
            moving: None,
            scan_started: Instant::now(),
        }
    }

    /// A move or a permanent delete is under way; keys wait until it is done.
    pub fn working(&self) -> bool {
        self.purge.is_some() || self.moving.is_some()
    }

    /// Take in whatever the running work has finished, without waiting.
    pub fn poll_work(&mut self) {
        self.poll_purge();
        self.poll_move();
    }

    /// Block until the running move or delete is done.
    pub fn wait_for_work(&mut self) {
        self.wait_for_purge();
        while let Some(moving) = &mut self.moving {
            match moving.rx.recv() {
                Ok(line) => moving.done.push(line),
                Err(_) => self.finish_move(),
            }
        }
    }

    /// Move the selected items into holding, off the interface thread.
    fn start_move(&mut self) {
        let items = self.selected_items();
        let dry = self.dry_run();
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let todo = items.clone();
        std::thread::spawn(move || {
            for item in todo {
                // hold_item looks at what is running afresh for every item.
                let (kind, detail) = match hold::hold_item(&ctx, &item, dry) {
                    Ok(Outcome::Held(_)) => (ResultKind::Held, "moved to holding".to_string()),
                    Ok(Outcome::WouldHold) => (ResultKind::WouldHold, "would be moved".to_string()),
                    Ok(Outcome::Refused(r @ crate::guard::Refusal::InUse(_))) => {
                        (ResultKind::Refused, format!("skipped: {r}"))
                    }
                    Ok(Outcome::Refused(r)) => (ResultKind::Refused, format!("left alone: {r}")),
                    Err(e) => (ResultKind::Failed, format!("left alone: {e:#}")),
                };
                let line = ResultLine { path: item.path, bytes: item.bytes, kind, detail };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        self.moving = Some(Moving { rx, items, done: Vec::new(), dry, started: Instant::now() });
    }

    fn poll_move(&mut self) {
        let Some(moving) = &mut self.moving else { return };
        loop {
            match moving.rx.try_recv() {
                Ok(line) => moving.done.push(line),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        self.finish_move();
    }

    fn finish_move(&mut self) {
        let Some(Moving { done, dry, .. }) = self.moving.take() else { return };
        let moved: HashSet<&PathBuf> =
            done.iter().filter(|r| r.kind == ResultKind::Held).map(|r| &r.path).collect();
        if !moved.is_empty() {
            self.changed = true;
            // Take what moved off the list now, rather than leaving it there
            // looking untouched until the next scan has finished.
            if let Some(report) = &mut self.report {
                for group in &mut report.groups {
                    group.items.retain(|i| !moved.contains(&i.path));
                    group.bytes = group.items.iter().map(|i| i.bytes).sum();
                }
                report.groups.retain(|g| !g.items.is_empty());
                report.held_bytes +=
                    done.iter().filter(|r| r.kind == ResultKind::Held).map(|r| r.bytes).sum::<u64>();
            }
        }
        if !dry {
            self.selected.clear();
        }
        self.results = done;
        self.screen = Screen::Result;
        self.cursor = self.cursor.min(self.rows().len().saturating_sub(1));
    }

    /// A permanent delete is under way; keys wait until it is done.
    pub fn purging(&self) -> bool {
        self.purge.is_some()
    }

    /// Delete everything held, off the interface thread: a big item can take
    /// minutes, and the screen must keep drawing meanwhile.
    fn start_purge(&mut self) {
        let ids: Vec<String> = self.held.iter().map(|e| e.id.clone()).collect();
        let items = self.held.iter().map(|e| (origin(&self.ctx, e), e.bytes)).collect();
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let removed = Arc::new(AtomicU64::new(0));
        let counter = removed.clone();
        std::thread::spawn(move || {
            for id in &ids {
                for result in hold::purge_counting(&ctx, std::slice::from_ref(id), &counter) {
                    if tx.send(result).is_err() {
                        return;
                    }
                }
            }
        });
        self.purge = Some(Purge { rx, items, done: Vec::new(), removed, started: Instant::now() });
        self.poll_purge();
    }

    /// Take in whatever the running delete has finished, without waiting.
    pub fn poll_purge(&mut self) {
        let Some(purge) = &mut self.purge else { return };
        let finished = loop {
            match purge.rx.try_recv() {
                Ok(result) => purge.done.push(result),
                Err(mpsc::TryRecvError::Empty) => break false,
                Err(mpsc::TryRecvError::Disconnected) => break true,
            }
        };
        if finished {
            self.finish_purge();
        } else {
            self.message = Some(format!(
                "Deleting for good: {} of {} done, {} files removed so far.",
                purge.done.len(),
                purge.items.len(),
                purge.removed.load(Ordering::Relaxed)
            ));
        }
    }

    /// Block until the running delete is done.
    pub fn wait_for_purge(&mut self) {
        while let Some(purge) = &mut self.purge {
            match purge.rx.recv() {
                Ok(result) => purge.done.push(result),
                Err(_) => self.finish_purge(),
            }
        }
    }

    fn finish_purge(&mut self) {
        let Some(Purge { done: results, .. }) = self.purge.take() else { return };
        let freed = results.iter().filter(|r| r.outcome == hold::PurgeOutcome::Freed).count();
        let mut message = format!(
            "Permanently deleted {freed} item(s), about {}.",
            human_size(hold::freed_bytes(&results))
        );
        let left: Vec<&hold::PurgeResult> =
            results.iter().filter(|r| r.outcome != hold::PurgeOutcome::Freed).collect();
        if let Some(first) = left.first() {
            let why = match &first.outcome {
                hold::PurgeOutcome::InUse(who) => format!("still in use by {who}"),
                hold::PurgeOutcome::Failed(e) => e.clone(),
                hold::PurgeOutcome::Freed => String::new(),
            };
            message.push_str(&format!(" {} left in holding ({why}).", left.len()));
        }
        self.message = Some(message);
        self.changed = true;
        self.held = hold::held_entries(&self.ctx);
        self.held_cursor = 0;
    }

    /// A fresh scan must not replace the list the user is in the middle of confirming.
    pub fn accepts_report(&self) -> bool {
        self.screen != Screen::Confirm
    }

    /// True: start a scan now. False: one is running, so this is queued.
    pub fn request_rescan(&mut self) -> bool {
        if self.scanning {
            self.rescan_pending = true;
            false
        } else {
            true
        }
    }

    /// Was a rescan asked for while the last one ran? (Clears the request.)
    pub fn take_pending_rescan(&mut self) -> bool {
        std::mem::take(&mut self.rescan_pending)
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run_forced || self.cfg.dry_run
    }

    /// Install a fresh scan. Selections that no longer exist are dropped.
    pub fn set_report(&mut self, report: Report) {
        // A selection survives only if the item is still there, still selectable,
        // and in the same tier it was chosen in: something picked as Safe must not
        // stay picked after it has become a Review item.
        fn tiers(r: &Report) -> std::collections::HashMap<&PathBuf, Tier> {
            r.groups.iter().flat_map(|g| g.items.iter().map(|i| (&i.path, i.tier))).collect()
        }
        let new = tiers(&report);
        let old = self.report.as_ref().map(tiers).unwrap_or_default();
        self.selected.retain(|p| match new.get(p) {
            Some(Tier::Protected | Tier::InUse) | None => false,
            Some(tier) => old.get(p).is_none_or(|was| was == tier),
        });
        if !report.warnings.is_empty() {
            self.message = Some(report.warnings.join("  "));
        }
        self.report = Some(report);
        self.scanning = false;
        self.cursor = self.cursor.min(self.rows().len().saturating_sub(1));
    }

    /// The rows currently visible on the overview, top to bottom.
    pub fn rows(&self) -> Vec<Row> {
        let Some(report) = &self.report else { return Vec::new() };
        if self.searching() {
            return self.search_rows(report);
        }
        let mut rows = Vec::new();
        let mut last_tier = None;
        for (gi, g) in report.groups.iter().enumerate() {
            if last_tier != Some(g.tier) {
                rows.push(Row::Tier(g.tier));
                last_tier = Some(g.tier);
            }
            rows.push(Row::Group(gi));
            if self.expanded.contains(&(g.tier, g.name)) {
                rows.extend((0..g.items.len()).map(|ii| Row::Item(gi, ii)));
            }
        }
        if !report.other.is_empty() {
            rows.push(Row::OtherHeader);
            fn add(app: &App, n: &Node, depth: usize, rows: &mut Vec<Row>) {
                rows.push(Row::Other {
                    path: n.path.clone(),
                    bytes: n.bytes,
                    depth,
                    has_children: !n.children.is_empty(),
                });
                if app.expanded_other.contains(&n.path) {
                    for c in &n.children {
                        add(app, c, depth + 1, rows);
                    }
                }
            }
            for n in &report.other {
                add(self, n, 0, &mut rows);
            }
        }
        rows
    }

    /// The overview is showing search matches instead of the grouped list.
    pub fn searching(&self) -> bool {
        self.typing || !self.query.trim().is_empty()
    }

    /// The text the search looks at for one item: its path, then its group.
    fn item_text(&self, group: &Group, item: &Item) -> String {
        // A line break between them: one search word never spans both.
        format!("{}\n{}", display_path(&self.ctx, &item.path), group.name)
    }

    /// Every match as one flat list: closest first, then largest first.
    /// Searching only changes what is listed, never what may be selected.
    fn search_rows(&self, report: &Report) -> Vec<Row> {
        let mut found: Vec<(i64, u64, Row)> = Vec::new();
        for (gi, g) in report.groups.iter().enumerate() {
            for (ii, item) in g.items.iter().enumerate() {
                if let Some(m) = fuzzy::matches(&self.query, &self.item_text(g, item)) {
                    found.push((m.score, item.bytes, Row::Item(gi, ii)));
                }
            }
        }
        fn add(app: &App, n: &Node, found: &mut Vec<(i64, u64, Row)>) {
            if let Some(m) = fuzzy::matches(&app.query, &display_path(&app.ctx, &n.path)) {
                let row =
                    Row::Other { path: n.path.clone(), bytes: n.bytes, depth: 0, has_children: false };
                found.push((m.score, n.bytes, row));
            }
            for c in &n.children {
                add(app, c, found);
            }
        }
        for n in &report.other {
            add(self, n, &mut found);
        }
        found.sort_by_key(|(score, bytes, _)| (std::cmp::Reverse(*score), std::cmp::Reverse(*bytes)));
        found.into_iter().map(|(_, _, row)| row).collect()
    }

    fn close_search(&mut self) {
        self.query.clear();
        self.typing = false;
        self.cursor = self.cursor_before.min(self.rows().len().saturating_sub(1));
    }

    /// Keys while the search box has the keyboard.
    fn search_key(&mut self, key: KeyCode) -> Action {
        let last = self.rows().len().saturating_sub(1);
        match key {
            KeyCode::Esc => self.close_search(),
            KeyCode::Enter => {
                self.typing = false;
                if !self.searching() {
                    self.close_search();
                }
            }
            KeyCode::Backspace => {
                if self.query.pop().is_none() {
                    self.close_search();
                } else {
                    self.cursor = 0;
                }
            }
            KeyCode::Char(c) => {
                self.query.push(c);
                self.cursor = 0;
            }
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(last),
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(15),
            KeyCode::PageDown => self.cursor = (self.cursor + 15).min(last),
            _ => {}
        }
        Action::None
    }

    /// Selected items that are still allowed to be selected, largest first.
    pub fn selected_items(&self) -> Vec<Item> {
        let Some(report) = &self.report else { return Vec::new() };
        let mut items: Vec<Item> = report
            .groups
            .iter()
            .filter(|g| matches!(g.tier, Tier::Safe | Tier::Review))
            .flat_map(|g| g.items.iter())
            .filter(|i| self.selected.contains(&i.path))
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.bytes));
        items
    }

    pub fn selected_bytes(&self) -> u64 {
        self.selected_items().iter().map(|i| i.bytes).sum()
    }

    pub fn on_key(&mut self, key: KeyCode) -> Action {
        if self.working() {
            // Nothing may change under a move or delete that is still running.
            return Action::None;
        }
        self.message = None;
        match self.screen {
            Screen::Overview if self.typing => self.search_key(key),
            Screen::Overview => self.overview_key(key),
            Screen::Confirm => self.confirm_key(key),
            Screen::Result => self.back_to_overview(),
            Screen::Held => self.held_key(key),
            Screen::ConfirmPurge => self.confirm_purge_key(key),
            Screen::ConfirmDryOff => self.confirm_dry_off_key(key),
        }
    }

    fn overview_key(&mut self, key: KeyCode) -> Action {
        let rows = self.rows();
        match key {
            KeyCode::Esc if self.searching() => self.close_search(),
            KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
            KeyCode::Char('/') => {
                if !self.searching() {
                    self.cursor_before = self.cursor;
                    self.cursor = 0;
                }
                self.typing = true;
            }
            // Search results are a flat list: nothing to open or close.
            KeyCode::Right | KeyCode::Left | KeyCode::Char('l') if self.searching() => {}
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(rows.len().saturating_sub(1));
            }
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(15),
            KeyCode::PageDown => self.cursor = (self.cursor + 15).min(rows.len().saturating_sub(1)),
            KeyCode::Right | KeyCode::Char('l') => self.set_expanded(rows.get(self.cursor), true),
            KeyCode::Left => match rows.get(self.cursor) {
                Some(Row::Item(gi, _)) => {
                    // Fold the group this item belongs to and land on it.
                    let gi = *gi;
                    self.set_expanded(Some(&Row::Group(gi)), false);
                    self.cursor = rows.iter().position(|r| *r == Row::Group(gi)).unwrap_or(0);
                }
                row => self.set_expanded(row, false),
            },
            KeyCode::Char(' ') => self.toggle(rows.get(self.cursor)),
            KeyCode::Char('a') => self.toggle_all_safe(),
            KeyCode::Enter => {
                if self.selected_items().is_empty() {
                    self.message = Some(
                        "Nothing selected. Press space on an item, or a for everything safe."
                            .into(),
                    );
                } else {
                    self.confirm_scroll = 0;
                    self.screen = Screen::Confirm;
                }
            }
            KeyCode::Char('h') => {
                self.held = hold::held_entries(&self.ctx);
                self.held_cursor = 0;
                self.screen = Screen::Held;
            }
            KeyCode::Char('r') => return Action::Rescan,
            KeyCode::Char('d') => self.toggle_dry_run(),
            _ => {}
        }
        Action::None
    }

    fn set_expanded(&mut self, row: Option<&Row>, open: bool) {
        let Some(report) = &self.report else { return };
        match row {
            Some(Row::Group(gi)) => {
                let key = (report.groups[*gi].tier, report.groups[*gi].name);
                if open {
                    self.expanded.insert(key);
                } else {
                    self.expanded.remove(&key);
                }
            }
            Some(Row::Other { path, has_children: true, .. }) => {
                if open {
                    self.expanded_other.insert(path.clone());
                } else {
                    self.expanded_other.remove(path);
                }
            }
            _ => {}
        }
    }

    fn toggle(&mut self, row: Option<&Row>) {
        let Some(report) = &self.report else { return };
        match row {
            Some(Row::Item(gi, ii)) => {
                let item = &report.groups[*gi].items[*ii];
                if item.tier == Tier::InUse {
                    self.message = Some(format!(
                        "Skipped while it is {}. Nothing for you to close.",
                        item.note.as_deref().unwrap_or("in use")
                    ));
                } else if item.tier == Tier::Protected {
                    self.message = Some(format!(
                        "Protected, cannot be selected: {}",
                        item.note.as_deref().unwrap_or("failed a safety check")
                    ));
                } else if !self.selected.remove(&item.path) {
                    self.selected.insert(item.path.clone());
                }
            }
            Some(Row::Group(gi)) => {
                let g = &report.groups[*gi];
                match g.tier {
                    Tier::Safe => {
                        let all = g.items.iter().all(|i| self.selected.contains(&i.path));
                        for i in &g.items {
                            if all {
                                self.selected.remove(&i.path);
                            } else {
                                self.selected.insert(i.path.clone());
                            }
                        }
                    }
                    Tier::Review => {
                        self.message = Some(
                            "Review items are picked one at a time: press → to open, then space."
                                .into(),
                        );
                    }
                    Tier::InUse => {
                        self.message = Some(
                            "In use right now, so reclaim skips these. Nothing for you to close."
                                .into(),
                        );
                    }
                    Tier::Protected => {
                        self.message = Some("Protected items cannot be selected.".into());
                    }
                }
            }
            Some(Row::Other { .. } | Row::OtherHeader) => {
                self.message = Some(
                    "View only. reclaim removes nothing it cannot prove is rebuildable.".into(),
                );
            }
            _ => {}
        }
    }

    /// `a`: every Safe item, or while searching only the Safe items listed.
    fn toggle_all_safe(&mut self) {
        let Some(report) = &self.report else { return };
        let safe: Vec<PathBuf> = if self.searching() {
            self.rows()
                .iter()
                .filter_map(|r| match r {
                    Row::Item(gi, ii) => Some(&report.groups[*gi].items[*ii]),
                    _ => None,
                })
                .filter(|i| i.tier == Tier::Safe)
                .map(|i| i.path.clone())
                .collect()
        } else {
            report
                .groups
                .iter()
                .filter(|g| g.tier == Tier::Safe)
                .flat_map(|g| g.items.iter().map(|i| i.path.clone()))
                .collect()
        };
        if safe.is_empty() && self.searching() {
            self.message = Some("None of these matches is in the safe tier.".into());
        }
        let all = !safe.is_empty() && safe.iter().all(|p| self.selected.contains(p));
        for p in safe {
            if all {
                self.selected.remove(&p);
            } else {
                self.selected.insert(p);
            }
        }
    }

    fn toggle_dry_run(&mut self) {
        if self.dry_run_forced {
            self.message = Some("Started with --dry-run, so it stays on for this session.".into());
        } else if self.cfg.dry_run {
            self.screen = Screen::ConfirmDryOff;
        } else {
            self.cfg.dry_run = true;
            self.save_config("Dry run is on. Nothing will be moved.");
        }
    }

    fn save_config(&mut self, ok_message: &str) {
        self.message = Some(match config::save(&self.ctx, &self.cfg) {
            Ok(()) => ok_message.to_string(),
            Err(e) => format!("{ok_message} (could not save the setting: {e})"),
        });
    }

    fn confirm_key(&mut self, key: KeyCode) -> Action {
        match key {
            KeyCode::Up | KeyCode::Char('k') => {
                self.confirm_scroll = self.confirm_scroll.saturating_sub(1);
                return Action::None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.confirm_scroll += 1; // clamped when drawn
                return Action::None;
            }
            _ => {}
        }
        if key != KeyCode::Char('y') {
            self.screen = Screen::Overview;
            self.message = Some("Cancelled. Nothing was moved.".into());
            return Action::None;
        }
        self.start_move();
        Action::None
    }

    /// Back to the overview; rescan if the disk changed.
    fn back_to_overview(&mut self) -> Action {
        self.screen = Screen::Overview;
        if std::mem::take(&mut self.changed) { Action::Rescan } else { Action::None }
    }

    fn held_key(&mut self, key: KeyCode) -> Action {
        match key {
            KeyCode::Up | KeyCode::Char('k') => self.held_cursor = self.held_cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.held_cursor = (self.held_cursor + 1).min(self.held.len().saturating_sub(1));
            }
            KeyCode::Char('u') => {
                let Some(entry) = self.held.get(self.held_cursor).cloned() else {
                    return Action::None;
                };
                let shown = display_path(&self.ctx, &entry.original);
                if self.dry_run() {
                    self.message = Some(format!("Dry run: would restore {shown}"));
                } else {
                    self.message = Some(match hold::restore(&self.ctx, &entry.id) {
                        Ok(()) => {
                            self.changed = true;
                            format!("Restored {shown}")
                        }
                        Err(e) => format!("Not restored: {e:#}"),
                    });
                    self.held = hold::held_entries(&self.ctx);
                    self.held_cursor = self.held_cursor.min(self.held.len().saturating_sub(1));
                }
            }
            KeyCode::Char('P') => {
                if self.held.is_empty() {
                    self.message = Some("Nothing is held.".into());
                } else {
                    self.confirm_scroll = 0;
                    self.screen = Screen::ConfirmPurge;
                }
            }
            KeyCode::Char('q' | 'h') | KeyCode::Esc | KeyCode::Left => {
                return self.back_to_overview();
            }
            _ => {}
        }
        Action::None
    }

    fn confirm_purge_key(&mut self, key: KeyCode) -> Action {
        match key {
            KeyCode::Up | KeyCode::Char('k') => {
                self.confirm_scroll = self.confirm_scroll.saturating_sub(1);
                return Action::None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.confirm_scroll += 1; // clamped when drawn
                return Action::None;
            }
            _ => {}
        }
        self.screen = Screen::Held;
        if key != KeyCode::Char('y') {
            self.message = Some("Cancelled. Nothing was deleted.".into());
        } else if self.dry_run() {
            self.message = Some("Dry run is on: nothing was deleted.".into());
        } else {
            self.start_purge();
        }
        Action::None
    }

    fn confirm_dry_off_key(&mut self, key: KeyCode) -> Action {
        self.screen = Screen::Overview;
        if key == KeyCode::Char('y') {
            self.cfg.dry_run = false;
            self.save_config("Dry run is OFF. Confirmed items will really be moved to holding.");
        } else {
            self.message = Some("Dry run stays on.".into());
        }
        Action::None
    }
}

/// Where a held item came from, for display.
fn origin(ctx: &Ctx, e: &Entry) -> String {
    if e.original.as_os_str().is_empty() {
        format!("(no record of where this came from: holding/{})", e.id)
    } else {
        display_path(ctx, &e.original)
    }
}

fn tier_color(tier: Tier) -> Color {
    match tier {
        Tier::Safe => Color::Green,
        Tier::Review => Color::Yellow,
        Tier::InUse => Color::Cyan,
        Tier::Protected => Color::DarkGray,
    }
}

fn tier_tag(tier: Tier) -> &'static str {
    match tier {
        Tier::Safe => "safe",
        Tier::Review => "review",
        Tier::InUse => "in use",
        Tier::Protected => "protected",
    }
}

/// `text` with the characters the search landed on picked out.
/// `offset` is where `text` begins inside the string that was searched.
fn highlighted(text: &str, offset: usize, hits: &[usize]) -> Vec<Span<'static>> {
    let hit = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let mut spans: Vec<(bool, String)> = Vec::new();
    for (i, c) in text.chars().enumerate() {
        let is_hit = hits.binary_search(&(offset + i)).is_ok();
        match spans.last_mut() {
            Some((same, run)) if *same == is_hit => run.push(c),
            _ => spans.push((is_hit, c.to_string())),
        }
    }
    spans
        .into_iter()
        .map(|(is_hit, run)| if is_hit { Span::styled(run, hit) } else { Span::raw(run) })
        .collect()
}

fn tier_heading(tier: Tier) -> &'static str {
    match tier {
        Tier::Safe => "Safe to reclaim (rebuildable)",
        Tier::Review => "Review: your call, picked one at a time",
        Tier::InUse => "In use right now (skipped, nothing to close)",
        Tier::Protected => "Protected (failed a safety check, view only)",
    }
}

fn bold(text: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(color).add_modifier(Modifier::BOLD))
}
fn plain(text: impl Into<String>) -> Span<'static> {
    Span::raw(text.into())
}
fn dim(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(Color::DarkGray))
}

/// Keep `cursor` inside a window of `height` rows starting at `*scroll`.
fn window(cursor: usize, scroll: &mut usize, height: usize) -> std::ops::Range<usize> {
    let height = height.max(1);
    if cursor < *scroll {
        *scroll = cursor;
    } else if cursor >= *scroll + height {
        *scroll = cursor + 1 - height;
    }
    *scroll..*scroll + height
}

fn header(app: &App) -> Vec<Line<'static>> {
    let mut top = vec![bold("reclaim", Color::Cyan)];
    if let Some(r) = &app.report {
        let used = r.disk_total.saturating_sub(r.disk_free);
        let pct = (used * 100).checked_div(r.disk_total).unwrap_or(0);
        top.push(plain(format!(
            "   {} disk · {} free ({pct}% used)",
            human_size(r.disk_total),
            human_size(r.disk_free)
        )));
        if r.held_bytes > 0 {
            top.push(plain(format!("   · {} held, press h", human_size(r.held_bytes))));
        }
    }
    if app.dry_run() {
        top.push(bold("   [DRY RUN: nothing will be moved]", Color::Magenta));
    }
    if app.scanning && app.report.is_some() {
        top.push(bold(
            format!("   {} rescanning {}", spinner(app.scan_started), clock(app.scan_started)),
            Color::Yellow,
        ));
    }
    let n = app.selected_items().len();
    let second = if n > 0 {
        Line::from(bold(
            format!("{n} selected, {}", human_size(app.selected_bytes())),
            Color::Green,
        ))
    } else {
        Line::from("")
    };
    vec![Line::from(top), second]
}

fn overview(app: &mut App, height: usize, progress: &str) -> Vec<Line<'static>> {
    let Some(report) = &app.report else {
        return vec![
            Line::from(vec![
                bold(format!("{} Scanning", spinner(app.scan_started)), Color::Cyan),
                plain(format!(" (read-only, nothing is changed)   {}", clock(app.scan_started))),
            ]),
            Line::from(dim(format!("  measuring {progress}"))),
            Line::from(""),
            Line::from(dim("  The first look at a large home folder can take a minute or two.")),
        ];
    };
    let rows = app.rows();
    let searching = app.searching();
    let mut lines = Vec::new();
    let mut height = height;
    if searching {
        let caret = if app.typing { "▏" } else { "" };
        let count = match rows.len() {
            1 => "1 match".to_string(),
            n => format!("{n} matches"),
        };
        lines.push(Line::from(vec![
            bold(format!("/ {}{caret}", app.query), Color::Cyan),
            dim(format!("   {count}, closest first")),
        ]));
        height = height.saturating_sub(1);
    }
    let mut scroll = app.scroll;
    let visible = window(app.cursor, &mut scroll, height);
    for (index, row) in rows.iter().enumerate().skip(visible.start).take(height.max(1)) {
        let mut line = match row {
            Row::Tier(tier) => {
                let total: u64 =
                    report.groups.iter().filter(|g| g.tier == *tier).map(|g| g.bytes).sum();
                Line::from(bold(
                    format!("{:<52}{:>10}", tier_heading(*tier), human_size(total)),
                    tier_color(*tier),
                ))
            }
            Row::Group(gi) => {
                let g = &report.groups[*gi];
                let chosen = g.items.iter().filter(|i| app.selected.contains(&i.path)).count();
                let mark = match (g.tier, chosen) {
                    (Tier::Protected | Tier::InUse, _) => "   ",
                    (_, 0) => "[ ]",
                    (_, n) if n == g.items.len() => "[x]",
                    _ => "[-]",
                };
                let arrow = if app.expanded.contains(&(g.tier, g.name)) { "▾" } else { "▸" };
                Line::from(vec![
                    plain(format!("  {arrow} {mark} {:<42}", g.name)),
                    plain(format!("{:>10}", human_size(g.bytes))),
                    dim(format!("   {} item(s)", g.items.len())),
                ])
            }
            Row::Item(gi, ii) => {
                let item = &report.groups[*gi].items[*ii];
                let mark = if matches!(item.tier, Tier::Protected | Tier::InUse) {
                    "   "
                } else if app.selected.contains(&item.path) {
                    "[x]"
                } else {
                    "[ ]"
                };
                let path = display_path(&app.ctx, &item.path);
                let mut spans = if searching {
                    let group = &report.groups[*gi];
                    let hits = fuzzy::matches(&app.query, &app.item_text(group, item))
                        .map(|m| m.positions)
                        .unwrap_or_default();
                    let mut spans = vec![
                        plain(format!("  {mark} {:>10}  ", human_size(item.bytes))),
                        Span::styled(
                            format!("{:<10}", tier_tag(item.tier)),
                            Style::default().fg(tier_color(item.tier)),
                        ),
                    ];
                    spans.extend(highlighted(&path, 0, &hits));
                    spans.push(dim("  "));
                    spans.extend(
                        highlighted(group.name, path.chars().count() + 1, &hits)
                            .into_iter()
                            .map(|s| if s.style == Style::default() { dim(s.content) } else { s }),
                    );
                    spans
                } else {
                    vec![plain(format!("        {mark} {:>10}  ", human_size(item.bytes))), plain(path)]
                };
                if let Some(note) = &item.note {
                    spans.push(Span::styled(
                        format!("   ({note})"),
                        Style::default().fg(tier_color(item.tier)),
                    ));
                }
                Line::from(spans)
            }
            Row::OtherHeader => {
                let total: u64 = report.other.iter().map(|n| n.bytes).sum();
                let mut spans = vec![bold(
                    format!("{:<52}{:>10}", "Everything else in home (view only)", human_size(total)),
                    Color::Blue,
                )];
                if !report.unreadable.is_empty() {
                    spans.push(dim(format!(
                        "   {} folder(s) macOS would not let reclaim read",
                        report.unreadable.len()
                    )));
                }
                Line::from(spans)
            }
            Row::Other { path, bytes, .. } if searching => {
                let text = display_path(&app.ctx, path);
                let hits =
                    fuzzy::matches(&app.query, &text).map(|m| m.positions).unwrap_or_default();
                let mut spans = vec![
                    plain(format!("      {:>10}  ", human_size(*bytes))),
                    dim(format!("{:<10}", "view only")),
                ];
                spans.extend(highlighted(&text, 0, &hits));
                Line::from(spans)
            }
            Row::Other { path, bytes, depth, has_children } => {
                let arrow = match (has_children, app.expanded_other.contains(path)) {
                    (false, _) => " ",
                    (true, true) => "▾",
                    (true, false) => "▸",
                };
                Line::from(vec![
                    plain(format!("  {}{arrow} {:>10}  ", "  ".repeat(*depth), human_size(*bytes))),
                    plain(display_path(&app.ctx, path)),
                ])
            }
        };
        if index == app.cursor {
            line = line.style(Style::default().add_modifier(Modifier::REVERSED));
        }
        lines.push(line);
    }
    app.scroll = scroll;
    lines
}

fn confirm(app: &mut App, height: usize) -> Vec<Line<'static>> {
    let items = app.selected_items();
    let total: u64 = items.iter().map(|i| i.bytes).sum();
    let title = if app.dry_run() {
        bold("DRY RUN: nothing will be moved. This is what would happen:", Color::Magenta)
    } else {
        bold("Move these into holding? Each stays restorable until you purge it.", Color::Yellow)
    };
    let mut lines = vec![Line::from(title), Line::from("")];
    let room = height.saturating_sub(4).max(1);
    app.confirm_scroll = app.confirm_scroll.min(items.len().saturating_sub(room));
    for item in items.iter().skip(app.confirm_scroll).take(room) {
        lines.push(Line::from(vec![
            plain(format!("  {:>10}  ", human_size(item.bytes))),
            plain(display_path(&app.ctx, &item.path)),
            dim(format!("   {}", item.rule)),
            Span::styled(
                match (item.tier, &item.note) {
                    (Tier::Review, Some(note)) => format!("   REVIEW: {note}"),
                    (Tier::Review, None) => "   REVIEW item".to_string(),
                    _ => String::new(),
                },
                Style::default().fg(Color::Yellow),
            ),
        ]));
    }
    let hidden = items.len().saturating_sub(room);
    lines.push(Line::from(if hidden > 0 {
        dim(format!("  showing {room} of {}: ↑↓ to scroll", items.len()))
    } else {
        plain("")
    }));
    lines.push(Line::from(bold(
        format!("{} item(s), {} in total.", items.len(), human_size(total)),
        Color::White,
    )));
    lines
}

fn result(app: &App, height: usize) -> Vec<Line<'static>> {
    let count = |k: ResultKind| app.results.iter().filter(|r| r.kind == k).count();
    let bytes = |k: ResultKind| -> u64 {
        app.results.iter().filter(|r| r.kind == k).map(|r| r.bytes).sum()
    };
    let summary = if count(ResultKind::WouldHold) > 0 {
        format!(
            "Dry run: {} item(s), {} would be moved. Nothing was touched.",
            count(ResultKind::WouldHold),
            human_size(bytes(ResultKind::WouldHold))
        )
    } else {
        format!(
            "Moved {} item(s), {} into holding. Space is freed when you purge (h, then P).",
            count(ResultKind::Held),
            human_size(bytes(ResultKind::Held))
        )
    };
    let mut lines = vec![Line::from(bold(summary, Color::White)), Line::from("")];
    // Problems first: they are what the user needs to read.
    let mut ordered: Vec<&ResultLine> = app.results.iter().collect();
    ordered.sort_by_key(|r| !matches!(r.kind, ResultKind::Refused | ResultKind::Failed));
    for r in ordered.into_iter().take(height.saturating_sub(2)) {
        let color = match r.kind {
            ResultKind::Held => Color::Green,
            ResultKind::WouldHold => Color::Magenta,
            ResultKind::Refused | ResultKind::Failed => Color::Red,
        };
        lines.push(Line::from(vec![
            plain(format!("  {:>10}  ", human_size(r.bytes))),
            plain(display_path(&app.ctx, &r.path)),
            Span::styled(format!("   {}", r.detail), Style::default().fg(color)),
        ]));
    }
    lines
}

fn held(app: &mut App, height: usize) -> Vec<Line<'static>> {
    let total: u64 = app.held.iter().map(|e| e.bytes).sum();
    let mut lines = vec![
        Line::from(bold(
            format!("Held by reclaim: {} item(s), {}", app.held.len(), human_size(total)),
            Color::Cyan,
        )),
        Line::from(dim(format!("  kept in {}", display_path(&app.ctx, &app.ctx.holding_dir)))),
    ];
    if app.held.is_empty() {
        lines.push(Line::from("  Nothing is held."));
        return lines;
    }
    let room = height.saturating_sub(2).max(1);
    let mut scroll = app.scroll_held;
    let visible = window(app.held_cursor, &mut scroll, room);
    app.scroll_held = scroll;
    for (index, e) in app.held.iter().enumerate().skip(visible.start).take(room) {
        let mut line = Line::from(vec![
            plain(format!("  {:>10}  ", human_size(e.bytes))),
            plain(origin(&app.ctx, e)),
            dim(format!("   held {}", e.time)),
            Span::styled(
                if e.state == hold::State::PurgeFailed { "   cannot be restored, only purged" } else { "" },
                Style::default().fg(Color::Red),
            ),
        ]);
        if index == app.held_cursor {
            line = line.style(Style::default().add_modifier(Modifier::REVERSED));
        }
        lines.push(line);
    }
    lines
}

/// What the held screen shows while a permanent delete is running.
fn purging(purge: &Purge, height: usize) -> Vec<Line<'static>> {
    const BAR: usize = 30;
    let elapsed = purge.started.elapsed();
    let spin = spinner(purge.started);
    let total: u64 = purge.items.iter().map(|(_, bytes)| bytes).sum();
    let done: u64 = purge.items.iter().take(purge.done.len()).map(|(_, bytes)| bytes).sum();
    let filled = ((done as u128 * BAR as u128).checked_div(total as u128).unwrap_or(0) as usize).min(BAR);
    let secs = elapsed.as_secs();
    let mut lines = vec![
        Line::from(bold(
            format!("{spin} Deleting for good: {} of {} item(s) done", purge.done.len(), purge.items.len()),
            Color::Red,
        )),
        Line::from(vec![
            plain(format!("  {}{}", "█".repeat(filled), "░".repeat(BAR - filled))),
            plain(format!("  {} of {}", human_size(done), human_size(total))),
        ]),
        Line::from(dim(format!(
            "  {} files removed · {}:{:02} so far",
            purge.removed.load(Ordering::Relaxed),
            secs / 60,
            secs % 60
        ))),
        Line::from(""),
    ];
    // Keep the item being deleted in view.
    let room = height.saturating_sub(lines.len()).max(1);
    let first = (purge.done.len() + 1).saturating_sub(room);
    for (index, (path, bytes)) in purge.items.iter().enumerate().skip(first).take(room) {
        let size = format!("{:>10}  ", human_size(*bytes));
        lines.push(match purge.done.get(index) {
            Some(r) if r.outcome == hold::PurgeOutcome::Freed => {
                Line::from(vec![bold("  ✓ ", Color::Green), dim(size), dim(path.clone())])
            }
            Some(_) => Line::from(vec![
                bold("  ! ", Color::Yellow),
                plain(size),
                plain(path.clone()),
                dim("   left in holding"),
            ]),
            None if index == purge.done.len() => Line::from(vec![
                bold(format!("  {spin} "), Color::Red),
                bold(size, Color::Reset),
                bold(path.clone(), Color::Reset),
            ]),
            None => Line::from(vec![plain("    "), plain(size), plain(path.clone())]),
        });
    }
    lines
}

/// What is shown while the selected items are being moved into holding.
fn moving(ctx: &Ctx, job: &Moving, height: usize) -> Vec<Line<'static>> {
    let spin = spinner(job.started);
    let verb = if job.dry { "Checking (dry run, nothing is moved)" } else { "Moving into holding" };
    let mut lines = vec![
        Line::from(bold(
            format!("{spin} {verb}: {} of {} item(s) done   {}", job.done.len(), job.items.len(), clock(job.started)),
            Color::Yellow,
        )),
        Line::from(dim("  Each item is checked once more before it moves.")),
        Line::from(""),
    ];
    // Keep the item being worked on in view.
    let room = height.saturating_sub(lines.len()).max(1);
    let first = (job.done.len() + 1).saturating_sub(room);
    for (index, item) in job.items.iter().enumerate().skip(first).take(room) {
        let size = format!("{:>10}  ", human_size(item.bytes));
        let path = display_path(ctx, &item.path);
        lines.push(match job.done.get(index) {
            Some(r) if matches!(r.kind, ResultKind::Held | ResultKind::WouldHold) => {
                Line::from(vec![bold("  ✓ ", Color::Green), dim(size), dim(path)])
            }
            Some(r) => Line::from(vec![
                bold("  ! ", Color::Red),
                plain(size),
                plain(path),
                dim(format!("   {}", r.detail)),
            ]),
            None if index == job.done.len() => Line::from(vec![
                bold(format!("  {spin} "), Color::Yellow),
                bold(size, Color::Reset),
                bold(path, Color::Reset),
            ]),
            None => Line::from(vec![plain("    "), plain(size), plain(path)]),
        });
    }
    lines
}

pub fn draw(frame: &mut Frame, app: &mut App, progress: &str) {
    let [head, body, foot] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(0), Constraint::Length(2)])
            .areas(frame.area());
    let height = body.height as usize;
    frame.render_widget(Paragraph::new(header(app)), head);

    let (lines, help) = match app.screen {
        _ if app.purge.is_some() => {
            let lines = app.purge.as_ref().map(|p| purging(p, height)).unwrap_or_default();
            (lines, "deleting: keys wait until it is done    ctrl-c quit once it is done")
        }
        _ if app.moving.is_some() => {
            let lines = app.moving.as_ref().map(|m| moving(&app.ctx, m, height)).unwrap_or_default();
            (lines, "moving: keys wait until it is done    ctrl-c quit once it is done")
        }
        Screen::Overview if app.report.is_none() => (overview(app, height, progress), "q quit"),
        Screen::Overview => {
            let help = if app.typing {
                "type to search  ↑↓ move  enter keep these matches  esc clear the search"
            } else if app.searching() {
                "↑↓ move  space select  a all safe shown  enter review  / edit search  esc clear the search  q quit"
            } else {
                "↑↓ move  →← open/close  space select  a all safe  / search  enter review  h held  d dry run  r rescan  q quit"
            };
            (overview(app, height, progress), help)
        }
        Screen::Confirm => (confirm(app, height), "y proceed    any other key cancels    ↑↓ scroll"),
        Screen::Result => (result(app, height), "press any key"),
        Screen::Held => (
            held(app, height),
            "↑↓ move  u restore this one  P permanently delete all held  esc back",
        ),
        Screen::ConfirmPurge => {
            let total: u64 = app.held.iter().map(|e| e.bytes).sum();
            let mut lines = vec![
                Line::from(bold(
                    format!(
                        "Permanently delete {} held item(s), {}?",
                        app.held.len(),
                        human_size(total)
                    ),
                    Color::Red,
                )),
                Line::from("This cannot be undone. Only reclaim's holding folder is touched."),
                Line::from("Anything a program still has open is left in holding."),
                Line::from(""),
            ];
            let room = height.saturating_sub(5).max(1);
            app.confirm_scroll = app.confirm_scroll.min(app.held.len().saturating_sub(room));
            for e in app.held.iter().skip(app.confirm_scroll).take(room) {
                lines.push(Line::from(vec![
                    plain(format!("  {:>10}  ", human_size(e.bytes))),
                    plain(origin(&app.ctx, e)),
                    dim(format!("   held {}", e.time)),
                ]));
            }
            if app.held.len() > room {
                lines.push(Line::from(dim(format!(
                    "  showing {room} of {}: ↑↓ to scroll",
                    app.held.len()
                ))));
            }
            (lines, "y delete for good    any other key cancels    ↑↓ scroll")
        }
        Screen::ConfirmDryOff => (
            vec![
                Line::from(bold("Turn off dry run?", Color::Yellow)),
                Line::from("Items you confirm will really be moved into holding."),
                Line::from("They stay restorable until you purge them."),
            ],
            "y turn off    any other key keeps it on",
        ),
    };
    frame.render_widget(Paragraph::new(lines), body);

    let message = app.message.clone().unwrap_or_default();
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(message, Style::default().fg(Color::Yellow))),
            Line::from(dim(help)),
        ]),
        foot,
    );
}

/// Run the full-screen app until the user quits.
/// `notice` is shown once at the bottom when the app opens.
pub fn run(
    ctx: Ctx,
    cfg: Config,
    dry_run_forced: bool,
    notice: Option<String>,
) -> anyhow::Result<()> {
    let mut app = App::new(ctx, cfg, dry_run_forced);
    app.message = notice;
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, app);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut ratatui::DefaultTerminal, mut app: App) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<Report>();
    let progress = Arc::new(Mutex::new(String::new()));
    let start_scan = |app: &mut App| {
        app.scanning = true;
        app.scan_started = Instant::now();
        app.ctx.now = SystemTime::now();
        let ctx = app.ctx.clone();
        let opts = ScanOptions {
            roots: app.cfg.roots.clone(),
            active_days: app.cfg.active_days,
            measure_other: true,
        };
        let (tx, progress) = (tx.clone(), progress.clone());
        std::thread::spawn(move || {
            let report = scan(&ctx, &opts, &|path| {
                if let Ok(mut shown) = progress.try_lock() {
                    *shown = display_path(&ctx, path);
                }
            });
            let _ = tx.send(report);
        });
    };
    start_scan(&mut app);
    loop {
        let shown = progress.lock().map(|s| s.clone()).unwrap_or_default();
        app.poll_work();
        terminal.draw(|frame| draw(frame, &mut app, &shown))?;
        if app.accepts_report()
            && let Ok(report) = rx.try_recv()
        {
            // Keep a notice that is already showing unless the scan has news.
            let showing = app.message.take();
            app.set_report(report);
            app.message = app.message.take().or(showing);
            if app.take_pending_rescan() {
                start_scan(&mut app);
            }
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if app.working() {
                // Stopping halfway would leave an item half done.
                ratatui::restore();
                println!("Finishing the work that is under way, then quitting…");
                app.wait_for_work();
            }
            break;
        }
        match app.on_key(key.code) {
            Action::Quit => break,
            Action::Rescan if app.request_rescan() => start_scan(&mut app),
            Action::Rescan => {
                app.message =
                    Some("A scan is already running; a fresh one will follow it.".into());
            }
            _ => {}
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn file(root: &Path, rel: &str, age_days: u64) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "x").unwrap();
        let when = SystemTime::now() - Duration::from_secs(age_days * 86_400);
        fs::File::options().write(true).open(&p).unwrap().set_modified(when).unwrap();
    }

    /// Fake home: two idle JS projects (Safe), one live project (Review),
    /// one emulator (Review), one node_modules with a .git inside (Protected).
    fn app(dry_run: bool) -> (TempDir, App) {
        let t = TempDir::new().unwrap();
        let h = t.path();
        for name in ["a", "b"] {
            file(h, &format!("code/{name}/package.json"), 30);
            file(h, &format!("code/{name}/node_modules/p/i.js"), 30);
        }
        file(h, "code/live/package.json", 0);
        file(h, "code/live/node_modules/p/i.js", 0);
        file(h, "code/odd/package.json", 30);
        file(h, "code/odd/node_modules/.git/HEAD", 30);
        file(h, ".android/avd/pixel.avd/disk.img", 30);
        let ctx = Ctx::for_test(h);
        let mut cfg = Config::defaults(&ctx);
        cfg.dry_run = dry_run;
        let opts = ScanOptions { roots: cfg.roots.clone(), active_days: 3, measure_other: false };
        let report = scan(&ctx, &opts, &|_| {});
        let mut app = App::new(ctx, cfg, false);
        app.set_report(report);
        (t, app)
    }

    fn keys(app: &mut App, keys: &[KeyCode]) -> Action {
        let mut last = Action::None;
        for k in keys {
            last = app.on_key(*k);
            // Moves and permanent deletes run on their own thread; let them finish.
            app.wait_for_work();
        }
        last
    }
    fn ch(c: char) -> KeyCode {
        KeyCode::Char(c)
    }
    /// Put the cursor on the first row matching `pred`.
    fn goto(app: &mut App, pred: impl Fn(&App, &Row) -> bool) {
        let rows = app.rows();
        app.cursor = rows.iter().position(|r| pred(app, r)).expect("row not found");
    }
    fn group_row(tier: Tier) -> impl Fn(&App, &Row) -> bool {
        move |app, r| matches!(r, Row::Group(gi) if app.report.as_ref().unwrap().groups[*gi].tier == tier)
    }
    fn item_row(tier: Tier) -> impl Fn(&App, &Row) -> bool {
        move |app, r| matches!(r, Row::Item(gi, _) if app.report.as_ref().unwrap().groups[*gi].tier == tier)
    }
    fn tiers_of_selected(app: &App) -> Vec<Tier> {
        app.selected_items().iter().map(|i| i.tier).collect()
    }

    #[test]
    fn a_selects_every_safe_item_and_nothing_else() {
        let (_t, mut app) = app(true);
        keys(&mut app, &[ch('a')]);
        assert_eq!(tiers_of_selected(&app), [Tier::Safe, Tier::Safe]);
        keys(&mut app, &[ch('a')]);
        assert!(app.selected.is_empty(), "a again clears");
    }

    #[test]
    fn space_on_a_safe_group_toggles_all_its_items() {
        let (_t, mut app) = app(true);
        goto(&mut app, group_row(Tier::Safe));
        keys(&mut app, &[ch(' ')]);
        assert_eq!(app.selected.len(), 2);
        keys(&mut app, &[ch(' ')]);
        assert!(app.selected.is_empty());
    }

    #[test]
    fn space_on_a_review_group_selects_nothing() {
        let (_t, mut app) = app(true);
        goto(&mut app, group_row(Tier::Review));
        keys(&mut app, &[ch(' ')]);
        assert!(app.selected.is_empty());
        assert!(app.message.as_deref().unwrap().contains("one at a time"));
    }

    #[test]
    fn a_review_item_can_be_picked_individually() {
        let (_t, mut app) = app(true);
        goto(&mut app, group_row(Tier::Review));
        keys(&mut app, &[KeyCode::Right]);
        goto(&mut app, item_row(Tier::Review));
        keys(&mut app, &[ch(' ')]);
        assert_eq!(tiers_of_selected(&app), [Tier::Review]);
    }

    #[test]
    fn protected_items_cannot_be_selected() {
        let (_t, mut app) = app(true);
        goto(&mut app, group_row(Tier::Protected));
        keys(&mut app, &[ch(' '), KeyCode::Right]);
        goto(&mut app, item_row(Tier::Protected));
        keys(&mut app, &[ch(' ')]);
        assert!(app.selected.is_empty());
        assert!(app.message.as_deref().unwrap().contains("Protected"));
    }

    #[test]
    fn enter_with_nothing_selected_stays_on_the_overview() {
        let (_t, mut app) = app(true);
        keys(&mut app, &[KeyCode::Enter]);
        assert_eq!(app.screen, Screen::Overview);
        assert!(app.message.is_some());
    }

    #[test]
    fn anything_but_y_at_the_confirmation_moves_nothing() {
        let (t, mut app) = app(false);
        for cancel in [ch('n'), KeyCode::Enter, KeyCode::Esc, ch('Y'), ch(' ')] {
            keys(&mut app, &[ch('a'), KeyCode::Enter]);
            assert_eq!(app.screen, Screen::Confirm);
            keys(&mut app, &[cancel]);
            assert_eq!(app.screen, Screen::Overview);
            keys(&mut app, &[ch('a')]); // clear
        }
        assert!(t.path().join("code/a/node_modules").exists());
        assert!(hold::held_entries(&app.ctx).is_empty());
    }

    #[test]
    fn confirming_in_dry_run_moves_nothing() {
        let (t, mut app) = app(true);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y')]);
        assert_eq!(app.screen, Screen::Result);
        assert_eq!(app.results.len(), 2);
        assert!(app.results.iter().all(|r| r.kind == ResultKind::WouldHold));
        assert!(t.path().join("code/a/node_modules").exists());
        assert!(t.path().join("code/b/node_modules").exists());
        assert_eq!(keys(&mut app, &[KeyCode::Enter]), Action::None, "nothing changed, no rescan");
        assert_eq!(app.selected.len(), 2, "selection is kept after a dry run");
    }

    #[test]
    fn confirming_for_real_moves_only_the_selected_items_then_asks_for_a_rescan() {
        let (t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y')]);
        assert!(app.results.iter().all(|r| r.kind == ResultKind::Held));
        assert!(!t.path().join("code/a/node_modules").exists());
        assert!(!t.path().join("code/b/node_modules").exists());
        assert!(t.path().join("code/live/node_modules").exists());
        assert!(t.path().join("code/odd/node_modules").exists());
        assert!(t.path().join(".android/avd/pixel.avd").exists());
        assert_eq!(hold::held_entries(&app.ctx).len(), 2);
        assert_eq!(keys(&mut app, &[KeyCode::Enter]), Action::Rescan);
        assert_eq!(app.screen, Screen::Overview);
    }

    #[test]
    fn turning_dry_run_off_needs_a_y_and_is_saved() {
        let (_t, mut app) = app(true);
        keys(&mut app, &[ch('d'), ch('n')]);
        assert!(app.dry_run());
        keys(&mut app, &[ch('d'), ch('y')]);
        assert!(!app.dry_run());
        assert!(!config::load(&app.ctx).dry_run);
        keys(&mut app, &[ch('d')]);
        assert!(app.dry_run(), "turning it back on needs no confirmation");
        assert!(config::load(&app.ctx).dry_run);
    }

    #[test]
    fn dry_run_flag_cannot_be_turned_off_in_the_app() {
        let (t, mut app) = app(false);
        app.dry_run_forced = true;
        keys(&mut app, &[ch('d'), ch('y')]);
        assert!(app.dry_run());
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y')]);
        assert!(t.path().join("code/a/node_modules").exists());
    }

    #[test]
    fn held_screen_restores_one_item() {
        let (t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter, ch('h')]);
        assert_eq!((app.screen, app.held.len()), (Screen::Held, 2));
        let original = app.held[0].original.clone();
        keys(&mut app, &[ch('u')]);
        assert!(original.exists());
        assert_eq!(app.held.len(), 1);
        assert_eq!(keys(&mut app, &[KeyCode::Esc]), Action::Rescan);
        drop(t);
    }

    #[test]
    fn purge_needs_capital_p_then_y() {
        let (_t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter, ch('h')]);
        keys(&mut app, &[ch('p')]);
        assert_eq!(app.screen, Screen::Held, "lowercase p does nothing");
        keys(&mut app, &[ch('P'), ch('n')]);
        assert_eq!(hold::held_entries(&app.ctx).len(), 2);
        keys(&mut app, &[ch('P'), ch('y')]);
        assert!(hold::held_entries(&app.ctx).is_empty());
        assert!(app.held.is_empty());
        assert!(!app.ctx.holding_dir.read_dir().unwrap().any(|_| true));
    }

    #[test]
    fn the_purge_runs_in_the_background_and_keys_wait_for_it() {
        let (_t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter, ch('h'), ch('P')]);
        // Straight to the app, not through `keys`, which waits for the delete.
        assert_eq!(app.on_key(ch('y')), Action::None);
        assert!(app.purging(), "the key handler must not do the deleting itself");
        assert_eq!(app.screen, Screen::Held);
        assert!(app.message.clone().unwrap().contains("Deleting for good"));
        {
            use ratatui::Terminal;
            use ratatui::backend::TestBackend;
            for (w, h) in [(100, 30), (20, 5), (1, 1)] {
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &mut app, "")).unwrap();
                let text: String =
                    term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
                assert!(w < 100 || text.contains("0 of 2 item(s) done"), "{text}");
                assert!(w < 100 || text.contains("files removed"), "{text}");
            }
        }
        // Restore and leave are both ignored until the delete is done.
        assert_eq!(app.on_key(ch('u')), Action::None);
        assert_eq!(app.on_key(KeyCode::Esc), Action::None);
        assert_eq!((app.screen, app.held.len()), (Screen::Held, 2));
        app.wait_for_purge();
        assert!(!app.purging());
        assert!(app.held.is_empty());
        assert!(hold::held_entries(&app.ctx).is_empty());
        assert!(app.message.clone().unwrap().contains("deleted 2 item"));
        assert_eq!(app.on_key(KeyCode::Esc), Action::Rescan);
    }

    #[test]
    fn the_move_runs_in_the_background_and_keys_wait_for_it() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter]);
        // Straight to the app, not through `keys`, which waits for the move.
        assert_eq!(app.on_key(ch('y')), Action::None);
        assert!(app.working(), "the key handler must not do the moving itself");
        for (w, h) in [(100, 30), (20, 5), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app, "")).unwrap();
            let text: String =
                term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
            assert!(w < 100 || text.contains("Moving into holding: 0 of 2 item(s) done"), "{text}");
        }
        // Nothing gets through until the move is done.
        assert_eq!(app.on_key(ch('q')), Action::None);
        assert_eq!(app.screen, Screen::Confirm);
        app.wait_for_work();
        assert!(!app.working());
        assert_eq!(app.screen, Screen::Result);
        assert_eq!(app.results.iter().filter(|r| r.kind == ResultKind::Held).count(), 2);
        assert!(!t.path().join("code/a/node_modules").exists());
    }

    #[test]
    fn what_was_moved_leaves_the_list_at_once_without_waiting_for_a_rescan() {
        let (_t, mut app) = app(false);
        let before: Vec<PathBuf> = app
            .report
            .iter()
            .flat_map(|r| r.groups.iter().flat_map(|g| g.items.iter().map(|i| i.path.clone())))
            .collect();
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y')]);
        let moved: Vec<PathBuf> = app.results.iter().map(|r| r.path.clone()).collect();
        assert_eq!(moved.len(), 2);
        let report = app.report.as_ref().unwrap();
        let after: Vec<&PathBuf> =
            report.groups.iter().flat_map(|g| g.items.iter().map(|i| &i.path)).collect();
        assert_eq!(after.len(), before.len() - 2);
        assert!(moved.iter().all(|p| !after.contains(&p)));
        assert!(report.groups.iter().all(|g| !g.items.is_empty()));
        assert!(report.held_bytes > 0);
        assert!(app.cursor < app.rows().len().max(1));
    }

    #[test]
    fn a_dry_run_move_leaves_the_list_as_it_was() {
        let (_t, mut app) = app(true);
        let count = |app: &App| app.report.as_ref().unwrap().groups.iter().map(|g| g.items.len()).sum::<usize>();
        let before = count(&app);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y')]);
        assert_eq!(app.screen, Screen::Result);
        assert_eq!(count(&app), before);
    }

    #[test]
    fn scanning_shows_a_clock_and_what_is_being_measured() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (_t, mut app) = app(false);
        let draw_text = |app: &mut App| {
            let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
            term.draw(|f| draw(f, app, "~/code")).unwrap();
            term.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>()
        };
        app.scanning = true;
        let text = draw_text(&mut app);
        assert!(text.contains("rescanning 0:0"), "{text}");
        app.report = None;
        let text = draw_text(&mut app);
        assert!(text.contains("Scanning") && text.contains("0:0"), "{text}");
        assert!(text.contains("measuring ~/code"), "{text}");
    }

    #[test]
    fn polling_a_running_purge_never_waits_and_picks_up_the_end() {
        let (_t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter, ch('h'), ch('P')]);
        app.on_key(ch('y'));
        let started = std::time::Instant::now();
        while app.purging() {
            app.poll_purge();
            assert!(started.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(app.held.is_empty());
        assert!(app.message.clone().unwrap().contains("deleted 2 item"));
    }

    #[test]
    fn purge_and_restore_do_nothing_in_dry_run() {
        let (_t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter]);
        app.cfg.dry_run = true;
        keys(&mut app, &[ch('h'), ch('u'), ch('P'), ch('y')]);
        assert_eq!(hold::held_entries(&app.ctx).len(), 2);
    }

    #[test]
    fn a_new_scan_drops_selections_that_no_longer_exist() {
        let (t, mut app) = app(true);
        keys(&mut app, &[ch('a')]);
        fs::remove_dir_all(t.path().join("code/a/node_modules")).unwrap();
        let opts = ScanOptions { roots: app.cfg.roots.clone(), active_days: 3, measure_other: false };
        let report = scan(&app.ctx, &opts, &|_| {});
        app.set_report(report);
        assert_eq!(app.selected.len(), 1);
    }

    #[test]
    fn every_screen_draws_without_panicking_even_when_tiny() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (_t, mut app) = app(false);
        for (w, h) in [(100, 30), (20, 5), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            app.screen = Screen::Overview;
            term.draw(|f| draw(f, &mut app, "")).unwrap();
            keys(&mut app, &[ch('a'), KeyCode::Enter]);
            term.draw(|f| draw(f, &mut app, "")).unwrap();
            for s in [Screen::Result, Screen::Held, Screen::ConfirmPurge, Screen::ConfirmDryOff] {
                app.screen = s;
                term.draw(|f| draw(f, &mut app, "")).unwrap();
            }
            keys(&mut app, &[ch('a')]);
        }
        app.report = None;
        app.scanning = true;
        app.screen = Screen::Overview;
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw(f, &mut app, "~/code")).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Scanning"));
    }

    #[test]
    fn a_rescan_deselects_items_that_stopped_being_safe() {
        let (t, mut app) = app(false);
        keys(&mut app, &[ch('a')]);
        assert_eq!(app.selected.len(), 2);
        // The user starts working in project `a`: its node_modules is now "in use".
        file(t.path(), "code/a/package.json", 0);
        let opts = ScanOptions { roots: app.cfg.roots.clone(), active_days: 3, measure_other: false };
        let report = scan(&app.ctx, &opts, &|_| {});
        app.set_report(report);
        assert_eq!(tiers_of_selected(&app), [Tier::Safe], "the Review item must not ride along");
    }

    #[test]
    fn a_new_scan_is_not_swapped_in_while_confirming() {
        let (_t, mut app) = app(false);
        assert!(app.accepts_report());
        keys(&mut app, &[ch('a'), KeyCode::Enter]);
        assert_eq!(app.screen, Screen::Confirm);
        assert!(!app.accepts_report());
    }

    // --- in use and other corner cases ---

    fn rescan_with_a_in_use(t: &TempDir, app: &mut App) {
        let f = t.path().canonicalize().unwrap().join("code/a/node_modules/p/i.js");
        let busy = crate::busy::Snapshot::from_procs(vec![crate::busy::Proc {
            pid: 7,
            name: "node".into(),
            cwd: None,
            open: vec![f],
        }]);
        let opts = ScanOptions { roots: app.cfg.roots.clone(), active_days: 3, measure_other: false };
        let report = crate::scan::scan_with(&app.ctx, &opts, &busy, &|_| {});
        app.set_report(report);
    }

    #[test]
    fn in_use_items_are_skipped_by_select_all_and_cannot_be_picked() {
        let (t, mut app) = app(false);
        rescan_with_a_in_use(&t, &mut app);
        keys(&mut app, &[ch('a')]);
        assert_eq!(app.selected.len(), 1);
        assert!(app.selected.iter().all(|p| p.ends_with("code/b/node_modules")));
        keys(&mut app, &[ch('a')]);
        goto(&mut app, group_row(Tier::InUse));
        keys(&mut app, &[ch(' '), KeyCode::Right]);
        goto(&mut app, item_row(Tier::InUse));
        keys(&mut app, &[ch(' ')]);
        assert!(app.selected.is_empty());
        assert!(app.message.as_deref().unwrap().contains("Nothing for you to close"));
    }

    #[test]
    fn a_selected_item_that_comes_into_use_is_deselected_on_rescan() {
        let (t, mut app) = app(false);
        keys(&mut app, &[ch('a')]);
        rescan_with_a_in_use(&t, &mut app);
        assert_eq!(app.selected.len(), 1);
    }

    #[test]
    fn a_rescan_asked_for_during_a_scan_is_queued_not_dropped() {
        let (_t, mut app) = app(false);
        assert!(app.request_rescan(), "idle: start now");
        app.scanning = true;
        assert!(!app.request_rescan(), "busy: do not start a second one");
        assert!(app.take_pending_rescan());
        assert!(!app.take_pending_rescan(), "only once");
    }

    #[test]
    fn the_purge_confirmation_scrolls_instead_of_cancelling() {
        let (_t, mut app) = app(false);
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter, ch('h'), ch('P')]);
        keys(&mut app, &[KeyCode::Down, KeyCode::Up, ch('j'), ch('k')]);
        assert_eq!(app.screen, Screen::ConfirmPurge);
        keys(&mut app, &[ch('n')]);
        assert_eq!(app.screen, Screen::Held);
        assert_eq!(hold::held_entries(&app.ctx).len(), 2);
    }

    #[test]
    fn purge_says_what_it_left_behind() {
        use std::os::unix::fs::PermissionsExt;
        let (t, mut app) = app(false);
        fs::create_dir_all(t.path().join("code/a/node_modules/p/locked")).unwrap();
        fs::write(t.path().join("code/a/node_modules/p/locked/f"), "x").unwrap();
        keys(&mut app, &[ch('a'), KeyCode::Enter, ch('y'), KeyCode::Enter, ch('h')]);
        let stuck = app.held.iter().find(|e| e.original.ends_with("code/a/node_modules")).unwrap();
        let locked = stuck.held.join("p/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        keys(&mut app, &[ch('P'), ch('y')]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let msg = app.message.clone().unwrap();
        assert!(msg.contains("deleted 1 item"), "{msg}");
        assert!(msg.contains("1 left in holding"), "{msg}");
        assert_eq!(app.held.len(), 1);
    }

    fn search(app: &mut App, query: &str) {
        app.on_key(ch('/'));
        for c in query.chars() {
            app.on_key(ch(c));
        }
    }
    /// The item paths on screen, top to bottom, as the user reads them.
    fn shown(app: &App) -> Vec<String> {
        let report = app.report.as_ref().unwrap();
        app.rows()
            .iter()
            .filter_map(|r| match r {
                Row::Item(gi, ii) => Some(display_path(&app.ctx, &report.groups[*gi].items[*ii].path)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typing_after_slash_narrows_the_list_to_matching_items() {
        let (_t, mut app) = app(true);
        search(&mut app, "pixel");
        assert_eq!(shown(&app), ["~/.android/avd/pixel.avd"]);
        assert_eq!(app.rows().len(), 1, "no headings, no groups, only matches");
    }

    #[test]
    fn search_finds_items_inside_closed_groups_and_by_group_name() {
        let (_t, mut app) = app(true);
        search(&mut app, "emulators");
        assert_eq!(shown(&app), ["~/.android/avd/pixel.avd"]);
    }

    #[test]
    fn the_closest_match_is_listed_first() {
        let (_t, mut app) = app(true);
        search(&mut app, "odd");
        assert_eq!(shown(&app)[0], "~/code/odd/node_modules");
        assert_eq!(app.cursor, 0);
    }

    #[test]
    fn letters_typed_into_the_search_are_not_commands() {
        let (_t, mut app) = app(true);
        search(&mut app, "a");
        assert!(app.selected.is_empty(), "a must not select everything safe");
        assert_eq!(keys(&mut app, &[ch('q'), ch('r'), ch('d'), ch('h'), ch(' ')]), Action::None);
        assert_eq!(app.screen, Screen::Overview);
        assert!(app.selected.is_empty());
        assert!(shown(&app).is_empty(), "nothing matches \"aqrdh\"");
    }

    #[test]
    fn enter_keeps_the_matches_so_one_can_be_selected() {
        let (_t, mut app) = app(true);
        search(&mut app, "code/b");
        assert_eq!(keys(&mut app, &[KeyCode::Enter]), Action::None);
        assert_eq!(app.screen, Screen::Overview, "enter closes the box, it does not confirm");
        keys(&mut app, &[ch(' ')]);
        let picked: Vec<_> = app.selected.iter().map(|p| display_path(&app.ctx, p)).collect();
        assert_eq!(picked, ["~/code/b/node_modules"]);
    }

    #[test]
    fn a_while_searching_selects_only_the_safe_matches() {
        let (_t, mut app) = app(true);
        search(&mut app, "code/b");
        keys(&mut app, &[KeyCode::Enter, ch('a')]);
        let picked: Vec<_> = app.selected.iter().map(|p| display_path(&app.ctx, p)).collect();
        assert_eq!(picked, ["~/code/b/node_modules"], "the other safe item is not on screen");
        keys(&mut app, &[ch('a')]);
        assert!(app.selected.is_empty(), "a again clears them");
    }

    #[test]
    fn a_while_searching_never_selects_review_items() {
        let (_t, mut app) = app(true);
        search(&mut app, "pixel");
        keys(&mut app, &[KeyCode::Enter, ch('a')]);
        assert!(app.selected.is_empty());
    }

    #[test]
    fn search_cannot_select_a_protected_item() {
        let (_t, mut app) = app(true);
        search(&mut app, "odd");
        keys(&mut app, &[KeyCode::Enter, ch(' ')]);
        assert!(app.selected.is_empty());
        assert!(app.message.as_deref().unwrap().contains("Protected"));
    }

    #[test]
    fn escape_clears_the_search_before_it_quits() {
        let (_t, mut app) = app(true);
        let before = app.rows();
        search(&mut app, "pixel");
        assert_eq!(keys(&mut app, &[KeyCode::Esc]), Action::None, "while typing");
        assert_eq!(app.rows(), before);
        search(&mut app, "pixel");
        assert_eq!(keys(&mut app, &[KeyCode::Enter, KeyCode::Esc]), Action::None, "after enter");
        assert_eq!(app.rows(), before);
        assert_eq!(keys(&mut app, &[KeyCode::Esc]), Action::Quit);
    }

    #[test]
    fn backspace_edits_the_search_and_closes_it_when_empty() {
        let (_t, mut app) = app(true);
        let before = app.rows();
        search(&mut app, "pixelz");
        assert!(shown(&app).is_empty());
        keys(&mut app, &[KeyCode::Backspace]);
        assert_eq!(shown(&app), ["~/.android/avd/pixel.avd"]);
        for _ in 0..6 {
            keys(&mut app, &[KeyCode::Backspace]);
        }
        assert_eq!(app.rows(), before);
        assert_eq!(keys(&mut app, &[ch('q')]), Action::Quit, "typing is over");
    }

    #[test]
    fn arrows_move_through_matches_while_typing() {
        let (_t, mut app) = app(true);
        search(&mut app, "node");
        assert!(shown(&app).len() >= 4);
        keys(&mut app, &[KeyCode::Down, KeyCode::Down, KeyCode::Up]);
        assert_eq!(app.cursor, 1);
        keys(&mut app, &[ch('m')]);
        assert_eq!(app.cursor, 0, "a new letter goes back to the best match");
    }

    #[test]
    fn selections_made_outside_the_search_survive_it() {
        let (_t, mut app) = app(true);
        keys(&mut app, &[ch('a')]);
        search(&mut app, "pixel");
        keys(&mut app, &[KeyCode::Enter, ch(' '), KeyCode::Esc]);
        assert_eq!(tiers_of_selected(&app).len(), 3);
        keys(&mut app, &[KeyCode::Enter]);
        assert_eq!(app.screen, Screen::Confirm, "the confirmation still lists every selection");
    }

    #[test]
    fn left_and_right_do_nothing_to_search_results() {
        let (_t, mut app) = app(true);
        search(&mut app, "code/b");
        keys(&mut app, &[KeyCode::Enter, KeyCode::Left, KeyCode::Right, ch('l')]);
        assert_eq!(shown(&app), ["~/code/b/node_modules"]);
        keys(&mut app, &[KeyCode::Esc]);
        assert!(shown(&app).is_empty(), "no group was opened behind the search");
    }

    #[test]
    fn the_search_draws_its_box_and_survives_tiny_screens() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (_t, mut app) = app(true);
        search(&mut app, "pixel");
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| draw(f, &mut app, "")).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("/ pixel"), "the box shows what was typed");
        assert!(text.contains("1 match"));
        assert!(text.contains("pixel.avd"));
        assert!(text.contains("review"), "each match says which tier it is in");
        search(&mut app, "zzzz");
        for (w, h) in [(100, 30), (20, 5), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app, "")).unwrap();
        }
    }

    #[test]
    fn search_lists_view_only_folders_but_they_stay_view_only() {
        let (_t, mut app) = app(true);
        let movies = app.ctx.home.join("Movies");
        let clip = movies.join("clips");
        app.report.as_mut().unwrap().other = vec![Node {
            path: movies,
            bytes: 9,
            children: vec![Node { path: clip.clone(), bytes: 5, children: vec![] }],
        }];
        search(&mut app, "clips");
        assert_eq!(
            app.rows(),
            [Row::Other { path: clip, bytes: 5, depth: 0, has_children: false }],
            "found although its parent was never opened"
        );
        keys(&mut app, &[KeyCode::Enter, ch(' '), ch('a')]);
        assert!(app.selected.is_empty());
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|f| draw(f, &mut app, "")).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("view only"));
    }

    #[test]
    fn warnings_from_the_scan_are_shown() {
        let (_t, mut app) = app(false);
        let opts = ScanOptions {
            roots: vec![app.ctx.home.clone()],
            active_days: 3,
            measure_other: false,
        };
        let report = scan(&app.ctx, &opts, &|_| {});
        app.set_report(report);
        assert!(app.message.as_deref().unwrap().contains("Ignoring scan folder"));
    }
}
