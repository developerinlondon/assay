#!/usr/bin/env bash
# Exercises .githooks/pre-push and scripts/check-buildspec.py in a scratch repo.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
W="$(mktemp -d)"
trap 'rm -rf "$W"' EXIT
fail=0
expect() {
  local want=$1 name=$2; shift 2
  local rc=0
  "$@" >"$W/out" 2>&1 || rc=$?
  if { [ "$want" = pass ] && [ $rc -eq 0 ]; } || { [ "$want" = fail ] && [ $rc -ne 0 ]; }; then
    echo "ok   $name"
  else
    echo "FAIL $name (rc=$rc)"; sed 's/^/     /' "$W/out"; fail=1
  fi
}

git -C "$W" init -q repo
R="$W/repo"
mkdir -p "$R/scripts"
cp "$ROOT/scripts/check-buildspec.py" "$R/scripts/"
good='version: 40
jobs:
  - name: a
    steps:
      - !CommandStep
        image: rust:1@@sha256:abc
        commands: |
          echo @commit_hash@
'
bad="${good/@@sha256/@sha256}"
push() { (cd "$R" && printf 'refs/heads/x %s refs/heads/x %s\n' "$1" "$2" | bash "$ROOT/.githooks/pre-push"); }
commit() { printf '%s' "$1" > "$R/.onedev-buildspec.yml"; echo "$2" > "$R/f"; git -C "$R" add -A; git -C "$R" -c user.name=t -c user.email=t@t commit -qm "$2"; git -C "$R" rev-parse HEAD; }
ZERO=0000000000000000000000000000000000000000

g1=$(commit "$good" one)
b1=$(commit "$bad" two)
printf '%s' "$good" > "$R/.onedev-buildspec.yml"
expect fail "broken commit fails even with a fixed working copy" push "$b1" "$g1"
expect pass "good new branch passes" push "$g1" "$ZERO"
git -C "$R" checkout -q -- .onedev-buildspec.yml
b2=$(commit "$bad" three)
expect pass "push that leaves an already-broken spec unchanged is skipped" push "$b2" "$b1"
printf '%s          echo me@host\n' "$good" > "$W/multi.yml"
expect pass "the failing line is quoted, not the first line with an @" \
  bash -c "python3 '$R/scripts/check-buildspec.py' '$W/multi.yml' 2>&1 | grep -q 'echo me@host'"
expect pass "missing PyYAML gives an install hint" \
  bash -c "python3 -S '$R/scripts/check-buildspec.py' /dev/null 2>&1 | grep -q 'pip install pyyaml'"
exit $fail
