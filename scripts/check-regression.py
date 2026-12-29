#!/usr/bin/env python3
"""Check a change for regressions: compare ok-emu built from the working tree with a base.

Usage:
    check-regression.py --rom-path DIR [--base REV] [--apply PATCH ...] [--movie PATH ...]
                        [--frames N] [--no-bench] [--repeat N] [--threshold PERCENT] [--fresh]

It builds the base, REV (HEAD by default) with the given patches applied, and the working
tree as it is, then compares the two builds on the ROMs in DIR:
  * emulation: the picture and audio hashes of `ok-emu run --headless --hash`, from power-on
    for --frames frames (3000, as many as `ok-emu bench` runs), and to their end for the
    movies given (files, or directories of .okmv files), each on the ROM in DIR whose SHA-1
    the movie names; the new build also runs each with --engine interp, and hashes that
    differ from its JIT's are a regression like those that differ from the base's;
  * speed: scripts/bench-compare.py, unless --no-bench.
It prints a summary and exits with status 1 if the builds emulate a ROM or a movie
differently, if the new build fails where the base ran (in either comparison), or if
bench-compare marks ROMs as slower, and with status 2 if a build or another step fails, such
as bench-compare when no ROM ran with both builds. A ROM that only the new build runs, such
as one of a newly supported mapper, is listed apart.
The last line gives the findings and the exit status again, for a reader that keeps only
the end of the output or pipes it: the emulation summary comes before bench-compare's table,
which has a line for every ROM, and a pipeline's status is its last command's. It also counts
the ROMs that bench-compare measured while other programs kept the machine busy, whose speed
it could not tell.

Why it runs this way:
  * The base is built in a git worktree and a cargo target directory of its own. Both stay
    between runs, and the worktree is checked out again only when the base changes:
    rewritten files get new times, which cargo takes for changes.
  * The worktree lies outside the repository, in the cache directory
    ($XDG_CACHE_HOME/ok-emu/check-regression/): cargo reads the .cargo/config.toml of every
    directory above the one it builds in and joins their rustflags, so a worktree inside the
    repository would build with the flags of the working tree as well as its own. The target
    directory is target/check-regression/, which `cargo clean` removes.
  * rustc writes the paths of some sources into the binary (panic locations), and the
    worktree's longer path made .rodata longer (by 256 bytes in one case), which moved all
    the code after it. The base is built with its paths remapped to the repository's: from
    the same sources, both builds then have the same .rodata and every function at the same
    address.
  * The hashes do not depend on a quiet machine and run in parallel; the speed is measured
    after them, as bench-compare needs the cores that it does not use quiet.
  * Only the new build runs the interpreter: its JIT is compared with the base's already,
    so one run more per ROM and movie shows whether all three agree. A run with the
    interpreter takes about three times as long as one with the JIT: the hashes of 44 games
    for 3000 frames took 25 s instead of 8. `ok-emu lockstep` compares more (whole states every
    frame, and the PPU stepped dot by dot) but takes some 25 times as long as the JIT, and
    from power-on it feeds pseudo-random input, so it checks other runs than these.
  * The two binaries are copied to target/check-regression/ok-emu-old and ok-emu-new, where
    no later build replaces them. Each has a key next to it, made of all that its build read:
    the sources, the toolchain, cargo's configuration and the environment's. A tree with the
    key of one of them is not built again, which takes almost three minutes: the base mostly
    is the tree that the last check had as the new build, since committed or saved as a patch
    of the series.
  * The emulation is deterministic, so the hashes of a binary's runs stay true: hashes.json
    keeps those of the two binaries, by the contents of the binary, of the ROM with the
    firmware that its core finds, and of the movie. Only the base's are read from it. The new
    build always runs, with the JIT and with the interpreter, so that each result of the base
    still has two runs of today to agree with.

Headless runs and `ok-emu bench` neither read nor write save files.

The ROMs are the files in DIR that console_roms.py lists, those of the cores whose
commands the comparison runs: `info` (for the `SHA-1 :` line that ties a movie to its ROM),
`run --headless --hash [--play MOVIE] [--engine interp]` and, in bench-compare, `bench`.
Of these it compares those of the cores that the changes reach, with the movies recorded on
them (its CORES gives a core's extensions and movies' magic number): the files that differ
between the base (REV and the patches) and the working tree, untracked ones included, reach
the core whose directory under cores/ holds them; a change to a workspace file (Cargo.toml,
Cargo.lock, .cargo/ and the like) or under crates/ reaches every core, as do changes that
reach none (scripts, documents). A line before the summary names the cores compared and
counts the ROMs and movies left out. It and the last line name the cores that the changes
reach but that have no ROM in DIR, which are not checked: another run does that, with a
directory of their ROMs (the test programs of the Mega Drive and the PlayStation are in
cores/<core>/tests/roms/external/programs) and with the builds of this one. The cores do not
depend on each other, so the hashes and the speed of another core's ROMs cannot change, and
comparing them only takes time: after a change to oksfc's GSU, 79 of the 95 ROMs were the NES's.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

from console_roms import CORES, MOVIE_MAGICS, ROM_SUFFIXES, companions, is_rom, roms_in

ROOT = Path(__file__).resolve().parent.parent
BENCH_COMPARE = ROOT / "scripts" / "bench-compare.py"
WORK = ROOT / "target" / "check-regression"
BASE_TARGET = WORK / "base-target"
OLD, NEW = WORK / "ok-emu-old", WORK / "ok-emu-new"
HASHES = WORK / "hashes.json"
# The last line of bench-compare's report.
MARKED = re.compile(r"^(\d+) of (\d+) ROMs take more cycles", re.MULTILINE)
BUSY = re.compile(r"; (\d+) ROMs? measured while other programs")
HASH = re.compile(r"^(video|audio) hash: (\w+)$", re.MULTILINE)
# Files whose change reaches every core's build, as full-check has.
WORKSPACE_FILES = (
    "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", "rustfmt.toml",
    ".rustfmt.toml", "clippy.toml", ".clippy.toml",
)
WORKSPACE_DIRS = (".cargo/", "crates/")
# With the workspace files, all that a build reads of the repository.
BUILD_DIRS = (".cargo/", "crates/", "cores/")
# A path in a patch, after its `--- a/` or `+++ b/`.
PATCH_PATH = re.compile(r"^(?:---|\+\+\+) [ab]/(.+)$", re.MULTILINE)
SHA1 = re.compile(r"^SHA-1\s*:\s*(\w+)$", re.MULTILINE)


class Failure(Exception):
    """A step the comparison cannot go on without failed."""


def run(cmd: list[str], cwd: Path = ROOT, env: dict[str, str] | None = None):
    return subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True
    )


def git(*args: str, cwd: Path = ROOT) -> str:
    p = run(["git", *args], cwd)
    if p.returncode:
        raise Failure(f"git {' '.join(args)}: {p.stdout.strip()}")
    return p.stdout.strip()


def stage(text: str) -> None:
    print(text, file=sys.stderr, flush=True)


# --- builds ---


def base_worktree() -> Path:
    """The worktree of this repository's base, in the cache directory."""
    cache = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    repo = hashlib.sha1(str(ROOT).encode()).hexdigest()[:12]
    return cache / "ok-emu" / "check-regression" / repo / "base-src"


def prepare_base(rev: str, patches: list[Path]) -> tuple[Path, str]:
    """Check the base out in its worktree, unless it holds it already; returns the worktree
    and what the base is."""
    commit = git("rev-parse", "--verify", f"{rev}^{{commit}}")
    short = git("rev-parse", "--short", commit)
    what = f"{rev} ({short})" if rev != short else short
    if patches:
        what += f" + {len(patches)} patch{'es' if len(patches) > 1 else ''}"
    key = "\n".join([commit] + [hashlib.sha256(p.read_bytes()).hexdigest() for p in patches])
    src = base_worktree()
    key_file = src.parent / "base-key"
    git("worktree", "prune")
    listed = git("worktree", "list", "--porcelain").splitlines()
    if f"worktree {src}" not in listed:
        shutil.rmtree(src, ignore_errors=True)
        key_file.unlink(missing_ok=True)
        src.parent.mkdir(parents=True, exist_ok=True)
        git("worktree", "add", "--detach", str(src), commit)
    if key_file.exists() and key_file.read_text() == key:
        return src, what
    # Rewriting files that did not change would give them new times and rebuild their crates.
    key_file.unlink(missing_ok=True)
    stage(f"checking out the base: {what}")
    git("checkout", "--detach", "--force", commit, cwd=src)
    git("clean", "-fdx", cwd=src)
    for patch in patches:
        git("apply", str(patch), cwd=src)
    key_file.write_text(key)
    return src, what


def reached_cores(rev: str, patches: list[Path]) -> tuple[list[str], str]:
    """The cores that the changes from the base (`rev` and `patches`) to the working tree
    reach, and why in a few words."""
    commit = git("rev-parse", "--verify", f"{rev}^{{commit}}")
    changed = set(git("diff", commit, "--name-only", "--no-renames").splitlines())
    changed |= set(git("ls-files", "--others", "--exclude-standard").splitlines())
    for patch in patches:
        changed |= set(PATCH_PATH.findall(patch.read_text(errors="replace")))
    cores: dict[str, list[str]] = {}
    for path in sorted(p for p in changed if not p.startswith("patches/")):
        parts = path.split("/")
        if parts[0] == "cores" and len(parts) > 2 and parts[1] in CORES:
            cores.setdefault(parts[1], []).append(path)
        elif path in WORKSPACE_FILES or path.startswith(WORKSPACE_DIRS) or parts[0] == "cores":
            return sorted(CORES), f"{path} changed, which every core's build reads"
    if not cores:
        return sorted(CORES), "the changes reach no core's code"
    files = [f"{p[0]} and {len(p) - 1} more" if len(p) > 1 else p[0] for p in cores.values()]
    return sorted(cores), f"the changes reach only {'its' if len(cores) == 1 else 'their'} code ({', '.join(files)})"


def remap_to_root(src: Path) -> dict[str, str]:
    """Environment that has rustc write ROOT for `src` in the paths it puts into binaries."""
    flag = f"--remap-path-prefix={src}={ROOT}"
    # RUSTFLAGS replaces the rustflags of the configuration; the target's variable joins them.
    if "RUSTFLAGS" in os.environ:
        return {"RUSTFLAGS": f"{os.environ['RUSTFLAGS']} {flag}"}
    host = re.search(r"^host: (\S+)$", run(["rustc", "-vV"]).stdout, re.MULTILINE)
    if host is None:
        raise Failure("rustc -vV names no host")
    var = f"CARGO_TARGET_{host[1].upper().replace('-', '_')}_RUSTFLAGS"
    return {var: f"{os.environ.get(var, '')} {flag}".strip()}


def build(src: Path, target: Path, what: str, env: dict[str, str] | None = None) -> Path:
    """Build ok-emu as `cargo build --release` does in `src`; returns the binary."""
    stage(f"building {what}")
    env = dict(os.environ, **(env or {}), CARGO_TARGET_DIR=str(target))
    p = run(["cargo", "build", "--release"], src, env)
    if p.returncode:
        tail = "\n".join(p.stdout.rstrip().splitlines()[-30:])
        raise Failure(f"building {what} failed:\n{tail}")
    return target / "release" / "ok-emu"


def build_key(src: Path) -> str:
    """A digest of all that a build in `src` reads: the files git does not ignore among the
    workspace's, the toolchain, cargo's configuration outside `src` and the environment's."""
    digest = hashlib.sha256()
    digest.update(run(["rustc", "-vV"], src).stdout.encode())
    for name in sorted(os.environ):
        if name.startswith(("CARGO_", "RUST")) and name != "CARGO_TARGET_DIR":
            digest.update(f"{name}={os.environ[name]}\0".encode())
    home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    for config in (home / "config.toml", home / "config"):
        digest.update(config.read_bytes() if config.is_file() else b"none\0")
    listing = git("ls-files", "-z", "--cached", "--others", "--exclude-standard", cwd=src)
    for name in sorted(set(filter(None, listing.split("\0")))):
        path = src / name
        if (name in WORKSPACE_FILES or name.startswith(BUILD_DIRS)) and path.is_file():
            digest.update(f"{name}\0{hashlib.sha256(path.read_bytes()).hexdigest()}\0".encode())
    return digest.hexdigest()


def key_of(kept: Path) -> str | None:
    """The key of a binary that `keep` copied aside, if both are there."""
    file = kept.with_name(kept.name + ".key")
    return file.read_text() if file.exists() and kept.exists() else None


def keep(binary: Path, kept: Path, key: str | None) -> None:
    """Copy a binary aside, where the next build cannot replace it, with its key (None: it
    has none that holds)."""
    WORK.mkdir(parents=True, exist_ok=True)
    file = kept.with_name(kept.name + ".key")
    file.unlink(missing_ok=True)
    shutil.copy2(binary, kept)
    if key:
        file.write_text(key)


def build_both(rev: str, patches: list[Path], fresh: bool) -> str:
    """Leave the base's binary in OLD and the working tree's in NEW, building what neither
    holds from an earlier run (with `fresh`, both); returns what the base is."""
    src, base = prepare_base(rev, patches)
    base_key = build_key(src)
    holds = [kept for kept in (OLD, NEW) if not fresh and key_of(kept) == base_key]
    if holds:
        stage(f"the base, {base}, is the {'base' if holds[0] == OLD else 'new build'} of the last check")
        if holds[0] != OLD:
            keep(NEW, OLD, base_key)
    # The change first: it is the one more likely not to build.
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    key = build_key(ROOT)
    if not fresh and key_of(NEW) == key:
        stage("the working tree is the new build of the last check")
    else:
        binary = build(ROOT, target, "the working tree")
        # Sources edited meanwhile may or may not be in the binary.
        keep(binary, NEW, key if build_key(ROOT) == key else None)
    if not holds:
        keep(build(src, BASE_TARGET, f"the base, {base}", remap_to_root(src)), OLD, base_key)
    return base


# --- emulation ---


@dataclass
class Run:
    """One ROM from power-on, or one movie: what the summary calls it and ok-emu's arguments."""

    name: str
    args: list[str]
    old: tuple[str, str] | str = ""  # (video, audio) hashes, or why there are none
    new: tuple[str, str] | str = ""
    interp: tuple[str, str] | str = ""  # the new build's with --engine interp


def hashes(ok_emu: Path, args: list[str]) -> tuple[str, str] | str:
    p = run([str(ok_emu), *args])
    found = dict(HASH.findall(p.stdout))
    if p.returncode or set(found) != {"video", "audio"}:
        lines = p.stdout.strip().splitlines()
        return lines[-1] if lines else f"exit status {p.returncode}"
    return found["video"], found["audio"]


def movie_files(paths: list[Path]) -> list[Path]:
    files = []
    for path in paths:
        if path.is_dir():
            files += sorted(p for p in path.iterdir() if p.suffix == ".okmv")
        else:
            files.append(path)
    return files


def movie_magic(path: Path) -> bytes:
    with path.open("rb") as f:
        return f.read(8)


def movie_rom_sha1(path: Path) -> str:
    """The SHA-1 of the ROM a movie was recorded on, from its header (see ok-run's
    movie.rs: the core's magic, version, then the length and JSON of the header)."""
    data = path.read_bytes()
    if data[:8] not in MOVIE_MAGICS or len(data) < 16:
        raise Failure(f"{path}: not an input movie of ok-emu")
    (length,) = struct.unpack_from("<I", data, 12)
    return json.loads(data[16 : 16 + length])["rom_sha1"].lower()


def rom_sha1(ok_emu: Path, rom: Path) -> str | None:
    match = SHA1.search(run([str(ok_emu), "info", str(rom)]).stdout)
    return match[1].lower() if match else None


@dataclass
class Emulation:
    alike: list[Run] = field(default_factory=list)
    differ: list[tuple[Run, list[str]]] = field(default_factory=list)
    new_only: list[Run] = field(default_factory=list)
    new_fails: list[Run] = field(default_factory=list)
    both_fail: list[Run] = field(default_factory=list)
    skipped: list[str] = field(default_factory=list)
    engines_differ: list[tuple[Run, str]] = field(default_factory=list)

    def regressed(self) -> bool:
        return bool(self.differ or self.new_fails or self.engines_differ)


def engine_difference(r: Run) -> str:
    """How the new build's interpreter differs from its JIT, or "" if it does not or the JIT
    failed (which the comparison with the base reports)."""
    if isinstance(r.new, str) or r.interp == r.new:
        return ""
    if isinstance(r.interp, str):
        return f"the interpreter fails: {r.interp}"
    return " and ".join(k for k, j, i in zip(("video", "audio"), r.new, r.interp) if j != i)


def file_digest(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


class KnownHashes:
    """The hashes of the runs of the last check's two binaries, from HASHES, for the base's
    runs, and those of this check's for the next."""

    def __init__(self, old: Path, new: Path, roms: list[Path], movies: list[Path], fresh: bool):
        self.binaries = {b: file_digest(b) for b in (old, new)}
        with ThreadPoolExecutor(os.cpu_count()) as pool:
            files = [*roms, *movies]
            self.files = dict(zip(map(str, files), pool.map(file_digest, files)))
        # Firmware that a game's chip runs lies next to the ROM, as do a disc's tracks. A BIOS may
        # also lie in the directory that `run` starts the binaries in, or the user's.
        beside = {p for d in {r.parent for r in roms} for p in d.glob("*.bin") if not is_rom(p)}
        firmware = sorted(beside.union(*(companions(r, ROOT) for r in roms)))
        self.firmware = [f"{p.name} {file_digest(p)}" for p in firmware]
        try:
            known = {} if fresh else json.loads(HASHES.read_text())
        except (OSError, ValueError):
            known = {}
        self.known = {b: known.get(b, {}) for b in self.binaries.values()}

    def run_key(self, args: list[str]) -> str:
        # A ROM's or movie's contents in the place of its path.
        named = [self.files.get(a, a) for a in args]
        return hashlib.sha256("\n".join(named + self.firmware).encode()).hexdigest()

    def of(self, ok_emu: Path, args: list[str]) -> tuple[str, str] | None:
        found = self.known[self.binaries[ok_emu]].get(self.run_key(args))
        return tuple(found) if found else None

    def add(self, ok_emu: Path, args: list[str], found: tuple[str, str] | str) -> None:
        if not isinstance(found, str):  # a failure may have had a passing cause
            self.known[self.binaries[ok_emu]][self.run_key(args)] = found

    def save(self) -> None:
        HASHES.write_text(json.dumps(self.known))


def compare_emulation(
    old: Path, new: Path, roms: list[Path], movies: list[Path], frames: int, fresh: bool
) -> Emulation:
    result = Emulation()
    hash_args = ["--headless", "--hash"]
    movies = [m.resolve() for m in movies]
    runs = [Run(r.name, ["run", str(r), *hash_args, "--frames", str(frames)]) for r in roms]
    if movies:
        with ThreadPoolExecutor(os.cpu_count()) as pool:
            by_sha1 = dict(zip(pool.map(lambda rom: rom_sha1(new, rom), roms), roms))
        for movie in movies:
            rom = by_sha1.get(movie_rom_sha1(movie))
            if rom is None:
                result.skipped.append(f"{movie.name} (its ROM is not in the directory)")
                continue
            args = ["run", str(rom), *hash_args, "--play", str(movie)]
            runs.append(Run(f"{movie.name} on {rom.name}", args))
    known = KnownHashes(old, new, roms, movies, fresh)
    for r in runs:
        r.old = known.of(old, r.args) or ""
    todo = [r for r in runs if not r.old]
    stage(f"hashing {len(runs)} runs with the new build, its JIT and its interpreter, and"
          f" {len(todo)} with the base" + (", whose others are known" if len(todo) < len(runs) else ""))
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        # The longest runs first, so that the pool does not end with them alone.
        interps = pool.map(lambda r: hashes(new, [*r.args, "--engine", "interp"]), runs)
        ran = pool.map(lambda r: hashes(old, r.args), todo)
        news = pool.map(lambda r: hashes(new, r.args), runs)
        for r, o in zip(todo, ran):
            r.old = o
        for r, n, i in zip(runs, news, interps):
            r.new, r.interp = n, i
            known.add(old, r.args, r.old)
            known.add(new, r.args, r.new)
    known.save()
    for r in runs:
        engines = engine_difference(r)
        if engines:
            result.engines_differ.append((r, engines))
        if isinstance(r.old, str) and isinstance(r.new, str):
            result.both_fail.append(r)
        elif isinstance(r.old, str):
            result.new_only.append(r)
        elif isinstance(r.new, str):
            result.new_fails.append(r)
        elif r.old != r.new:
            which = [k for k, o, n in zip(("video", "audio"), r.old, r.new) if o != n]
            result.differ.append((r, which))
        elif not engines:
            result.alike.append(r)
    return result


def print_emulation(e: Emulation, roms: int, movies: int, frames: int) -> None:
    what = f"{roms} ROMs for {frames} frames from power-on"
    if movies:
        what += f" and {movies} movie{'s' if movies > 1 else ''} to their end"
    print(f"Emulation (ok-emu run --hash; the new build also with --engine interp), {what}:")
    print(f"  {len(e.alike)} alike")
    for r, which in e.differ:
        print(f"  DIFFER ({' and '.join(which)}): {r.name}")
    for r, which in e.engines_differ:
        print(f"  NEW BUILD'S JIT AND INTERPRETER DIFFER ({which}): {r.name}")
    if e.engines_differ:
        print(f"  (`ok-emu lockstep ROM --play MOVIE` tells the frame and the instruction; record a"
              f" run from power-on with `ok-emu run ROM --headless --frames {frames} --record"
              " MOVIE` first: lockstep's own input from power-on is pseudo-random, these had"
              " none)")
    for r in e.new_fails:
        print(f"  NEW BUILD FAILS: {r.name}: {r.new}")
    for r in e.new_only:
        print(f"  only the new build runs: {r.name} (base: {r.old})")
    for r in e.both_fail:
        print(f"  both builds fail: {r.name}: {r.new}")
    for s in e.skipped:
        print(f"  skipped movie: {s}")


# --- speed ---


def compare_speed(
    old: Path, new: Path, rom_path: Path, suffixes: list[str], repeat: int, threshold: float
) -> tuple[bool, int]:
    """Print bench-compare's report on the ROMs with the extensions `suffixes`; returns
    whether it marks ROMs as slower or the new build fails on ROMs that the base runs, and how
    many ROMs it marks as measured on a busy machine."""
    stage(f"measuring the speed (bench-compare.py, {repeat} runs per build and ROM)")
    cmd = [sys.executable, str(BENCH_COMPARE), "--old", str(old), "--new", str(new)]
    cmd += ["--rom-path", str(rom_path), "--repeat", str(repeat), "--threshold", str(threshold)]
    cmd += [arg for suffix in suffixes for arg in ("--suffix", suffix)]
    p = run(cmd + ["--quiet"])
    marked = MARKED.search(p.stdout)
    # Status 1: the new build fails where the base runs. 2: no ROM ran with both builds.
    if p.returncode not in (0, 1) or marked is None:
        raise Failure(f"bench-compare.py failed:\n{p.stdout.rstrip()}")
    print(f"Speed (bench-compare.py, fewest cycles of {repeat} runs per build):")
    print(p.stdout.rstrip())
    busy = BUSY.search(p.stdout)
    return p.returncode == 1 or int(marked[1]) > 0, int(busy[1]) if busy else 0


def verdict(
    e: Emulation, benched: bool, speed_regressed: bool, busy: int, unchecked: list[str], status: int
) -> str:
    """The last line of the output: the findings and the exit status, which a reader that
    keeps only the end of the output (or pipes it) would otherwise lose."""
    if e.regressed():
        found = (
            f"emulation: {len(e.differ)} differ from the base, {len(e.engines_differ)} where"
            f" the new build's JIT and interpreter differ, {len(e.new_fails)} fail in the new build"
        )
    else:
        found = f"emulation: {len(e.alike)} alike"
    if not benched:
        speed = "speed: not measured"
    elif speed_regressed:
        speed = "speed: slower or failing"
    else:
        speed = "speed: no ROM slower"
    if busy:
        roms = f"{busy} ROMs" if busy > 1 else "1 ROM"
        speed += f", but {roms} measured while other programs kept the machine busy"
    if unchecked:
        speed += f"; NOT CHECKED, without a ROM in --rom-path: {', '.join(unchecked)}"
    return f"check-regression: {found}; {speed}; exit status {status}"


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Compare ok-emu built from the working tree with a base build: emulation "
        "(hashes) and speed (bench-compare.py) over the ROMs in a directory."
    )
    parser.add_argument("--rom-path", type=Path, required=True, help="directory of ROM files")
    parser.add_argument("--base", default="HEAD", help="revision to compare with (default HEAD)")
    parser.add_argument(
        "--apply",
        type=Path,
        nargs="+",
        default=[],
        metavar="PATCH",
        help="patches to apply to the base, in order: the earlier changes of a series",
    )
    parser.add_argument(
        "--movie",
        type=Path,
        action="append",
        default=[],
        metavar="PATH",
        help="input movie, or directory of .okmv files, to compare to its end (repeatable)",
    )
    parser.add_argument(
        "--frames", type=int, default=3000, help="frames from power-on to hash (default 3000)"
    )
    parser.add_argument("--no-bench", action="store_true", help="compare the emulation only")
    parser.add_argument(
        "--repeat", type=int, default=5, help="bench-compare runs per build and ROM (default 5)"
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=3.0,
        help="bench-compare marks ROMs slower by more than this many percent (default 3)",
    )
    parser.add_argument(
        "--fresh", action="store_true",
        help="build both and run the base even if an earlier check's binaries and hashes serve",
    )
    args = parser.parse_args()

    if not args.rom_path.is_dir():
        parser.error(f"--rom-path: {args.rom_path} is not a directory")
    roms = [p.resolve() for p in roms_in(args.rom_path)]
    if not roms:
        parser.error(f"--rom-path: no {'/'.join(ROM_SUFFIXES)} files in {args.rom_path}")
    patches = [p.resolve() for p in args.apply]
    for p in patches:
        if not p.is_file():
            parser.error(f"--apply: {p} is not a file")
    movies = movie_files(args.movie)
    for m in movies:
        if not m.is_file():
            parser.error(f"--movie: {m} is not a file")
    if args.frames < 1 or args.repeat < 1:
        parser.error("--frames and --repeat must be at least 1")

    try:
        cores, why = reached_cores(args.base, patches)
        suffixes = [s for core in cores for s in CORES[core][0]]
        magics = tuple(CORES[core][1] for core in cores)
        kept = [r for r in roms if r.suffix.lower() in suffixes]
        kept_movies = [m for m in movies if movie_magic(m) in magics]
        unchecked = [c for c in cores if not any(r.suffix.lower() in CORES[c][0] for r in kept)]
        scope = f"ROMs and movies of {', '.join(c for c in cores if c not in unchecked)}: {why}"
        left = [f"{n} {what}" for n, what in ((len(roms) - len(kept), "ROMs"),
                                              (len(movies) - len(kept_movies), "movies")) if n]
        if left:
            scope += f"; {' and '.join(left)} of other cores left out"
        if unchecked:
            scope += f"; NOT CHECKED, without a ROM in {args.rom_path}: {', '.join(unchecked)}"
        if not kept:
            raise Failure(f"no ROM of {', '.join(cores)} in {args.rom_path}")
        roms, movies = kept, kept_movies
        base = build_both(args.base, patches, args.fresh)
        emulation = compare_emulation(OLD, NEW, roms, movies, args.frames, args.fresh)
        print(f"base: {base}: {OLD.relative_to(ROOT)}")
        print(f"new:  the working tree: {NEW.relative_to(ROOT)}")
        print(scope)
        print()
        print_emulation(emulation, len(roms), len(movies), args.frames)
        speed_regressed, busy = False, 0
        if not args.no_bench:
            print(flush=True)
            speed_regressed, busy = compare_speed(
                OLD, NEW, args.rom_path, suffixes, args.repeat, args.threshold
            )
    except Failure as e:
        print(f"check-regression: {e}", file=sys.stderr)
        print("check-regression: failed; exit status 2", file=sys.stderr)
        return 2
    status = 1 if emulation.regressed() or speed_regressed else 0
    print()
    print(verdict(emulation, not args.no_bench, speed_regressed, busy, unchecked, status))
    return status


if __name__ == "__main__":
    sys.exit(main())
