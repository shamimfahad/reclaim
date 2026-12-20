//! Settings, kept in `<data_dir>/config.toml`.

use crate::Ctx;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Config {
    /// When true, nothing is ever moved; the app only shows what it would do.
    pub dry_run: bool,
    /// Folders searched for project build output.
    pub roots: Vec<PathBuf>,
    /// A project touched within this many days counts as in use.
    pub active_days: u64,
}

impl Config {
    pub fn defaults(ctx: &Ctx) -> Config {
        Config { dry_run: true, roots: vec![ctx.home.join("code")], active_days: 3 }
    }
}

#[derive(Deserialize)]
struct Partial {
    dry_run: Option<bool>,
    roots: Option<Vec<PathBuf>>,
    active_days: Option<u64>,
}

fn path(ctx: &Ctx) -> PathBuf {
    ctx.data_dir.join("config.toml")
}

/// A missing or unreadable file gives the defaults (dry run on); keys missing
/// from the file keep their defaults.
pub fn load(ctx: &Ctx) -> Config {
    let d = Config::defaults(ctx);
    let Ok(text) = std::fs::read_to_string(path(ctx)) else { return d };
    let Ok(p) = toml::from_str::<Partial>(&text) else { return d };
    Config {
        dry_run: p.dry_run.unwrap_or(d.dry_run),
        roots: p.roots.unwrap_or(d.roots),
        active_days: p.active_days.unwrap_or(d.active_days),
    }
}

pub fn save(ctx: &Ctx, c: &Config) -> anyhow::Result<()> {
    std::fs::create_dir_all(&ctx.data_dir)?;
    std::fs::write(path(ctx), toml::to_string_pretty(c)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_gives_safe_defaults() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let c = load(&ctx);
        assert!(c.dry_run);
        assert_eq!(c.roots, [t.path().join("code")]);
        assert_eq!(c.active_days, 3);
    }

    #[test]
    fn save_then_load_round_trips() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        let c = Config { dry_run: false, roots: vec![t.path().join("work")], active_days: 7 };
        save(&ctx, &c).unwrap();
        assert_eq!(load(&ctx), c);
    }

    #[test]
    fn a_garbled_file_falls_back_to_defaults_with_dry_run_on() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        std::fs::create_dir_all(&ctx.data_dir).unwrap();
        std::fs::write(ctx.data_dir.join("config.toml"), "dry_run = fal{{{").unwrap();
        assert_eq!(load(&ctx), Config::defaults(&ctx));
    }

    #[test]
    fn a_partial_file_keeps_defaults_for_missing_keys() {
        let t = TempDir::new().unwrap();
        let ctx = Ctx::for_test(t.path());
        std::fs::create_dir_all(&ctx.data_dir).unwrap();
        std::fs::write(ctx.data_dir.join("config.toml"), "active_days = 9\n").unwrap();
        let c = load(&ctx);
        assert_eq!(c.active_days, 9);
        assert!(c.dry_run);
        assert_eq!(c.roots, [t.path().join("code")]);
    }
}
