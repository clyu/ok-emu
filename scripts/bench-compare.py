#!/usr/bin/env python3
"""Compare the emulation speed of two ok-emu builds over every ROM in a directory.

Usage:
    bench-compare.py --old OLD_OK_EMU --new NEW_OK_EMU --rom-path DIR
                     [--suffix EXT ...] [--repeat N] [--threshold PERCENT] [--quiet]

Each ROM (a file directly in DIR with an extension in ROM_SUFFIXES, those of the cores' ROMs,
or in those that --suffix gives, such as .sfc and .smc for one core's) is benchmarked with
`ok-emu bench ROM` under `perf stat`, which counts the CPU cycles that ok-emu spends in user
space and in the kernel, and its instructions and mispredicted branches in user space. The builds take turns, one run at a time and N runs
each, and each keeps its run with the fewest cycles. The report lists those cycle counts,
their change, split into the parts from user space and from the kernel (in percent of the old
build's cycles, so that the parts add up), and the change in instructions and in mispredicted
branches. It marks the ROMs whose new build takes more cycles by more than the threshold as
possible regressions, and as busy those measured while other programs kept the machine so
busy that they shared ok-emu's core. Its last row gives the geometric mean of the changes in
cycles, instructions and mispredictions and the plain mean of the parts.
With --quiet it prints the report alone, without the builds, the number of ROMs and a line
of progress per ROM.

It exits with status 1 if the new build fails on a ROM that the old one runs (the ROM's row
gives the error), with status 2 if no ROM ran with both builds or an argument is wrong, and
with status 130 if it is interrupted (the report then holds the ROMs measured so far).
ROMs marked as slower leave the status at 0; the report's last line counts them, "N of M ROMs
take more cycles by more than T%", M being the ROMs that ran with both builds, and then those
marked busy, "K ROMs measured while other programs kept ...". It ends with
the exit status, and the reason when that is not 0, for a reader that keeps only the end of
the output or pipes it: without it a run in which the new build failed would end like one
without a regression, and a pipeline's status is its last command's.

Why it runs this way:
  * Wall time grows whenever another program takes ok-emu's CPU for a while and when a laptop
    lowers its clock as it heats up. Cycles leave out the time ok-emu waits for the CPU, and as
    cycles rather than seconds they hardly depend on the clock.
  * The kernel does part of ok-emu's work: bank switches that rebuild a fastmem window call
    mmap, and the JIT's fastmem accesses fault into a signal handler.
  * Cycles still grow while another program runs on the other hardware thread of the same
    core, which shares the core with ok-emu: a busy loop there doubled them, while one on ok-emu's
    own CPU or on another core changed them by 1% at most. Such load comes and goes, so each
    build keeps its run with the fewest cycles, which the load disturbed least, and the builds
    take turns so that lasting load falls on both alike. The scheduler gives programs cores of
    their own while some are idle: on a laptop with 4 cores of 2 hardware threads, ok-emu's
    fewest cycles stayed the same beside 3 busy loops, and beside 4 most runs took twice as
    many. Load that lasts as long as a ROM's runs, such as other ok-emu instances or a build,
    leaves no run undisturbed, so each run also measures how many hardware threads other
    programs kept busy meanwhile (the CPU time /proc/stat counts, less that of perf and ok-emu,
    over the run's wall time), and the ROMs where that came to as many as there are cores for
    a run kept are marked busy.
  * Instructions in user space do not change with load at all (those in the kernel do): they
    repeat to within 0.01% from run to run, so a change in them is work that one build does
    and the other does not. They leave out what makes the same instructions slower or faster,
    such as cache misses, branch mispredictions and code alignment, and some of that depends
    on where the code lies, which a change anywhere moves for all the code after it and ASLR
    moves again on every run. After a change to a mapper that it does not use, Super Mario
    Bros. 3 took 3% more cycles for the same instructions in 3 of 8 runs of the new build and
    in none of the old: a loop exit in `Ppu::a12_irq_time`, which only a long branch history
    predicts, went from predicted to mispredicted, 850K times in 3000 frames. Hence the count
    of mispredicted branches; other such effects show in cycles alone (Super Mario Bros. took
    2% fewer cycles with one build than with another, for the same instructions and as many
    mispredictions).
  * Each run is a process of its own, so the counts include starting ok-emu and loading the ROM,
    some 25M cycles, half of them in the kernel: 1-3% of what a game's 3000 frames take.

Even so, cycle counts vary by a percent or two. perf has to be installed and allowed to count
the user-space and kernel events of one's own processes (kernel.perf_event_paranoid at most
1). `ok-emu bench` neither reads nor writes save files, cheats or states.

Every build replaces target/release/ok-emu.
"""

from __future__ import annotations

import argparse
import math
import os
import re
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

# The line `ok-emu bench` prints once its runs have finished, e.g.
# "frames    : 3000 in 0.384 s (7805.2 fps)": without it, they did not finish.
FRAMES_LINE = re.compile(r"^frames\s*:\s*\d+ in ", re.MULTILINE)
EVENTS = ("cycles:u", "cycles:k", "instructions:u", "branch-misses:u")
# The extensions of the cores' ROMs (`extensions` of each core's machine), as check-regression
# has.
ROM_SUFFIXES = (".nes", ".sfc", ".smc", ".md", ".gen", ".smd")


@dataclass
class Counts:
    user: int  # cycles in user space
    kernel: int  # cycles in the kernel
    instructions: int  # in user space
    mispredictions: int  # branches mispredicted in user space
    # Hardware threads that other programs kept busy during the run, on average.
    others: float = 0.0

    @property
    def cycles(self) -> int:
        return self.user + self.kernel


def perf_stat(cmd: list[str], log: Path) -> tuple[subprocess.CompletedProcess[str], Counts | None]:
    """Run cmd under `perf stat`; return it and its counts, if perf wrote them."""
    perf = ["perf", "stat", "--field-separator=,", f"--event={','.join(EVENTS)}"]
    # The counts of an earlier run must not pass for those of one that perf did not count.
    log.unlink(missing_ok=True)
    proc = subprocess.run(
        perf + [f"--output={log}", "--", *cmd],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    counts: dict[str, int] = {}
    text = log.read_text() if log.exists() else ""
    for line in text.splitlines():
        # value,unit,event,...; the value is "<not counted>" or "<not supported>" when perf has
        # none. On CPUs with two kinds of cores, the event comes once per kind of core, as
        # e.g. "cpu_core/cycles:u/".
        fields = line.split(",")
        if line.startswith("#") or len(fields) < 3 or not fields[0].isdigit():
            continue
        for event in EVENTS:
            if event in fields[2]:
                counts[event] = counts.get(event, 0) + int(fields[0])
    if not all(event in counts for event in EVENTS):
        return proc, None
    return proc, Counts(*(counts[event] for event in EVENTS))


def busy_seconds() -> float:
    """The CPU time that all hardware threads have spent busy, from /proc/stat."""
    with open("/proc/stat") as f:
        # cpu user nice system idle iowait irq softirq steal ...; guest time is in user's.
        user, nice, system, _, _, irq, softirq, steal = map(int, f.readline().split()[1:9])
    return (user + nice + system + irq + softirq + steal) / os.sysconf("SC_CLK_TCK")


def children_seconds() -> float:
    """The CPU time of this process's children that have ended: perf and ok-emu."""
    t = os.times()
    return t.children_user + t.children_system


def cores() -> int:
    """The number of CPU cores, each shared by its hardware threads."""
    lists = Path("/sys/devices/system/cpu").glob("cpu[0-9]*/topology/thread_siblings_list")
    return len({p.read_text().strip() for p in lists}) or os.cpu_count() or 1


def bench(ok_emu: Path, rom: Path, log: Path) -> Counts | str:
    """Count one run of `ok-emu bench`; return the counts, or why there are none."""
    start, busy, own = time.monotonic(), busy_seconds(), children_seconds()
    try:
        proc, counts = perf_stat([str(ok_emu), "bench", str(rom)], log)
    except OSError as e:
        return str(e)
    others = busy_seconds() - busy - (children_seconds() - own)
    others /= time.monotonic() - start
    if proc.returncode != 0 or FRAMES_LINE.search(proc.stdout) is None:
        lines = proc.stdout.strip().splitlines()
        return lines[-1] if lines else f"exit status {proc.returncode}"
    if counts is None:
        return f"perf counted no {' or '.join(EVENTS)}"
    counts.others = others
    return counts


@dataclass
class Result:
    """The run of one build on one ROM with the fewest cycles, or why a run failed."""

    best: Counts | None = None
    error: str | None = None

    def add(self, run: Counts | str) -> None:
        if isinstance(run, str):
            self.error = run
        elif self.best is None or run.cycles < self.best.cycles:
            self.best = run

    def text(self) -> str:
        return f"{self.best.cycles / 1e6:.1f}" if self.best and not self.error else "error"


@dataclass
class Change:
    """How the new build's counts differ from the old one's, as fractions."""

    cycles: float  # new / old - 1
    user: float  # the part of `cycles` from user space: change in user cycles / old cycles
    kernel: float  # the part from the kernel, so that user + kernel == cycles
    instructions: float  # new / old - 1
    mispredictions: float  # new / old - 1

    def columns(self) -> tuple[float, float, float, float, float]:
        return (self.cycles, self.user, self.kernel, self.instructions, self.mispredictions)


COLUMNS = ("cycles", "user", "kernel", "insns", "mispred")


def change(old: Result, new: Result) -> Change | None:
    if old.error or new.error or old.best is None or new.best is None:
        return None
    o, n = old.best, new.best
    return Change(
        cycles=n.cycles / o.cycles - 1,
        user=(n.user - o.user) / o.cycles,
        kernel=(n.kernel - o.kernel) / o.cycles,
        instructions=n.instructions / o.instructions - 1,
        mispredictions=n.mispredictions / o.mispredictions - 1,
    )


def percent(fraction: float) -> str:
    return f"{fraction * 100:>+7.2f}%"


def report(
    rows: list[tuple[str, Result, Result]],
    threshold: float,
    cores: int,
    interrupted: bool = False,
) -> int:
    """Print the report and return the exit status, which its last line gives too: 1 if the
    new build failed on ROMs where the old one ran, 2 if no ROM ran with both builds, 130 if
    the run was interrupted (the rows are then the ROMs measured so far), else 0. A ROM is
    marked busy when, during a run it keeps, other programs kept as many hardware threads
    busy as there are `cores`."""
    color = sys.stdout.isatty() and "NO_COLOR" not in os.environ
    red, green, reset = ("\033[1;31m", "\033[32m", "\033[0m") if color else ("", "", "")
    width = max([len("ROM")] + [len(name) for name, _, _ in rows])
    head = f"{'ROM':<{width}}  {'old Mcycles':>11}  {'new Mcycles':>11}"
    print(head + "".join(f"  {name:>8}" for name in COLUMNS))
    changes = []
    regressions = busy = 0
    for name, old, new in rows:
        line = f"{name:<{width}}  {old.text():>11}  {new.text():>11}"
        c = change(old, new)
        if c is None:
            sides = (("old", old), ("new", new))
            errors = "; ".join(f"{which}: {r.error}" for which, r in sides if r.error)
            print(f"{red}{line}  {errors}{reset}")
            continue
        changes.append(c)
        line += "".join(f"  {percent(x)}" for x in c.columns())
        marks = []
        if c.cycles > threshold / 100:
            regressions += 1
            marks.append("regression?")
        assert old.best and new.best
        others = max(old.best.others, new.best.others)
        if others > cores - 0.5:
            busy += 1
            marks.append(f"busy: {others:.1f} other threads")
        if marks:
            line += f"  <- {', '.join(marks)}"
        if c.cycles > threshold / 100:
            print(f"{red}{line}{reset}")
        elif c.cycles < -threshold / 100:
            print(f"{green}{line}{reset}")
        else:
            print(line)
    if changes:

        def geometric(xs: list[float]) -> float:
            return math.exp(sum(math.log1p(x) for x in xs) / len(xs)) - 1

        means = (
            geometric([c.cycles for c in changes]),
            sum(c.user for c in changes) / len(changes),
            sum(c.kernel for c in changes) / len(changes),
            geometric([c.instructions for c in changes]),
            geometric([c.mispredictions for c in changes]),
        )
        label = f"{'mean':<{width}}  {'':>11}  {'':>11}"
        print(label + "".join(f"  {percent(x)}" for x in means))
    # A ROM that only the new build runs, such as one of a newly supported mapper, and one
    # that neither runs are no failures of the new build.
    new_fails = sum(1 for _, old, new in rows if new.error and not old.error)
    if new_fails:
        roms = f"{new_fails} ROM{'s' if new_fails > 1 else ''}"
        failure = f"NEW BUILD FAILS on {roms} that the old build runs"
    elif not changes:
        failure = "no ROM ran with both builds, so their speed was not compared"
    else:
        failure = ""
    if failure:
        print(f"{red}{failure}{reset}")
    status = 1 if new_fails else 0 if changes else 2
    if interrupted:
        status, failure = 130, "interrupted: only the ROMs measured so far"
    if regressions:
        print(
            "(insns repeat to within 0.01% from run to run, so a change there is more work, or the"
            " same work compiled into more instructions: the counters of `ok-emu bench`, which a"
            " dev build (`cargo build`) keeps and counts the same with, tell the two apart. More"
            " work shows in a dev build too, where a change can be tried and rebuilt; more"
            " instructions for the same work show only in release builds such as these, as dev"
            " inlines differently. The same work also takes more or fewer cycles where its code"
            " lies elsewhere, which any change moves and ASLR moves on every run: that changes how"
            " well branches are predicted (mispred), among others, and as a rebuild moves the code"
            " again, only these two binaries show it.)"
        )
    variance = "; cycle counts vary by a percent or two" if regressions else ""
    if busy:
        roms, them = (f"{busy} ROMs", "them") if busy > 1 else ("1 ROM", "it")
        variance += (
            f"; {roms} measured while other programs kept as many hardware threads busy as"
            f" there are cores ({cores}), enough for one to share ok-emu's core, which doubles its"
            f" cycles (marked busy): measure {them} again on a quiet machine"
        )
    why = f"; {failure}" if failure else ""
    print(f"{regressions} of {len(changes)} ROMs take more cycles by more than {threshold:g}%"
          f"{variance}{why}; exit status {status}")
    return status


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Compare the emulation speed of two ok-emu builds over the ROMs in a directory."
    )
    parser.add_argument("--old", type=Path, required=True, help="ok-emu binary to compare against")
    parser.add_argument("--new", type=Path, required=True, help="ok-emu binary under test")
    parser.add_argument("--rom-path", type=Path, required=True, help="directory of ROM files")
    parser.add_argument(
        "--suffix",
        action="append",
        choices=ROM_SUFFIXES,
        metavar="EXT",
        help=f"only the ROMs with this extension, one of {', '.join(ROM_SUFFIXES)} (repeatable)",
    )
    parser.add_argument(
        "--repeat", type=int, default=5, help="runs per build and ROM, one at a time (default 5)"
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=3.0,
        help="mark ROMs that take more cycles by more than this many percent (default 3)",
    )
    parser.add_argument(
        "--quiet", action="store_true", help="print the report only, without header and progress"
    )
    args = parser.parse_args()

    for which in ("old", "new"):
        path = getattr(args, which)
        if not (path.is_file() and os.access(path, os.X_OK)):
            parser.error(f"--{which}: {path} is not an executable file")
    if not args.rom_path.is_dir():
        parser.error(f"--rom-path: {args.rom_path} is not a directory")
    if args.repeat < 1:
        parser.error("--repeat must be at least 1")
    suffixes = tuple(args.suffix or ROM_SUFFIXES)
    roms = [p for p in args.rom_path.iterdir() if p.is_file() and p.suffix.lower() in suffixes]
    roms.sort(key=lambda p: p.name.lower())
    if not roms:
        parser.error(f"--rom-path: no {'/'.join(suffixes)} files in {args.rom_path}")

    with tempfile.TemporaryDirectory(prefix="bench-compare-") as tmp:
        log = Path(tmp) / "perf.csv"
        # Find out now rather than once for every ROM when perf cannot count here.
        try:
            proc, counts = perf_stat(["true"], log)
        except OSError as e:
            parser.error(f"cannot run perf: {e}")
        if counts is None:
            lines = proc.stdout.strip().splitlines()
            why = lines[-1] if lines else f"no {' or '.join(EVENTS)}"
            parser.error(
                "perf stat cannot count cycles in user space and the kernel"
                f" (kernel.perf_event_paranoid must be at most 1): {why}"
            )

        if not args.quiet:
            print(f"old: {args.old}")
            print(f"new: {args.new}")
            print(f"{len(roms)} ROMs, fewest cycles of {args.repeat} runs per build")
            print(flush=True)

        rows: list[tuple[str, Result, Result]] = []
        try:
            for i, rom in enumerate(roms, 1):
                old, new = Result(), Result()
                for turn in range(args.repeat):
                    # Alternate which build goes first: the second run of a turn took about
                    # 0.2% more cycles even when both were the same build.
                    builds = [(args.old, old), (args.new, new)]
                    for ok_emu, result in builds if turn % 2 == 0 else reversed(builds):
                        # A build that failed on this ROM fails again: emulation is
                        # deterministic.
                        if result.error is None:
                            result.add(bench(ok_emu, rom, log))
                c = change(old, new)
                shown = f" Mcycles ({percent(c.cycles).strip()} cycles)" if c else ""
                progress = f"[{i}/{len(roms)}] {rom.name}: old {old.text()}, new {new.text()}"
                if not args.quiet:
                    print(f"{progress}{shown}", file=sys.stderr)
                rows.append((rom.name, old, new))
        except KeyboardInterrupt:
            print("interrupted; ROMs measured so far:", file=sys.stderr)
            if rows:
                if not args.quiet:
                    print()
                report(rows, args.threshold, cores(), interrupted=True)
            return 130
    if not args.quiet:
        print()
    return report(rows, args.threshold, cores())


if __name__ == "__main__":
    sys.exit(main())
