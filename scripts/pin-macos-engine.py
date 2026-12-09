#!/usr/bin/env python3
"""Pin the macOS engine build in crates/aisetup/manifest.json.

The macOS engine is put together on the Mac from two official downloads, each pinned here by
size and sha256 (crates/aisetup/src/manifest.rs checks the hosts and paths):

- a relocatable CPython for Apple silicon from python-build-standalone's GitHub releases
  (checked against the release's own SHA256SUMS as well), and
- ComfyUI's source release for the version the manifest pins (`comfy.version`), from
  github.com/Comfy-Org/ComfyUI.

With --measure (on a Mac) the engine is also put together the way the app does it: both
archives unpacked, ComfyUI's requirements installed by that Python's pip from PyPI, and
`import torch` tried. Its size on disk becomes `unpackedBytes`, which the wizard checks free
space against.

Usage: python3 -I scripts/pin-macos-engine.py [--pbs-tag 20261208] [--python 3.12] [--measure]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "crates" / "aisetup" / "manifest.json"
VARIANT = "macos_arm64"
PBS = "astral-sh/python-build-standalone"
UA = "layercake-pin-macos-engine"
# Estimate of pip's packages when not measured (PyTorch and the rest), in bytes.
PACKAGES_ESTIMATE = 3_000_000_000


def get(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/vnd.github+json"})
    token = os.environ.get("GITHUB_TOKEN")
    if token and url.startswith("https://api.github.com/"):
        req.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, timeout=120) as r:
        return r.read()


def download(url: str, dest: Path) -> tuple[int, str]:
    h = hashlib.sha256()
    size = 0
    req = urllib.request.Request(url, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=600) as r, open(dest, "wb") as f:
        while chunk := r.read(1 << 20):
            h.update(chunk)
            f.write(chunk)
            size += len(chunk)
    return size, h.hexdigest()


def python_asset(tag: str, minor: str) -> tuple[str, str]:
    """The install_only Apple silicon build of `minor` in release `tag`, and its published sha256."""
    release = json.loads(get(f"https://api.github.com/repos/{PBS}/releases/tags/{tag}"))
    pattern = re.compile(rf"^cpython-{re.escape(minor)}\.\d+\+{re.escape(tag)}-aarch64-apple-darwin-install_only\.tar\.gz$")
    names = {a["name"]: a["browser_download_url"] for a in release["assets"]}
    found = sorted(n for n in names if pattern.match(n))
    if not found:
        sys.exit(f"no cpython-{minor} aarch64-apple-darwin install_only build in {PBS} {tag}")
    name = found[-1]
    sums = get(names["SHA256SUMS"]).decode() if "SHA256SUMS" in names else ""
    published = next((line.split()[0] for line in sums.splitlines() if line.strip().endswith(name)), "")
    return names[name], published


def measure(python_tgz: Path, source_tgz: Path) -> int:
    """Put the engine together as the app does; its bytes on disk."""
    with tempfile.TemporaryDirectory() as tmp:
        engine = Path(tmp) / "engine"
        for archive, into in [(python_tgz, "python"), (source_tgz, "ComfyUI")]:
            out = engine / into
            out.mkdir(parents=True)
            subprocess.run(["tar", "-xzf", str(archive), "-C", str(out), "--strip-components", "1"], check=True)
        python = engine / "python" / "bin" / "python3"
        req = engine / "ComfyUI" / "requirements.txt"
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PIP_", "PYTHON"))}
        env["PYTHONNOUSERSITE"] = "1"
        subprocess.run(
            [str(python), "-s", "-m", "pip", "install", "--isolated", "--disable-pip-version-check", "--no-input",
             "--progress-bar", "off", "--index-url", "https://pypi.org/simple", "-r", str(req)],
            check=True, env=env, cwd=engine,
        )
        subprocess.run([str(python), "-s", "-c", "import torch; print('torch', torch.__version__, 'mps', torch.backends.mps.is_built())"], check=True, env=env)
        total = 0
        for dirpath, _, files in os.walk(engine):
            for name in files:
                p = Path(dirpath) / name
                if not p.is_symlink():
                    total += p.stat().st_size
        return total


def render(asset: dict) -> str:
    """`"macos_arm64": {…}` indented as the other builds are."""
    inner = json.dumps(asset, indent=2).splitlines()
    return "\n".join([f'      "{VARIANT}": {{'] + ["      " + line for line in inner[1:-1]] + ["      }"])


def write(asset: dict) -> None:
    text = MANIFEST.read_text()
    block = render(asset)
    existing = re.compile(rf'      "{VARIANT}": \{{.*?\n      \}}', re.S)
    if existing.search(text):
        text = existing.sub(lambda _: block, text, count=1)
    else:
        anchor = '    "assets": {\n'
        if anchor not in text:
            sys.exit("manifest.json has no comfy.assets to add the macOS build to")
        text = text.replace(anchor, anchor + block + ",\n", 1)
    json.loads(text)  # still JSON
    MANIFEST.write_text(text)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--pbs-tag", default="20261208")
    ap.add_argument("--python", default="3.12")
    ap.add_argument("--measure", action="store_true", help="put the engine together (macOS only) to measure it")
    args = ap.parse_args()

    manifest = json.loads(MANIFEST.read_text())
    version = manifest["comfy"]["version"]
    python_url, published = python_asset(args.pbs_tag, args.python)
    source_url = f"https://github.com/Comfy-Org/ComfyUI/archive/refs/tags/v{version}.tar.gz"
    with tempfile.TemporaryDirectory() as tmp:
        py, src = Path(tmp) / "python.tar.gz", Path(tmp) / "source.tar.gz"
        py_size, py_sha = download(python_url, py)
        if published and published != py_sha:
            sys.exit(f"{python_url}: sha256 {py_sha} is not the release's own {published}")
        src_size, src_sha = download(source_url, src)
        with tarfile.open(src) as t:
            if not any(n.endswith("/main.py") and n.count("/") == 1 for n in t.getnames()):
                sys.exit(f"{source_url} has no top-level main.py")
        unpacked = measure(py, src) if args.measure else 0
    asset = {
        "platform": "macos",
        "url": python_url,
        "size": py_size,
        "sha256": py_sha,
        "unpackedBytes": unpacked or (py_size * 4 + src_size * 4 + PACKAGES_ESTIMATE),
        "python": "python/bin/python3",
        "script": "ComfyUI/main.py",
        "source": {"url": source_url, "size": src_size, "sha256": src_sha},
    }
    write(asset)
    print(json.dumps(asset, indent=2))


if __name__ == "__main__":
    main()
