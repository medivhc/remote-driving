#!/usr/bin/env python3
"""Collect dependency notices from the exact locked Linux/Windows Rust sources."""
import json
from pathlib import Path
import subprocess

packages = {}
for platform in ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-gnu"):
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked",
        "--filter-platform", platform]))
    for package in metadata["packages"]:
        if package["source"]:
            packages[package["id"]] = package

for _, package in sorted(packages.items()):
    name = package["name"]
    print(f'\n=== {name} {package["version"]} / {package["license"]} ===')
    print(package.get("repository") or f"https://crates.io/crates/{name}")
    folder = Path(package["manifest_path"]).parent
    texts = [p for p in folder.iterdir() if p.is_file() and
             p.name.upper().startswith(("LICEN", "COPYING", "NOTICE", "COPYRIGHT"))]
    if name == "openh264-sys2":
        texts.append(folder / "upstream" / "LICENSE")
    for filename in sorted(texts):
        print(filename.read_text(errors="replace"))
