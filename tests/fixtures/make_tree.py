#!/usr/bin/env python3
"""Generate the deterministic TEST_FIXTURES.md §2 dataset and SHA256 manifest.

Usage: make_tree.py <dest-dir> [--manifest <sha256-file>]

All regular files get mtime 2026-01-01 00:00:00 UTC (fixed timestamp).
"""

import argparse
import hashlib
import os
import sys
from pathlib import Path

MTIME = 1767225600  # 2026-01-01 00:00:00 UTC

RESUME = hashlib.shake_256(b"moftp-resume.bin").digest(1024 * 1024)
BIG = b"".join(
    hashlib.shake_256(f"moftp-big.bin-block-{i}".encode()).digest(1024 * 1024)
    for i in range(20)
)


def pattern(size: int, tag: bytes) -> bytes:
    """Deterministic, reproducible content of exactly `size` bytes."""
    if size <= len(RESUME):
        return RESUME[:size]
    chunks = []
    remaining = size
    i = 0
    while remaining > 0:
        chunk = hashlib.shake_256(tag + str(i).encode()).digest(min(remaining, 1 << 20))
        chunks.append(chunk)
        remaining -= len(chunk)
        i += 1
    return b"".join(chunks)


def write_file(root: Path, rel: str, data: bytes, mode: int = 0o644) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    os.chmod(path, mode)
    os.utime(path, (MTIME, MTIME))


def make_symlink(root: Path, rel: str, target: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.is_symlink() or path.exists():
        path.unlink()
    os.symlink(target, path)
    os.utime(path, (MTIME, MTIME), follow_symlinks=False)


def generate(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    write_file(root, "README.txt", b"moftp test!\n")
    write_file(root, "hello world.txt", b"h" * 37)
    write_file(root, "中文-测试.txt", pattern(128, b"cn-"))
    write_file(root, ".hidden", pattern(64, b"hidden-"))
    write_file(root, "empty.bin", b"")
    write_file(root, "resume.bin", RESUME)
    write_file(root, "big.bin", BIG)
    exec_data = b"#!/bin/sh\necho ok\n"
    exec_data += b"#" * (45 - len(exec_data))
    write_file(root, "exec.sh", exec_data, 0o755)
    write_file(root, "sub1/a.txt", pattern(100, b"sub1-a-"))
    write_file(root, "sub1/b.log", pattern(200, b"sub1-b-"))
    write_file(root, "sub1/deep/c.dat", pattern(300, b"sub1-deep-c-"))
    (root / "sub1/deep/empty_dir").mkdir(parents=True, exist_ok=True)
    os.utime(root / "sub1/deep/empty_dir", (MTIME, MTIME))
    write_file(root, "sub2/d.txt", pattern(400, b"sub2-d-"))
    make_symlink(root, "link.txt", "README.txt")
    make_symlink(root, "dir_link", "sub1")
    for d in [root, root / "sub1", root / "sub1/deep", root / "sub2"]:
        os.utime(d, (MTIME, MTIME))


def manifest(root: Path) -> str:
    """Canonical tree manifest: sorted lines of type/mode/size/sha256|target."""
    lines = []
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        rel_dir = os.path.relpath(dirpath, root)
        if rel_dir != ".":
            mode = os.lstat(dirpath).st_mode & 0o7777
            lines.append(f"D {mode:04o} 0 - {rel_dir}")
        for name in filenames:
            full = Path(dirpath) / name
            rel = os.path.relpath(full, root)
            st = os.lstat(full)
            mode = st.st_mode & 0o7777
            if os.path.islink(full):
                lines.append(f"L {mode:04o} 0 ->{os.readlink(full)} {rel}")
            else:
                digest = hashlib.sha256(full.read_bytes()).hexdigest()
                lines.append(f"F {mode:04o} {st.st_size} {digest} {rel}")
    # symlinks appear in dirnames when using os.walk with followlinks=False
    for dirpath, dirnames, _ in os.walk(root, followlinks=False):
        for name in sorted(dirnames):
            full = Path(dirpath) / name
            if os.path.islink(full):
                rel = os.path.relpath(full, root)
                lines.append(f"L {os.lstat(full).st_mode & 0o7777:04o} 0 ->{os.readlink(full)} {rel}")
    lines.sort()
    return "\n".join(lines) + "\n"


def sha256sum_manifest(root: Path) -> str:
    lines = []
    for dirpath, _, filenames in os.walk(root, followlinks=False):
        for name in sorted(filenames):
            full = Path(dirpath) / name
            if os.path.islink(full):
                continue
            rel = os.path.relpath(full, root)
            digest = hashlib.sha256(full.read_bytes()).hexdigest()
            lines.append(f"{digest}  {rel}")
    lines.sort(key=lambda line: line.split("  ", 1)[1])
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("dest", type=Path, help="destination directory")
    ap.add_argument("--manifest", type=Path, help="write canonical tree manifest here")
    ap.add_argument("--sha256", type=Path, help="write sha256sum format manifest here")
    ap.add_argument("--print-manifest", action="store_true", help="print canonical manifest")
    ap.add_argument("--manifest-only", action="store_true", help="do not regenerate dest; inspect existing tree")
    args = ap.parse_args()

    if not args.manifest_only:
        generate(args.dest)
    canonical = manifest(args.dest)
    if args.manifest:
        args.manifest.parent.mkdir(parents=True, exist_ok=True)
        args.manifest.write_text(canonical, encoding="utf-8")
    if args.sha256:
        args.sha256.parent.mkdir(parents=True, exist_ok=True)
        args.sha256.write_text(sha256sum_manifest(args.dest), encoding="utf-8")
    if args.print_manifest:
        sys.stdout.write(canonical)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
