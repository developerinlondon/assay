#!/usr/bin/env python3
"""Validate .onedev-buildspec.yml before it reaches OneDev.

OneDev reads `@name@` in any buildspec string as a variable and `@@` as a
literal `@`. A stray `@` (an image digest such as `rust@sha256:...`) fails
spec validation, and a spec that fails validation fires no trigger at all:
the commit shows zero builds and no error. This check runs without OneDev.
"""
import sys

try:
    import yaml
except ImportError:
    sys.exit("check-buildspec: PyYAML is missing; install it with `pip install pyyaml` (or apt install python3-yaml)")

KNOWN_VARS = {
    "branch", "build_number", "build_version", "commit_hash", "job_name",
    "job_token", "project_name", "project_path", "pull_request_number",
    "ref", "server", "server_host", "server_url", "tag", "workspace",
}
PREFIXES = ("secret:", "param:", "property:", "file:", "script:", "attribute:")


class Loader(yaml.SafeLoader):
    pass


def _tagged(loader, _suffix, node):
    if isinstance(node, yaml.MappingNode):
        return loader.construct_mapping(node, deep=True)
    if isinstance(node, yaml.SequenceNode):
        return loader.construct_sequence(node, deep=True)
    return loader.construct_scalar(node)


Loader.add_multi_constructor("!", _tagged)


def strings(node, path):
    if isinstance(node, dict):
        for k, v in node.items():
            yield from strings(v, f"{path}.{k}")
    elif isinstance(node, list):
        for i, v in enumerate(node):
            yield from strings(v, f"{path}[{i}]")
    elif isinstance(node, str):
        yield path, node


def problems(value):
    rest = value.replace("@@", "")
    parts = rest.split("@")
    if len(parts) % 2 == 0:
        yield "unpaired @ (write @@ for a literal @)"
        return
    for name in parts[1::2]:
        if name not in KNOWN_VARS and not name.startswith(PREFIXES):
            yield f"unknown variable @{name}@ (write @@ for a literal @)"


def main(path):
    try:
        with open(path) as f:
            spec = yaml.load(f, Loader)
    except yaml.YAMLError as e:
        print(f"{path}: YAML does not parse: {e}", file=sys.stderr)
        return 1
    if not isinstance(spec, dict) or not isinstance(spec.get("jobs"), list):
        print(f"{path}: no jobs list", file=sys.stderr)
        return 1
    bad = 0
    for loc, value in strings(spec, "spec"):
        for line in value.splitlines():
            for msg in problems(line):
                print(f"{path}: {loc}: {msg}: {line.strip()[:120]}", file=sys.stderr)
                bad += 1
    names = [j.get("name") for j in spec["jobs"]]
    dupes = {n for n in names if names.count(n) > 1}
    if dupes:
        print(f"{path}: duplicate job names: {sorted(dupes)}", file=sys.stderr)
        bad += 1
    if bad:
        return 1
    print(f"{path}: ok ({len(names)} jobs)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else ".onedev-buildspec.yml"))
