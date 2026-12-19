#!/usr/bin/env python3
"""Generate catalog.json for a Loadout source from a folder on your server.

Layout it understands (all optional, mix freely):

    library/
      pc/
        Space Shooter/            <- one folder per PC game
          space-shooter.zip       (or .7z / .rar parts / setup.exe)
          cover.jpg               (portrait cover, optional)
          info.json               (optional overrides: title, exe, args, description, tags, version...)
      snes/                       <- folder name = platform
        Cool Game (USA).sfc
        Cool Game (USA).png       (cover with the same name, optional)
      psx/
        Big RPG/                  <- multi-file ROMs get their own folder
          Big RPG (Disc 1).chd
          Big RPG (Disc 2).chd

Usage:
    python3 make_catalog.py /srv/library            # writes /srv/library/catalog.json
    python3 make_catalog.py /srv/library --no-hash  # skip sha256 (faster for huge libraries)

Point Loadout's source at https://your.site/library/ (or .../catalog.json).
URLs in the catalog are relative, so the same file works from anywhere.
"""
import argparse, hashlib, json, os, sys
from urllib.parse import quote

IMAGES = {".jpg", ".jpeg", ".png", ".webp"}
SKIP = {".json", ".txt", ".nfo", ".md", ".sfv", ".torrent"} | IMAGES
PC_NAMES = {"pc", "windows", "games", "pc-games"}


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def rel_url(root, path):
    return "/".join(quote(p) for p in os.path.relpath(path, root).split(os.sep))


def file_entry(root, path, do_hash):
    e = {"url": rel_url(root, path), "name": os.path.basename(path), "size": os.path.getsize(path)}
    if do_hash:
        e["sha256"] = sha256(path)
    return e


def find_cover(folder, stem=None):
    names = sorted(os.listdir(folder))
    for n in names:
        s, ext = os.path.splitext(n)
        if ext.lower() in IMAGES and stem and s.lower() == stem.lower():
            return os.path.join(folder, n)
    if stem:
        return None
    for pref in ("cover", "boxart", "poster", "folder"):
        for n in names:
            if n.lower().startswith(pref) and os.path.splitext(n)[1].lower() in IMAGES:
                return os.path.join(folder, n)
    return None


def load_info(folder):
    p = os.path.join(folder, "info.json")
    if os.path.exists(p):
        with open(p, encoding="utf-8") as f:
            return json.load(f)
    return {}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("root")
    ap.add_argument("--no-hash", action="store_true")
    ap.add_argument("-o", "--output")
    a = ap.parse_args()
    root = os.path.abspath(a.root)
    games = []

    for plat in sorted(os.listdir(root)):
        pdir = os.path.join(root, plat)
        if not os.path.isdir(pdir) or plat.startswith("."):
            continue
        platform = "pc" if plat.lower() in PC_NAMES else plat.lower()
        for name in sorted(os.listdir(pdir)):
            path = os.path.join(pdir, name)
            if name.startswith("."):
                continue
            if os.path.isdir(path):
                files = [os.path.join(path, f) for f in sorted(os.listdir(path)) if os.path.isfile(os.path.join(path, f)) and os.path.splitext(f)[1].lower() not in SKIP]
                if not files:
                    continue
                info = load_info(path)
                g = {"title": name, "platform": platform, "files": [file_entry(root, f, not a.no_hash) for f in files]}
                cover = find_cover(path)
                if cover:
                    g["cover"] = rel_url(root, cover)
                if platform != "pc":
                    g["install"] = {"kind": "rom"}
                g.update({k: v for k, v in info.items() if k not in ("install",)})
                if "install" in info:
                    g["install"] = {**g.get("install", {}), **info["install"]}
                games.append(g)
            else:
                stem, ext = os.path.splitext(name)
                if ext.lower() in SKIP:
                    continue
                g = {"title": stem, "platform": platform, "files": [file_entry(root, path, not a.no_hash)]}
                cover = find_cover(pdir, stem)
                if cover:
                    g["cover"] = rel_url(root, cover)
                if platform != "pc":
                    g["install"] = {"kind": "rom"}
                games.append(g)
            print(f"  {platform:<10} {g['title']}", file=sys.stderr)

    out = a.output or os.path.join(root, "catalog.json")
    with open(out, "w", encoding="utf-8") as f:
        json.dump({"name": os.path.basename(root), "games": games}, f, indent=2, ensure_ascii=False)
    print(f"Wrote {len(games)} entries to {out}", file=sys.stderr)


if __name__ == "__main__":
    main()
