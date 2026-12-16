"""Write the licences of the Rust crates compiled into the released Windows programs.

    python -I scripts/third-party-licenses.py <source folder> <output file>

Licence and notice files are taken from anywhere inside each crate, as some vendor code
under its own licence. A crate that ships no such file needs an entry in SUPPLIED; if
one has neither, nothing is written and the script fails.
"""
import json, os, re, subprocess, sys

TEXTS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "third-party-texts")
FILE = re.compile(r"(?i)^(LICEN[SC]E|COPYING|NOTICE|UNLICENSE)")
CODE = (".rs", ".py", ".js", ".json", ".toml")
# Crates that ship no licence file, and where the text of their declared licence comes
# from: another crate in the same build, or a file in third-party-texts.
SUPPLIED = {
    "alloc-stdlib": ("crate", "alloc-no-stdlib", "LICENSE"),
    "dasp_sample": ("crate", "anyhow", "LICENSE-APACHE"),
    "selectors": ("crate", "cssparser", "LICENSE"),
    "webview2-com": ("mit",),
    "webview2-com-macros": ("mit",),
    "webview2-com-sys": ("mit",),
}
# Code compiled in from outside the crate registry's own sources.
ALSO = {
    "webview2-com-sys": ("Microsoft Edge WebView2 SDK (WebView2LoaderStatic.lib)", "webview2-sdk.txt"),
}


def read(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read().replace("\r\n", "\n").strip()

src, out = sys.argv[1], sys.argv[2]
packages = {}
for manifest, roots in (("Cargo.toml", ["spectrum-cli"]), ("apps/canvas/Cargo.toml", ["spectrum-canvas"])):
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "x86_64-pc-windows-msvc",
         "--manifest-path", os.path.join(src, manifest)], capture_output=True, check=True).stdout)
    by_id = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    todo = [p["id"] for p in meta["packages"] if p["name"] in roots]
    seen = set()
    while todo:
        i = todo.pop()
        if i in seen:
            continue
        seen.add(i)
        for dep in nodes[i]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    for i in seen:
        p = by_id[i]
        if p["source"]:
            packages[(p["name"], p["version"])] = p
texts, missing = {}, []
folders = {p["name"]: os.path.dirname(p["manifest_path"]) for p in packages.values()}
lines = ["Third-party software compiled into spectrum.exe and spectrum-canvas.exe", "",
         f"{len(packages)} Rust crates. Each is listed with its declared licence; the licence and notice",
         "files the crates ship follow, each text once with the crates it came with.",
         "Crates under MPL-2.0 are used unmodified; their source is available from",
         "https://crates.io at the versions listed and from the repositories listed.", ""]
for (name, version), p in sorted(packages.items()):
    lines.append(f"{name} {version}  {p.get('license') or 'see its licence file'}  {p.get('repository') or ''}".rstrip())
    folder = os.path.dirname(p["manifest_path"])
    found = False
    for where, dirs, files in os.walk(folder):
        dirs.sort()
        for f in sorted(files):
            if FILE.match(f) and not f.lower().endswith(CODE):
                path = os.path.join(where, f)
                rel = os.path.relpath(path, folder).replace("\\", "/")
                texts.setdefault(read(path), []).append(f"{name} {version} ({rel})")
                found = found or where == folder
    if not found:
        how = SUPPLIED.get(name)
        declared = p.get("license")
        if how and how[0] == "crate" and how[1] in folders:
            path = os.path.join(folders[how[1]], how[2])
            if os.path.isfile(path):
                texts.setdefault(read(path), []).append(f"{name} {version} ({declared}; the crate ships no licence file)")
                found = True
        elif how and how[0] == "mit":
            t = read(os.path.join(TEXTS, "mit.txt")).replace("{authors}", ", ".join(p["authors"]) or f"the {name} authors")
            texts.setdefault(t, []).append(f"{name} {version} ({declared}; the crate ships no licence file)")
            found = True
        if not found:
            missing.append(f"{name} {version}  {declared}")
    if name in ALSO:
        label, file = ALSO[name]
        texts.setdefault(read(os.path.join(TEXTS, file)), []).append(f"{label}, linked through {name} {version}")
if missing:
    sys.exit("nothing was written; no licence text for:\n  " + "\n  ".join(missing))
for t, users in texts.items():
    lines += ["", "=" * 78, *users, "-" * 78, t]
open(out, "w", encoding="utf-8", newline="\n").write("\n".join(lines) + "\n")
print(f"{len(packages)} crates, {len(texts)} distinct licence texts, {os.path.getsize(out) // 1024} KB")
from collections import Counter
for k, n in Counter(p.get("license") or "(file)" for p in packages.values()).most_common():
    print(f"  {n:4} {k}")
