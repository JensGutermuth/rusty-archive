# rusty-archive

## Scope and review

- Check `git status --short --branch` and `git worktree list` before editing. Confirm the target branch and its current commit. For stacked PRs, compare each head with its immediate parent and recheck the diff after each parent merges.
- Find tracked paths with `git ls-tree -r --name-only HEAD -- src tests .github/workflows`. Give reviewers without shell access the worktree path, relevant diff, changed paths (including new files) and test names. Flag missing files instead of guessing paths.

## Focused checks

CLI parsing and dispatch live in `src/cli.rs` and `src/main.rs`. Extend the existing integration target for the behavior you change.

| Area | Test command | What to check |
| --- | --- | --- |
| State files | `cargo test --test state_zstd` | Write `.state.zst`, keep reading `.state` and `.state.zstd`, handle corrupt input. |
| Deletion | `cargo test --test verify_delete` | Use disposable directories for both dry runs and actual deletion. Check which files remain. |
| CLI behavior | `cargo test --test cli_filters --test update_cli --test verify_cli` | Check exit status, stdout and stderr separately. |

## Before handoff

Run the local checks from [CI](.github/workflows/ci.yml) and report any failure with its first relevant diagnostic. Flag platform-specific changes for the Linux, macOS and Windows jobs.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo test
```
