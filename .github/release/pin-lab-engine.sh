#!/usr/bin/env bash
# Opens or updates the eda/infra merge request that pins the lab assay-engine.
# Usage: pin-lab-engine.sh <version> [branch-suffix]
# Env: EDA_INFRA_DEPLOY_KEY (private key, write deploy key on bizfoundry/eda/infra), GH_TOKEN.
set -euo pipefail

version=${1:?version}
suffix=${2:-}
branch="chore/pin-engine-${version}${suffix}"
repo=git@gitlab.com:bizfoundry/eda/infra.git
file=inventories/production/hosts.yml
tag="assay-engine-v${version}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
install -m 600 /dev/null "$work/key"
printf '%s\n' "$EDA_INFRA_DEPLOY_KEY" > "$work/key"
export GIT_SSH_COMMAND="ssh -i $work/key -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new"

# The checksum file is "<sha256>  <asset>" per line; take the x86_64 engine, the one lab runs.
sum=$(gh release download "$tag" --pattern engine-checksums.txt -O - | awk '$2=="assay-engine-linux-x86_64"{print $1}')
[[ $sum =~ ^[0-9a-f]{64}$ ]] || { echo "no x86_64 checksum for $tag" >&2; exit 1; }

git clone -q --depth 50 "$repo" "$work/infra"
cd "$work/infra"
git config user.name "Nayeem Syed"
git config user.email "smn7818@gmail.com"

new_branch=1
if git ls-remote --exit-code --heads origin "$branch" >/dev/null 2>&1; then
  new_branch=0
  git fetch -q --depth 50 origin "$branch"
  git checkout -q -b "$branch" FETCH_HEAD
  git merge -q --no-edit origin/main -m "chore: merge main" || true
else
  git checkout -q -b "$branch"
fi

# The lab host block is the one that enables the NeutronID engine; a second host further
# down the file has the same keys and must stay untouched.
python3 - "$file" "$version" "$sum" <<'PY'
import re, sys
path, version, checksum = sys.argv[1:]
text = open(path).read()
anchor = min(i for i in (text.find("neutronid_assay_engine_enabled: true"), text.find("assay_agentid_engine_enabled: true")) if i >= 0)
pat = re.compile(r'(assay_engine_version: ")[^"]*(".*\n\s*assay_engine_checksum: ")[0-9a-f]{64}(")')
m = pat.search(text, anchor)
if not m:
    sys.exit("lab engine pin not found")
# The comment block above the pin describes the previous release; replace it with a neutral one.
start = text.rfind("\n", 0, m.start()) + 1
indent = text[start:m.start()]
cstart = start
while True:
    prev = text.rfind("\n", 0, cstart - 1) + 1
    if text[prev:cstart].strip().startswith("#"):
        cstart = prev
    else:
        break
text = text[:cstart] + indent + "# Pinned by the assay Release follow-up (pin-lab-engine).\n" + text[start:]
m = pat.search(text, anchor)
text = text[:m.start()] + m.group(1) + version + m.group(2) + checksum + m.group(3) + text[m.end():]
open(path, "w").write(text)
PY

if git diff --quiet; then
  if [ "$new_branch" = 1 ]; then echo "main already pins ${version}; nothing to do"; exit 0; fi
  echo "branch ${branch} already carries the pin"
else
  git commit -q -a -m "chore(lab): assay-engine ${version}"
fi

git push origin "$branch" \
  -o merge_request.create \
  -o merge_request.target=main \
  -o merge_request.merge_when_pipeline_succeeds \
  -o merge_request.remove_source_branch \
  -o merge_request.squash \
  -o "merge_request.title=chore(lab): assay-engine ${version}" \
  -o "merge_request.description=Automated pin of the lab engine to ${tag} (x86_64 sha256 ${sum}), opened by the assay Release follow-up."
