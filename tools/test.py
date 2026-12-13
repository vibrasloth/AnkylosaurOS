#!/usr/bin/env python3
"""Automated tests: boot the kernel in QEMU and drive it over the serial console.

usage: tools/test.py [--no-build] [--release] [-k NAME] [-v]

  --no-build   use the existing binaries instead of running cargo first
  --release    test the optimized QEMU build instead of the debug one
  -k NAME      run only the boots whose name contains NAME (main, halt-locked, fat32, ...)
  -v           echo the console of every boot as it runs

Each "boot" is one QEMU run of the QEMU build (`--features qemu`) with a FAT test disk the
script makes itself (deterministic contents, checked against zlib.crc32), on free host ports,
so it can run next to a `cargo qemu` session. A boot runs a list of checks; a failed check is
reported and the boot goes on where that makes sense. Console logs: target/test-logs/<boot>.log.
Exit status 0 = all checks passed.

Needs: qemu-system-i386, mtools (mcopy, mmd), mkfs.fat, objdump. Python standard library only.
"""

import argparse
import os
import random
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LOGS = os.path.join(ROOT, "target", "test-logs")
PROMPT = "ankylo> "
ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")

failures = []
passes = 0


def check(name, ok, detail=""):
    global passes
    if ok:
        passes += 1
        print(f"  ok    {name}")
    else:
        failures.append(name)
        print(f"  FAIL  {name}" + (f": {detail}" if detail else ""))
    return ok


def clean(raw):
    """Console bytes -> text: drop ANSI escapes and CRs (the editor's redraws stay visible)."""
    return ANSI.sub("", raw.decode("utf-8", "replace")).replace("\r", "")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Timeout(Exception):
    pass


class Abort(Exception):
    """The console stopped answering: skip the rest of this boot (its checks would only time out)."""


class Kernel:
    """One QEMU run, driven through its serial console (QEMU's stdio)."""

    def __init__(self, name, elf, disk, verbose=False):
        self.name, self.verbose = name, verbose
        self.http_port, self.telnet_port = free_port(), free_port()
        env = dict(os.environ, HTTP_PORT=str(self.http_port), TELNET_PORT=str(self.telnet_port),
                   DISK=disk or "/nonexistent")
        self.raw = b""
        self.pos = 0  # position in clean(self.raw) up to which output has been consumed
        self.lock = threading.Lock()
        self.proc = subprocess.Popen([os.path.join(ROOT, "tools", "qemu-run.sh"), elf], env=env,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.STDOUT)
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        while chunk := self.proc.stdout.read1(4096):
            with self.lock:
                self.raw += chunk
            if self.verbose:
                sys.stdout.write(clean(chunk))
                sys.stdout.flush()

    def text(self):
        with self.lock:
            return clean(self.raw)

    def expect(self, pattern, timeout=10):
        """Wait for regex `pattern` in the output after what was consumed; consume up to its end.
        Returns (match, the text before it)."""
        rx = re.compile(pattern)
        end = time.time() + timeout
        while True:
            t = self.text()
            m = rx.search(t, self.pos)
            if m:
                before = t[self.pos:m.start()]
                self.pos = m.end()
                return m, before
            if time.time() > end or self.proc.poll() is not None:
                raise Timeout(f"no {pattern!r} within {timeout} s; got: {t[self.pos:][-300:]!r}")
            time.sleep(0.05)

    def send(self, s):
        self.proc.stdin.write(s.encode())
        self.proc.stdin.flush()

    def cmd(self, line, timeout=10):
        """Run a shell command on COM1; returns its output (up to the next prompt)."""
        self.send(line + "\r")
        self.expect(re.escape(line) + r"\n", timeout)
        return self.expect(r"(?:^|\n)" + re.escape(PROMPT), timeout)[1]

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        os.makedirs(LOGS, exist_ok=True)
        with open(os.path.join(LOGS, self.name + ".log"), "w") as f:
            f.write(self.text())


class Telnet:
    """Minimal telnet client: ignores option negotiation, strips IAC sequences."""

    IAC = re.compile(rb"\xff[\xfb-\xfe].|\xff[\xf0-\xfa\xff]", re.S)

    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.sock.settimeout(0.2)
        self.buf = b""
        self.pos = 0
        self.closed = False

    def _fill(self):
        try:
            d = self.sock.recv(4096)
            if d:
                self.buf += d
            else:
                self.closed = True
        except socket.timeout:
            pass

    def expect(self, pattern, timeout=10):
        rx = re.compile(pattern)
        end = time.time() + timeout
        while True:
            t = clean(self.IAC.sub(b"", self.buf)).replace("\0", "")
            m = rx.search(t, self.pos)
            if m:
                before = t[self.pos:m.start()]
                self.pos = m.end()
                return m, before
            if time.time() > end or self.closed:
                raise Timeout(f"telnet: no {pattern!r}; got: {t[self.pos:][-300:]!r}")
            self._fill()

    def cmd(self, line, prompt, timeout=10):
        self.sock.sendall(line.encode() + b"\r\n")
        self.expect(re.escape(line) + r"\n", timeout)
        return self.expect(r"(?:^|\n)" + re.escape(prompt), timeout)[1]

    def wait_closed(self, timeout=5):
        end = time.time() + timeout
        while not self.closed and time.time() < end:
            self._fill()
        return self.closed

    def close(self):
        self.sock.close()


# ---- test disk ----------------------------------------------------------------------------

def make_files():
    """Deterministic test files: {path on the FAT volume: bytes}."""
    rng = random.Random(4501)
    return {
        "ANKYLO.CFG": b"# test config\ntest_key=ankylo-test\n",
        "README.TXT": b"AnkylosaurOS test disk\nsecond line\n",
        "LongFileName-Test.bin": bytes(rng.getrandbits(8) for _ in range(150_000)),
        "SUBDIR/nested-file.dat": bytes(rng.getrandbits(8) for _ in range(5_000)),
        "SUBDIR/DEEPER/EMPTY.TXT": b"",
    }


def make_disk(path, fat_bits, files):
    """A partitionless (superfloppy) FAT volume holding `files`."""
    size_kib = {12: 4096, 16: 16384, 32: 65536}[fat_bits]
    subprocess.run(["mkfs.fat", "-C", "-F", str(fat_bits), "-n", f"TEST{fat_bits}", path,
                    str(size_kib)], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, MTOOLS_SKIP_CHECK="1")
    with tempfile.TemporaryDirectory() as tmp:
        made = set()
        for name, data in files.items():
            parts = name.split("/")
            for i in range(1, len(parts)):
                d = "/".join(parts[:i])
                if d not in made:
                    subprocess.run(["mmd", "-i", path, "::" + d], check=True, env=env)
                    made.add(d)
            local = os.path.join(tmp, "f")
            with open(local, "wb") as f:
                f.write(data)
            subprocess.run(["mcopy", "-i", path, local, "::" + name], check=True, env=env)


# ---- boots --------------------------------------------------------------------------------

def boot_up(k, dhcp=True):
    _, banner = k.expect(r"type 'help' for commands", 60)
    k.expect(re.escape(PROMPT))
    check("boot reaches the shell", True)
    if "EXCEPTION" in banner or "PANIC" in banner:
        check("boot without faults", False, banner[-300:])
    if dhcp:
        k.expect(r"dhcp: 10\.0\.2\.15/24", 30)
        k.expect(re.escape(PROMPT))
        check("DHCP lease", True)
    return banner


def check_files(k, files):
    for name, data in files.items():
        out = k.cmd(f"crc32 /{name}", 30)
        want = f"{zlib.crc32(data):08x}  {len(data)} bytes"
        check(f"crc32 /{name}", want in out, out.strip())


def alive(k):
    """After a failed check: does the COM1 shell still answer? If not, abort the boot."""
    try:
        k.cmd("echo probe", 5)
    except Timeout:
        raise Abort("the COM1 shell no longer answers")


def run_crash(k, kind, killed_pattern, extra=None):
    """A fault that must kill the COM1 shell and start a new one."""
    k.send(f"crash {kind}\r")
    try:
        if extra:
            k.expect(extra, 20)
        k.expect(killed_pattern, 30)
        k.expect(re.escape(PROMPT), 10)
        out = k.cmd("echo still-alive")
        check(f"crash {kind}: shell replaced", "still-alive" in out, out)
    except Timeout as e:
        check(f"crash {kind}: shell replaced", False, str(e))
        alive(k)


def main_boot(k, files):
    banner = boot_up(k)
    for want in ["paging on", "interrupts on", "sched: preemptive", "fs: mounted", "eth0:"]:
        check(f"banner: {want}", want in banner)

    out = k.cmd("version")
    with open(os.path.join(ROOT, "Cargo.toml")) as f:
        want = re.search(r'^version = "([^"]+)"', f.read(), re.M).group(1)
    check(f"version is {want}", f"AnkylosaurOS {want} (" in out, out)
    out = k.cmd("help")
    check("help lists commands", all(c in out for c in ["crash", "thread", "crc32", "ping"]), out[:200])
    out = k.cmd("heaptest", 20)
    check("heaptest", "sum 49995000" in out and "-> ok" in out and "MISALIGNED" not in out, out)
    out = k.cmd("ps")
    check("ps: main, idle, net", all(re.search(rf"\b{n}\b", out) for n in ["main", "idle", "net"]), out)

    # File system and config.
    check_files(k, files)
    out = k.cmd("cat /README.TXT")
    check("cat", "second line" in out, out)
    out = k.cmd("ls /SUBDIR")
    check("ls shows long names", "nested-file.dat" in out and "DEEPER" in out, out)
    out = k.cmd("crc32 /NO/SUCH/FILE")
    check("crc32 of a missing file fails cleanly", "crc32 /NO/SUCH/FILE:" in out, out)
    out = k.cmd("config")
    check("config file read", "test_key" in out and "ankylo-test" in out, out)

    # Threads.
    out = k.cmd("thread sleep 500")
    m = re.search(r"slept (\d+) ticks \((\d+) ms\)", out)
    check("thread sleep 500", bool(m) and 490 <= int(m.group(2)) <= 530, out)
    out = k.cmd("thread wake 2000", 30)
    check("thread wake: no timeouts", ", 0 timeouts" in out, out)
    k.cmd("thread spin 2")
    t0 = time.time()
    out = k.cmd("echo responsive")
    check("shell responsive while a thread spins", "responsive" in out and time.time() - t0 < 1.5)
    try:
        k.expect(r"spin1: done", 10)
        k.cmd("echo sync-spin")  # the background line made the editor redraw: resync
        check("spinning thread finishes", True)
    except Timeout as e:
        check("spinning thread finishes", False, str(e))

    # Network.
    out = k.cmd("ping 10.0.2.2 3", 15)
    check("ping gateway", "3 sent, 3 received" in out, out)
    out = k.cmd("arping eth0 10.0.2.2 10.0.2.15")
    check("arping gateway", "reply: 10.0.2.2 is-at" in out, out)
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{k.http_port}/", timeout=10) as r:
            body = r.read().decode("utf-8", "replace")
            check("HTTP status page", r.status == 200 and "AnkylosaurOS" in body, f"status {r.status}")
    except OSError as e:
        check("HTTP status page", False, str(e))

    telnet_session(k)

    # Faults that must be survived.
    out = k.cmd("crash int3")
    check("crash int3 resumes", "(resuming)" in out, out)
    shell = r"killed thread \d+ \([\w]+\) on tty0; a new shell runs on COM1\."
    for kind in ["null", "gp", "ud", "div0", "wp", "panic"]:
        run_crash(k, kind, shell)
    run_crash(k, "overflow", shell, extra=r"DOUBLE FAULT")
    for kind in ["fault", "overflow"]:
        k.send(f"thread {kind}\r")
        try:
            k.expect(rf"killed thread \d+ \({kind}\) on tty0\.\n", 30)
            out = k.cmd("echo after-thread")
            check(f"thread {kind}: only the thread dies", "after-thread" in out, out)
        except Timeout as e:
            check(f"thread {kind}: only the thread dies", False, str(e))
            alive(k)

    out = k.cmd("ps")
    names = re.findall(r"^\s+\d+ (\S+)", out, re.M)
    check("ps after the faults: idle, net, shell, nothing left over",
          sorted(names) == ["idle", "net", "shell"], out)
    out = k.cmd("heaptest", 20)
    check("heap still sound after the faults", "sum 49995000" in out and "-> ok" in out, out)


def telnet_session(k):
    prompt = "ankylo:tty1> "
    try:
        t = Telnet(k.telnet_port)
    except OSError as e:
        return check("telnet connect", False, str(e))
    try:
        t.expect(re.escape(prompt))
        check("telnet login gets a shell", True)
        k.expect(r"logged in on tty1", 5)
        out = t.cmd("who", prompt)
        check("telnet: who", "tty1  telnet from" in out and "<- you" in out, out)
        t.sock.sendall(b"crash null\r\n")
        t.expect(r"Page Fault \(#PF\): thread \d+ \(tty1\) killed; a new shell runs on its tty", 20)
        t.expect(re.escape(prompt))
        out = t.cmd("echo telnet-alive", prompt)
        check("telnet: crashed shell replaced, session kept", "telnet-alive" in out, out)
        k.expect(r"killed thread \d+ \(tty1\) on tty1", 5)
        t.sock.sendall(b"logout\r\n")
        check("telnet: logout closes the connection", t.wait_closed())
        k.expect(r"logged out of tty1", 5)
    except Timeout as e:
        check("telnet session", False, str(e))
    finally:
        t.close()
    k.cmd("echo sync-telnet")  # the telnet log lines made the COM1 editor redraw: resync


def halt_boot(kind, reason):
    def run(k, files):
        boot_up(k, dhcp=False)
        k.send(f"crash {kind}\r")
        try:
            k.expect(r"system halted \(" + re.escape(reason), 20)
            check(f"crash {kind} halts", True)
        except Timeout as e:
            check(f"crash {kind} halts", False, str(e))
    return run


def fs_boot(k, files):
    boot_up(k, dhcp=False)
    check_files(k, files)


def board_boot(k, files):
    """The board build in QEMU: the MMCR reads garbage there, but it must boot without faults."""
    boot_up(k, dhcp=False)
    out = k.cmd("ps")
    check("board build: ps", "idle" in out, out)


# ---- main ---------------------------------------------------------------------------------

def no_486_violations(label, elf):
    out = subprocess.run(["objdump", "-d", elf], capture_output=True, text=True, check=True).stdout
    bad = re.findall(r"\b(cmov\w*|rdtsc|cmpxchg8b|cpuid|xmm\d+)\b", out)
    return check(f"no non-486 instructions in the {label}", not bad, ", ".join(sorted(set(bad))))


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--release", action="store_true")
    ap.add_argument("-k", dest="only", default="")
    ap.add_argument("-v", dest="verbose", action="store_true")
    a = ap.parse_args()

    for tool in ["qemu-system-i386", "mkfs.fat", "mcopy", "mmd", "objdump"]:
        if not shutil.which(tool):
            sys.exit(f"missing tool: {tool}")

    profile = "release" if a.release else "debug"
    qemu_elf = os.path.join(ROOT, "target", "i486-none", profile, "ankylosauros")
    qemu_build = ["cargo", "build", "--offline", "--features", "qemu"] + (["--release"] if a.release else [])
    board_build = ["cargo", "build", "--offline", "--release"]
    board_elf = os.path.join(ROOT, "target", "i486-none", "release", "ankylosauros")
    # The board and release-QEMU builds share target/.../release: build the board one first
    # and keep a copy, then the build under test.
    with tempfile.TemporaryDirectory() as tmp:
        if not a.no_build:
            print("building the board build and the", profile, "QEMU build ...")
            subprocess.run(board_build, cwd=ROOT, check=True)
        board_copy = os.path.join(tmp, "board.elf")
        shutil.copy(board_elf, board_copy)
        if not a.no_build:
            subprocess.run(qemu_build, cwd=ROOT, check=True)

        print("static checks")
        no_486_violations(f"{profile} QEMU build", qemu_elf)
        no_486_violations("board build", board_copy)

        files = make_files()
        disks = {}
        for bits in (12, 16, 32):
            disks[bits] = os.path.join(tmp, f"fat{bits}.img")
            make_disk(disks[bits], bits, files)

        boots = [
            ("main", qemu_elf, disks[16], main_boot),
            ("fat12", qemu_elf, disks[12], fs_boot),
            ("fat32", qemu_elf, disks[32], fs_boot),
            ("halt-locked", qemu_elf, None, halt_boot("locked", "the thread holds a lock")),
            ("halt-cli", qemu_elf, None, halt_boot("cli", "interrupts were disabled")),
            ("board-build", board_copy, None, board_boot),
        ]
        start = time.time()
        for name, elf, disk, fn in boots:
            if a.only not in name:
                continue
            print(f"boot {name}")
            k = Kernel(name, elf, disk, a.verbose)
            try:
                fn(k, files)
            except Timeout as e:
                check(f"{name}: unexpected stop", False, str(e))
            except Abort as e:
                check(f"{name}: rest of the boot skipped", False, str(e))
            finally:
                k.close()

    print(f"\n{passes} passed, {len(failures)} failed in {time.time() - start:.0f} s"
          f" (console logs in {os.path.relpath(LOGS, ROOT)}/)")
    for f in failures:
        print(f"  failed: {f}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
