---
name: cargo-steward
description: Use when building or cleaning Rust workspaces with cargo-steward, creating or retiring their worktrees, diagnosing cold or waiting builds, or changing a Cargo wrapper or target directory.
---

# Working with cargo-steward

## Check the build path

Run `command -v cargo-steward` and `cargo steward doctor --json`. A passing
`wrapper` check confirms Cargo uses cargo-steward as its rustc wrapper. Preserve
it. Set `CARGO_STEWARD_INNER` to select an inner wrapper if needed. Setting
`RUSTC_WRAPPER`, even to an empty string, bypasses the configured wrapper.

Check routing separately from the build's working directory. For example,
`cargo steward shim explain --json -- test -p foo` describes the planned build.

- Leave the target directory alone when **both** `proxy.active` and
  `target_dir.routed` are true. Otherwise follow the project's output policy.
  Check `tmp_dir.routed` separately for temporary files.
- Before a large build, check `target_dir.free_bytes` for an active route,
  or run `df` on the actual output volume. If space is low, inspect
  `cargo steward status --discover --sizes --json` and identify what you own.
- Use the project's worktree location. Check that the new checkout picks up
  its Cargo configuration and the intended route. For a cold build, an
  occupied slot, a wrapper error, or detailed JSON fields, read
  [operations](references/operations.md). Wait for other builds to release
  their slots. Keep the proxy and the other builds running.

## Clean up within scope

Preserve warm targets, running programs, and shared output. Protect a build
needed for a long run with `cargo steward pin <build-dir>`, then `unpin` it
when finished. Never use `cargo clean` or manually delete managed targets,
object files, dependencies, or incremental sessions.

1. For one worktree, preview `cargo steward remove --worktree <dir> --json`
   **before** deleting the checkout. For a custom target, preview
   `cargo steward remove <build-dir> --json`. Check every proposed path,
   owner, and dependency, including other worktrees.
2. For confirmed disposable output, repeat the same command with `--apply`.
   Check `skipped` and resolve any ownership or activity issues before
   retiring the checkout. Preserve unmerged work.
3. Reserve `cargo steward gc` and `remove --orphaned` for authorized
   machine-wide maintenance. Review their full previews before applying.
   Low disk space alone doesn't expand project cleanup.

Report recovered space from `freed_on_disk[].bytes`. Directory sizes count
shared clones more than once. Change settings only when the user asks.
