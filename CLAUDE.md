# limits-tui

Rust TUI that shows Claude, Codex and Devin usage limits. User-facing setup is in README.md.

## Workflow

- `master` is protected by the `protect-default-branch` ruleset: branch and open a PR, no direct pushes. It requires one
  approving review; the repository admin role can bypass it (`gh pr merge --admin`).
- Before every commit that touches `src/`, `crates/`, a `Cargo.toml` or `Cargo.lock`, run the `verify` skill
  (`.claude/skills/verify/verify.sh`). Plain `cargo test` doesn't drive the TUI.
  `verify.sh quick` (fmt, clippy, tests) is enough for test-only changes; anything in `src/` or `crates/` needs the full run.
- Run it: `cargo run -- --once` prints one snapshot; `cargo run` starts the TUI.
- Don't add dependencies or run `cargo update` unless asked.

## Layout

A cargo workspace: the `limits-tui` binary at the root, one crate per plugin in `crates/`.

- `src/main.rs`: CLI flags, `--help`, `--once`, the event loop, and `providers()`, the plugin registry (row order):
  `builtins()` plus the external plugins `crates/limits-external` finds (protocol in `docs/plugins.md`).
  Each provider is an optional dependency behind a cargo feature of the same name (`claude`, `codex`, `devin`, and
  `external` for plugin discovery; all on by default). `src/ui.rs`: drawing, one row per provider.
- `crates/limits-plugin`: the base plugin. `lib.rs` holds the `Provider` trait (id, brand, poll, staleness, `--help`
  env vars, hidden argv mode, `fetch`), the result types (`FetchOk`, `ProbeError`), JSON and timeout helpers, bounded
  file reads, safe `PATH` handling and `kill_children()`; `child.rs` runs child processes with deadlines and kills
  their process groups (`CHILDREN` registry; `CHILDREN.spawn` hands back a `RegisteredChild`, reaped only through its
  `reap`/`kill` or its drop, which forget the group first); `helper.rs` runs blocking work (a stat or read that a stalled
  filesystem can hang) on a helper thread under a deadline (`run_until`), with `OneAtATime` to refuse more while one
  is stuck. Its `test-support` feature (provider crates' dev-dependencies only) exposes `test_support` and the
  `child.rs` test hooks.
- `crates/limits-claude`, `crates/limits-codex`, `crates/limits-devin`: one `Provider` impl each.
- `crates/limits-external`: discovers external plugins in `LIMITS_TUI_PLUGIN_DIR` (skips any writable by group or
  others) and wraps each as a `Provider`; `examples/plugins/demo` is the sample plugin `verify.sh run` installs.
- `tests/resolve_child.rs`: checks that the binary's hidden `__resolve` mode (the DNS lookup child the Devin probe
  spawns) is dispatched from `main`.

## Rules

- Coding rules are path-scoped in `.claude/rules/` and load with the files they cover.
- Reviews follow `REVIEW.md`, read from the base branch together with `.claude/rules/`.

## Pitfalls

- How each source is read: Claude from the capture file `~/.local/state/herdr-claude-limits/rate_limits.json`
  written by `scripts/claude-limits-tap` (no network); Codex through `codex app-server` JSON-RPC over stdio; Devin
  by an https POST with the key from its credentials TOML. The probes are ports of the herdr `*-limits` Python mods.
- Keep the capture path: the tap script and existing installs write there.
- `--once` output and the account numbers are real account data: never paste them into docs, commits or PRs.
- When adding or changing a CLI flag, key or environment variable, update `--help` (the provider's `env_vars()` for its variables) and the README
  in the same change.
