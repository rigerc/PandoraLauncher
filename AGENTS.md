# Agent instructions

- Build, check and test with `--locked --offline`.
- Don't run `cargo update` or edit `vendor/` unless the task is a dependency change.
- To add a dependency, edit `Cargo.toml`, then run `./vendor.sh`.
- Don't set `CARGO_TARGET_DIR`.
- Work only in your own worktree.
