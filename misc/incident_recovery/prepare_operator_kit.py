#!/usr/bin/env python3
"""Assemble the SORA v2 Linux AMD64 operator kit from verified release inputs."""
from __future__ import annotations

import argparse
import gzip
import hashlib
import json
from pathlib import Path
import re
import shutil
import sys
import tarfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
KIT_FILES = ("sora-recovery", "Dockerfile", ".dockerignore", "README.md")
SPEC_NAME = "sora-nexus-recovery-28191817.json"
BUNDLE_NAME = "sora-nexus-recovery-work-bundle"
V71_SHA256 = "6e39ce84b3df33b1efad74b3410aa9a47d48a0ed1f9b2a003a73e5a8372eb676"


def sha(path: Path) -> str:
    with path.open("rb") as stream:
        digest = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def pins(launcher: Path) -> dict:
    text = launcher.read_text()
    return {name: re.search(rf"^{name}=(\S+)$", text, re.M).group(1)
            for name in ("SOURCE_COMMIT", "SNAPSHOT_SHA256", "SPEC_SHA256", "BUNDLE_SHA256", "NODE_SHA256")}


def release_spec(path: Path, expected: str) -> bytes:
    """Accept either the exact v7.1 source or the already updated release spec."""
    data = path.read_bytes()
    seeds = (ROOT / "node/chain_spec/recovery-bootnodes.txt").read_text().splitlines()
    if hashlib.sha256(data).hexdigest() == V71_SHA256:
        original = json.loads(data)
        if len(seeds) != len(original["bootNodes"]):
            raise ValueError("unexpected bootnode count")
        for old, new in zip(original["bootNodes"], seeds):
            data = data.replace(old.encode(), new.encode(), 1)
        if json.loads(data) != dict(original, bootNodes=seeds):
            raise ValueError("non-discovery metadata changed")
    if hashlib.sha256(data).hexdigest() != expected or json.loads(data)["bootNodes"] != seeds:
        raise ValueError("unexpected recovery spec or bootnodes")
    return data


def pack(directory: Path, archive: Path) -> None:
    """Normalize member ordering, ownership, modes and times on Linux and macOS."""
    with archive.open("xb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w|") as tar:
            for file in sorted(directory.rglob("*")):
                if file.is_file():
                    entry = tarfile.TarInfo(file.relative_to(directory.parent).as_posix())
                    entry.mode = 0o755 if file.name in {"framenode", "sora-recovery"} else 0o644
                    entry.size = file.stat().st_size
                    with file.open("rb") as stream:
                        tar.addfile(entry, stream)


def prepare(spec: Path, bundle: Path, destination: Path, node: Path) -> dict:
    source = HERE / "operator_kit"
    pin = pins(source / "sora-recovery")
    data = release_spec(spec, pin["SPEC_SHA256"])
    if sha(node) != pin["NODE_SHA256"]:
        raise ValueError("unexpected framenode binary")
    if sha(bundle / "BUNDLE.json") != pin["BUNDLE_SHA256"]:
        raise ValueError("unexpected work bundle")
    destination.mkdir(parents=False)
    for name in KIT_FILES:
        shutil.copyfile(source / name, destination / name)
    shutil.copyfile(ROOT / "LICENSE", destination / "LICENSE")
    shutil.copyfile(node, destination / "framenode")
    for name in ("sora-recovery", "framenode"):
        (destination / name).chmod(0o755)
    (destination / SPEC_NAME).write_bytes(data)
    work = destination / BUNDLE_NAME
    work.mkdir()
    meta = json.loads((bundle / "BUNDLE.json").read_bytes())
    for row in meta["envelopes"]:
        shutil.copyfile(bundle / row["file"], work / row["file"])
        if sha(work / row["file"]) != row["sha256"]:
            raise ValueError(f"bundle file differs from BUNDLE.json: {row['file']}")
    shutil.copyfile(bundle / "BUNDLE.json", work / "BUNDLE.json")
    shutil.copyfile(HERE / "recovery_feeder.py", work / "recovery_feeder.py")
    files = sorted(path for path in destination.rglob("*") if path.is_file())
    (destination / "SHA256SUMS").write_text(
        "".join(f"{sha(path)}  {path.relative_to(destination).as_posix()}\n" for path in files))
    archive = destination.parent / f"{destination.name}.tar.gz"
    pack(destination, archive)
    return {"kit": destination.name, "archive": archive.name, "archiveBytes": archive.stat().st_size,
            "archiveSha256": sha(archive), "sha256sums": sha(destination / "SHA256SUMS"),
            "launcherSha256": sha(destination / "sora-recovery"), "dockerfileSha256": sha(destination / "Dockerfile"),
            "feederSha256": sha(work / "recovery_feeder.py"), "envelopes": len(meta["envelopes"]), **pin}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--spec", type=Path, required=True, help="v7.1 or updated recovery chain specification")
    parser.add_argument("--bundle", type=Path, required=True, help="v7.1 recovery work bundle")
    parser.add_argument("--node", type=Path, required=True, help="verified 4.8.20 Linux AMD64 framenode")
    parser.add_argument("--destination", type=Path, required=True, help="new kit directory")
    args = parser.parse_args()
    json.dump(prepare(args.spec, args.bundle, args.destination, args.node), sys.stdout, indent=2)
    print()
