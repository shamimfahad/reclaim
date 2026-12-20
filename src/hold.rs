//! The only module that changes the disk.
//!
//! "Removing" an item means renaming it into reclaim's holding folder
//! (`~/.reclaim/holding/<id>/<name>`). It stays there, restorable, until the
//! user purges it. `purge` is the only permanent deletion in the program and
//! it only ever deletes inside the holding folder.

use crate::guard::{self, Refusal};
use crate::{Ctx, Item};
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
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

/// Every action ever logged, one per id with its latest state, oldest first.
/// Lines that do not parse (a crash mid-write) are skipped.
pub fn entries(ctx: &Ctx) -> Vec<Entry> {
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
    append(ctx, &entry)?;
    if let Err(e) = std::fs::rename(&item.path, &entry.held) {
        let _ = std::fs::remove_dir(&id_dir);
        return Err(e).with_context(|| format!("could not move {}", item.path.display()));
    }
    Ok(Outcome::Held(entry))
}

/// Put a held item back where it came from. Refuses if something is there now.
pub fn restore(ctx: &Ctx, id: &str) -> anyhow::Result<()> {
    let mut entry = find_held(ctx, id)?;
    if entry.state == State::PurgeFailed {
        bail!("this item was partly deleted by a purge that failed; it can only be purged");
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
    if let Some(parent) = original.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&entry.held, original)
        .with_context(|| format!("could not restore {}", original.display()))?;
    entry.state = State::Restored;
    append(ctx, &entry)?;
    let _ = std::fs::remove_dir(id_dir);
    Ok(())
}

/// Permanently delete held items. The only permanent deletion in reclaim.
/// Returns the bytes freed (as measured when each item was held).
pub fn purge(ctx: &Ctx, ids: &[String]) -> anyhow::Result<u64> {
    let mut freed = 0;
    for id in ids {
        let mut entry = find_held(ctx, id)?;
        let id_dir = validated_id_dir(ctx, &entry)?;
        if let Err(e) = std::fs::remove_dir_all(&id_dir) {
            // Some of it may be gone already: never offer it for restore again.
            entry.state = State::PurgeFailed;
            append(ctx, &entry)?;
            return Err(e).with_context(|| format!("could not fully delete {}", id_dir.display()));
        }
        entry.state = State::Purged;
        append(ctx, &entry)?;
        freed += entry.bytes;
    }
    Ok(freed)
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
    fn purge_deletes_the_held_copy_and_reports_bytes() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let e = held(hold_item(&ctx, &project(t.path(), "app"), false).unwrap());
        assert_eq!(purge(&ctx, std::slice::from_ref(&e.id)).unwrap(), 4096);
        assert!(!e.held.exists());
        assert!(!ctx.holding_dir.join(&e.id).exists());
        assert_eq!(entries(&ctx)[0].state, State::Purged);
        assert!(purge(&ctx, &[e.id]).is_err(), "already purged");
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
        assert!(purge(&ctx, &["evil".into()]).is_err());
        forge(&ctx, "../../Documents", &t.path().join("Documents"));
        assert!(purge(&ctx, &["../../Documents".into()]).is_err());
        // Path that climbs out of holding with `..`
        forge(&ctx, "climb", &ctx.holding_dir.join("climb/../../../Documents"));
        assert!(purge(&ctx, &["climb".into()]).is_err());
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
        assert!(purged.is_err());
        assert_eq!(state, State::PurgeFailed);
        assert!(restored.is_err(), "a half-deleted copy must not be restored as if whole");
        assert_eq!(held_entries(&ctx).len(), 1, "still listed so the purge can be retried");
        // Once readable again, purging finishes the job.
        purge(&ctx, std::slice::from_ref(&e.id)).unwrap();
        assert!(held_entries(&ctx).is_empty());
    }
}
