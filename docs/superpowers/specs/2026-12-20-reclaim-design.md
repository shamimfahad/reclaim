# reclaim — design

Date: 2026-12-20. Status: approved by the user in conversation.

## Intent

A terminal app for a heavy-development Mac (228 GB disk, routinely 95% full) that shows
what is using the disk and reclaims space. The user runs it regularly.

**Non-negotiable:** it must never remove anything that cannot be rebuilt or that the user
would miss. When in doubt, the app refuses.

## Goals

- Show free space and a ranked view of what uses the disk, grouped by kind.
- Reclaim build output and caches safely, with every action undoable.
- Fast enough to run often (parallel scan, no following symlinks).

## Non-goals

- Not a general file manager or duplicate finder.
- No deleting arbitrary paths the user points at.
- No system-level cleaning (`/Library`, `/System`, `/private/var`), no `sudo`.
- No Linux/Windows support for now (macOS only).

## Anti-goals (failure even if it "works")

- Removing source code, uncommitted work, keys, secrets, or app data.
- Removing anything without the user seeing the exact path and size first.
- Permanent deletion as the default path.

## Approaches considered

1. **Rust + ratatui full-screen app (chosen).** Rust is installed; one fast binary; strong
   typing for the safety rules; easy to unit-test the rules against temp directories.
2. **Shell script wrapping `du`/`find`/`rm`.** Quick, but safety rules in shell are fragile
   (quoting, symlinks) — works against the non-negotiable.
3. **Node/Python TUI.** Slower scan, needs a runtime that the app itself may be asked to clean.

## Design

### Tiers

Every item the scanner reports carries one tier:

- **Safe** — matches a known rebuildable pattern; may be selected in bulk.
- **Review** — large and possibly disposable, but only the user can know. Listed, never
  pre-selected, never included in "select all"; each needs individual selection.
- **Protected** — everything else. View-only; the app has no code path to remove it.

### Rules (allowlist)

Project build output (found by walking `~/code`, configurable roots), Safe only when a
marker file proves what it is:

| Directory | Required sibling marker |
|---|---|
| `node_modules` | `package.json` |
| `target` | `Cargo.toml` (or contains `CACHEDIR.TAG`) |
| `.next`, `.turbo`, `.nuxt` | `package.json` |
| `build` | `build.gradle` / `build.gradle.kts` |
| `.gradle` (project-local) | `build.gradle*` / `settings.gradle*` |
| `.venv`, `venv` | contains `pyvenv.cfg` |
| `Pods` | `Podfile` |
| `DerivedData` | — (only under `~/Library/Developer/Xcode`) |

`dist` and `vendor` are deliberately not rules (often committed / hand-made).

Global caches (fixed paths under home), Safe:
`~/.gradle/caches`, `~/.npm/_cacache`, `~/Library/Caches/pnpm`, `~/Library/pnpm/store`,
`~/Library/Caches/ms-playwright`, `~/.cache/uv`, `~/Library/Caches/pip`,
`~/Library/Caches/Homebrew`, `~/Library/Caches/node-gyp`, `~/.cargo/registry/cache`,
`~/.cargo/registry/src`, browser caches under `~/Library/Caches/{Google,BraveSoftware}`.

Review: Android emulators (`~/.android/avd/*.avd`), Ollama models, Hugging Face cache,
git worktrees (`<repo>/.worktrees/*`), `X.zip` sitting beside a folder `X`, large files in
`~/Downloads`.

### Safety guards (applied at scan time and again immediately before acting)

1. Path must be inside the home directory, canonicalised, and must not be a symlink.
   Walks never follow symlinks and never cross filesystems.
2. Path must still match its rule (marker file still present) at action time.
3. Hard block list — an item is refused if it *is or contains* any of: `.git` directory
   (as a real repo root), `.ssh`, `.gnupg`, `*.jks`, `*.keystore`, `*.pem`, `*.key`,
   `.env*`, `id_rsa*`, `id_ed25519*`. (Checked by a bounded walk for Review items;
   Safe-rule directories are not expected to hold these, but the check still runs on
   top-level entries.)
4. Activity guard — a project's build output is downgraded to Review (shown as "in use")
   if any file directly in the project root or its source was modified in the last
   3 days (configurable).
5. Worktrees — never removed whole. Only their Safe build output can go, and not when
   `git status --porcelain` in that worktree is non-empty *and* the output is the kind
   that could hold untracked work (i.e. never applies to `node_modules`/`target`; applies
   to the worktree-level Review item, which the app will only *show*, not remove).
6. No `sudo`, no running of other tools' cleaners; the app only moves directories.

### Removal

> **Amended during planning:** the holding area is `~/.reclaim/holding/` rather than
> `~/.Trash`, with reclaim's own Restore and Purge. macOS privacy rules can block terminals
> from `~/.Trash`, and a plain rename there gives no Finder "Put Back". The text below is
> the original; the plan's Global Constraints carry the current decision.

Items are moved to the macOS Trash (same-volume rename: instant, needs no free space,
restorable with Finder's "Put Back"). The app records each move in
`~/Library/Application Support/reclaim/actions.log` (JSON lines: time, original path,
size, rule, trash path).

Space is freed only when the Trash is emptied. The app offers a separate, separately
confirmed step: "permanently delete the items reclaim put in the Trash" — it deletes only
entries recorded in its own log that are still in `~/.Trash`, nothing else there.

### Dry run

Default on first launch and whenever `--dry-run` is passed: the full flow runs, but the
final step prints what would move instead of moving it. A setting in
`~/Library/Application Support/reclaim/config.toml` turns it off after the user opts in
from inside the app.

### Screens

```
 reclaim            228 GB disk · 12 GB free (95% used)        [dry run]
 ─────────────────────────────────────────────────────────────────────
  Safe to reclaim                     35.2 GB   (0 selected)
  ▸ Rust build output                 15.5 GB   2 items
  ▸ node_modules                       8.1 GB   31 items
  ▸ Gradle caches                      6.1 GB   1 item
  ▸ Package caches (npm/pnpm/…)        5.4 GB   4 items
  Review — your call                  41.9 GB
  ▸ Android emulators                 27.0 GB   2 items
  ▸ Ollama models                      7.1 GB   1 item
  Everything else (view only)        110.3 GB
 ─────────────────────────────────────────────────────────────────────
  ↑↓ move  → expand  space select  a select all safe  enter review  q quit
```

Enter opens a confirmation screen listing every selected path with size and rule, total,
and requires typing `y`. A second tab/keystroke opens "Trash" (items reclaim trashed,
restore hint, permanent-delete step) and "Log".

A non-interactive `reclaim scan` prints the same grouped summary as plain text.

## Structure

- `rules` — rule table, tier, marker checks. Pure, unit-tested.
- `guard` — the safety checks. Pure functions over paths; the most heavily tested module.
- `scan` — parallel walk, size accounting (allocated blocks, hard links counted once).
- `trash` — move to Trash, action log, purge-own-items.
- `ui` — ratatui screens. Holds no safety logic; it can only act through `guard` + `trash`.

## Testing

Guards and rules are tested against temp-directory fixtures, including: symlink to outside
home, marker file missing, keystore inside a candidate, path outside home, item changed
between scan and action. The Trash is injected as a directory so tests never touch the
real one.

## Left to the builder

Crate choices, exact key bindings, size-formatting details, scan concurrency.
