"""Writes the licences of all Rust libraries in the app to a file.

python scripts/licenses.py OUT.txt
"""
import json, pathlib, subprocess, sys

meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--filter-platform", "x86_64-pc-windows-msvc"], encoding="utf-8"))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
todo, seen = [meta["resolve"]["root"]], set()
while todo:
    node = todo.pop()
    if node not in seen:
        seen.add(node)
        # Not what only builds or tests it.
        todo += [d["pkg"] for d in nodes[node]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
seen.discard(meta["resolve"]["root"])

texts, missing = {}, []
for p in sorted((packages[i] for i in seen), key=lambda p: p["name"]):
    folder = pathlib.Path(p["manifest_path"]).parent
    files = [f for f in sorted(folder.iterdir())
             if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE"))]
    # The fonts' own licences.
    files += sorted(folder.glob("fonts/*.txt"))
    name = f'{p["name"]} {p["version"]} ({p["license"] or "see below"}) {p["repository"] or ""}'.strip()
    if not files:
        missing.append(name)
    for f in files:
        texts.setdefault(f.read_text(encoding="utf-8", errors="replace").strip(), []).append(name)

out = ["The Rust libraries in this program, and their licences.\n"]
if missing:
    out.append("These come without a licence text of their own. Those under \"MIT OR Apache-2.0\" and \"Apache-2.0\"\n"
               "are used under the Apache License 2.0, whose text is below. The text of LGPL-3.0 is in\n"
               "WinDivert-LICENSE.txt.\n\n" + "\n".join(missing) + "\n")
out += ["=" * 78 + "\n" + "\n".join(names) + "\n" + "-" * 78 + "\n" + text + "\n" for text, names in texts.items()]
pathlib.Path(sys.argv[1]).write_text("\n".join(out), encoding="utf-8")
print(f"{len(seen)} libraries, {len(missing)} without a text")
