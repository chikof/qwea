#!/usr/bin/env bash
# Self-check for commit-lint.sh: every good subject passes, every bad one fails.
cd "$(dirname "$0")" || exit
fail=0
check() { # check <pass|fail> <subject>
  local got=pass
  ./commit-lint.sh <(printf '%s\n\nbody line that is not linted\n' "$2") 2>/dev/null || got=fail
  [[ $got == "$1" ]] || { echo "FAIL: expected $1: '$2'"; fail=1; }
}
check pass 'feat(web): add landing page'
check pass 'fix: handle empty input'
check pass 'refactor(api)!: drop v1 routes'
check pass 'chore(deps): bump serde to 1.0.200'
check pass "Merge pull request 'x' (#1) from issue-1-x into main"
check pass 'Revert "feat: add thing"'
check fail 'fixed thing'
check fail 'Feat: capitalised type'
check fail 'feat(Web): uppercase scope'
check fail 'feat: Capitalised description'
check fail 'feat: ends with a period.'
check fail 'feat: two changes; one subject'
check fail 'feat:no space after colon'
check fail 'feat: this subject is far too long because it keeps going and going past seventy-two chars'
check fail 'unknown(scope): type not allowed'
exit $fail
