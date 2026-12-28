#!/usr/bin/env bash
# Conventional Commits subject check.
#   commit-lint.sh <message-file>   commit-msg hook: lint the subject (first line) of one message
#   commit-lint.sh --range <range>  CI: lint every non-merge commit subject in a git range
set -euo pipefail

types='feat|fix|refactor|docs|test|chore|ci|build|perf|style|revert'

# Print an error and return 1 if the subject breaks a rule.
lint_subject() {
  local s=$1
  case $s in "Merge "* | 'Revert "'* | "fixup! "* | "squash! "*) return 0 ;; esac
  if ! [[ $s =~ ^($types)(\([a-z0-9][a-z0-9._/-]*\))?!?:\ .+ ]]; then
    echo "commit-lint: '$s'" >&2
    echo "  expected 'type(scope): description' with type in: ${types//|/, }" >&2
    return 1
  fi
  local d=${s#*: }
  if ((${#s} > 72)); then echo "commit-lint: subject is ${#s} chars, max 72: '$s'" >&2; return 1; fi
  if [[ $d == [A-Z]* ]]; then echo "commit-lint: description must start lowercase: '$s'" >&2; return 1; fi
  if [[ $d == *. ]]; then echo "commit-lint: description must not end with a period: '$s'" >&2; return 1; fi
  if [[ $d == *';'* ]]; then echo "commit-lint: one change per commit, no ';' in subject: '$s'" >&2; return 1; fi
}

case ${1:-} in
  --range)
    [[ -n ${2:-} ]] || { echo "usage: commit-lint.sh --range <range>" >&2; exit 2; }
    rc=0
    while IFS= read -r subject; do lint_subject "$subject" || rc=1; done < <(git log --no-merges --format=%s "$2")
    exit $rc
    ;;
  "") echo "usage: commit-lint.sh <message-file> | --range <range>" >&2; exit 2 ;;
  *) lint_subject "$(head -n1 "$1")" ;;
esac
