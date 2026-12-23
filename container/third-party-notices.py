#!/usr/bin/env python3
"""Write the licences of every crate scryer-optical-freemkv links.

    third-party-notices.py METADATA OUT

METADATA is `cargo metadata --locked --format-version 1 --filter-platform
<target> --features scryer-optical-freemkv/library` for one target; OUT
gets each crate the helper depends on (normal dependencies only, since build
scripts and dev tools are not shipped) with its version, licence, source and
the licence files it ships. A crate that ships none stops the script.
"""
import json, os, re, sys

meta = json.load(open(sys.argv[1]))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
members = set(meta["workspace_members"])
root = next(i for i in members if packages[i]["name"] == "scryer-optical-freemkv")
# Normal dependencies only: build scripts and dev tools are not shipped.
seen, todo = set(), [root]
while todo:
    for dep in nodes[todo.pop()]["deps"]:
        if any(k["kind"] is None for k in dep["dep_kinds"]) and dep["pkg"] not in seen:
            seen.add(dep["pkg"])
            todo.append(dep["pkg"])
licence = re.compile(r"^(licen[cs]e|copying|notice|unlicense)([-_.].*)?$", re.I)
out = ["Third-party software in scryer-optical-freemkv", ""]
for pkg in sorted((packages[i] for i in seen - members), key=lambda p: (p["name"], p["version"])):
    out += ["=" * 78, f'{pkg["name"]} {pkg["version"]}', f'License: {pkg.get("license") or "see below"}']
    if pkg.get("repository"):
        out.append(f'Source: {pkg["repository"]}')
    root_dir = os.path.dirname(pkg["manifest_path"])
    files = sorted(f for f in os.listdir(root_dir) if licence.match(f) and os.path.isfile(os.path.join(root_dir, f)))
    if pkg.get("license_file"):
        files = sorted(set(files) | {pkg["license_file"]})
    if not files:
        sys.exit(f'{pkg["name"]} {pkg["version"]} ships no licence file')
    for f in files:
        out += ["", f"--- {f}", "", open(os.path.join(root_dir, f), encoding="utf-8", errors="replace").read().rstrip()]
    out.append("")
open(sys.argv[2], "w", encoding="utf-8").write("\n".join(out) + "\n")
