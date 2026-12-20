//! Finds candidates, measures them, and measures everything else in home so
//! the user can see where the disk went. Read-only: nothing here changes disk.

use crate::{Ctx, Item, Tier, guard, rules};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct ScanOptions {
    /// Folders to search for project build output.
    pub roots: Vec<PathBuf>,
    /// A project touched within this many days is treated as in use.
    pub active_days: u64,
    /// Also measure everything else in home (slower; the "where did it go" view).
    pub measure_other: bool,
}

#[derive(Debug)]
pub struct Group {
    pub name: &'static str,
    pub tier: Tier,
    pub bytes: u64,
    pub items: Vec<Item>,
}

/// A view-only entry in the "everything else" tree.
#[derive(Debug, Clone)]
pub struct Node {
    pub path: PathBuf,
    pub bytes: u64,
    pub children: Vec<Node>,
}

#[derive(Debug)]
pub struct Report {
    /// Sorted by tier, then size (largest first). Items largest first.
    pub groups: Vec<Group>,
    /// Home's contents with every listed item left out, largest first.
    pub other: Vec<Node>,
    pub held_bytes: u64,
    pub disk_total: u64,
    pub disk_free: u64,
}

/// "Everything else" keeps three levels of detail, and only entries this big.
const OTHER_DEPTH: usize = 3;
const OTHER_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// Measures disk usage the way `du` does: allocated blocks, each hard-linked
/// file once, links not followed, other volumes not entered.
struct Walker<'a> {
    dev: u64,
    links: Mutex<HashSet<(u64, u64)>>,
    incomplete: AtomicBool,
    excluded: &'a HashSet<PathBuf>,
}

impl<'a> Walker<'a> {
    fn new(dev: u64, excluded: &'a HashSet<PathBuf>) -> Self {
        Walker { dev, links: Mutex::new(HashSet::new()), incomplete: AtomicBool::new(false), excluded }
    }

    /// Size of `path`, plus (while `depth > 0`) its large children as nodes.
    fn size(&self, path: &Path, meta: &Metadata, depth: usize) -> (u64, Vec<Node>) {
        if meta.dev() != self.dev {
            return (0, Vec::new());
        }
        let own = meta.blocks() * 512;
        if !meta.is_dir() {
            if meta.nlink() > 1 && !self.links.lock().unwrap().insert((meta.dev(), meta.ino())) {
                return (0, Vec::new());
            }
            return (own, Vec::new());
        }
        let entries: Vec<_> = match std::fs::read_dir(path) {
            Ok(rd) => rd.flatten().collect(),
            Err(_) => {
                self.incomplete.store(true, Ordering::Relaxed);
                return (own, Vec::new());
            }
        };
        let measured: Vec<(PathBuf, u64, Vec<Node>)> = entries
            .par_iter()
            .filter_map(|entry| {
                let child = entry.path();
                if self.excluded.contains(&child) {
                    return None;
                }
                // DirEntry::metadata does not follow links.
                let Ok(child_meta) = entry.metadata() else {
                    self.incomplete.store(true, Ordering::Relaxed);
                    return None;
                };
                let (bytes, kids) = self.size(&child, &child_meta, depth.saturating_sub(1));
                Some((child, bytes, kids))
            })
            .collect();
        let total = own + measured.iter().map(|(_, b, _)| b).sum::<u64>();
        let mut children = Vec::new();
        if depth > 0 {
            children = measured
                .into_iter()
                .filter(|(_, bytes, _)| *bytes >= OTHER_MIN_BYTES)
                .map(|(path, bytes, children)| Node { path, bytes, children })
                .collect();
            children.sort_by_key(|a| std::cmp::Reverse(a.bytes));
        }
        (total, children)
    }
}

/// Returns (bytes, everything was readable).
fn measure(path: &Path) -> (u64, bool) {
    let Ok(meta) = path.symlink_metadata() else { return (0, false) };
    let none = HashSet::new();
    let walker = Walker::new(meta.dev(), &none);
    let (bytes, _) = walker.size(path, &meta, 0);
    (bytes, !walker.incomplete.load(Ordering::Relaxed))
}

pub fn dir_size(path: &Path) -> u64 {
    measure(path).0
}

/// Walk a project root looking for rule matches. Matched directories are not
/// entered; neither are `.git`, links, fixed cache locations or reclaim's own folder.
fn find_candidates(dir: &Path, skip: &HashSet<PathBuf>, out: &mut Vec<(PathBuf, rules::Match, bool)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            if entry.file_name() == ".git" || skip.contains(&path) {
                continue;
            }
            match rules::match_project_dir(&path) {
                Some(m) => out.push((path, m, true)),
                None => find_candidates(&path, skip, out),
            }
        } else if ft.is_file()
            && let Some(m) = rules::match_project_file(&path)
        {
            out.push((path, m, true));
        }
    }
}

fn disk_totals(home: &Path) -> (u64, u64) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(home.as_os_str().as_bytes()) else { return (0, 0) };
    // SAFETY: statfs only writes into the zeroed struct we hand it, and
    // c_path is a valid NUL-terminated string for the duration of the call.
    unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        if libc::statfs(c_path.as_ptr(), &mut s) != 0 {
            return (0, 0);
        }
        let block = s.f_bsize as u64;
        (s.f_blocks as u64 * block, s.f_bavail as u64 * block)
    }
}

/// Read-only. `progress` is called with each path as it starts being measured.
pub fn scan(ctx: &Ctx, opts: &ScanOptions, progress: &(dyn Fn(&Path) + Sync)) -> Report {
    let reclaim_dir = ctx.home.join(".reclaim");

    // 1. Find candidates: fixed locations, then project output under the roots.
    let mut found: Vec<(PathBuf, rules::Match, bool)> = rules::fixed_locations(ctx)
        .into_iter()
        .map(|(p, m)| (p, m, false))
        .collect();
    let mut skip: HashSet<PathBuf> = found.iter().map(|(p, _, _)| p.clone()).collect();
    skip.insert(reclaim_dir.clone());
    for root in &opts.roots {
        let is_dir = root.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false);
        if root.starts_with(&ctx.home) && is_dir && !root.starts_with(&reclaim_dir) {
            progress(root);
            find_candidates(root, &skip, &mut found);
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);

    // 2. Measure and label each one.
    let mut items: Vec<Item> = found
        .par_iter()
        .map(|(path, m, is_project)| {
            progress(path);
            let (bytes, complete) = measure(path);
            let mut item = Item {
                path: path.clone(),
                rule: m.rule,
                group: m.group,
                tier: m.tier,
                bytes,
                note: (!complete).then(|| "size is a lower bound".to_string()),
            };
            match guard::check_removable(ctx, &item) {
                Err(refusal) => {
                    item.tier = Tier::Protected;
                    item.note = Some(refusal.to_string());
                }
                Ok(()) => {
                    let in_use = *is_project
                        && item.tier == Tier::Safe
                        && path.parent().is_some_and(|root| {
                            guard::recently_active(ctx, root, opts.active_days)
                        });
                    if in_use {
                        item.tier = Tier::Review;
                        item.note =
                            Some(format!("project changed in the last {} days", opts.active_days));
                    }
                }
            }
            item
        })
        .collect();

    // 3. Group.
    items.sort_by_key(|a| std::cmp::Reverse(a.bytes));
    let mut groups: Vec<Group> = Vec::new();
    for item in items {
        match groups.iter_mut().find(|g| g.name == item.group && g.tier == item.tier) {
            Some(g) => {
                g.bytes += item.bytes;
                g.items.push(item);
            }
            None => groups.push(Group {
                name: item.group,
                tier: item.tier,
                bytes: item.bytes,
                items: vec![item],
            }),
        }
    }
    groups.sort_by(|a, b| a.tier.cmp(&b.tier).then(b.bytes.cmp(&a.bytes)));

    // 4. Everything else in home, with the listed items left out.
    let mut other = Vec::new();
    if opts.measure_other
        && let Ok(home_meta) = ctx.home.symlink_metadata()
    {
        let mut excluded: HashSet<PathBuf> =
            groups.iter().flat_map(|g| &g.items).map(|i| i.path.clone()).collect();
        excluded.insert(reclaim_dir);
        progress(&ctx.home);
        let walker = Walker::new(home_meta.dev(), &excluded);
        other = walker.size(&ctx.home, &home_meta, OTHER_DEPTH).1;
    }

    let (disk_total, disk_free) = disk_totals(&ctx.home);
    Report { groups, other, held_bytes: dir_size(&ctx.holding_dir), disk_total, disk_free }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;
    use tempfile::TempDir;

    fn dir(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }
    fn file(root: &Path, rel: &str, bytes: usize) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![7u8; bytes]).unwrap();
        p
    }
    fn old(p: &Path, ctx: &Ctx) {
        let when = ctx.now - Duration::from_secs(30 * 86_400);
        fs::File::options().write(true).open(p).unwrap().set_modified(when).unwrap();
    }
    fn opts(home: &Path) -> ScanOptions {
        ScanOptions { roots: vec![home.join("code")], active_days: 3, measure_other: true }
    }
    /// An idle JS project with `bytes` of node_modules.
    fn js_project(home: &Path, ctx: &Ctx, name: &str, bytes: usize) {
        let pj = file(home, &format!("code/{name}/package.json"), 10);
        old(&pj, ctx);
        file(home, &format!("code/{name}/node_modules/pkg/index.js"), bytes);
    }
    fn quiet(_: &Path) {}

    #[test]
    fn groups_items_by_kind_largest_first() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        js_project(t.path(), &ctx, "small", 10_000);
        js_project(t.path(), &ctx, "big", 500_000);
        let r = scan(&ctx, &opts(t.path()), &quiet);
        assert_eq!(r.groups.len(), 1);
        let g = &r.groups[0];
        assert_eq!((g.name, g.tier), ("node_modules", Tier::Safe));
        assert_eq!(g.items.len(), 2);
        assert!(g.items[0].path.ends_with("big/node_modules"));
        assert!(g.items[0].bytes >= 500_000);
        assert_eq!(g.bytes, g.items[0].bytes + g.items[1].bytes);
    }

    #[test]
    fn a_matched_directory_is_not_searched_for_more_matches() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        js_project(t.path(), &ctx, "app", 1000);
        file(t.path(), "code/app/node_modules/dep/package.json", 10);
        file(t.path(), "code/app/node_modules/dep/node_modules/x/i.js", 1000);
        let r = scan(&ctx, &opts(t.path()), &quiet);
        assert_eq!(r.groups[0].items.len(), 1);
    }

    #[test]
    fn hard_links_are_counted_once() {
        let t = TempDir::new().unwrap();
        let a = file(t.path(), "d/a", 1_000_000);
        let one = dir_size(&t.path().join("d"));
        fs::hard_link(&a, t.path().join("d/b")).unwrap();
        let two = dir_size(&t.path().join("d"));
        assert!(one >= 1_000_000);
        assert!(two < one + 100_000, "one={one} two={two}");
    }

    #[test]
    fn symlinks_add_nothing_and_are_not_followed() {
        let t = TempDir::new().unwrap();
        file(t.path(), "big/blob", 2_000_000);
        dir(t.path(), "d");
        symlink(t.path().join("big"), t.path().join("d/link")).unwrap();
        assert!(dir_size(&t.path().join("d")) < 100_000);
    }

    #[test]
    fn unreadable_folder_gives_a_lower_bound_not_a_crash() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        js_project(t.path(), &ctx, "app", 1000);
        let locked = dir(t.path(), "code/app/node_modules/locked");
        file(t.path(), "code/app/node_modules/locked/f", 1000);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let r = scan(&ctx, &opts(t.path()), &quiet);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let it = &r.groups[0].items[0];
        assert_eq!(it.note.as_deref(), Some("size is a lower bound"));
    }

    #[test]
    fn build_output_of_a_project_in_use_becomes_review() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        file(t.path(), "code/live/package.json", 10); // modified just now
        file(t.path(), "code/live/node_modules/p/i.js", 1000);
        let r = scan(&ctx, &opts(t.path()), &quiet);
        let it = &r.groups[0].items[0];
        assert_eq!(it.tier, Tier::Review);
        assert_eq!(r.groups[0].tier, Tier::Review);
        assert_eq!(it.note.as_deref(), Some("project changed in the last 3 days"));
    }

    #[test]
    fn an_item_the_guard_refuses_is_shown_as_protected_with_the_reason() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        js_project(t.path(), &ctx, "app", 1000);
        dir(t.path(), "code/app/node_modules/.git");
        let r = scan(&ctx, &opts(t.path()), &quiet);
        let it = &r.groups[0].items[0];
        assert_eq!(it.tier, Tier::Protected);
        assert!(it.note.as_deref().unwrap().contains("key or secret"));
    }

    #[test]
    fn fixed_locations_are_found_without_being_in_roots() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        file(t.path(), ".gradle/caches/x/y.jar", 5000);
        file(t.path(), ".android/avd/p.avd/disk.img", 5000);
        let r = scan(&ctx, &opts(t.path()), &quiet);
        let names: Vec<_> = r.groups.iter().map(|g| (g.name, g.tier)).collect();
        assert_eq!(names, [("Gradle caches", Tier::Safe), ("Android emulators", Tier::Review)]);
    }

    #[test]
    fn everything_else_leaves_out_listed_items_and_reclaims_own_folder() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        js_project(t.path(), &ctx, "app", 300_000_000);
        file(t.path(), "code/app/src/main.ts", 70_000_000);
        file(t.path(), ".reclaim/holding/x/blob", 1_000_000);
        let r = scan(&ctx, &opts(t.path()), &quiet);
        assert_eq!(r.other.len(), 1, "{:?}", r.other);
        let code = &r.other[0];
        assert!(code.path.ends_with("code"));
        assert!(code.bytes >= 70_000_000 && code.bytes < 100_000_000, "{}", code.bytes);
        assert!(code.children[0].path.ends_with("code/app"));
        assert!(r.held_bytes >= 1_000_000 && r.held_bytes < 2_000_000);
        assert!(r.disk_total > 0 && r.disk_free > 0);
    }

    #[test]
    fn roots_outside_home_or_missing_are_ignored() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let outside = TempDir::new().unwrap();
        file(outside.path(), "app/package.json", 10);
        file(outside.path(), "app/node_modules/p/i.js", 1000);
        let o = ScanOptions {
            roots: vec![outside.path().to_path_buf(), t.path().join("nope")],
            active_days: 3,
            measure_other: false,
        };
        let r = scan(&ctx, &o, &quiet);
        assert!(r.groups.is_empty());
        assert!(r.other.is_empty());
    }
}
