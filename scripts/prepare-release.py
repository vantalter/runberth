#!/usr/bin/env python3
"""Stamp a release checkout with its exact tag, including the RC suffix.

Only the workspace version and its two lockfile entries change. This runs
before every release build so Cargo, Info.plist and package metadata agree.
"""

import re
import sys
from pathlib import Path


def prepare(root, tag):
    manifest = root / "Cargo.toml"
    lock = root / "Cargo.lock"
    text = manifest.read_text()
    pattern = r'(\[workspace\.package\]\s*\nversion = ")([^"\n]+)(")'
    match = re.search(pattern, text)
    if not match:
        raise ValueError("Workspace version not found")
    base = match[2]
    version = tag.removeprefix("v")
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:-rc\.\d+)?", version):
        raise ValueError("Expected vX.Y.Z or vX.Y.Z-rc.N")
    if tag != "v" + version or (version != base and not re.fullmatch(re.escape(base) + r"-rc\.\d+", version)):
        raise ValueError("Tag does not match the workspace version")
    locked = lock.read_text()
    for name in ("runberth", "runberth-app"):
        record = r'(\[\[package\]\]\nname = "' + re.escape(name) + r'"\nversion = ")' + re.escape(base) + '"'
        locked, count = re.subn(record, lambda m: m[1] + version + '"', locked)
        if count != 1:
            raise ValueError("Missing or inconsistent lock entry: " + name)
    text = re.sub(pattern, lambda m: m[1] + version + m[3], text, count=1)
    manifest.write_text(text)
    lock.write_text(locked)


if __name__ == "__main__":
    prepare(Path(__file__).resolve().parent.parent, sys.argv[1])
