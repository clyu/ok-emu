#!/usr/bin/env python3
"""List the slowest frames and the slowest runs of SNES games, from power-on and with movies.

Usage:
    slowest-frames.py [--top N] [--sources {both,power-on,movies}] [--frames N] [--repeat N]
                      [--rom-path DIR] [--movie-path DIR] [--ok-emu PATH] [--suffix EXT ...]
                      [--json]

Each ROM in --rom-path (rom/ by default) with an extension that --suffix gives (.sfc and .smc
by default) runs under `ok-emu bench`: from power-on, for --frames frames (bench's default,
3000), and once more for each movie in --movie-path (movie/ by default) whose header ties it
to that ROM by SHA-1, to the movie's end, with --play. Movies of a core that has none of the
extensions are left out, and those that name none of the ROMs are skipped. The runs go one
after another, as their times are the result: a program that keeps a hardware thread busy
shows in them, so keep the machine otherwise quiet (a game in the user's window counts as such
a program).

The report has two tables of the --top slowest of all the runs:
  * frames, by wall time: each frame's time, its number (the frame `ok-emu run --frames n`
    stops at), its game and its source (power-on, or the movie's file name), with the median
    of its run's frames, which shows what a typical frame cost there;
  * runs, by frames per second: the lowest fps that bench reports for a run, with the frames
    and seconds it took. These frames are the machine's, of which a few end within another
    frame, so a run can have some more of them than frames in the first table.
With --repeat N, bench repeats each run N times and keeps each frame's fastest time; a run's
fps is then that of its fastest repeat.

The report comes after the last run. The runs that failed and the movies that were skipped go
to stderr, each with the reason. With --json, stdout holds one JSON object instead of the
tables, and the last line goes to stderr:
  runs            every finished run, in the order they ran: game, source, frames, seconds, fps,
                  median_ms and slowest_frame (its frame and ms)
  slowest_frames  the first table: ms, frame, median_ms, game and source of each
  slowest_runs    the second table: each as in runs
  frames_timed    the frames the first table is drawn from
  failed          the runs that failed: game, source and reason (the source is "movies" if
                  ok-emu gave no SHA-1 for the game, so that its movies were not looked for)
  skipped_movies  movie and reason of each
  movies_left_out the number of movies of other cores
  interrupted     whether it was, and runs_to_go how many runs had not ended then
  exit_status     as below; with 2 there is no JSON

Exit status: 0 if every run finished, 1 if a run failed (the others still run), 2 for bad
arguments, an ok-emu that is no executable file, a missing ROM or movie directory, or nothing
to run (no ROM with the extensions, or with --sources movies no movie of one), and 130 if
interrupted (the report then holds the runs finished so far). The last line gives the findings
and the exit status.
"""

from __future__ import annotations

import argparse
import csv
import json
import os
import re
import statistics
import struct
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# The extensions of the cores' ROMs and the magic numbers of their input movies, by the core's
# directory under cores/ (as check-regression has them).
CORES = {
    "okfc": ((".nes",), b"OKFCMOVI"),
    "oksfc": ((".sfc", ".smc"), b"OKSFCMOV"),
    # Without .bin, which the core takes too: that may be a chip's firmware.
    "okmd": ((".md", ".gen", ".smd"), b"OKMDMOVI"),
}
ROM_SUFFIXES = tuple(s for suffixes, _ in CORES.values() for s in suffixes)
MOVIE_MAGICS = tuple(magic for _, magic in CORES.values())
DEFAULT_SUFFIXES = CORES["oksfc"][0]
# The line `ok-emu bench` prints once its runs have finished, e.g.
# "frames    : 3000 in 0.384 s (7805.2 fps)": its frames, wall seconds and fps.
FRAMES_LINE = re.compile(r"^frames\s*:\s*(\d+) in ([\d.]+) s \(([\d.]+) fps\)", re.MULTILINE)
# The line `ok-emu info` prints with a ROM's SHA-1, which the movies recorded on it name.
SHA1 = re.compile(r"^SHA-1\s*:\s*(\w+)$", re.MULTILINE)


@dataclass
class Run:
    """One ROM from power-on, or with one movie, as `ok-emu bench` measured it."""

    game: str
    source: str  # "power-on", or the movie's file name
    frames: list[tuple[int, float]]  # (frame number, wall time in ms), in order
    count: int  # the machine's frames, as bench reports them: at least len(frames)
    seconds: float  # the run's wall time, as bench reports it
    fps: float  # the frames a second over the run, as bench reports it

    def median(self) -> float:
        return statistics.median(ms for _, ms in self.frames)

    def as_dict(self) -> dict:
        frame, ms = max(self.frames, key=lambda f: f[1])
        return {
            "game": self.game,
            "source": self.source,
            "frames": self.count,
            "seconds": self.seconds,
            "fps": self.fps,
            "median_ms": round(self.median(), 6),
            "slowest_frame": {"frame": frame, "ms": ms},
        }


@dataclass
class SlowFrame:
    """One of the slowest frames of all the runs."""

    ms: float
    frame: int
    run: Run

    def as_dict(self) -> dict:
        return {
            "ms": self.ms,
            "frame": self.frame,
            "median_ms": round(self.run.median(), 6),
            "game": self.run.game,
            "source": self.run.source,
        }


def positive(text: str) -> int:
    n = int(text)
    if n < 1:
        raise argparse.ArgumentTypeError(f"{text} is not at least 1")
    return n


def run_ok_emu(cmd: list[str]) -> subprocess.CompletedProcess[str]:
    """Run ok-emu; if it cannot be started, the reason stands for its output."""
    try:
        return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, cwd=ROOT)
    except OSError as e:
        return subprocess.CompletedProcess(cmd, 126, stdout=str(e))


def movie_origin(path: Path) -> tuple[bytes, str] | None:
    """The magic of the core a movie was recorded with and the SHA-1 of its ROM, from its
    header: the magic, the u32 format version, the u32 length and the JSON header (ok-run's
    movie.rs). None if the file is no input movie of ok-emu."""
    with path.open("rb") as f:
        head = f.read(16)
        if len(head) < 16 or head[:8] not in MOVIE_MAGICS:
            return None
        (length,) = struct.unpack_from("<I", head, 12)
        try:
            return head[:8], json.loads(f.read(length))["rom_sha1"].lower()
        except (ValueError, KeyError):
            return None


def rom_sha1(ok_emu: Path, rom: Path) -> str | None:
    match = SHA1.search(run_ok_emu([str(ok_emu), "info", str(rom)]).stdout)
    return match[1].lower() if match else None


def source_name(movie: Path | None) -> str:
    return movie.name if movie is not None else "power-on"


def bench(ok_emu: Path, rom: Path, movie: Path | None, args: argparse.Namespace, log: Path) -> Run | str:
    """The run that `ok-emu bench` makes of a ROM, from power-on or with a movie; or why it
    did not finish, as the last line of its output."""
    log.unlink(missing_ok=True)
    cmd = [str(ok_emu), "bench", str(rom), "--repeat", str(args.repeat), "--frame-log", str(log)]
    if movie is not None:
        cmd += ["--play", str(movie)]
    elif args.frames is not None:
        cmd += ["--frames", str(args.frames)]
    proc = run_ok_emu(cmd)
    found = FRAMES_LINE.search(proc.stdout)
    if proc.returncode or found is None or not log.exists():
        lines = proc.stdout.strip().splitlines()
        return lines[-1] if lines else f"exit status {proc.returncode}"
    with log.open(newline="") as f:
        # The log has a tenth of a microsecond.
        frames = [(int(row["frame"]), round(float(row["us"]) / 1e3, 4)) for row in csv.DictReader(f)]
    return Run(rom.name, source_name(movie), frames, int(found[1]), float(found[2]), float(found[3]))


def tables(frames: list[SlowFrame], slow: list[Run], runs: list[Run]) -> list[str]:
    total = sum(len(run.frames) for run in runs)
    out = [f"slowest frames, of {total} frames in {len(runs)} runs:"]
    width = max(len(run.game) for run in runs)
    out.append(f"{'rank':>4} {'ms':>9} {'frame':>6} {'median ms':>10}  {'game':<{width}}  source")
    for rank, f in enumerate(frames, 1):
        out.append(
            f"{rank:>4} {f.ms:>9.3f} {f.frame:>6} {f.run.median():>10.3f}  {f.run.game:<{width}}  {f.run.source}"
        )
    out.append("slowest runs, by fps:")
    out.append(f"{'rank':>4} {'fps':>9} {'frames':>6} {'seconds':>8}  {'game':<{width}}  source")
    for rank, run in enumerate(slow, 1):
        out.append(
            f"{rank:>4} {run.fps:>9.1f} {run.count:>6} {run.seconds:>8.3f}  {run.game:<{width}}  {run.source}"
        )
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--top", type=positive, default=5, help="how many slowest frames and runs to list (default 5)")
    parser.add_argument(
        "--sources",
        choices=("both", "power-on", "movies"),
        default="both",
        help="runs from power-on, with movies, or both (default)",
    )
    parser.add_argument("--frames", type=positive, help="frames of each run from power-on (default: bench's 3000)")
    parser.add_argument(
        "--repeat", type=positive, default=1, help="runs of each game, keeping each frame's fastest time (default 1)"
    )
    parser.add_argument("--rom-path", type=Path, default=ROOT / "rom", help="directory of the ROMs (default rom/)")
    parser.add_argument(
        "--movie-path", type=Path, default=ROOT / "movie", help="directory of the .okmv movies (default movie/)"
    )
    parser.add_argument(
        "--ok-emu",
        type=Path,
        default=ROOT / "target" / "release" / "ok-emu",
        help="the ok-emu binary (default target/release/ok-emu)",
    )
    parser.add_argument(
        "--suffix",
        action="append",
        choices=ROM_SUFFIXES,
        metavar="EXT",
        help=f"only the ROMs with this extension, one of {', '.join(ROM_SUFFIXES)} (repeatable; "
        f"default {' and '.join(DEFAULT_SUFFIXES)})",
    )
    parser.add_argument(
        "--json", action="store_true", help="print every run and the tables as JSON, and the last line to stderr"
    )
    args = parser.parse_args()
    # ok-emu runs in ROOT, where a path relative to the caller's directory names another file.
    args.ok_emu, args.rom_path, args.movie_path = (
        path.resolve() for path in (args.ok_emu, args.rom_path, args.movie_path)
    )
    suffixes = tuple(args.suffix or DEFAULT_SUFFIXES)

    def finish(findings: str, status: int) -> int:
        # After what stdout holds, also where both go to the same file.
        sys.stdout.flush()
        print(f"slowest-frames: {findings}; exit status {status}", file=sys.stderr if args.json else sys.stdout)
        return status

    def fail(findings: str) -> int:
        return finish(findings, 2)

    if not (args.ok_emu.is_file() and os.access(args.ok_emu, os.X_OK)):
        return fail(f"{args.ok_emu} is not an executable file (build it with cargo build --release)")
    if not args.rom_path.is_dir():
        return fail(f"{args.rom_path} is not a directory")
    roms = sorted(p for p in args.rom_path.iterdir() if p.is_file() and p.suffix.lower() in suffixes)
    if not roms:
        return fail(f"no ROM with the extension {' or '.join(suffixes)} in {args.rom_path}")
    movies: dict[str, list[Path]] = {}
    skipped: list[tuple[str, str]] = []  # a movie's file name, and why
    left_out = 0  # movies of cores with none of the extensions
    if args.sources != "power-on":
        if not args.movie_path.is_dir():
            return fail(f"{args.movie_path} is not a directory")
        magics = [magic for core_suffixes, magic in CORES.values() if set(core_suffixes) & set(suffixes)]
        for path in sorted(args.movie_path.glob("*.okmv")):
            origin = movie_origin(path)
            if origin is None:
                skipped.append((path.name, "not an input movie of ok-emu"))
            elif origin[0] not in magics:
                left_out += 1
            else:
                movies.setdefault(origin[1], []).append(path)

    runs: list[Run] = []
    planned: list[tuple[Path, Path | None]] = []  # a ROM, and its movie or None from power-on
    failed: list[tuple[str, str, str]] = []  # the game, the source, and why
    ended = 0
    interrupted = False

    def failure(game: str, source: str, why: str) -> None:
        failed.append((game, source, why))
        print(f"{game} | {source}: FAILED: {why}", file=sys.stderr)

    with tempfile.TemporaryDirectory() as tmp:
        log = Path(tmp) / "frames.csv"
        try:
            # Which movies have a ROM is known before the first run, so that an interrupted
            # report tells those without one from those whose turn had not come.
            named: set[str] = set()
            for rom in roms:
                if args.sources != "movies":
                    planned.append((rom, None))
                if not movies:
                    continue
                sha = rom_sha1(args.ok_emu, rom)
                if sha is None:
                    failure(rom.name, "movies", "ok-emu info printed no SHA-1")
                    continue
                named.add(sha)
                planned += [(rom, movie) for movie in movies.get(sha, [])]
            for sha, sha_movies in movies.items():
                if sha not in named:
                    why = f"ok-emu info gives its SHA-1 for no {' or '.join(suffixes)} ROM in {args.rom_path}"
                    skipped += [(m.name, why) for m in sha_movies]
            for rom, movie in planned:
                result = bench(args.ok_emu, rom, movie, args, log)
                ended += 1
                if isinstance(result, str):
                    failure(rom.name, source_name(movie), result)
                else:
                    runs.append(result)
        except KeyboardInterrupt:
            interrupted = True

    for name, why in skipped:
        print(f"skipped {name}: {why}", file=sys.stderr)
    to_go = len(planned) - ended
    status = 130 if interrupted else 1 if failed else 0 if runs else 2
    frames = [SlowFrame(ms, n, run) for run in runs for n, ms in run.frames]
    slowest_frames = sorted(frames, key=lambda f: -f.ms)[: args.top]
    slowest_runs = sorted(runs, key=lambda run: run.fps)[: args.top]
    if args.json and status != 2:
        report = {
            "runs": [run.as_dict() for run in runs],
            "slowest_frames": [f.as_dict() for f in slowest_frames],
            "slowest_runs": [run.as_dict() for run in slowest_runs],
            "frames_timed": len(frames),
            "failed": [{"game": game, "source": source, "reason": why} for game, source, why in failed],
            "skipped_movies": [{"movie": name, "reason": why} for name, why in skipped],
            "movies_left_out": left_out,
            "interrupted": interrupted,
            "runs_to_go": to_go,
            "exit_status": status,
        }
        print(json.dumps(report, indent=2))
    elif runs:
        print("\n".join(tables(slowest_frames, slowest_runs, runs)))

    counts = f"{len(failed)} failed, {len(skipped)} movies skipped"
    if left_out:
        counts += f", {left_out} movies of other cores left out"
    if interrupted:
        counts += f", interrupted with {to_go} runs to go"
    if not runs:
        return finish(f"no run finished, {counts}", status)
    top, slow = slowest_frames[0], slowest_runs[0]
    return finish(
        f"top frame {top.ms:.3f} ms ({top.run.game}, {top.run.source}, frame {top.frame}); "
        f"slowest run {slow.fps:.1f} fps ({slow.game}, {slow.source}); "
        f"{len(runs)} runs finished, {counts}",
        status,
    )


if __name__ == "__main__":
    raise SystemExit(main())
