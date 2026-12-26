//! The only module that changes the disk.
//!
//! "Removing" an item means renaming it into reclaim's holding folder
//! (`~/.reclaim/holding/<id>/<name>`). It stays there, restorable, until the
//! user purges it. `purge` is the only permanent deletion in the program and
//! it only ever deletes inside the holding folder.

use crate::busy::Snapshot;
use crate::guard::{self, Refusal};
use crate::{Ctx, Item};
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Held,
    Restored,
    Purged,
    /// A purge started and failed partway: the held copy is incomplete.
    PurgeFailed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub time: String,
    pub original: PathBuf,
    pub held: PathBuf,
    pub bytes: u64,
    pub rule: String,
    pub state: State,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeOutcome {
    Freed,
    /// A program still has files open in the held copy; it stays in holding.
    InUse(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct PurgeResult {
    pub id: String,
    pub original: PathBuf,
    pub bytes: u64,
    pub outcome: PurgeOutcome,
}

/// Bytes freed by a purge (as measured when each item was held).
pub fn freed_bytes(results: &[PurgeResult]) -> u64 {
    results.iter().filter(|r| r.outcome == PurgeOutcome::Freed).map(|r| r.bytes).sum()
}

/// Only one reclaim may change things at a time. Returns the lock while we
/// hold it, or `None` if another reclaim already has it.
pub fn lock(ctx: &Ctx) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    std::fs::create_dir_all(&ctx.data_dir).ok()?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(ctx.data_dir.join("lock"))
        .ok()?;
    // SAFETY: flock on a descriptor we own; it is released when `file` is dropped.
    let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (got == 0).then_some(file)
}

/// A copy of the log entry kept beside each held item, so holding can be
/// rebuilt if the log is lost.
const RECORD: &str = "reclaim-record.json";

#[derive(Debug)]
pub enum Outcome {
    Held(Entry),
    WouldHold,
    Refused(Refusal),
}

fn log_path(ctx: &Ctx) -> PathBuf {
    ctx.data_dir.join("actions.log")
}

/// Append one JSON line and flush it to disk before returning.
fn append(ctx: &Ctx, entry: &Entry) -> anyhow::Result<()> {
    std::fs::create_dir_all(&ctx.data_dir)?;
    let path = log_path(ctx);
    // If a crash left a half-written last line, start on a fresh one.
    let needs_newline = std::fs::read(&path).is_ok_and(|b| !b.is_empty() && !b.ends_with(b"\n"));
    let mut f = std::fs::File::options().create(true).append(true).open(&path)?;
    let mut line = String::new();
    if needs_newline {
        line.push('\n');
    }
    line.push_str(&serde_json::to_string(entry)?);
    line.push('\n');
    f.write_all(line.as_bytes())?;
    f.sync_all()?;
    Ok(())
}

/// One entry per id with its latest state, oldest first.
/// Lines that do not parse (a crash mid-write) are skipped.
fn logged_entries(ctx: &Ctx) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(log_path(ctx)) else { return Vec::new() };
    let mut out: Vec<Entry> = Vec::new();
    for entry in text.lines().filter_map(|l| serde_json::from_str::<Entry>(l).ok()) {
        match out.iter_mut().find(|e| e.id == entry.id) {
            Some(existing) => *existing = entry,
            None => out.push(entry),
        }
    }
    out
}

/// Every action ever logged, plus held items the log has lost track of
/// (rebuilt from the record kept beside each one).
pub fn entries(ctx: &Ctx) -> Vec<Entry> {
    let mut out = logged_entries(ctx);
    let Ok(folders) = std::fs::read_dir(&ctx.holding_dir) else { return out };
    let mut recovered: Vec<Entry> = folders
        .flatten()
        .filter_map(|folder| {
            let id = folder.file_name().to_string_lossy().into_owned();
            if out.iter().any(|e| e.id == id) {
                return None;
            }
            if !folder.file_type().is_ok_and(|t| t.is_dir()) {
                return None;
            }
            let record = std::fs::read_to_string(folder.path().join(RECORD))
                .ok()
                .and_then(|text| serde_json::from_str::<Entry>(&text).ok())
                // The record must describe the folder it sits in.
                .filter(|entry| entry.id == id);
            Some(match record {
                Some(mut entry) => {
                    // A purge that started is remembered; anything else is held.
                    if entry.state != State::PurgeFailed {
                        entry.state = State::Held;
                    }
                    entry
                }
                // Nothing trustworthy says where this came from, so it can
                // never be restored: list it so it can at least be purged.
                None => Entry {
                    bytes: crate::scan::dir_size(&folder.path()),
                    held: folder.path().join("unknown"),
                    id,
                    time: String::new(),
                    original: PathBuf::new(),
                    rule: String::new(),
                    state: State::PurgeFailed,
                },
            })
        })
        .collect();
    recovered.sort_by(|a, b| a.id.cmp(&b.id));
    out.extend(recovered);
    out
}

/// Items currently sitting in holding: logged as held and really there, plus
/// any whose purge failed partway (so the purge can be retried).
pub fn held_entries(ctx: &Ctx) -> Vec<Entry> {
    let exists = |p: &Path| p.symlink_metadata().is_ok();
    entries(ctx)
        .into_iter()
        .filter(|e| match e.state {
            State::Held => exists(&e.held),
            State::PurgeFailed => exists(&ctx.holding_dir.join(&e.id)),
            State::Restored | State::Purged => false,
        })
        .collect()
}

fn find_held(ctx: &Ctx, id: &str) -> anyhow::Result<Entry> {
    let entry = entries(ctx)
        .into_iter()
        .find(|e| e.id == id)
        .with_context(|| format!("no logged action with id {id}"))?;
    if !matches!(entry.state, State::Held | State::PurgeFailed) {
        bail!("{id} is not held (it was already restored or purged)");
    }
    Ok(entry)
}

/// The log is only a text file, so never trust a path read from it. Returns
/// the entry's own folder inside holding, after proving the entry has exactly
/// the shape `hold_item` writes: `<holding>/<id>/<name>`, no links, no `..`.
fn validated_id_dir(ctx: &Ctx, entry: &Entry) -> anyhow::Result<PathBuf> {
    let mut id_parts = Path::new(&entry.id).components();
    let single_name =
        matches!((id_parts.next(), id_parts.next()), (Some(Component::Normal(_)), None));
    if !single_name {
        bail!("refusing: malformed id in log");
    }
    let id_dir = ctx.holding_dir.join(&entry.id);
    if entry.held.parent() != Some(id_dir.as_path())
        || entry.held.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("refusing: {} is not inside reclaim's holding folder", entry.held.display());
    }
    // After a failed purge the held copy itself may be gone; its folder is what matters.
    let must_exist: &[&PathBuf] =
        if entry.state == State::PurgeFailed { &[&id_dir] } else { &[&id_dir, &entry.held] };
    let real_holding = ctx.holding_dir.canonicalize()?;
    for p in must_exist {
        let meta = p.symlink_metadata().with_context(|| format!("{} is missing", p.display()))?;
        if meta.file_type().is_symlink() {
            bail!("refusing: {} is a link", p.display());
        }
        let real = p.canonicalize()?;
        if real == real_holding || !real.starts_with(&real_holding) {
            bail!("refusing: {} is not inside reclaim's holding folder", p.display());
        }
    }
    Ok(id_dir)
}

/// Move one item into holding. Runs every guard first, every time.
/// With `dry_run` nothing is moved or logged.
pub fn hold_item(ctx: &Ctx, item: &Item, dry_run: bool) -> anyhow::Result<Outcome> {
    if let Err(refusal) = guard::check_removable(ctx, item) {
        return Ok(Outcome::Refused(refusal));
    }
    // Looked at only now, after the slower checks, so the picture of what is
    // running is as fresh as it can be when the item moves.
    if let Some(who) = guard::busy_reason(ctx, item, &Snapshot::take()) {
        return Ok(Outcome::Refused(Refusal::InUse(who)));
    }
    hold_checked(ctx, item, dry_run)
}

/// `hold_item` with the picture of running processes supplied by the caller.
pub fn hold_item_with(
    ctx: &Ctx,
    item: &Item,
    dry_run: bool,
    busy: &Snapshot,
) -> anyhow::Result<Outcome> {
    if let Err(refusal) = guard::check_removable(ctx, item) {
        return Ok(Outcome::Refused(refusal));
    }
    if let Some(who) = guard::busy_reason(ctx, item, busy) {
        return Ok(Outcome::Refused(Refusal::InUse(who)));
    }
    hold_checked(ctx, item, dry_run)
}

/// The move itself. Only called once every check has passed.
fn hold_checked(ctx: &Ctx, item: &Item, dry_run: bool) -> anyhow::Result<Outcome> {
    if dry_run {
        return Ok(Outcome::WouldHold);
    }

    std::fs::create_dir_all(&ctx.holding_dir)?;
    let real_holding = ctx.holding_dir.canonicalize()?;
    if !real_holding.starts_with(ctx.home.canonicalize()?) {
        bail!("holding folder {} is not inside home", ctx.holding_dir.display());
    }
    // A rename only stays instant and undoable on the same volume. Never copy.
    if item.path.symlink_metadata()?.dev() != real_holding.metadata()?.dev() {
        bail!("{} is on a different volume from the holding folder", item.path.display());
    }
    let name = item.path.file_name().context("item has no file name")?;

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let (y, mo, d, h, mi, s) = utc_parts(now.as_secs());
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let (id, id_dir) = loop {
        let salt = now.subsec_nanos()
            ^ (std::process::id() << 8)
            ^ COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B1);
        let id = format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}-{:06x}", salt & 0xFF_FFFF);
        let id_dir = ctx.holding_dir.join(&id);
        match std::fs::create_dir(&id_dir) {
            Ok(()) => break (id, id_dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };

    let entry = Entry {
        id,
        time: format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z"),
        original: item.path.clone(),
        held: id_dir.join(name),
        bytes: item.bytes,
        rule: item.rule.to_string(),
        state: State::Held,
    };
    // Log first: if we crash between the two steps, the log names an item that
    // never moved (ignored), rather than an item moving with no record.
    let record = id_dir.join(RECORD);
    let written = std::fs::write(&record, serde_json::to_vec(&entry)?)
        .map_err(anyhow::Error::from)
        .and_then(|()| append(ctx, &entry));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&record);
        let _ = std::fs::remove_dir(&id_dir);
        return Err(e.context("could not record the move, so nothing was moved"));
    }
    if let Err(e) = std::fs::rename(&item.path, &entry.held) {
        let _ = std::fs::remove_file(&record);
        let _ = std::fs::remove_dir(&id_dir);
        return Err(e).with_context(|| format!("could not move {}", item.path.display()));
    }
    Ok(Outcome::Held(entry))
}

/// Rename that fails instead of replacing whatever is at `to`.
fn move_without_overwriting(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: both are valid NUL-terminated strings for the duration of the call.
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Put a held item back where it came from. Refuses if something is there now.
pub fn restore(ctx: &Ctx, id: &str) -> anyhow::Result<()> {
    let mut entry = find_held(ctx, id)?;
    if entry.state == State::PurgeFailed {
        bail!("this item is incomplete or has no record of where it came from; it can only be purged");
    }
    let id_dir = validated_id_dir(ctx, &entry)?;
    let original = &entry.original;
    if !original.starts_with(&ctx.home)
        || original.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("refusing: {} is not inside home", original.display());
    }
    if original.symlink_metadata().is_ok() {
        bail!(
            "{} exists again (probably rebuilt). Move it away first, or purge the held copy.",
            original.display()
        );
    }
    // No folder on the way back may be a link: the item must land where it
    // came from, not wherever a link now points.
    let mut ancestor = ctx.home.clone();
    for part in original.strip_prefix(&ctx.home)?.parent().into_iter().flat_map(Path::components) {
        ancestor.push(part);
        if ancestor.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("refusing: {} is now a link", ancestor.display());
        }
    }
    if let Some(parent) = original.parent() {
        std::fs::create_dir_all(parent)?;
    }
    move_without_overwriting(&entry.held, original)
        .with_context(|| format!("could not restore {}", original.display()))?;
    entry.state = State::Restored;
    append(ctx, &entry)?;
    let _ = std::fs::remove_file(id_dir.join(RECORD));
    let _ = std::fs::remove_dir(id_dir);
    Ok(())
}

/// Permanently delete held items. The only permanent deletion in reclaim.
/// Carries on past an item that cannot be deleted and reports each one.
pub fn purge(ctx: &Ctx, ids: &[String]) -> Vec<PurgeResult> {
    purge_counting(ctx, ids, &AtomicU64::new(0))
}

/// `purge`, adding one to `removed` for every file and folder as it is
/// deleted, so that whoever is watching can show the delete moving.
pub fn purge_counting(ctx: &Ctx, ids: &[String], removed: &AtomicU64) -> Vec<PurgeResult> {
    // A fresh look at what is running before each item: deleting a large one
    // can take long enough for the picture to change.
    ids.iter()
        .flat_map(|id| purge_each(ctx, std::slice::from_ref(id), &Snapshot::take(), removed))
        .collect()
}

pub fn purge_with(ctx: &Ctx, ids: &[String], busy: &Snapshot) -> Vec<PurgeResult> {
    purge_each(ctx, ids, busy, &AtomicU64::new(0))
}

/// Delete a folder and everything in it, counting each thing removed.
/// A link is removed itself; what it points to is never touched or entered.
fn remove_tree(dir: &Path, removed: &AtomicU64) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // `file_type` does not follow links, so a link to a folder is a file here.
        if entry.file_type()?.is_dir() {
            remove_tree(&entry.path(), removed)?;
        } else {
            std::fs::remove_file(entry.path())?;
            removed.fetch_add(1, Ordering::Relaxed);
        }
    }
    std::fs::remove_dir(dir)?;
    removed.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn purge_each(
    ctx: &Ctx,
    ids: &[String],
    busy: &Snapshot,
    removed: &AtomicU64,
) -> Vec<PurgeResult> {
    ids.iter()
        .map(|id| {
            let mut result = PurgeResult {
                id: id.clone(),
                original: PathBuf::new(),
                bytes: 0,
                outcome: PurgeOutcome::Freed,
            };
            if let Err(e) = purge_one(ctx, id, busy, removed, &mut result) {
                result.outcome = PurgeOutcome::Failed(format!("{e:#}"));
            }
            result
        })
        .collect()
}

fn purge_one(
    ctx: &Ctx,
    id: &str,
    busy: &Snapshot,
    removed: &AtomicU64,
    result: &mut PurgeResult,
) -> anyhow::Result<()> {
    let mut entry = find_held(ctx, id)?;
    result.original = entry.original.clone();
    result.bytes = entry.bytes;
    let id_dir = validated_id_dir(ctx, &entry)?;
    if let Some(who) = busy.user_of(&id_dir) {
        // It followed the move and still has files open: leave it, still restorable.
        result.outcome = PurgeOutcome::InUse(who);
        return Ok(());
    }
    // From here on the copy may be incomplete. Say so in the record beside it
    // first, so that even without the log it is never offered for restore.
    entry.state = State::PurgeFailed;
    if let Ok(json) = serde_json::to_vec(&entry) {
        let _ = std::fs::write(id_dir.join(RECORD), json);
    }
    if let Err(e) = remove_tree(&id_dir, removed) {
        append(ctx, &entry)?;
        return Err(e).with_context(|| format!("could not fully delete {}", id_dir.display()));
    }
    entry.state = State::Purged;
    append(ctx, &entry)?;
    Ok(())
}

/// Seconds since 1970 → (year, month, day, hour, minute, second), UTC.
fn utc_parts(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant's algorithm), valid for all dates after 1970.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day, rem / 3_600, rem % 3_600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tier;
    use std::fs;
    use tempfile::TempDir;

    fn file(root: &Path, rel: &str, body: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p
    }
    /// A fake home with a node_modules item in project `name`.
    fn project(home: &Path, name: &str) -> Item {
        file(home, &format!("code/{name}/package.json"), "{}");
        file(home, &format!("code/{name}/node_modules/pkg/index.js"), name);
        Item {
            path: home.join(format!("code/{name}/node_modules")),
            rule: "node_modules",
            group: "node_modules",
            tier: Tier::Safe,
            bytes: 4096,
            note: None,
        }
    }
    fn held(o: Outcome) -> Entry {
        match o {
            Outcome::Held(e) => e,
            other => panic!("expected Held, got {other:?}"),
        }
    }
    fn all_failed(results: &[PurgeResult]) -> bool {
        !results.is_empty() && results.iter().all(|r| matches!(r.outcome, PurgeOutcome::Failed(_)))
    }
    fn log_lines(ctx: &Ctx) -> usize {
        fs::read_to_string(ctx.data_dir.join("actions.log")).map(|s| s.lines().count()).unwrap_or(0)
    }

    #[test]
    fn hold_moves_the_item_and_logs_it() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        assert!(!it.path.exists());
        assert!(e.held.starts_with(&ctx.holding_dir));
        assert_eq!(fs::read_to_string(e.held.join("pkg/index.js")).unwrap(), "app");
        assert_eq!((e.original.clone(), e.bytes, e.rule.as_str(), e.state), (it.path.clone(), 4096, "node_modules", State::Held));
        assert_eq!(log_lines(&ctx), 1);
        assert_eq!(held_entries(&ctx).len(), 1);
    }

    #[test]
    fn dry_run_moves_nothing_and_logs_nothing() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        assert!(matches!(hold_item(&ctx, &it, true).unwrap(), Outcome::WouldHold));
        assert!(it.path.exists());
        assert_eq!(log_lines(&ctx), 0);
        assert!(!ctx.holding_dir.exists());
    }

    #[test]
    fn dry_run_still_reports_refusals() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let mut it = project(t.path(), "app");
        it.tier = Tier::Protected;
        assert!(matches!(hold_item(&ctx, &it, true).unwrap(), Outcome::Refused(Refusal::NotRemovableTier)));
    }

    #[test]
    fn a_refused_item_is_not_moved() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let mut it = project(t.path(), "app");
        it.tier = Tier::Protected;
        assert!(matches!(hold_item(&ctx, &it, false).unwrap(), Outcome::Refused(Refusal::NotRemovableTier)));
        assert!(it.path.exists());
        assert_eq!(log_lines(&ctx), 0);
    }

    #[test]
    fn the_guard_runs_again_at_hold_time() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        // Between scan and action the marker disappears.
        fs::remove_file(t.path().join("code/app/package.json")).unwrap();
        assert!(matches!(hold_item(&ctx, &it, false).unwrap(), Outcome::Refused(Refusal::NoLongerMatches)));
        assert!(it.path.exists());
    }

    #[test]
    fn two_items_with_the_same_name_do_not_collide() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let a = held(hold_item(&ctx, &project(t.path(), "a"), false).unwrap());
        let b = held(hold_item(&ctx, &project(t.path(), "b"), false).unwrap());
        assert_ne!(a.held, b.held);
        assert_ne!(a.id, b.id);
        assert_eq!(fs::read_to_string(a.held.join("pkg/index.js")).unwrap(), "a");
        assert_eq!(fs::read_to_string(b.held.join("pkg/index.js")).unwrap(), "b");
    }

    #[test]
    fn restore_puts_it_back_exactly() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        restore(&ctx, &e.id).unwrap();
        assert_eq!(fs::read_to_string(it.path.join("pkg/index.js")).unwrap(), "app");
        assert!(!e.held.exists());
        assert_eq!(entries(&ctx)[0].state, State::Restored);
        assert!(held_entries(&ctx).is_empty());
    }

    #[test]
    fn restore_refuses_to_overwrite_a_rebuilt_original() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        file(t.path(), "code/app/node_modules/new/index.js", "rebuilt");
        assert!(restore(&ctx, &e.id).is_err());
        assert_eq!(fs::read_to_string(e.held.join("pkg/index.js")).unwrap(), "app");
        assert_eq!(fs::read_to_string(it.path.join("new/index.js")).unwrap(), "rebuilt");
        assert_eq!(held_entries(&ctx).len(), 1);
    }

    #[test]
    fn restore_recreates_a_missing_parent_folder() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        fs::remove_dir_all(t.path().join("code/app")).unwrap();
        restore(&ctx, &e.id).unwrap();
        assert!(it.path.join("pkg/index.js").exists());
    }

    #[test]
    fn purge_counts_what_it_removes_and_leaves_link_targets_alone() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let outside = file(t.path(), "keep/precious", "x");
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        std::os::unix::fs::symlink(t.path().join("keep"), e.held.join("link-to-folder")).unwrap();
        let before = fs::read_dir(ctx.holding_dir.join(&e.id)).unwrap().count() as u64;
        let removed = AtomicU64::new(0);
        let results = purge_counting(&ctx, std::slice::from_ref(&e.id), &removed);
        assert_eq!(results[0].outcome, PurgeOutcome::Freed);
        assert!(!ctx.holding_dir.join(&e.id).exists());
        assert!(outside.exists(), "a link is removed, never followed");
        // At least: the id folder, everything directly in it, and the link.
        assert!(removed.load(Ordering::Relaxed) >= before + 2);
    }

    #[test]
    fn purge_deletes_the_held_copy_and_reports_bytes() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        assert_eq!(freed_bytes(&purge(&ctx, std::slice::from_ref(&e.id))), 4096);
        assert!(!e.held.exists());
        assert!(!ctx.holding_dir.join(&e.id).exists());
        assert_eq!(entries(&ctx)[0].state, State::Purged);
        assert!(all_failed(&purge(&ctx, &[e.id])), "already purged");
    }

    fn forge(ctx: &Ctx, id: &str, held: &Path) {
        let e = Entry {
            id: id.into(),
            time: "2026-01-01T00:00:00Z".into(),
            original: ctx.home.join("code/x/node_modules"),
            held: held.to_path_buf(),
            bytes: 1,
            rule: "node_modules".into(),
            state: State::Held,
        };
        fs::create_dir_all(&ctx.data_dir).unwrap();
        let mut f = fs::File::options().create(true).append(true).open(ctx.data_dir.join("actions.log")).unwrap();
        writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
    }

    #[test]
    fn purge_refuses_a_log_entry_pointing_outside_holding() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        fs::create_dir_all(&ctx.holding_dir).unwrap();
        let precious = file(t.path(), "Documents/thesis.txt", "years of work");
        forge(&ctx, "evil", &t.path().join("Documents"));
        assert!(all_failed(&purge(&ctx, &["evil".into()])));
        forge(&ctx, "../../Documents", &t.path().join("Documents"));
        assert!(all_failed(&purge(&ctx, &["../../Documents".into()])));
        // Path that climbs out of holding with `..`
        forge(&ctx, "climb", &ctx.holding_dir.join("climb/../../../Documents"));
        assert!(all_failed(&purge(&ctx, &["climb".into()])));
        assert_eq!(fs::read_to_string(precious).unwrap(), "years of work");
    }

    #[test]
    fn restore_refuses_a_log_entry_pointing_outside_holding() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        fs::create_dir_all(&ctx.holding_dir).unwrap();
        file(t.path(), "Documents/thesis.txt", "years of work");
        forge(&ctx, "evil", &t.path().join("Documents"));
        assert!(restore(&ctx, "evil").is_err());
        assert!(t.path().join("Documents/thesis.txt").exists());
    }

    #[test]
    fn a_truncated_last_log_line_does_not_lose_earlier_entries() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        let mut f = fs::File::options().append(true).open(ctx.data_dir.join("actions.log")).unwrap();
        write!(f, "{{\"id\":\"x\",\"ti").unwrap();
        drop(f);
        let all = entries(&ctx);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, e.id);
        // And the log is still usable afterwards.
        restore(&ctx, &e.id).unwrap();
        assert_eq!(entries(&ctx)[0].state, State::Restored);
    }

    #[test]
    fn a_held_entry_whose_copy_is_gone_is_not_listed_as_held() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        fs::remove_dir_all(ctx.holding_dir.join(&e.id)).unwrap();
        assert!(held_entries(&ctx).is_empty());
    }

    #[test]
    fn utc_timestamps_are_formatted_correctly() {
        assert_eq!(utc_parts(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_parts(1_797_761_472), (2026, 12, 20, 10, 11, 12));
        assert_eq!(utc_parts(951_782_400), (2000, 2, 29, 0, 0, 0));
    }

    #[test]
    fn a_purge_that_fails_partway_is_recorded_and_cannot_be_restored_as_if_intact() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        file(t.path(), "code/app/node_modules/pkg/locked/f", "x");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        let locked = e.held.join("pkg/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let purged = purge(&ctx, std::slice::from_ref(&e.id));
        let state = entries(&ctx)[0].state;
        let restored = restore(&ctx, &e.id);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(all_failed(&purged));
        assert_eq!(state, State::PurgeFailed);
        assert!(restored.is_err(), "a half-deleted copy must not be restored as if whole");
        assert_eq!(held_entries(&ctx).len(), 1, "still listed so the purge can be retried");
        // Once readable again, purging finishes the job.
        assert_eq!(freed_bytes(&purge(&ctx, std::slice::from_ref(&e.id))), 4096);
        assert!(held_entries(&ctx).is_empty());
    }

    // --- in use and other corner cases ---

    fn opened(file: &Path) -> Snapshot {
        let real = file.parent().unwrap().canonicalize().unwrap().join(file.file_name().unwrap());
        Snapshot::from_procs(vec![crate::busy::Proc { pid: 7, name: "node".into(), cwd: None, open: vec![real] }])
    }

    #[test]
    fn an_item_that_came_into_use_after_the_scan_is_skipped() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        let busy = opened(&it.path.join("pkg/index.js"));
        match hold_item_with(&ctx, &it, false, &busy).unwrap() {
            Outcome::Refused(Refusal::InUse(who)) => assert_eq!(who, "node (pid 7)"),
            other => panic!("{other:?}"),
        }
        assert!(it.path.exists());
        assert!(matches!(hold_item_with(&ctx, &it, true, &busy).unwrap(), Outcome::Refused(Refusal::InUse(_))));
    }

    #[test]
    fn holding_survives_a_lost_log() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        fs::remove_file(ctx.data_dir.join("actions.log")).unwrap();
        let found = held_entries(&ctx);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].id.as_str(), &found[0].original), (e.id.as_str(), &it.path));
        restore(&ctx, &e.id).unwrap();
        assert_eq!(fs::read_to_string(it.path.join("pkg/index.js")).unwrap(), "app");
        assert!(!ctx.holding_dir.join(&e.id).exists(), "nothing left behind");
        assert!(held_entries(&ctx).is_empty());
    }

    #[test]
    fn a_folder_in_holding_with_no_trustworthy_record_can_only_be_purged() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        fs::remove_file(ctx.data_dir.join("actions.log")).unwrap();
        // The record now sits in a folder it does not describe.
        fs::rename(ctx.holding_dir.join(&e.id), ctx.holding_dir.join("renamed")).unwrap();
        let found = held_entries(&ctx);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].id.as_str(), found[0].state), ("renamed", State::PurgeFailed));
        assert!(restore(&ctx, "renamed").is_err());
        assert!(!t.path().join("code/app/node_modules").exists(), "nothing was put back");
        assert_eq!(purge(&ctx, &["renamed".into()])[0].outcome, PurgeOutcome::Freed);
        assert!(!ctx.holding_dir.join("renamed").exists());
    }

    #[test]
    fn a_half_purged_item_is_not_restorable_even_after_the_log_is_lost() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let it = project(t.path(), "app");
        file(t.path(), "code/app/node_modules/pkg/locked/f", "x");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        let locked = e.held.join("pkg/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let results = purge(&ctx, std::slice::from_ref(&e.id));
        fs::remove_file(ctx.data_dir.join("actions.log")).unwrap();
        let found = held_entries(&ctx);
        let restored = restore(&ctx, &e.id);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(all_failed(&results));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, State::PurgeFailed);
        assert!(restored.is_err());
        assert!(!it.path.exists());
    }

    #[test]
    fn restore_will_not_follow_a_link_out_of_home() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let outside = TempDir::new().unwrap();
        let it = project(t.path(), "app");
        let e = held(hold_item(&ctx, &it, false).unwrap());
        // Since the hold, the project folder was swapped for a link pointing elsewhere.
        fs::remove_dir_all(t.path().join("code/app")).unwrap();
        std::os::unix::fs::symlink(outside.path(), t.path().join("code/app")).unwrap();
        assert!(restore(&ctx, &e.id).is_err());
        assert!(!outside.path().join("node_modules").exists());
        assert!(e.held.exists(), "held copy untouched");
    }

    #[test]
    fn restore_never_overwrites_a_file_that_appeared() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let held_copy = file(t.path(), "h/a.zip", "held");
        let original = file(t.path(), "o/a.zip", "new work");
        assert!(move_without_overwriting(&held_copy, &original).is_err());
        assert_eq!(fs::read_to_string(&original).unwrap(), "new work");
        assert_eq!(fs::read_to_string(&held_copy).unwrap(), "held");
        fs::remove_file(&original).unwrap();
        move_without_overwriting(&held_copy, &original).unwrap();
        assert_eq!(fs::read_to_string(&original).unwrap(), "held");
        let _ = ctx;
    }

    #[test]
    fn purge_carries_on_past_an_item_it_cannot_delete() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let stuck_item = project(t.path(), "stuck");
        file(t.path(), "code/stuck/node_modules/pkg/locked/f", "x");
        let stuck = held(hold_item(&ctx, &stuck_item, false).unwrap());
        let fine = held(hold_item(&ctx, &project(t.path(), "fine"), false).unwrap());
        let locked = stuck.held.join("pkg/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let results = purge(&ctx, &[stuck.id.clone(), fine.id.clone()]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(results[0].outcome, PurgeOutcome::Failed(_)));
        assert_eq!(results[1].outcome, PurgeOutcome::Freed);
        assert_eq!(results[0].original, stuck_item.path);
        assert_eq!(freed_bytes(&results), 4096);
        assert!(!fine.held.exists());
    }

    #[test]
    fn purge_leaves_a_held_item_that_is_still_open_somewhere() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        let busy = opened(&e.held.join("pkg/index.js"));
        let results = purge_with(&ctx, std::slice::from_ref(&e.id), &busy);
        assert_eq!(results[0].outcome, PurgeOutcome::InUse("node (pid 7)".into()));
        assert!(e.held.join("pkg/index.js").exists());
        assert_eq!(held_entries(&ctx)[0].state, State::Held, "still restorable");
    }

    #[test]
    fn only_one_reclaim_holds_the_lock() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let first = lock(&ctx);
        assert!(first.is_some());
        assert!(lock(&ctx).is_none());
        drop(first);
        assert!(lock(&ctx).is_some());
    }
}
