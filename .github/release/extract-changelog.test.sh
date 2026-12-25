#!/usr/bin/env bash
set -euo pipefail
extract="$PWD/.github/release/extract-changelog.sh"
work=$(mktemp -d)
trap 'rm -f "$work/CHANGELOG.md"; rmdir "$work"' EXIT
cd "$work"
cat > CHANGELOG.md <<'END'
## assay-engine 0.11.10
later patch
## [0.11.1]
CLI release
## assay-engine 0.11.1, assay-auth 0.14.1 and assay-vault 0.8.1 — 2026-12-25
engine release
### Upgrade
keep this paragraph
## assay-auth 0.14.0
separate release
END
[[ $("$extract" "assay-engine 0.11.1") == $'engine release\n### Upgrade\nkeep this paragraph' ]]
[[ $("$extract" "0.11.1") == 'CLI release' ]]
if "$extract" "assay-engine 0.11.2" 2>/dev/null; then exit 1; fi
