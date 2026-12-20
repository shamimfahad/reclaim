use clap::{Parser, Subcommand};
use reclaim::scan::{Node, Report, ScanOptions, scan};
use reclaim::{Ctx, Tier, config, display_path, hold, human_size};

/// See what is using your disk and safely reclaim rebuildable space.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Never move anything, whatever the saved setting says.
    #[arg(long, global = true)]
    dry_run: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print a report and exit. Changes nothing.
    Scan {
        /// Skip measuring the rest of your home folder (faster).
        #[arg(long)]
        quick: bool,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let ctx = Ctx::real()?;
    let mut cfg = config::load(&ctx);
    if cli.dry_run {
        cfg.dry_run = true;
    }
    match cli.command {
        Some(Command::Scan { quick }) => {
            let opts = ScanOptions {
                roots: cfg.roots.clone(),
                active_days: cfg.active_days,
                measure_other: !quick,
            };
            eprintln!("Scanning (read-only)…");
            let report = scan(&ctx, &opts, &|_| {});
            for warning in &report.warnings {
                eprintln!("{warning}");
            }
            print!("{}", render_text(&ctx, &report));
            Ok(())
        }
        None => {
            // Held for as long as the app runs. A second reclaim is read-only.
            let lock = hold::lock(&ctx);
            let notice = lock.is_none().then(|| {
                "Another reclaim is open, so this one is read-only (dry run).".to_string()
            });
            reclaim::ui::run(ctx, cfg, cli.dry_run || lock.is_none(), notice)
        }
    }
}

fn tier_heading(tier: Tier) -> &'static str {
    match tier {
        Tier::Safe => "Safe to reclaim (rebuildable)",
        Tier::Review => "Review — your call",
        Tier::InUse => "In use right now (skipped, nothing to close)",
        Tier::Protected => "Protected (matched a rule but failed a safety check)",
    }
}

fn render_text(ctx: &Ctx, r: &Report) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let used = r.disk_total.saturating_sub(r.disk_free);
    let pct = (used * 100).checked_div(r.disk_total).unwrap_or(0);
    let _ = writeln!(
        out,
        "reclaim   {} disk · {} free ({pct}% used)\n",
        human_size(r.disk_total),
        human_size(r.disk_free)
    );
    for tier in [Tier::Safe, Tier::Review, Tier::InUse, Tier::Protected] {
        let groups: Vec<_> = r.groups.iter().filter(|g| g.tier == tier).collect();
        if groups.is_empty() {
            continue;
        }
        let total: u64 = groups.iter().map(|g| g.bytes).sum();
        let _ = writeln!(out, "{:<58}{:>10}", tier_heading(tier), human_size(total));
        for g in groups {
            let _ = writeln!(out, "  {:<56}{:>10}   {} item(s)", g.name, human_size(g.bytes), g.items.len());
            for item in &g.items {
                let note = item.note.as_deref().map(|n| format!("  [{n}]")).unwrap_or_default();
                let _ = writeln!(out, "    {:>10}  {}{note}", human_size(item.bytes), display_path(ctx, &item.path));
            }
        }
        out.push('\n');
    }
    if !r.other.is_empty() {
        let total: u64 = r.other.iter().map(|n| n.bytes).sum();
        let _ = writeln!(out, "{:<58}{:>10}", "Everything else in home (view only)", human_size(total));
        fn node(ctx: &Ctx, n: &Node, depth: usize, out: &mut String) {
            use std::fmt::Write;
            let _ = writeln!(out, "  {:>10}  {}{}", human_size(n.bytes), "  ".repeat(depth), display_path(ctx, &n.path));
            for c in n.children.iter().take(8) {
                node(ctx, c, depth + 1, out);
            }
        }
        for n in &r.other {
            node(ctx, n, 0, &mut out);
        }
        out.push('\n');
    }
    if !r.unreadable.is_empty() {
        let _ = writeln!(out, "macOS would not let reclaim read (not counted above):");
        for p in r.unreadable.iter().take(8) {
            let _ = writeln!(out, "  {}", display_path(ctx, p));
        }
        if r.unreadable.len() > 8 {
            let _ = writeln!(out, "  and {} more", r.unreadable.len() - 8);
        }
        out.push('\n');
    }
    let held = hold::held_entries(ctx);
    if !held.is_empty() || r.held_bytes > 0 {
        let _ = writeln!(out, "Held by reclaim, waiting for you to purge: {} in {} item(s)", human_size(r.held_bytes), held.len());
    }
    out
}
