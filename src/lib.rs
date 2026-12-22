//! reclaim — see what uses the disk and safely reclaim rebuildable space.
//!
//! All logic lives in this library. The only way anything is ever moved is
//! `hold::hold_item`, which re-runs every safety check in `guard` itself.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub mod busy;
pub mod config;
pub mod fuzzy;
pub mod guard;
pub mod hold;
pub mod rules;
pub mod scan;
pub mod ui;

/// Where "home" and reclaim's own directories are. Passed everywhere so tests
/// never touch the real home directory.
#[derive(Clone, Debug)]
pub struct Ctx {
    pub home: PathBuf,
    pub data_dir: PathBuf,
    pub holding_dir: PathBuf,
    pub now: SystemTime,
}

impl Ctx {
    pub fn real() -> anyhow::Result<Ctx> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("HOME is not set to an absolute path"))?;
        let home = home.canonicalize()?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        check_home(&home, unsafe { libc::geteuid() })?;
        Ok(Ctx {
            data_dir: home.join("Library/Application Support/reclaim"),
            holding_dir: home.join(".reclaim/holding"),
            home,
            now: SystemTime::now(),
        })
    }

    pub fn for_test(home: &Path) -> Ctx {
        Ctx {
            home: home.to_path_buf(),
            data_dir: home.join(".data"),
            holding_dir: home.join(".reclaim/holding"),
            now: SystemTime::now(),
        }
    }
}

/// reclaim works on one person's home folder. Refuse anything else.
pub fn check_home(home: &Path, euid: u32) -> anyhow::Result<()> {
    if euid == 0 {
        anyhow::bail!("reclaim does not run as root. Run it as yourself, without sudo.");
    }
    let names = home.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count();
    if !home.is_absolute() || names < 2 {
        anyhow::bail!("HOME is {}, which does not look like a home folder.", home.display());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize, PartialOrd, Ord)]
pub enum Tier {
    /// Rebuildable; may be selected in bulk.
    Safe,
    /// Possibly disposable, only the user can know. Never bulk-selected.
    Review,
    /// A running program is using it right now. Skipped; cannot be selected.
    InUse,
    /// View only. No code path removes it.
    Protected,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    pub rule: &'static str,
    pub group: &'static str,
    pub tier: Tier,
    pub bytes: u64,
    pub note: Option<String>,
}

/// 1024-based, one decimal above bytes: "0 B", "1.5 KB", "13.0 GB".
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A path as the user thinks of it: `~/code/app` rather than `/Users/me/code/app`.
pub fn display_path(ctx: &Ctx, path: &Path) -> String {
    match path.strip_prefix(&ctx.home) {
        Ok(rel) if rel.as_os_str().is_empty() => "~".to_string(),
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_path_shortens_home() {
        let ctx = Ctx::for_test(Path::new("/Users/me"));
        assert_eq!(display_path(&ctx, Path::new("/Users/me/code/app")), "~/code/app");
        assert_eq!(display_path(&ctx, Path::new("/Users/me")), "~");
        assert_eq!(display_path(&ctx, Path::new("/opt/x")), "/opt/x");
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(13 * 1024 * 1024 * 1024), "13.0 GB");
    }

    #[test]
    fn test_ctx_keeps_everything_under_the_given_home() {
        let p = Path::new("/tmp/fakehome");
        let ctx = Ctx::for_test(p);
        assert_eq!(ctx.home, p);
        assert_eq!(ctx.holding_dir, p.join(".reclaim/holding"));
        assert_eq!(ctx.data_dir, p.join(".data"));
    }

    #[test]
    fn refuses_root_and_homes_that_are_not_a_persons_folder() {
        assert!(check_home(Path::new("/Users/me"), 501).is_ok());
        assert!(check_home(Path::new("/Users/me"), 0).is_err(), "never as root");
        assert!(check_home(Path::new("/"), 501).is_err());
        assert!(check_home(Path::new("/Users"), 501).is_err());
    }
}
