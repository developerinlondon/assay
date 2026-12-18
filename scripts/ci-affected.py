#!/usr/bin/env python3
"""Print the cargo workspace packages a change affects, as `-p` arguments.

A package is affected when a changed file lies under its directory or under
the directory of any workspace package it depends on (normal, dev or build
dependencies, so a crate's tests rerun when a library it tests against
changes). Output is `ALL` when the change cannot be attributed to packages,
`NONE` when it only touches ignored paths. A Cargo.lock change that leaves
every non-workspace package as it was (a version bump) counts as no change, and otherwise `-p a -p b ...`.

Usage: ci-affected.py BASE [--head REF] [--ignore GLOB]...

BASE is the commit to diff against (the merge base is taken with HEAD, or
with REF when --head is given).
A file outside every package directory selects ALL unless an --ignore glob
matches it; the caller decides which paths cannot reach the build.
"""
import fnmatch
import json
import os
import subprocess
import sys
import tomllib


def run(*cmd):
    return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout


def external_packages(rev, workspace):
    """Locked packages that are not workspace members, at a revision."""
    lock = tomllib.loads(run("git", "show", f"{rev}:Cargo.lock"))
    return sorted(
        (p["name"], p["version"], p.get("source", ""), p.get("checksum", ""))
        for p in lock["package"]
        if p["name"] not in workspace
    )


def main(argv):
    if not argv:
        sys.exit(__doc__)
    base, head, ignores = argv[0], "HEAD", []
    rest = iter(argv[1:])
    for arg in rest:
        if arg == "--head":
            head = next(rest)
        elif arg == "--ignore":
            ignores.append(next(rest))
        else:
            sys.exit(f"unknown argument {arg}")

    root = run("git", "rev-parse", "--show-toplevel").strip()
    meta = json.loads(run("cargo", "metadata", "--no-deps", "--locked", "--format-version", "1"))
    pkgs = {}
    for p in meta["packages"]:
        rel = os.path.relpath(os.path.dirname(p["manifest_path"]), root)
        pkgs[p["name"]] = "" if rel == "." else rel + "/"

    merge_base = run("git", "merge-base", base, head).strip()
    changed = run("git", "diff", "--name-only", merge_base, head).split("\n")
    changed = [f for f in changed if f]

    if "Cargo.lock" in changed and external_packages(merge_base, pkgs) == external_packages(head, pkgs):
        changed.remove("Cargo.lock")

    direct, unowned = set(), []
    for f in changed:
        owners = [n for n, d in pkgs.items() if d and f.startswith(d)]
        if owners:
            direct.add(max(owners, key=lambda n: len(pkgs[n])))
        elif not any(fnmatch.fnmatch(f, g) for g in ignores):
            unowned.append(f)

    for f in unowned:
        print(f"unowned change: {f}", file=sys.stderr)
    if unowned or any(pkgs[n] == "" for n in direct):
        print("ALL")
        return

    dependents = {n: set() for n in pkgs}
    for p in meta["packages"]:
        for dep in p["dependencies"]:
            if dep["name"] in pkgs:
                dependents[dep["name"]].add(p["name"])
    affected, queue = set(direct), list(direct)
    while queue:
        for d in dependents[queue.pop()] - affected:
            affected.add(d)
            queue.append(d)

    print(" ".join(f"-p {n}" for n in sorted(affected)) if affected else "NONE")


main(sys.argv[1:])
