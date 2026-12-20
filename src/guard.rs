//! The safety checks. `check_removable` is run when an item is found (to label
//! it) and again by `hold::hold_item` immediately before anything moves (to
//! enforce it). If any check fails, the item is not touched.

use crate::{Ctx, Item, Tier, rules};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Refusal {
    OutsideHome,
    IsSymlink,
    Missing,
    NoLongerMatches,
    ContainsSecret(PathBuf),
    IsHomeOrAncestor,
    InsideHolding,
    NotRemovableTier,
    WholeWorktree,
    InUse(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::OutsideHome => write!(f, "outside your home folder"),
            Refusal::IsSymlink => write!(f, "is a link, or sits behind one"),
            Refusal::Missing => write!(f, "no longer exists"),
            Refusal::NoLongerMatches => write!(f, "no longer looks like rebuildable output"),
            Refusal::ContainsSecret(p) => {
                write!(f, "contains something that looks like a key or secret: {}", p.display())
            }
            Refusal::IsHomeOrAncestor => write!(f, "is a top-level folder, not build output"),
            Refusal::InsideHolding => write!(f, "belongs to reclaim itself"),
            Refusal::NotRemovableTier => write!(f, "is protected"),
            Refusal::WholeWorktree => write!(f, "is a whole git worktree"),
            Refusal::InUse(who) => write!(f, "in use by {who}"),
        }
    }
}

/// Stop a full-depth secret search after this many entries and refuse the item:
/// if we could not look at all of it, we do not move it.
const SECRET_WALK_CAP: usize = 200_000;

/// Every check, in order. `Ok(())` means the item may be moved to holding.
pub fn check_removable(ctx: &Ctx, item: &Item) -> Result<(), Refusal> {
    let path = item.path.as_path();

    let meta = path.symlink_metadata().map_err(|_| Refusal::Missing)?;
    if meta.file_type().is_symlink() {
        return Err(Refusal::IsSymlink);
    }

    // Must be literally under home, with no `..` to argue about.
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Refusal::OutsideHome);
    }
    let rel = path.strip_prefix(&ctx.home).map_err(|_| Refusal::OutsideHome)?;

    // No folder between home and the item may be a link.
    let mut ancestor = ctx.home.clone();
    let parts: Vec<Component> = rel.components().collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        ancestor.push(part);
        let is_link = ancestor
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true);
        if is_link {
            return Err(Refusal::IsSymlink);
        }
    }

    // And where it really lives must be under where home really lives.
    let real_home = ctx.home.canonicalize().map_err(|_| Refusal::OutsideHome)?;
    let real_path = path.canonicalize().map_err(|_| Refusal::Missing)?;
    if !real_path.starts_with(&real_home) {
        return Err(Refusal::OutsideHome);
    }

    if parts.len() <= 1 {
        return Err(Refusal::IsHomeOrAncestor);
    }
    if path.starts_with(ctx.home.join(".reclaim")) || path.starts_with(&ctx.holding_dir) {
        return Err(Refusal::InsideHolding);
    }
    if matches!(item.tier, Tier::Protected | Tier::InUse) {
        return Err(Refusal::NotRemovableTier);
    }
    if path.parent().and_then(Path::file_name).is_some_and(|n| n == ".worktrees") {
        return Err(Refusal::WholeWorktree);
    }
    if !rules::still_matches(ctx, path, item.rule) {
        return Err(Refusal::NoLongerMatches);
    }
    if meta.is_dir()
        && let Some(found) = find_secret(path, secret_depth(item))
    {
        return Err(Refusal::ContainsSecret(found));
    }
    if let Some(repo) = find_nested_repo(path, item.rule) {
        return Err(Refusal::ContainsSecret(repo));
    }
    Ok(())
}

/// Who, if anyone, is using this item right now: a process with a file open
/// inside it, or (for project build output) a process working in that project.
pub fn busy_reason(ctx: &Ctx, item: &Item, busy: &crate::busy::Snapshot) -> Option<String> {
    busy.user_of(&item.path).or_else(|| {
        let parent = item.path.parent().filter(|_| rules::is_project_rule(item.rule))?;
        busy.worker_in(&project_top(ctx, parent))
    })
}

/// The top of the project that `dir` belongs to: the nearest folder at or above
/// it (but below home) holding a `.git` or a Gradle settings file. A build run
/// from there works on every module beneath it. Falls back to `dir` itself.
fn project_top(ctx: &Ctx, dir: &Path) -> PathBuf {
    const MARKERS: &[&str] = &[".git", "settings.gradle", "settings.gradle.kts"];
    dir.ancestors()
        .take_while(|a| a.starts_with(&ctx.home) && *a != ctx.home)
        .find(|a| MARKERS.iter().any(|m| a.join(m).symlink_metadata().is_ok()))
        .unwrap_or(dir)
        .to_path_buf()
}

/// How deep to look for keys and secrets, decided by what kind of thing it is.
///
/// Package trees and caches hold thousands of third-party files, and packages
/// legitimately ship `.pem` test fixtures and `.env.example` files deep down,
/// so those are checked at the top level only (plus `find_nested_repo` for the
/// places a developer's own git checkout really ends up). Other project output
/// is checked two levels down. Gradle `build` (which can hold signed release
/// output), emulators, models and anything unrecognised are searched completely.
fn secret_depth(item: &Item) -> usize {
    match item.rule {
        "node_modules" | "cargo-target" | "npm-cache" | "pnpm-cache" | "pnpm-store"
        | "playwright-browsers" | "uv-cache" | "pip-cache" | "homebrew-cache"
        | "node-gyp-cache" | "cargo-registry-cache" | "cargo-registry-src" | "gradle-caches"
        | "browser-cache" | "xcode-derived-data" => 1,
        "gradle-project-cache" | "js-framework-output" | "python-venv" | "cocoapods" => 2,
        _ => usize::MAX,
    }
}

fn looks_secret(name: &str, is_dir: bool) -> bool {
    if is_dir {
        return matches!(name, ".ssh" | ".gnupg" | ".git");
    }
    let name = name.to_lowercase();
    let name = name.as_str();
    if name == ".env" || name == ".envrc" || name.starts_with(".env.") {
        return true;
    }
    if name.starts_with("id_rsa") || name.starts_with("id_ed25519") {
        return true;
    }
    matches!(
        Path::new(name).extension().and_then(|e| e.to_str()),
        Some("pem" | "key" | "jks" | "keystore")
    )
}

/// A git checkout sitting where package tools put code a developer then edits:
/// a fork cloned into `node_modules/<pkg>` or `node_modules/@scope/<pkg>`, or
/// pip's editable checkouts in `<venv>/src/<pkg>`. Published packages do not
/// ship a `.git` folder, so finding one means someone's work may be inside.
fn find_nested_repo(root: &Path, rule: &str) -> Option<PathBuf> {
    let is_dir = |p: &Path| p.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false);
    let subdirs = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| is_dir(p)).collect())
            .unwrap_or_default()
    };
    let repo_in = |dirs: Vec<PathBuf>| dirs.into_iter().map(|d| d.join(".git")).find(|g| is_dir(g));
    match rule {
        "node_modules" => {
            let packages = subdirs(root);
            let scoped: Vec<PathBuf> = packages
                .iter()
                .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('@')))
                .flat_map(|scope| subdirs(scope))
                .collect();
            repo_in(packages).or_else(|| repo_in(scoped))
        }
        "python-venv" => repo_in(subdirs(&root.join("src"))),
        _ => None,
    }
}

/// Breadth-first, never following links. Returns the first secret-looking
/// entry, or the root itself if the search had to be cut short or met anything
/// it could not read: what we could not look at, we do not move.
fn find_secret(root: &Path, max_depth: usize) -> Option<PathBuf> {
    let mut seen = 0usize;
    let mut level = vec![root.to_path_buf()];
    let mut depth = 0usize;
    while !level.is_empty() && depth < max_depth {
        depth += 1;
        let mut next = Vec::new();
        for dir in level {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return Some(root.to_path_buf());
            };
            for entry in entries {
                let Ok(entry) = entry else { return Some(root.to_path_buf()) };
                seen += 1;
                if seen > SECRET_WALK_CAP {
                    return Some(root.to_path_buf());
                }
                let Ok(ft) = entry.file_type() else { return Some(root.to_path_buf()) };
                let name = entry.file_name();
                if looks_secret(&name.to_string_lossy(), ft.is_dir()) {
                    return Some(entry.path());
                }
                if ft.is_dir() {
                    next.push(entry.path());
                }
            }
        }
        level = next;
    }
    None
}

/// Has this project been edited recently? True if a file in the project
/// (searched a few levels deep, leaving out hidden folders and build output),
/// or git's `index`/`HEAD`, was modified within `days` of `ctx.now`.
/// A hint, not a guarantee: `busy_reason` is what detects real use.
pub fn recently_active(ctx: &Ctx, project_root: &Path, days: u64) -> bool {
    recently_active_capped(ctx, project_root, days, 20_000)
}

fn recently_active_capped(ctx: &Ctx, project_root: &Path, days: u64, max_entries: usize) -> bool {

    let Some(cutoff) = ctx.now.checked_sub(Duration::from_secs(days.saturating_mul(86_400))) else {
        return true;
    };
    let fresh = |p: &Path| {
        p.symlink_metadata()
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .is_some_and(|t| t > cutoff)
    };
    if fresh(&project_root.join(".git/index")) || fresh(&project_root.join(".git/HEAD")) {
        return true;
    }
    const MAX_DEPTH: usize = 10;
    let mut seen = 0usize;
    let mut level = vec![project_root.to_path_buf()];
    for _ in 0..MAX_DEPTH {
        let mut next = Vec::new();
        for dir in level {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                seen += 1;
                if seen > max_entries {
                    // Could not look at all of it: assume someone is working here.
                    return true;
                }
                let path = entry.path();
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_file() {
                    if fresh(&path) {
                        return true;
                    }
                } else if ft.is_dir()
                    && !entry.file_name().to_string_lossy().starts_with('.')
                    && rules::match_project_dir(&path).is_none()
                {
                    next.push(path);
                }
            }
        }
        level = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn dir(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }
    fn file(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"x").unwrap();
        p
    }
    fn item(path: &Path, rule: &'static str, tier: Tier) -> Item {
        Item { path: path.to_path_buf(), rule, group: "g", tier, bytes: 0, note: None }
    }
    /// A fake home with one valid node_modules item in it.
    fn valid() -> (TempDir, Ctx, Item) {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let nm = dir(t.path(), "code/app/node_modules");
        file(t.path(), "code/app/package.json");
        file(t.path(), "code/app/node_modules/left-pad/index.js");
        let it = item(&nm, "node_modules", Tier::Safe);
        (t, ctx, it)
    }

    #[test]
    fn a_valid_item_is_removable() {
        let (_t, ctx, it) = valid();
        assert_eq!(check_removable(&ctx, &it), Ok(()));
    }

    #[test]
    fn missing_is_refused() {
        let (_t, ctx, it) = valid();
        fs::remove_dir_all(&it.path).unwrap();
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::Missing));
    }

    #[test]
    fn item_swapped_for_a_symlink_after_scan_is_refused() {
        let (t, ctx, it) = valid();
        let elsewhere = dir(t.path(), "Documents/precious");
        fs::remove_dir_all(&it.path).unwrap();
        symlink(&elsewhere, &it.path).unwrap();
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::IsSymlink));
    }

    #[test]
    fn item_behind_a_symlinked_ancestor_is_refused() {
        let (t, ctx, _) = valid();
        let outside = TempDir::new().unwrap();
        dir(outside.path(), "app/node_modules");
        file(outside.path(), "app/package.json");
        symlink(outside.path(), t.path().join("code/linked")).unwrap();
        let it = item(&t.path().join("code/linked/app/node_modules"), "node_modules", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::IsSymlink));
    }

    #[test]
    fn outside_home_is_refused() {
        let (_t, ctx, _) = valid();
        let outside = TempDir::new().unwrap();
        let nm = dir(outside.path(), "app/node_modules");
        file(outside.path(), "app/package.json");
        let it = item(&nm, "node_modules", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::OutsideHome));
    }

    #[test]
    fn dot_dot_paths_are_refused() {
        let (t, ctx, _) = valid();
        let sneaky = t.path().join("code/app/../app/node_modules");
        let it = item(&sneaky, "node_modules", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::OutsideHome));
    }

    #[test]
    fn home_itself_and_its_direct_children_are_refused() {
        let (t, ctx, _) = valid();
        let home = item(t.path(), "node_modules", Tier::Safe);
        assert_eq!(check_removable(&ctx, &home), Err(Refusal::IsHomeOrAncestor));
        // ~/target beside ~/Cargo.toml matches the rule but is a direct child of home.
        let target = dir(t.path(), "target");
        file(t.path(), "Cargo.toml");
        let it = item(&target, "cargo-target", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::IsHomeOrAncestor));
    }

    #[test]
    fn anything_under_reclaims_own_folder_is_refused() {
        let (t, ctx, _) = valid();
        let nm = dir(t.path(), ".reclaim/holding/x/node_modules");
        file(t.path(), ".reclaim/holding/x/package.json");
        let it = item(&nm, "node_modules", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::InsideHolding));
    }

    #[test]
    fn protected_tier_is_refused() {
        let (_t, ctx, mut it) = valid();
        it.tier = Tier::Protected;
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::NotRemovableTier));
    }

    #[test]
    fn a_whole_worktree_is_refused() {
        let (t, ctx, _) = valid();
        let wt = dir(t.path(), "code/app/.worktrees/feature");
        let it = item(&wt, "node_modules", Tier::Review);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::WholeWorktree));
    }

    #[test]
    fn marker_gone_since_scan_is_refused() {
        let (t, ctx, it) = valid();
        fs::remove_file(t.path().join("code/app/package.json")).unwrap();
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::NoLongerMatches));
    }

    #[test]
    fn rule_name_must_match_what_the_path_really_is() {
        let (_t, ctx, mut it) = valid();
        it.rule = "cargo-target";
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::NoLongerMatches));
    }

    #[test]
    fn keystore_inside_gradle_build_is_refused() {
        let (t, ctx, _) = valid();
        let build = dir(t.path(), "code/droid/build");
        file(t.path(), "code/droid/build.gradle");
        let ks = file(t.path(), "code/droid/build/release.jks");
        let it = item(&build, "gradle-build", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(ks)));
    }

    #[test]
    fn secrets_two_levels_down_in_project_output_are_found() {
        let (t, ctx, _) = valid();
        let build = dir(t.path(), "code/droid/build");
        file(t.path(), "code/droid/build.gradle");
        let env = file(t.path(), "code/droid/build/outputs/.env.production");
        let it = item(&build, "gradle-build", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(env)));
    }

    #[test]
    fn git_repo_or_ssh_dir_at_top_of_node_modules_is_refused() {
        let (t, ctx, it) = valid();
        let git = dir(t.path(), "code/app/node_modules/.git");
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(git.clone())));
        fs::remove_dir_all(git).unwrap();
        let ssh = dir(t.path(), "code/app/node_modules/.ssh");
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(ssh)));
    }

    #[test]
    fn package_test_fixtures_deep_in_node_modules_do_not_block() {
        let (t, ctx, it) = valid();
        file(t.path(), "code/app/node_modules/some-tls-lib/test/fixtures/server.pem");
        assert_eq!(check_removable(&ctx, &it), Ok(()));
    }

    #[test]
    fn node_modules_downgraded_to_review_keeps_its_shallow_search() {
        let (t, ctx, mut it) = valid();
        it.tier = Tier::Review;
        file(t.path(), "code/app/node_modules/some-tls-lib/test/fixtures/server.pem");
        assert_eq!(check_removable(&ctx, &it), Ok(()));
    }

    #[test]
    fn review_items_get_a_full_depth_secret_search() {
        let (t, ctx, _) = valid();
        let avd = dir(t.path(), ".android/avd/pixel.avd");
        let it = item(&avd, "android-emulator", Tier::Review);
        assert_eq!(check_removable(&ctx, &it), Ok(()));
        let key = file(t.path(), ".android/avd/pixel.avd/a/b/c/d/upload.keystore");
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(key)));
    }

    #[test]
    fn secret_name_patterns() {
        for name in [".env", ".env.local", "id_rsa", "id_rsa.pub", "id_ed25519", "a.pem", "a.key", "a.jks", "a.keystore"] {
            assert!(looks_secret(name, false), "{name}");
        }
        for name in [".ssh", ".gnupg", ".git"] {
            assert!(looks_secret(name, true), "{name}");
        }
        for name in ["environment.js", "keys.rs", "pem.txt", "monkey", ".gitignore"] {
            assert!(!looks_secret(name, false), "{name}");
        }
        assert!(!looks_secret(".git", false), "a .git *file* is a worktree pointer, not a repo");
    }

    fn set_age(p: &Path, ctx: &Ctx, days: u64) {
        let when = ctx.now - Duration::from_secs(days * 86_400);
        fs::File::options().write(true).open(p).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn project_with_a_fresh_file_is_active() {
        let (t, ctx, _) = valid();
        let root = t.path().join("code/app");
        assert!(recently_active(&ctx, &root, 3));
        set_age(&root.join("package.json"), &ctx, 10);
        assert!(!recently_active(&ctx, &root, 3));
    }

    #[test]
    fn recent_source_edit_or_git_activity_counts_as_active() {
        let (t, ctx, _) = valid();
        let root = t.path().join("code/app");
        set_age(&root.join("package.json"), &ctx, 10);
        let src = file(t.path(), "code/app/src/main.ts");
        assert!(recently_active(&ctx, &root, 3));
        set_age(&src, &ctx, 10);
        assert!(!recently_active(&ctx, &root, 3));
        file(t.path(), "code/app/.git/index");
        assert!(recently_active(&ctx, &root, 3));
    }

    // --- found by the final review ---

    #[test]
    fn a_git_checkout_inside_node_modules_is_refused() {
        let (t, ctx, it) = valid();
        let git = dir(t.path(), "code/app/node_modules/forked-lib/.git");
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(git.clone())));
        fs::remove_dir_all(git).unwrap();
        let scoped = dir(t.path(), "code/app/node_modules/@me/lib/.git");
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(scoped)));
    }

    #[test]
    fn an_editable_git_checkout_inside_a_venv_is_refused() {
        let (t, ctx, _) = valid();
        let venv = dir(t.path(), "code/py/.venv");
        file(t.path(), "code/py/.venv/pyvenv.cfg");
        let it = item(&venv, "python-venv", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Ok(()));
        let git = dir(t.path(), "code/py/.venv/src/mylib/.git");
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(git)));
    }

    #[test]
    fn a_keystore_deep_inside_gradle_build_is_refused() {
        let (t, ctx, _) = valid();
        let build = dir(t.path(), "code/droid/build");
        file(t.path(), "code/droid/build.gradle");
        let ks = file(t.path(), "code/droid/build/outputs/apk/release/my.keystore");
        let it = item(&build, "gradle-build", Tier::Safe);
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::ContainsSecret(ks)));
    }

    #[test]
    fn a_folder_the_search_cannot_read_means_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let (t, ctx, _) = valid();
        let avd = dir(t.path(), ".android/avd/pixel.avd");
        let locked = dir(t.path(), ".android/avd/pixel.avd/locked");
        file(t.path(), ".android/avd/pixel.avd/locked/upload.keystore");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let it = item(&avd, "android-emulator", Tier::Review);
        let got = check_removable(&ctx, &it);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(got, Err(Refusal::ContainsSecret(avd)));
    }

    #[test]
    fn secret_names_match_whatever_the_case_and_cover_envrc() {
        for name in [".ENV", "KEY.PEM", "Release.JKS", ".envrc"] {
            assert!(looks_secret(name, false), "{name}");
        }
    }

    // --- in use ---

    fn busy(name: &str, cwd: Option<&Path>, open: &[&Path]) -> crate::busy::Snapshot {
        crate::busy::Snapshot::from_procs(vec![crate::busy::Proc {
            pid: 7,
            name: name.into(),
            cwd: cwd.map(|p| p.canonicalize().unwrap()),
            open: open.iter().map(|p| p.parent().unwrap().canonicalize().unwrap().join(p.file_name().unwrap())).collect(),
        }])
    }

    #[test]
    fn an_item_with_a_file_open_inside_is_in_use() {
        let (t, ctx, it) = valid();
        let f = t.path().join("code/app/node_modules/left-pad/index.js");
        assert_eq!(busy_reason(&ctx, &it, &busy("node", None, &[&f])).as_deref(), Some("node (pid 7)"));
        assert_eq!(busy_reason(&ctx, &it, &crate::busy::Snapshot::default()), None);
    }

    #[test]
    fn project_output_is_in_use_while_something_works_in_the_project() {
        let (t, ctx, it) = valid();
        let root = t.path().join("code/app");
        assert_eq!(busy_reason(&ctx, &it, &busy("node", Some(&root), &[])).as_deref(), Some("node (pid 7)"));
        assert_eq!(busy_reason(&ctx, &it, &busy("zsh", Some(&root), &[])), None, "an idle shell does not count");
        let elsewhere = dir(t.path(), "code/other");
        assert_eq!(busy_reason(&ctx, &it, &busy("node", Some(&elsewhere), &[])), None);
    }

    #[test]
    fn a_cache_is_not_in_use_just_because_something_works_beside_it() {
        let (t, ctx, _) = valid();
        let caches = dir(t.path(), ".gradle/caches");
        let gradle_home = t.path().join(".gradle");
        let it = item(&caches, "gradle-caches", Tier::Safe);
        assert_eq!(busy_reason(&ctx, &it, &busy("java", Some(&gradle_home), &[])), None);
        let lock = file(t.path(), ".gradle/caches/journal-1/journal-1.lock");
        assert_eq!(busy_reason(&ctx, &it, &busy("Gradle daemon", None, &[&lock])).as_deref(), Some("Gradle daemon (pid 7)"));
    }

    #[test]
    fn an_item_labelled_in_use_is_never_removable() {
        let (_t, ctx, mut it) = valid();
        it.tier = Tier::InUse;
        assert_eq!(check_removable(&ctx, &it), Err(Refusal::NotRemovableTier));
    }

    #[test]
    fn an_edit_deep_in_the_source_tree_counts_as_recent() {
        let (t, ctx, _) = valid();
        let root = t.path().join("code/app");
        set_age(&root.join("package.json"), &ctx, 10);
        assert!(!recently_active(&ctx, &root, 3));
        let deep = file(t.path(), "code/app/packages/ui/src/button.tsx");
        assert!(recently_active(&ctx, &root, 3));
        set_age(&deep, &ctx, 10);
        // Fresh files inside build output or hidden folders are not "your edits".
        file(t.path(), "code/app/node_modules/left-pad/fresh.js");
        file(t.path(), "code/app/.cache/fresh");
        assert!(!recently_active(&ctx, &root, 3));
    }

    #[test]
    fn work_at_the_top_of_a_multi_module_project_counts_for_every_module() {
        let (t, ctx, _) = valid();
        let build = dir(t.path(), "code/droid/app/build");
        file(t.path(), "code/droid/app/build.gradle");
        file(t.path(), "code/droid/settings.gradle.kts");
        let it = item(&build, "gradle-build", Tier::Safe);
        let top = t.path().join("code/droid");
        assert_eq!(busy_reason(&ctx, &it, &busy("java", Some(&top), &[])).as_deref(), Some("java (pid 7)"));
        // Same for a package deep in a git repository.
        let nm = dir(t.path(), "code/mono/packages/ui/node_modules");
        file(t.path(), "code/mono/packages/ui/package.json");
        dir(t.path(), "code/mono/.git");
        let it = item(&nm, "node_modules", Tier::Safe);
        let top = t.path().join("code/mono");
        assert!(busy_reason(&ctx, &it, &busy("node", Some(&top), &[])).is_some());
        // But not for work in the folder that merely holds all projects.
        let all = t.path().join("code");
        assert_eq!(busy_reason(&ctx, &it, &busy("node", Some(&all), &[])), None);
    }

    #[test]
    fn a_project_too_big_to_check_is_treated_as_recently_edited() {
        let (t, ctx, _) = valid();
        let root = t.path().join("code/app");
        set_age(&root.join("package.json"), &ctx, 10);
        for i in 0..30 {
            set_age(&file(t.path(), &format!("code/app/public/img/{i}.png")), &ctx, 10);
        }
        assert!(!recently_active_capped(&ctx, &root, 3, 4_000));
        assert!(recently_active_capped(&ctx, &root, 3, 20), "ran out of budget: assume yes");
    }

    #[test]
    fn an_edit_eight_levels_down_is_still_seen() {
        let (t, ctx, _) = valid();
        let root = t.path().join("code/app");
        set_age(&root.join("package.json"), &ctx, 10);
        file(t.path(), "code/app/a/b/c/d/e/f/g/page.tsx");
        assert!(recently_active(&ctx, &root, 3));
    }
}
