#!/usr/bin/env bash
#
# Usage: extract-changelog.sh "assay-engine <version>" or extract-changelog.sh <version>
#
# Prints the markdown body of the CHANGELOG.md section for the given version.
# Reads CHANGELOG.md from the repo root (current working directory when invoked
# by GitHub Actions). Accept a crate and version at the start of a release
# heading or the legacy bracketed key. Stop at the next level-two heading.
#
# Exits 0 on success, 1 if the version isn't found in the changelog.

set -euo pipefail

version="${1:?usage: extract-changelog.sh <version>}"

changelog="CHANGELOG.md"
if [ ! -f "$changelog" ]; then
    echo "error: $changelog not found (run from repo root)" >&2
    exit 1
fi

# A crate release and a CLI release can share a version. Compare the whole
# key literally and check its delimiter, including in coordinated releases.
body=$(awk -v key="$version" '
    /^## / {
        if (in_section) exit
        title = substr($0, 4)
        if (index(title, "[" key "]") == 1 ||
            (index(title, key) == 1 && substr(title, length(key) + 1, 1) ~ /^([ ,]|$)/))
            in_section = 1
        next
    }
    in_section { print }
' "$changelog")

if [ -z "$body" ]; then
    echo "error: no section found for version ${version} in ${changelog}" >&2
    exit 1
fi

# Strip leading/trailing blank lines for cleanliness.
printf '%s\n' "$body" | awk '
    NF { first = first ? first : NR; last = NR; lines[NR] = $0 }
    !NF { lines[NR] = $0 }
    END {
        for (i = first; i <= last; i++) print lines[i]
    }
'
