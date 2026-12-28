# Agent instructions

## GitHub workflow (issues and pull requests)

Work is tracked on GitHub, in the repository of `origin`. Use the `gh` CLI for issues, comments, PRs, reviews and merges. Rules:

1. **Read first.** Before work on an issue, read its body and all its comments.
2. **The issue body is a living spec.** Keep it current with `gh issue edit`. When the plan changes, edit the body and comment what changed and why.
3. **Extend thin issues.** If an issue is a link or one line, research the code and rewrite it as a spec: problem, goal, decisions, design, tasks, acceptance, open items.
4. **Track progress.** Tick task checkboxes as tasks land and comment with what was done and the PR link.
5. **One branch per issue or task**, named `issue-N-short-slug`, branched from `main`. Commits are Conventional Commits (`scripts/commit-lint.sh` enforces it; devenv's git-hooks install the hook, `.githooks/` is the no-Nix fallback).
6. **Open PRs with `gh pr create`** (`--base main`). Body: what changed, how you verified it, `Refs #N` (or `Closes #N` on the last task of an issue).
7. **Review before merge.** Merge only after a review exists on the PR (`gh pr view --json reviews,comments`) and every blocker or major finding is fixed or answered. No review: review it first, and do not merge even if asked; tell the user the review is missing.
8. **Do not close issues by hand** and do not merge your own PR unless the user asks (and rule 7 holds).
9. **Ask the user** only for preference or trade-off decisions the code cannot answer; write the answers into the issue body.

## Dev environment

Nix/devenv: `devenv.nix`, `devenv.yaml`, `.envrc` (`use devenv`). Run commands inside `devenv shell -- <cmd>` when the tools are not on `PATH`. `check` runs the self-checks. Never set `core.hooksPath` in a devenv checkout. Add the project's toolchain as `languages.*` in `devenv.nix`; `.env` (gitignored) holds secrets, `.env.example` documents them.

## Checks

<!-- Project-specific: build, lint, test commands. Keep in sync with CONTRIBUTING.md and `check` in devenv.nix. -->

```sh
devenv shell -- check
```

## Code style

Rust: follow `docs/rust-style.md` (Google Rust Style Guide). `rustfmt.toml` and the clippy lint table in that file are enforced by `cargo fmt --check` and `cargo clippy -- -D warnings`.
