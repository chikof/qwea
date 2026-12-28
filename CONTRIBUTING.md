# Contributing

## Setup

```sh
git clone <url> && cd <repo>
```

With Nix: `direnv allow` (or `devenv shell`). devenv provides the tools and installs the git hooks (commit-lint, shellcheck) into `.git/hooks`; run `check` inside the shell for the checks. Copy `.env.example` to `.env` for local secrets.

Without Nix: `git config core.hooksPath .githooks` for the commit-msg hook, and install bun 1.5 and shellcheck yourself. Do not set `core.hooksPath` in a devenv checkout: devenv's git-hooks refuse to install then.

Project-specific setup: `devenv shell`, then `check` (Rust toolchain comes from devenv).

## Checks

Run before every push; there is no CI. In a devenv shell the first line is the `check` command.

```sh
check                                                            # devenv shell: everything below
scripts/commit-lint-test.sh
cargo fmt --check && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo test --workspace --all-features && RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

## Workflow

1. **Issue first.** Every change has an issue with labels (`Kind/*`, `Priority/*`, `Scope/*`) and a milestone. Issues are living specs: `Problem`, `Goal`, `Decisions`, `Design`, `Tasks` (checkboxes, one PR each), `Acceptance`, `Open items`. Keep the body current as the plan changes.
2. **Branch.** `issue-N-short-slug` from `main`, one branch per issue or task:

   ```sh
   git fetch origin && git switch --no-track -c issue-12-short-slug origin/main
   ```

3. **Commit.** [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): description`.
   - Types: `feat fix refactor docs test chore ci build perf style revert`.
   - Subject at most 72 characters, lowercase, imperative, no trailing period, no `;`.
   - One logical change per commit; each commit leaves the build and tests green.
   - Breaking change: `type(scope)!: description` and a `Compat/Breaking` label on the PR.
4. **PR.** `base: main`. Body: What, How verified (exact commands and results), `Refs #N` (`Closes #N` only on the last task of the issue). Tick the issue's task checkbox when the PR lands.
5. **Review.** A PR is merged only after a review and after every blocker or major finding is fixed or answered. `check` must pass.
6. **Merge.** Merge commit (no squash, no rebase), branch deleted afterwards. Merging a PR with `Closes #N` closes the issue.

Never push to `main` directly and never force-push a shared branch.

## Code style

Rust code follows `docs/rust-style.md` (Google Rust Style Guide). Reviewers enforce its **[review]** rules; `check` enforces its **[tool]** rules.

Type and enum design (niches, boxed big variants, pinned sizes) follows [Memory layout](docs/rust-style.md#memory-layout).

## Labels and milestones

| Group | Values | Meaning |
| --- | --- | --- |
| `Kind/` | Bug, Feature, Enhancement, Documentation, Testing, Security | What sort of change |
| `Priority/` | Critical, High, Medium, Low | How soon |
| `Scope/` | per project area | Where in the code |
| `Status/` | Blocked, Need More Info, Abandoned | Why it is stuck |
| `Reviewed/` | Confirmed, Duplicate, Invalid, Won't Fix | Triage outcome |
| `Compat/` | Breaking | Needs a migration note |

Every issue has one `Kind`, one `Priority` and at least one `Scope` label, and belongs to a milestone (`vMAJOR.MINOR — Theme`).

## Release process

1. Move `## [Unreleased]` entries in `CHANGELOG.md` under `## [X.Y.Z] - YYYY-MM-DD` and open a PR (`chore(release): vX.Y.Z`).
2. After it merges: `git switch main && git pull && git tag -a vX.Y.Z -m vX.Y.Z && git push origin vX.Y.Z`.
3. Create the GitHub release for the tag with the changelog section as the body.
4. Close the milestone.
