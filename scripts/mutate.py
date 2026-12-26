#!/usr/bin/env python3
"""Take safeguards out of the code one at a time and see that a test fails for each.

Usage:
    mutate.py MUTANTS.py [--timeout SECONDS] -- CARGO_TEST_ARGS...

MUTANTS.py is a Python file that sets MUTANTS to a list of (name, file, old, new): the file,
relative to the repository, with the text `old`, which it must hold once, replaced by `new`.

    VDP = "cores/okmd/okmd-core/src/vdp/mod.rs"
    MUTANTS = [
        ("DMA not ready", VDP, "self.waiting == 4 && self.time >= self.ready", "self.waiting == 4"),
    ]

The arguments after `--` go to `cargo test`, for the tests that are to notice; the fewer
packages and test binaries they name, the less each mutant builds:
`mutate.py m.py -- -p okmd-core --lib vdp::`, or for two filters
`mutate.py m.py -- -p okmd-core -p okmd-jit --lib --test differential -- status_holds poll`.

It works on a copy of the working tree as it is at the start, so the tree can be edited, built
and tested meanwhile. The tests have to pass there unchanged first. Each mutant then is
  caught          a test fails, or its process crashes or does not end (by --timeout: ten times
                  what the unchanged tests took, at least 60 s, unless given);
  SURVIVED        every test passes: none covers the safeguard, or the code does not need it;
  DOES NOT BUILD  which tells nothing about the tests: write it another way.
The exit status is 0 if all are caught, 1 if not, and 2 if it could not tell: a mutant's text is
not there once, the unchanged tests fail or none runs, or cargo fails some other way. The last
line gives the counts and the exit status. target/mutate/logs/ keeps each run's whole output.

Why it runs this way:
  * cargo builds a crate again when a source is newer than its last build. `rsync -a`, `cp -a`
    and `mv` give a file put back the time it had before, older than the mutant's build, which
    then stays: the unchanged tests ran with the last mutant, and one in another crate seemed
    to be caught by it. So `put` writes the contents, which gives a file the time of writing,
    and only where they differ, so that nothing else is built again.
  * `put` also removes what the tests leave in the copy: proptest writes the inputs that failed
    into the sources, and tries them first in every later run.
  * The copy lies outside the repository, in the cache directory ($XDG_CACHE_HOME/ok-emu/mutate/):
    cargo joins the rustflags of the .cargo/config.toml of every directory above the one it
    builds in. Its builds are in target/mutate/, which `cargo clean` removes.
  * Tests whose third-party ROMs are missing pass, so the copy links to the repository's.
  * The build is a step of its own: it has no time limit, and its failure is not a test's.
  * Killing cargo leaves the test it runs behind, which goes on taking a core and holds the
    output open. Each run is a process group, which is killed as a whole.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import os
import re
import runpy
import shlex
import shutil
import signal
import subprocess
import sys
import time
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORK = ROOT / "target" / "mutate"
LOGS = WORK / "logs"
# All that a build or a test reads of the repository, besides the ROMs that git ignores.
SOURCES = (
    "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml",
    ".cargo", "crates", "cores",
)
ROMS = "cores/*/tests/roms/external"

RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed", re.MULTILINE)
FAILED = re.compile(r"^test (.+?)(?: - should panic)? \.\.\. FAILED$", re.MULTILINE)
# How a test's process ended, unless with libtest's status for failed tests.
CRASHED = re.compile(
    r"process didn't exit successfully: .*\((signal: .+|exit status: (?!101\)).+)\)$", re.MULTILINE
)
ERROR = re.compile(r"^error(?:\[\w+\])?: .+(?:\n\s+--> .+)?", re.MULTILINE)
MAX_TESTS = 3


class Failure(Exception):
    """What keeps it from telling whether the tests notice the mutants."""


def copy_dir() -> Path:
    """This repository's copy, in the cache directory."""
    cache = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    repo = hashlib.sha1(str(ROOT).encode()).hexdigest()[:12]
    return cache / "ok-emu" / "mutate" / repo / "src"


def working_tree() -> dict[str, bytes]:
    """The files among SOURCES that git does not ignore, with their contents."""
    listing = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *SOURCES],
        cwd=ROOT, stdout=subprocess.PIPE, check=True,
    ).stdout
    names = {os.fsdecode(raw) for raw in listing.split(b"\0") if raw}
    return {name: (ROOT / name).read_bytes() for name in names if (ROOT / name).is_file()}


def put(tree: dict[str, bytes], copy: Path) -> None:
    """Make `copy` hold the files of `tree` and no others, writing only those that differ."""
    for directory, _, files in os.walk(copy, topdown=False):
        for file in files:
            path = Path(directory, file)
            if path.relative_to(copy).as_posix() not in tree:
                path.unlink()
        if not os.listdir(directory):
            os.rmdir(directory)
    for name, content in tree.items():
        path = copy / name
        if not path.is_file() or path.read_bytes() != content:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
    for roms in ROOT.glob(ROMS):
        link = copy / roms.relative_to(ROOT)
        if not link.is_symlink():
            link.parent.mkdir(parents=True, exist_ok=True)
            link.symlink_to(roms)


def read_mutants(file: Path, tree: dict[str, bytes]) -> list[tuple[str, str, int, bytes]]:
    """Each mutant's name, its file, the line of its change and the file's contents with it."""
    try:
        listed = runpy.run_path(str(file))["MUTANTS"]
    except KeyError:
        raise Failure(f"{file} does not set MUTANTS") from None
    mutants, wrong = [], []
    for name, path, old, new in listed:
        text = tree.get(path, b"").decode()
        if path not in tree:
            wrong.append(f"{name}: no file {path}")
        elif text.count(old) != 1:
            wrong.append(f"{name}: {path} holds its text {text.count(old)} times instead of once")
        elif old == new:
            wrong.append(f"{name}: it changes nothing")
        else:
            line = text[: text.index(old)].count("\n") + 1
            mutants.append((name, path, line, text.replace(old, new).encode()))
    if wrong:
        raise Failure("\n  ".join(["these mutants cannot be made:", *wrong]))
    if not mutants:
        raise Failure(f"{file} lists no mutants")
    return mutants


def cargo(args: list[str], copy: Path, log: Path, timeout: float | None = None) -> int | None:
    """Run cargo in the copy, adding its output to `log`; its exit status, None if it did not end
    in time."""
    env = {**os.environ, "CARGO_TARGET_DIR": str(WORK / "target"), "CARGO_TERM_COLOR": "never"}
    with open(log, "a") as f:
        f.write(f"$ cargo {shlex.join(args)}\n")
        f.flush()
        p = subprocess.Popen(["cargo", *args], cwd=copy, env=env, stdin=subprocess.DEVNULL,
                             stdout=f, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            return p.wait(timeout)
        except subprocess.TimeoutExpired:
            return None
        finally:
            # Also after Ctrl-C and SIGTERM, which do not reach the group.
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()


def test(args: list[str], copy: Path, log: Path, timeout: float | None) -> tuple[str, str, float]:
    """Build and run the tests: "passes", "fails" or "does not build", with the details and the
    seconds that the tests ran."""
    log.unlink(missing_ok=True)
    if cargo(["test", "--no-run", *args], copy, log):
        text = log.read_text(errors="replace")
        errors = [m[0] for m in ERROR.finditer(text)]
        if not any(e.startswith("error: could not compile") for e in errors):
            raise Failure(f"cargo cannot build the tests: {'; '.join(errors)} ({log})")
        return "does not build", errors[0], 0
    start, built = time.monotonic(), log.stat().st_size
    status = cargo(["test", "--no-fail-fast", *args], copy, log, timeout)
    took = time.monotonic() - start
    text = log.read_bytes()[built:].decode(errors="replace")
    if status is None:
        return "fails", f"the tests did not end in {timeout:.0f} s", took
    passed = sum(int(m[1]) for m in RESULT.finditer(text))
    if status == 0:
        if passed == 0:
            raise Failure(f"no test runs with `cargo test {shlex.join(args)}` ({log})")
        return "passes", f"{passed} tests", took
    failed = list(dict.fromkeys(m[1] for m in FAILED.finditer(text)))
    if len(failed) > MAX_TESTS:
        failed[MAX_TESTS:] = [f"{len(failed) - MAX_TESTS} more"]
    failed += [f"a test's process ended with {m[1]}" for m in CRASHED.finditer(text)]
    if not failed:
        raise Failure(f"cargo test failed, but no test did ({log})")
    return "fails", ", ".join(failed), took


def run(file: Path, args: list[str], timeout: float | None, counts: dict[str, int]) -> None:
    """Test each mutant, print what became of it and count it in `counts`."""
    tree = working_tree()
    mutants = read_mutants(file, tree)
    copy = copy_dir()
    copy.parent.mkdir(parents=True, exist_ok=True)
    with open(copy.parent / "lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print("waiting for another mutate.py, which has the copy", flush=True)
            fcntl.flock(lock, fcntl.LOCK_EX)
        shutil.rmtree(LOGS, ignore_errors=True)
        LOGS.mkdir(parents=True)

        put(tree, copy)
        outcome, details, took = test(args, copy, LOGS / "00-unchanged.log", None)
        if outcome != "passes":
            raise Failure(f"unchanged, the code {outcome}: {details} ({LOGS / '00-unchanged.log'})")
        timeout = timeout or max(60, 10 * took)
        print(f"unchanged: passes {details} in {took:.1f} s", flush=True)
        for n, (name, path, line, mutated) in enumerate(mutants, 1):
            log = LOGS / f"{n:02}-{re.sub(r'[^A-Za-z0-9]+', '-', name).strip('-')}.log"
            put({**tree, path: mutated}, copy)
            outcome, details, _ = test(args, copy, log, timeout)
            verdict = {"fails": "caught", "passes": "SURVIVED"}.get(outcome, "DOES NOT BUILD")
            counts[verdict] += 1
            print(f"{verdict}: {name} ({path}:{line}): {details}", flush=True)


def main() -> int:
    argv, args = sys.argv[1:], []
    if "--" in argv:
        at = argv.index("--")
        argv, args = argv[:at], argv[at + 1:]
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
        usage="mutate.py MUTANTS.py [--timeout SECONDS] -- CARGO_TEST_ARGS...",
    )
    parser.add_argument("mutants", type=Path, metavar="MUTANTS.py")
    parser.add_argument("--timeout", type=float, metavar="SECONDS")
    opts = parser.parse_args(argv)
    if not args:
        parser.error("no arguments for cargo test: name the tests that are to notice after `--`")

    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    counts = {"caught": 0, "SURVIVED": 0, "DOES NOT BUILD": 0}
    status, stopped = 2, "stopped, "
    try:
        run(opts.mutants, args, opts.timeout, counts)
        status, stopped = int(counts["caught"] != sum(counts.values())), ""
    except Failure as e:
        print(e)
    except KeyboardInterrupt:
        status = 130
    except SystemExit as e:
        status = e.code
    except Exception:
        traceback.print_exc(file=sys.stdout)
    print(f"mutate: {stopped}{counts['caught']} caught, {counts['SURVIVED']} survived,"
          f" {counts['DOES NOT BUILD']} did not build; exit status {status}", flush=True)
    return status


if __name__ == "__main__":
    sys.exit(main())
