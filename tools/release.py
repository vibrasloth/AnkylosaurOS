#!/usr/bin/env python3
"""Make a release: set the version, date the changelog, test, commit, tag, reopen for development.

usage: tools/release.py X.Y.Z

Needs a clean tree on `main` and a non-empty "## Unreleased" section in CHANGELOG.md. Then:
  1. version X.Y.Z in Cargo.toml and Cargo.lock; "Unreleased" becomes "X.Y.Z (date)"
  2. tools/test.py on the debug and the release QEMU builds (a failure undoes step 1 and stops)
  3. commit "Release X.Y.Z" and annotated tag vX.Y.Z carrying the changelog section
  4. commit the next development version, X.(Y+1).0-dev, with a new "Unreleased" section
Nothing is pushed; it prints how. Published tags must never be moved: fix forward with a patch.
"""

import datetime
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FILES = ["Cargo.toml", "Cargo.lock", "CHANGELOG.md"]
UNRELEASED = re.compile(r"^## Unreleased\n(.*?)(?=^## |\Z)", re.M | re.S)


def git(*args, **kw):
    return subprocess.run(["git", *args], cwd=ROOT, check=True, text=True, capture_output=True, **kw).stdout.strip()


def edit(name, pattern, repl):
    path = os.path.join(ROOT, name)
    with open(path) as f:
        s = f.read()
    s, n = re.subn(pattern, lambda m: repl(m) if callable(repl) else repl, s, count=1, flags=re.M | re.S)
    if n != 1:
        raise RuntimeError(f"{name}: nothing matches {pattern!r}")
    with open(path, "w") as f:
        f.write(s)


def set_version(v):
    edit("Cargo.toml", r'^version = "[^"]*"', f'version = "{v}"')
    edit("Cargo.lock", r'^name = "ankylosauros"\nversion = "[^"]*"', f'name = "ankylosauros"\nversion = "{v}"')


def commit(msg):
    git("commit", "-q", "-F", "-", "--", *FILES, input=msg + "\n")


def main():
    if len(sys.argv) != 2 or not (m := re.fullmatch(r"(\d+)\.(\d+)\.(\d+)", sys.argv[1])):
        sys.exit(__doc__)
    version, tag = sys.argv[1], "v" + sys.argv[1]
    if git("status", "--porcelain"):
        sys.exit("the working tree isn't clean: commit or stash first")
    if git("symbolic-ref", "--short", "HEAD") != "main":
        sys.exit("not on main")
    if git("tag", "-l", tag):
        sys.exit(f"{tag} exists already")
    with open(os.path.join(ROOT, "CHANGELOG.md")) as f:
        section = UNRELEASED.search(f.read())
    notes = section.group(1).strip() if section else ""
    if not notes:
        sys.exit('CHANGELOG.md: nothing under "## Unreleased"')

    try:
        set_version(version)
        edit("CHANGELOG.md", r"^## Unreleased$", f"## {version} ({datetime.date.today()})")
        for args in ([], ["--release"]):
            subprocess.run([os.path.join(ROOT, "tools", "test.py"), *args], cwd=ROOT, check=True)
        commit(f"Release {version}")
    except BaseException:
        git("checkout", "-q", "HEAD", "--", *FILES)
        print("release stopped, version and changelog restored", file=sys.stderr)
        raise
    git("tag", "-a", "--no-sign", "--cleanup=whitespace", "-F", "-", tag,
        input=f"AnkylosaurOS {version}\n\n{notes}\n")

    dev = f"{m[1]}.{int(m[2]) + 1}.0-dev"
    set_version(dev)
    edit("CHANGELOG.md", rf"^## {re.escape(version)} ", f"## Unreleased\n\n## {version} ")
    commit(f"Start {dev}")
    print(f"\n{tag} tagged; main is now {dev}. To push:\n  git push origin main {tag}")


if __name__ == "__main__":
    main()
