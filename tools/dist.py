#!/usr/bin/env python3
"""Build the files for a release download from a version tag.

usage: tools/dist.py vX.Y.Z

Output in target/dist/vX.Y.Z/:
  ankylosauros-X.Y.Z.tar.gz   board and QEMU kernels (stripped), README, licenses
  SHA256SUMS
  release-notes.md            the tag's message, to paste into the release page

The tag is exported to a temporary directory and built there from scratch, offline, so nothing
uncommitted gets in. Nothing about this machine should get out either:
  - rustc embeds source paths (panic locations): --remap-path-prefix replaces them;
  - tar entries carry no owner, and the commit's date;
  - both kernels and all texts are searched for the home directory, and for the patterns in
    ~/.config/publish-github/deny if that exists; kernels also for the user and host name.
The tag's own tools/test.py then runs on exactly the kernels that ship. Any failure: no output.

No CF card image: it contains SYSLINUX (GPL), so distributing one means offering its source too.
"""

import getpass
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HOME = os.path.expanduser("~")

README = """\
AnkylosaurOS {version}
A hobby kernel for the Soekris net4501 (AMD Elan SC520), as is, without any warranty.
Source and documentation: https://github.com/vibrasloth/AnkylosaurOS

ankylo-board.elf   for the real net4501
ankylo-qemu.elf    for QEMU

Both are Multiboot (v1) kernels. The console is the first serial port, 19200 8N1.

Try it in QEMU (quit with Ctrl-A X):

  qemu-system-i386 -cpu 486 -m 32 -nographic -no-reboot -kernel ankylo-qemu.elf \\
    -nic user,model=pcnet,hostfwd=tcp:127.0.0.1:4501-:80,hostfwd=tcp:127.0.0.1:4523-:23

Then type "help"; http://localhost:4501/ is its status page, port 4523 a telnet shell.

On a net4501, boot ankylo-board.elf over the network with PXELINUX:

  SERIAL 0 19200
  DEFAULT ankylo
  LABEL ankylo
    KERNEL mboot.c32
    APPEND ankylo-board.elf

or make a CF card image from it with tools/mkimage.sh in the source repository.

The telnet shell has no password unless "telnet_password=..." is set, on the kernel command
line (APPEND line) or in ANKYLO.CFG; "telnet=off" disables it. Use it on trusted networks only.
"""


def run(*args, **kw):
    return subprocess.run(args, check=True, **kw)


def output(*args, **kw):
    return run(*args, capture_output=True, text=True, **kw).stdout.strip()


def build(src, target_dir, features):
    sysroot = output("rustc", "--print", "sysroot", cwd=src)
    # The last matching prefix wins, so go from general to specific.
    remap = [(HOME, "/home"), (sysroot, "/rust"), (src, "/ankylosauros"), (target_dir, "/target")]
    flags = [f"--remap-path-prefix={a}={b}" for a, b in remap]
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS="\x1f".join(flags), CARGO_TARGET_DIR=target_dir)
    run("cargo", "build", "--quiet", "--locked", "--offline", "--release", *features, cwd=src, env=env)
    elf = os.path.join(target_dir, "i486-none", "release", "ankylosauros")
    run("objcopy", "--strip-all", elf, elf + ".stripped")
    return elf + ".stripped"


def third_party(src):
    """License texts of everything linked into the kernel."""
    names = set(output("cargo", "tree", "--offline", "-e", "normal", "--prefix", "none",
                       "--format", "{p}", cwd=src).splitlines())
    wanted = {tuple(n.split()[:2]) for n in names}
    meta = json.loads(output("cargo", "metadata", "--offline", "--format-version", "1", cwd=src))
    text = ["The kernels contain code from these projects, under the licenses below.\n"
            "The Rust core and alloc libraries and compiler-builtins (https://www.rust-lang.org)\n"
            "are also linked in: Copyright (c) The Rust Project Contributors, MIT OR Apache-2.0\n"
            "(used here under the MIT license, whose text is the same as in the MIT entries).\n"]
    for p in sorted(meta["packages"], key=lambda p: p["name"]):
        if (p["name"], "v" + p["version"]) not in wanted or p["name"] == "ankylosauros":
            continue
        d = os.path.dirname(p["manifest_path"])
        files = [f for f in sorted(os.listdir(d)) if re.match(r"(?i)licen[sc]e", f)]
        files = [f for f in files if "MIT" in f] or files
        if not files:
            sys.exit(f"no license text found for {p['name']}")
        text.append(f"{'=' * 78}\n{p['name']} {p['version']} ({p['license']})\n{p.get('repository') or ''}\n")
        text += [open(os.path.join(d, f), encoding="utf-8").read() for f in files]
    return "\n".join(text)


def check_private(name, data, is_binary):
    patterns = [re.escape(HOME)]
    deny = os.path.join(HOME, ".config", "publish-github", "deny")
    if os.path.exists(deny):
        patterns += [l.strip() for l in open(deny) if l.strip() and not l.startswith("#")]
    if is_binary:  # in the texts these could be ordinary words or other people's names
        patterns += [rf"\b{re.escape(w)}\b" for w in (getpass.getuser(), socket.gethostname())]
    for p in patterns:
        if m := re.search(p.encode(), data, re.I):
            around = data[max(0, m.start() - 40):m.end() + 40]
            sys.exit(f"PRIVATE DATA in {name}: {p!r} matches {around!r}; nothing written")


def main():
    if len(sys.argv) != 2 or not re.fullmatch(r"v\d+\.\d+\.\d+", sys.argv[1]):
        sys.exit(__doc__)
    tag, version = sys.argv[1], sys.argv[1][1:]
    mtime = int(output("git", "log", "-1", "--format=%ct", f"refs/tags/{tag}", cwd=ROOT))
    notes = output("git", "for-each-ref", "--format=%(contents:body)", f"refs/tags/{tag}", cwd=ROOT) + "\n"

    with tempfile.TemporaryDirectory(prefix="ankylo-dist-") as tmp:
        src = os.path.join(tmp, "src")
        os.mkdir(src)
        run("tar", "-x", "-C", src, input=run("git", "archive", tag, cwd=ROOT, capture_output=True).stdout)
        print(f"building {tag} (board and QEMU kernels, from scratch) ...", flush=True)
        board = build(src, os.path.join(tmp, "board"), [])
        qemu = build(src, os.path.join(tmp, "qemu"), ["--features", "qemu"])

        read = lambda p: open(p, "rb").read()
        files = {
            "ankylo-board.elf": read(board),
            "ankylo-qemu.elf": read(qemu),
            "README.txt": README.format(version=version).encode(),
            "LICENSE": read(os.path.join(src, "LICENSE")),
            "THIRD-PARTY.txt": third_party(src).encode(),
        }
        for name, data in {**files, "release-notes.md": notes.encode()}.items():
            check_private(name, data, name.endswith(".elf"))
        print("no private data found", flush=True)

        # With --no-build, test.py takes the board kernel from target/i486-none/release and the
        # QEMU one from target/qemu/i486-none/debug (from target/i486-none/debug up to 0.1.0).
        for path, elf in [("i486-none/release", board), ("qemu/i486-none/debug", qemu),
                          ("i486-none/debug", qemu)]:
            d = os.path.join(src, "target", path)
            os.makedirs(d)
            shutil.copy(elf, os.path.join(d, "ankylosauros"))
        run(os.path.join(src, "tools", "test.py"), "--no-build", cwd=src)

    base = f"ankylosauros-{version}"
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for name, data in files.items():
            ti = tarfile.TarInfo(f"{base}/{name}")  # uid/gid 0, empty owner names
            ti.size, ti.mtime, ti.mode = len(data), mtime, 0o644
            tar.addfile(ti, io.BytesIO(data))
    tgz = gzip.compress(raw.getvalue(), 9, mtime=0)

    out = os.path.join(ROOT, "target", "dist", tag)
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    for name, data in {
        f"{base}.tar.gz": tgz,
        "SHA256SUMS": f"{hashlib.sha256(tgz).hexdigest()}  {base}.tar.gz\n".encode(),
        "release-notes.md": notes.encode(),
    }.items():
        with open(os.path.join(out, name), "wb") as f:
            f.write(data)
    print(f"\nwrote {os.path.relpath(out, ROOT)}/: {', '.join(sorted(os.listdir(out)))} ({len(tgz) // 1024} KiB)")


if __name__ == "__main__":
    main()
