//! The allowlist: what reclaim recognises as rebuildable (Safe) or as a
//! possibly-disposable big item (Review). Anything not matched here is
//! Protected and can never be removed.

use crate::{Ctx, Tier};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
    pub rule: &'static str,
    pub group: &'static str,
    pub tier: Tier,
}

const fn safe(rule: &'static str, group: &'static str) -> Match {
    Match { rule, group, tier: Tier::Safe }
}
const fn review(rule: &'static str, group: &'static str) -> Match {
    Match { rule, group, tier: Tier::Review }
}

fn is_real_dir(p: &Path) -> bool {
    p.symlink_metadata().map(|m| m.file_type().is_dir()).unwrap_or(false)
}
fn is_real_file(p: &Path) -> bool {
    p.symlink_metadata().map(|m| m.file_type().is_file()).unwrap_or(false)
}
fn sibling(dir: &Path, name: &str) -> bool {
    dir.parent().is_some_and(|p| is_real_file(&p.join(name)))
}
fn any_sibling(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|n| sibling(dir, n))
}

/// Called for each directory met while walking a project root.
/// `None` means "not a known rebuildable directory — keep walking into it".
/// A match needs both the directory name and a marker file proving what it is.
pub fn match_project_dir(dir: &Path) -> Option<Match> {
    if !is_real_dir(dir) {
        return None;
    }
    let name = dir.file_name()?.to_str()?;
    let m = match name {
        "node_modules" if sibling(dir, "package.json") => safe("node_modules", "node_modules"),
        "target" if sibling(dir, "Cargo.toml") || is_real_file(&dir.join("CACHEDIR.TAG")) => {
            safe("cargo-target", "Rust build output")
        }
        ".next" | ".turbo" | ".nuxt" if sibling(dir, "package.json") => {
            safe("js-framework-output", "JS framework output")
        }
        "build" if any_sibling(dir, &["build.gradle", "build.gradle.kts"]) => {
            safe("gradle-build", "Gradle build output")
        }
        ".gradle"
            if any_sibling(
                dir,
                &["build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"],
            ) =>
        {
            safe("gradle-project-cache", "Gradle build output")
        }
        ".venv" | "venv" if is_real_file(&dir.join("pyvenv.cfg")) => {
            safe("python-venv", "Python virtualenvs")
        }
        "Pods" if sibling(dir, "Podfile") => safe("cocoapods", "CocoaPods"),
        _ => return None,
    };
    Some(m)
}

/// `X.zip` sitting beside a directory `X`: probably a leftover archive.
pub fn match_project_file(file: &Path) -> Option<Match> {
    if !is_real_file(file) || file.extension()?.to_str()? != "zip" {
        return None;
    }
    let twin = file.with_extension("");
    is_real_dir(&twin).then_some(review("archive-beside-folder", "Archives beside their folder"))
}

const PACKAGE_CACHES: &str = "Package caches";

/// Fixed paths relative to home.
const FIXED: &[(&str, Match)] = &[
    (".npm/_cacache", safe("npm-cache", PACKAGE_CACHES)),
    ("Library/Caches/pnpm", safe("pnpm-cache", PACKAGE_CACHES)),
    ("Library/pnpm/store", safe("pnpm-store", PACKAGE_CACHES)),
    ("Library/Caches/ms-playwright", safe("playwright-browsers", PACKAGE_CACHES)),
    (".cache/uv", safe("uv-cache", PACKAGE_CACHES)),
    ("Library/Caches/pip", safe("pip-cache", PACKAGE_CACHES)),
    ("Library/Caches/Homebrew", safe("homebrew-cache", PACKAGE_CACHES)),
    ("Library/Caches/node-gyp", safe("node-gyp-cache", PACKAGE_CACHES)),
    (".cargo/registry/cache", safe("cargo-registry-cache", PACKAGE_CACHES)),
    (".cargo/registry/src", safe("cargo-registry-src", PACKAGE_CACHES)),
    (".gradle/caches", safe("gradle-caches", "Gradle caches")),
    // The cache folder itself, never the vendor folder above it: Android Studio
    // keeps its Local History under Library/Caches/Google.
    ("Library/Caches/Google/Chrome", safe("browser-cache", "Browser caches")),
    ("Library/Caches/BraveSoftware/Brave-Browser", safe("browser-cache", "Browser caches")),
    ("Library/Developer/Xcode/DerivedData", safe("xcode-derived-data", "Xcode build output")),
    (".ollama/models", review("ollama-models", "AI models")),
    // Downloads only: the login token lives beside these in .cache/huggingface.
    (".cache/huggingface/hub", review("huggingface-cache", "AI models")),
    (".cache/huggingface/xet", review("huggingface-cache", "AI models")),
];

const AVD: Match = review("android-emulator", "Android emulators");

/// Fixed-location items (caches, emulators, models). Only paths that exist as
/// real directories are returned.
pub fn fixed_locations(ctx: &Ctx) -> Vec<(PathBuf, Match)> {
    let mut out: Vec<(PathBuf, Match)> = FIXED
        .iter()
        .map(|(rel, m)| (ctx.home.join(rel), *m))
        .filter(|(p, _)| is_real_dir(p))
        .collect();
    if let Ok(entries) = std::fs::read_dir(ctx.home.join(".android/avd")) {
        let mut avds: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "avd") && is_real_dir(p))
            .collect();
        avds.sort();
        out.extend(avds.into_iter().map(|p| (p, AVD)));
    }
    out
}

/// Rules found by walking project folders (as opposed to fixed cache locations).
pub fn is_project_rule(rule: &str) -> bool {
    matches!(
        rule,
        "node_modules" | "cargo-target" | "js-framework-output" | "gradle-build"
            | "gradle-project-cache" | "python-venv" | "cocoapods"
    )
}

/// A reason to doubt that this particular item can be rebuilt, even though it
/// matches its rule. Such items are shown under Review.
pub fn rebuild_doubt(path: &Path, rule: &str) -> Option<&'static str> {
    match rule {
        "python-venv" => {
            const MANIFESTS: &[&str] = &[
                "pyproject.toml", "pipfile", "poetry.lock", "uv.lock", "setup.py", "setup.cfg",
                "environment.yml", "environment.yaml",
            ];
            let has_manifest = path.parent().and_then(|p| std::fs::read_dir(p).ok()).is_some_and(|rd| {
                rd.flatten().any(|e| {
                    let name = e.file_name().to_string_lossy().to_lowercase();
                    MANIFESTS.contains(&name.as_str())
                        || (name.starts_with("requirements") && name.ends_with(".txt"))
                })
            });
            (!has_manifest).then_some("no requirements file beside it, so it may not be rebuildable")
        }
        "gradle-build" => holds_release_output(&path.join("outputs"), 4)
            .then_some("holds release build output (signed apps, mapping files)"),
        _ => None,
    }
}

/// A folder named `release`, or an R8 `mapping.txt`, within `depth` levels.
fn holds_release_output(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| {
        let name = e.file_name();
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        (is_dir && name == "release")
            || (!is_dir && name == "mapping.txt")
            || (is_dir && depth > 1 && holds_release_output(&e.path(), depth - 1))
    })
}

/// Re-check, run immediately before anything is moved: does `path` still
/// qualify under the rule it was found by?
pub fn still_matches(ctx: &Ctx, path: &Path, rule: &str) -> bool {
    if match_project_dir(path).is_some_and(|m| m.rule == rule) {
        return true;
    }
    if match_project_file(path).is_some_and(|m| m.rule == rule) {
        return true;
    }
    fixed_locations(ctx).iter().any(|(p, m)| p == path && m.rule == rule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    #[test]
    fn node_modules_needs_package_json() {
        let t = TempDir::new().unwrap();
        let with = dir(t.path(), "a/node_modules");
        file(t.path(), "a/package.json");
        let without = dir(t.path(), "b/node_modules");
        let m = match_project_dir(&with).unwrap();
        assert_eq!((m.rule, m.group, m.tier), ("node_modules", "node_modules", Tier::Safe));
        assert_eq!(match_project_dir(&without), None);
    }

    #[test]
    fn cargo_target_needs_cargo_toml_or_cachedir_tag() {
        let t = TempDir::new().unwrap();
        let a = dir(t.path(), "a/target");
        file(t.path(), "a/Cargo.toml");
        let b = dir(t.path(), "b/target");
        file(t.path(), "b/target/CACHEDIR.TAG");
        let c = dir(t.path(), "c/target");
        assert_eq!(match_project_dir(&a).unwrap().group, "Rust build output");
        assert_eq!(match_project_dir(&b).unwrap().tier, Tier::Safe);
        assert_eq!(match_project_dir(&c), None);
    }

    #[test]
    fn gradle_build_needs_build_gradle() {
        let t = TempDir::new().unwrap();
        let a = dir(t.path(), "a/build");
        file(t.path(), "a/build.gradle.kts");
        let b = dir(t.path(), "b/build");
        assert_eq!(match_project_dir(&a).unwrap().group, "Gradle build output");
        assert_eq!(match_project_dir(&b), None);
    }

    #[test]
    fn js_framework_output_needs_package_json() {
        let t = TempDir::new().unwrap();
        let a = dir(t.path(), "a/.next");
        file(t.path(), "a/package.json");
        let b = dir(t.path(), "b/.next");
        assert_eq!(match_project_dir(&a).unwrap().group, "JS framework output");
        assert_eq!(match_project_dir(&b), None);
    }

    #[test]
    fn venv_needs_pyvenv_cfg_inside() {
        let t = TempDir::new().unwrap();
        let a = dir(t.path(), "a/venv");
        file(t.path(), "a/venv/pyvenv.cfg");
        let b = dir(t.path(), "b/.venv");
        assert_eq!(match_project_dir(&a).unwrap().group, "Python virtualenvs");
        assert_eq!(match_project_dir(&b), None);
    }

    #[test]
    fn dist_and_vendor_are_never_rules() {
        let t = TempDir::new().unwrap();
        file(t.path(), "a/package.json");
        file(t.path(), "a/Cargo.toml");
        file(t.path(), "a/build.gradle");
        assert_eq!(match_project_dir(&dir(t.path(), "a/dist")), None);
        assert_eq!(match_project_dir(&dir(t.path(), "a/vendor")), None);
        assert_eq!(match_project_dir(&dir(t.path(), "a/src")), None);
    }

    #[test]
    fn a_symlink_never_matches() {
        let t = TempDir::new().unwrap();
        file(t.path(), "a/package.json");
        let real = dir(t.path(), "elsewhere");
        let link = t.path().join("a/node_modules");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(match_project_dir(&link), None);
    }

    #[test]
    fn zip_beside_its_folder_is_review() {
        let t = TempDir::new().unwrap();
        dir(t.path(), "proj");
        let z = file(t.path(), "proj.zip");
        let lone = file(t.path(), "other.zip");
        let m = match_project_file(&z).unwrap();
        assert_eq!((m.group, m.tier), ("Archives beside their folder", Tier::Review));
        assert_eq!(match_project_file(&lone), None);
    }

    #[test]
    fn fixed_locations_lists_only_what_exists() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        assert!(fixed_locations(&ctx).is_empty());
        let gradle = dir(t.path(), ".gradle/caches");
        let avd = dir(t.path(), ".android/avd/a.avd");
        file(t.path(), ".android/avd/a.ini");
        let found = fixed_locations(&ctx);
        let g = found.iter().find(|(p, _)| p == &gradle).unwrap();
        assert_eq!((g.1.group, g.1.tier), ("Gradle caches", Tier::Safe));
        let a = found.iter().find(|(p, _)| p == &avd).unwrap();
        assert_eq!((a.1.group, a.1.tier), ("Android emulators", Tier::Review));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn still_matches_goes_false_when_marker_disappears() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let nm = dir(t.path(), "a/node_modules");
        let marker = file(t.path(), "a/package.json");
        assert!(still_matches(&ctx, &nm, "node_modules"));
        assert!(!still_matches(&ctx, &nm, "cargo-target"));
        fs::remove_file(marker).unwrap();
        assert!(!still_matches(&ctx, &nm, "node_modules"));
    }

    #[test]
    fn still_matches_covers_fixed_locations_and_archives() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let gradle = dir(t.path(), ".gradle/caches");
        assert!(still_matches(&ctx, &gradle, "gradle-caches"));
        dir(t.path(), "proj");
        let z = file(t.path(), "proj.zip");
        assert!(still_matches(&ctx, &z, "archive-beside-folder"));
        assert!(!still_matches(&ctx, &t.path().join("Documents"), "gradle-caches"));
    }

    #[test]
    fn browser_cache_rules_name_the_cache_not_the_vendor_folder() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        // Android Studio keeps Local History under Caches/Google.
        dir(t.path(), "Library/Caches/Google/AndroidStudio2025.1/LocalHistory");
        let chrome = dir(t.path(), "Library/Caches/Google/Chrome");
        let brave = dir(t.path(), "Library/Caches/BraveSoftware/Brave-Browser");
        let mut found: Vec<PathBuf> = fixed_locations(&ctx).into_iter().map(|(p, _)| p).collect();
        found.sort();
        assert_eq!(found, [brave, chrome]);
    }

    #[test]
    fn huggingface_rule_covers_downloads_not_the_login_token() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        file(t.path(), ".cache/huggingface/token");
        let hub = dir(t.path(), ".cache/huggingface/hub");
        let found: Vec<PathBuf> = fixed_locations(&ctx).into_iter().map(|(p, _)| p).collect();
        assert_eq!(found, [hub]);
    }

    #[test]
    fn a_venv_with_nothing_to_rebuild_it_from_is_doubted() {
        let t = TempDir::new().unwrap();
        let venv = dir(t.path(), "a/.venv");
        file(t.path(), "a/.venv/pyvenv.cfg");
        assert!(rebuild_doubt(&venv, "python-venv").unwrap().contains("requirements"));
        for manifest in ["requirements-dev.txt", "pyproject.toml", "uv.lock", "Pipfile", "setup.py"] {
            let m = file(t.path(), &format!("a/{manifest}"));
            assert_eq!(rebuild_doubt(&venv, "python-venv"), None, "{manifest}");
            fs::remove_file(m).unwrap();
        }
    }

    #[test]
    fn gradle_build_holding_release_output_is_doubted() {
        let t = TempDir::new().unwrap();
        let build = dir(t.path(), "a/build");
        file(t.path(), "a/build/intermediates/x.class");
        file(t.path(), "a/build/outputs/apk/debug/app-debug.apk");
        assert_eq!(rebuild_doubt(&build, "gradle-build"), None);
        file(t.path(), "a/build/outputs/apk/release/app-release.apk");
        assert!(rebuild_doubt(&build, "gradle-build").unwrap().contains("release"));
        let other = dir(t.path(), "b/build");
        file(t.path(), "b/build/outputs/mapping/release/mapping.txt");
        assert!(rebuild_doubt(&other, "gradle-build").is_some());
        assert_eq!(rebuild_doubt(&build, "node_modules"), None);
    }

    #[test]
    fn project_rules_and_fixed_rules_are_told_apart() {
        assert!(is_project_rule("node_modules") && is_project_rule("gradle-build"));
        assert!(!is_project_rule("gradle-caches") && !is_project_rule("android-emulator"));
    }
}
