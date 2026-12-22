# reclaim

A terminal app for macOS that shows what is using your disk and safely reclaims
space taken by build output and caches.

```
reclaim            # full-screen app
reclaim scan       # print a report and exit (changes nothing)
reclaim scan --quick   # skip measuring the rest of your home folder
reclaim --dry-run  # force dry run for this session
```

## The one rule

reclaim never removes anything it cannot prove is rebuildable, and nothing it
removes is gone until you say so.

## Three tiers

| Tier | What it is | How you select it |
|---|---|---|
| **Safe** | Build output and caches that tools recreate: `node_modules`, Rust `target`, `.next`, Gradle build folders and caches, virtualenvs, npm / pnpm / Playwright / uv / pip / Homebrew / Cargo caches, Chrome and Brave caches | Individually, per group, or all at once with `a` |
| **Review** | Big things only you can judge: Android emulators, AI models, zips sitting beside their folder, and build output of projects you touched in the last 3 days | One at a time only |
| **In use** | Anything a running program is using right now | Cannot be selected; skipped automatically |
| **Protected** | Everything else, plus anything that failed a safety check | Cannot be selected |

A folder only counts as build output when a marker file proves it: `node_modules`
needs a `package.json` beside it, `target` needs a `Cargo.toml`, `build` needs a
`build.gradle`, a virtualenv needs its `pyvenv.cfg`. `dist` and `vendor` are never
touched.

## Search

Press `/` and type. The list becomes every match, closest first, whichever
group it sits in, with its tier shown beside it.

- Several words narrow it down: `myapp nm` finds the `node_modules` folders under `myapp`.
- You can leave letters out (`tgt` finds `target`) or type initials (`nm`, `gbo`
  for "Gradle build output"). A word has to fit inside one folder or group
  name, so unrelated paths do not creep in.
- `enter` keeps the matches so the usual keys work on them: `space` selects
  one, `a` selects the Safe ones listed and nothing else. `/` edits the
  search, `esc` clears it.
- Folders from "everything else" are listed too, marked view only.

Search only changes what is listed. The tier rules and every safety check
apply exactly as before, and the confirmation still shows everything selected,
including items the search is not showing.

## You do not need to close anything

Before listing, and again just before moving, reclaim looks at your running
programs: the files each has open and the folder each is working in. An item is
**in use** when a program has a file open inside it, or (for a project's build
output) a program is working inside that project. In-use items are shown with
the reason, for example `in use by Brave Browser Helper` or `in use by Gradle
daemon`, and are left alone. Everything else can still be reclaimed. When the
program exits, the item becomes selectable on the next scan (`r`).

An idle terminal sitting in a project folder does not count. Programs owned by
other users cannot be inspected and are not considered.

A few Safe-looking items are moved to Review because they may not be
rebuildable: a virtualenv with no requirements file beside it, and a Gradle
`build` folder that holds release output.

## What happens when you confirm

Items are **moved**, not deleted, into `~/.reclaim/holding/`. The move is instant
and restorable. Disk space is freed only when you purge:

1. Select items, press `enter`, read the list, press `y`.
2. Press `h` to see what is held. `u` restores the highlighted item to where it was.
3. `P` (capital), then `y`, permanently deletes everything held. This is the only
   permanent deletion in the program, and it only ever deletes inside the holding folder.
   A held item some program still has open stays in holding; an item that cannot be
   deleted is reported and the rest carry on.

A sensible habit: reclaim, keep working for a day, purge once nothing has complained.

## Safety checks

Run when an item is found, and again immediately before it is moved:

- It must be inside your home folder, must not be a link, and must not sit behind a link.
- It must still match its rule (the marker file is still there).
- It must not be a top-level folder of your home, a whole git worktree, or reclaim's own folder.
- It must not contain anything that looks like a key or secret: `.ssh`, `.gnupg`,
  a `.git` folder, `*.jks`, `*.keystore`, `*.pem`, `*.key`, `.env*`, `id_rsa*`, `id_ed25519*`.
  Package trees and caches are checked at their top level, other project output two
  levels down; Gradle `build` folders, emulators and models all the way down. Anything
  the check cannot read counts as a refusal.
- A git checkout inside `node_modules` (a fork you cloned in to debug) or inside a
  virtualenv's `src/` (an editable install) blocks that item: your work may be in it.
- Scanning never follows links and never leaves the volume your home is on.
- There is no `sudo`, and no copying: if a move cannot be a plain rename, it is refused.

## Dry run

Dry run is on until you turn it off (`d`, then `y`). While it is on, the app shows
exactly what it would do and changes nothing. Starting with `--dry-run` locks it on.

## Good to know

- Each held item carries a small record of where it came from, so restore and purge
  keep working even if `actions.log` is lost.
- Only one reclaim can make changes at a time; a second one opens read-only.
- reclaim refuses to run as root.
- Cloud-synced folders (`~/Library/CloudStorage`, iCloud Drive) are not measured.
- Sizes are what `du` would report. Files shared between the pnpm store and
  `node_modules` are counted in both, so totals can overstate what a purge frees.
- Restore refuses if the original path exists again (for example the tool rebuilt it).

## Files

| Path | What |
|---|---|
| `~/.reclaim/holding/` | Held items, one folder per action |
| `~/Library/Application Support/reclaim/actions.log` | Every hold, restore and purge, one JSON line each |
| `~/Library/Application Support/reclaim/config.toml` | `dry_run`, `roots` (default `~/code`), `active_days` (default 3) |

## Build

```
cargo test
cargo install --path .
```
