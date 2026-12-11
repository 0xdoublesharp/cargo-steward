# Cargo Steward operations

## Build diagnostics

- **Cold build.** In the worktree, inspect `cargo steward shim explain --json`.
  Confirm `proxy.active`, the target, and the Cargo config first.
  `seed.status` reports `will_seed` when a copy-on-write warm start is ready,
  `source_missing` when no other checkout has built, `all_busy` when the
  sources are occupied, and `target_not_empty` when output already exists.
  For `nothing_routed`, check the project's target policy before considering
  `cargo steward seed --worktree <dir>` for an empty target.
- **Waiting for a build slot.** The diagnostic lists the `max-builds` slot
  holders. Wait for one to finish. If the holder is your own background
  job, finish it or stop it when obsolete. Compiler-slot waits can be silent.
  `max-compiles` and the optional `compile-memory-budget` operate independently.
  Reservations estimate memory use. They do not cap RSS. An inner compiler
  cache can make the estimate fall back to a configured value.
- **Failure naming cargo-steward.** Retry once. If it recurs, run
  `cargo steward doctor --json` and report the failing check. Leave
  `~/.cargo/config.toml` and the wrapper chain intact.
- **Disk pressure.** Automatic cleanup reclaims replaced incremental objects
  and periodically looks for stale sessions, unused build directories, and
  idle caches. Inspect `status --discover --sizes` for large idle targets.
  Use the scoped cleanup procedure in [the skill](../SKILL.md#clean-up-within-scope).
  Worktree removal also cleans routed temporary files, including on retry
  after the target is gone. It preserves pins, locks, running programs,
  and recorded output owned by other worktrees.

## Machine output

Use `cargo steward <command> --json` for one document on stdout with sizes
in bytes. Errors return a nonzero status and an `error` field. For
`shim explain`, put `--json` before `--` and the Cargo arguments.

| Command | Relevant fields |
| --- | --- |
| `doctor` | `sections[].checks[]` with `level`, `message`, and `fix` |
| `shim explain` | `target_dir` and `tmp_dir` with `routed`, `path`, and `free_bytes`, plus `seed`, `build_slot`, and `proxy.active` |
| `status --discover --sizes` | `build_dirs[]` with `path`, `last_used`, `pinned`, `orphaned`, `workspaces`, `size_bytes`, and `unshared_bytes`, plus `disks[].free_bytes` |
| `stats` | `target_dir` and `units[].observation` with calls, execution and queue time, direct-compiler CPU, and peak RSS |
| `gc` and `remove` | `applied`, `actions[]`, `skipped[].reason`, `total_bytes`, and `freed_on_disk[]`. Removal also lists `worktrees[]` |
| `dedup` | `files`, `bytes`, and `freed_on_disk_bytes` |

For interrupted cleanup, inspect `status` for `trash_dirs[]`, including
`owner_pid` and `owner_running`. Recovery uses a reviewed machine-wide
`gc` preview followed by `gc --apply` when in scope.
