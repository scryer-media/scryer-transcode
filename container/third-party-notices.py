#!/usr/bin/env python3
"""Write the licences of every crate shipped programs link.

    third-party-notices.py METADATA OUT [PROGRAM...]

PROGRAM names workspace crates, scryer-optical-freemkv alone by default, which
is what the macOS and Windows worker archives get. The Linux ones and the image
name scryer-optical-makemkv too, and the desktop installers every program they
hold.

METADATA is `cargo metadata --locked --format-version 1 --filter-platform
<target> --features scryer-optical-freemkv/library`, with a --filter-platform
for each target the programs are built for; OUT gets each crate the programs depend on (normal dependencies only, since build
scripts and dev tools are not shipped) with its version, licence, source and
the licence files it ships. A crate that ships none stops the script, with two
exceptions when programs are named: a crate from a git repository takes the
files of the nearest folder above it in that repository, and one that may be
used under the MIT licence gets that licence's text and the authors it names.
"""
import json, os, re, sys

MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""

named = sys.argv[3:]
programs = named or ["scryer-optical-freemkv"]
meta = json.load(open(sys.argv[1]))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
members = set(meta["workspace_members"])
roots = [i for i in members if packages[i]["name"] in programs]
missing = set(programs) - {packages[i]["name"] for i in roots}
if missing:
    sys.exit(f'not in the workspace: {", ".join(sorted(missing))}')
# Normal dependencies only: build scripts and dev tools are not shipped.
seen, todo = set(), roots
while todo:
    for dep in nodes[todo.pop()]["deps"]:
        if any(k["kind"] is None for k in dep["dep_kinds"]) and dep["pkg"] not in seen:
            seen.add(dep["pkg"])
            todo.append(dep["pkg"])
licence = re.compile(r"^(licen[cs]e|copying|notice|unlicense)([-_.].*)?$", re.I)


def licences_in(folder):
    return sorted(f for f in os.listdir(folder) if licence.match(f) and os.path.isfile(os.path.join(folder, f)))


def repository_folder(folder):
    """The nearest folder above that has licence files, inside the git checkout."""
    while not os.path.exists(os.path.join(folder, ".git")) and os.path.dirname(folder) != folder:
        folder = os.path.dirname(folder)
        if licences_in(folder):
            return folder
    return None


out = [f'Third-party software in {", ".join(programs)}', ""]
for pkg in sorted((packages[i] for i in seen - members), key=lambda p: (p["name"], p["version"])):
    out += ["=" * 78, f'{pkg["name"]} {pkg["version"]}', f'License: {pkg.get("license") or "see below"}']
    if pkg.get("repository"):
        out.append(f'Source: {pkg["repository"]}')
    root_dir = os.path.dirname(pkg["manifest_path"])
    files = licences_in(root_dir)
    if pkg.get("license_file"):
        files = sorted(set(files) | {pkg["license_file"]})
    if named and not files and (pkg.get("source") or "").startswith("git+"):
        above = repository_folder(root_dir)
        if above:
            root_dir, files = above, licences_in(above)
    if named and not files and "MIT" in re.split(r"\s+OR\s+|/", pkg.get("license") or ""):
        if pkg.get("authors"):
            out.append(f'Authors: {", ".join(pkg["authors"])}')
        out += ["", "--- MIT License (the crate ships no licence file)", "", MIT, ""]
        continue
    if not files:
        sys.exit(f'{pkg["name"]} {pkg["version"]} ships no licence file')
    for f in files:
        out += ["", f"--- {f}", "", open(os.path.join(root_dir, f), encoding="utf-8", errors="replace").read().rstrip()]
    out.append("")
open(sys.argv[2], "w", encoding="utf-8").write("\n".join(out) + "\n")
