//! End to end over a fake home: scan, hold everything Safe, and prove that
//! nothing outside the held items changed; then restore and prove the tree is
//! exactly what it was.

use reclaim::scan::{ScanOptions, scan};
use reclaim::{Ctx, Tier, hold};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

fn file(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, body).unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(30 * 86_400);
    fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
}

/// Every file under `root` (relative path → contents), leaving out reclaim's own folders.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_path_buf();
            if rel.starts_with(".reclaim") || rel.starts_with(".data") {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(rel, fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn holding_every_safe_item_touches_nothing_else_and_restore_is_exact() {
    let t = TempDir::new().unwrap();
    let home = t.path();
    // A real-looking project: source, secrets, git, and rebuildable output.
    file(home, "code/app/src/main.rs", "fn main() {}");
    file(home, "code/app/.env", "API_KEY=secret");
    file(home, "code/app/.git/HEAD", "ref: refs/heads/main");
    file(home, "code/app/.git/objects/ab/cdef", "blob");
    file(home, "code/app/Cargo.toml", "[package]");
    file(home, "code/app/package.json", "{}");
    file(home, "code/app/dist/bundle.js", "hand-made");
    file(home, "code/app/vendor/lib.js", "committed");
    file(home, "code/app/target/debug/app", "binary");
    file(home, "code/app/node_modules/pkg/index.js", "module");
    file(home, "code/app/release.keystore", "key");
    file(home, "Documents/notes.txt", "notes");
    file(home, ".ssh/id_ed25519", "private");
    file(home, ".gradle/caches/modules/a.jar", "jar");
    file(home, ".android/avd/pixel.avd/userdata.img", "emulator");

    let ctx = Ctx::for_test(home);
    let before = snapshot(home);
    let opts = ScanOptions { roots: vec![home.join("code")], active_days: 3, measure_other: true };
    let report = scan(&ctx, &opts, &|_| {});
    assert_eq!(snapshot(home), before, "scanning must not change anything");

    let safe: Vec<_> = report
        .groups
        .iter()
        .filter(|g| g.tier == Tier::Safe)
        .flat_map(|g| g.items.clone())
        .collect();
    let mut safe_paths: Vec<_> = safe.iter().map(|i| i.path.strip_prefix(home).unwrap().to_path_buf()).collect();
    safe_paths.sort();
    assert_eq!(
        safe_paths,
        [
            PathBuf::from(".gradle/caches"),
            PathBuf::from("code/app/node_modules"),
            PathBuf::from("code/app/target"),
        ]
    );

    let mut ids = Vec::new();
    for item in &safe {
        match hold::hold_item(&ctx, item, false).unwrap() {
            hold::Outcome::Held(e) => ids.push(e.id),
            other => panic!("{other:?}"),
        }
    }

    let after = snapshot(home);
    let expected: BTreeMap<_, _> = before
        .iter()
        .filter(|(p, _)| !safe_paths.iter().any(|s| p.starts_with(s)))
        .map(|(p, c)| (p.clone(), c.clone()))
        .collect();
    assert_eq!(after, expected, "only the held items may be gone");
    for kept in ["code/app/src/main.rs", "code/app/.env", "code/app/.git/HEAD", "code/app/dist/bundle.js",
                 "code/app/vendor/lib.js", "code/app/release.keystore", "Documents/notes.txt",
                 ".ssh/id_ed25519", ".android/avd/pixel.avd/userdata.img"] {
        assert!(after.contains_key(Path::new(kept)), "{kept} must survive");
    }

    for id in &ids {
        hold::restore(&ctx, id).unwrap();
    }
    assert_eq!(snapshot(home), before, "restore must put everything back exactly");
}
