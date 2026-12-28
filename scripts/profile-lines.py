#!/usr/bin/env python3
"""List the source lines and inlined functions in which a `perf record` found the time to go.

Usage:
    profile-lines.py [--symbol PART] [--total X] [--top N] [--callers N] [--event NAME] DATA

`perf report` stops at the functions of the build, into which most others were inlined: this
splits them up. It reads DATA, recorded with or without --call-graph, in 3 s and 1 GB of memory.

The report has the share of each binary (compiled guest code is in memfd:<core>-jit-code), and
two tables of the --top (30) largest shares in the build:
  * functions: the innermost one of our source, inlined or not, and the function of the build
    that holds it, which is the symbol that perf report names;
  * lines: the innermost one of our source, and the --callers (2) that it was inlined into. A
    line `?` is code that the compiler gives no line.
Code of the standard library and of other crates counts for our line that it was inlined into. The
shares are of all samples in DATA, weighted by their periods, as those of perf report.

  --symbol PART  only the functions of the build with PART in their names
  --total X      give parts of X in place of percent: with a frame's instructions divided by the
                 words that it writes, each line's instructions a word
  --event NAME   which event, if DATA has several

The build is the program with the most samples. If another one took its place since, the copy that
perf record keeps in ~/.debug serves.

Exit status: 0 with a report, 2 without one: for bad arguments, a DATA that perf cannot read, a
build that is gone or has no line tables, or no samples in what was asked for. The last line gives
the findings and the exit status.
"""

from __future__ import annotations

import argparse
import re
import subprocess
from collections import Counter
from pathlib import Path

# "    200003 cycles:u:      7f5c20c4c7de (/path/of/binary+0x247de)": period, event, address, and
# the binary with the offset in its file, which perf leaves out where it knows none.
SAMPLE = re.compile(r"^\s*(\d+)\s+(\S+):\s+[0-9a-f]+ \((.*?)(?:\+0x([0-9a-f]+))?\)$")
# "  LOAD  0x3fce20 0x00000000003fde20 0x00000000003fde20 0x122b450 ...": offset, address, size.
LOAD = re.compile(r"^\s*LOAD\s+0x(\w+)\s+0x(\w+)\s+0x\w+\s+0x(\w+)", re.MULTILINE)
# Sources that are not ours: the standard library's and those of other crates.
FOREIGN = re.compile(r"^\?\?|/rustc/|/\.rustup/|/\.cargo/|^library/")


class Stop(Exception):
    """Why there is no report."""


def output_of(*cmd: str, given: str = "") -> str:
    """What a command prints. It never waits for the terminal, as addr2line does that is given no
    address."""
    try:
        done = subprocess.run(cmd, input=given, capture_output=True, text=True, errors="replace")
    except OSError as e:
        raise Stop(f"{cmd[0]} does not start: {e}") from e
    if done.returncode:
        why = done.stderr.strip()[-300:] or f"status {done.returncode} (-9: killed, as when memory runs out)"
        raise Stop(f"{' '.join(cmd[:2])} failed: {why}")
    return done.stdout


def build_id(path: str) -> str:
    found = re.search(r"Build ID: (\w+)", output_of("readelf", "-n", path))
    return found[1] if found else ""


def recorded_build(data: str, binaries: Counter[str]) -> tuple[str, str]:
    """The path in DATA of the program with the most samples, and a file that still is that build:
    the one there, or the copy that perf record keeps."""
    programs = [p for p, _ in binaries.most_common() if p.startswith("/") and not re.search(r"^/memfd:|\.so\b", p)]
    if not programs:
        raise Stop(f"{data} has no samples in a program's own code")
    path = programs[0]
    listed = [line.strip().split(" ", 1) for line in output_of("perf", "buildid-list", "-i", data).splitlines()]
    wanted = next((i for i, *p in listed if p == [path]), "")
    kept = Path.home() / ".debug/.build-id" / wanted[:2] / wanted[2:] / "elf"
    for file in (path, str(kept)):
        if wanted and Path(file).is_file() and build_id(file) == wanted:
            return path, file
    raise Stop(f"{path} is no longer the build that {data} was recorded with, nor is there a copy of it in ~/.debug")


def places(build: str, offsets: set[int]) -> dict[int, list[tuple[str, str]]]:
    """For each offset in the build's file, the functions there, the innermost inlined one first,
    each with its source line."""
    segments = [[int(n, 16) for n in m] for m in LOAD.findall(output_of("readelf", "-lW", build))]
    at = {}
    for offset in offsets:
        for start, address, size in segments:
            if start <= offset < start + size:
                at[address + offset - start] = offset
    if not at:
        return {}
    found: dict[int, list[tuple[str, str]]] = {}
    lines = output_of("addr2line", "-a", "-i", "-f", "-C", "-e", build, given="\n".join(map(hex, at))).splitlines()
    i = 0
    while i < len(lines):
        if re.fullmatch(r"0x[0-9a-f]{16}", lines[i]):
            frames = found[at[int(lines[i], 16)]] = []
            i += 1
        else:
            frames.append((re.sub(r"::h[0-9a-f]{16}$", "", lines[i]), lines[i + 1].split(" (discriminator")[0]))
            i += 2
    return found


def short(function: str) -> str:
    """A function's name without its path and types, and a closure's with the function it is in."""
    while (less := re.sub(r"<[^<>]*>", "", function)) != function:
        function = less
    parts = [p for p in function.split("::") if p] or [function]
    named = [i for i, p in enumerate(parts) if not p.startswith("{{")]
    return "::".join(parts[named[-1] if named else 0 :])


def file_of(line: str) -> str:
    """A source line's file from its crate on, without the src/, and its line number."""
    return re.sub(r"^.*?([^/]+)/src/(?!.*/src/)", r"\1/", line)


def report(args: argparse.Namespace) -> str:
    """Prints the tables, and returns the findings."""
    # Without --no-inline, perf looks up what was inlined at each address of each call chain, which
    # takes it a hundred times as long.
    fields = "event,period,ip,dso,dsoff"
    script = output_of("perf", "script", "-i", args.data, "--no-inline", "-G", "-F", fields)
    samples = [m.groups() for line in script.splitlines() if (m := SAMPLE.match(line))]
    if not samples:
        raise Stop(f"{args.data} has no samples")
    events = sorted({s[1] for s in samples})
    event = args.event or events[0]
    if event not in events or not args.event and len(events) > 1:
        raise Stop(f"{args.data} has the events {', '.join(events)}: --event takes one of them")
    samples = [s for s in samples if s[1] == event]

    binaries: Counter[str] = Counter()
    for period, _, binary, _ in samples:
        binaries[binary] += int(period)
    count = sum(binaries.values())
    path, build = recorded_build(args.data, binaries)
    hits: Counter[int] = Counter()
    for period, _, binary, offset in samples:
        if binary == path and offset:
            hits[int(offset, 16)] += int(period)

    symbols: Counter[str] = Counter()
    functions: Counter[str] = Counter()
    lines: Counter[str] = Counter()
    found = places(build, set(hits))
    unknown = sum(hits[o] for o, frames in found.items() if all(line.startswith("??") for _, line in frames))
    if unknown > sum(hits.values()) / 2:
        raise Stop(
            f"addr2line finds no source lines for {100 * unknown / count:.0f}% of the samples: {build} "
            "has no line tables, or there was not enough memory to read them"
        )
    for offset, frames in found.items():
        symbol = frames[-1][0]
        symbols[symbol] += hits[offset]
        if args.symbol not in symbol:
            continue
        ours = [f for f in frames if not FOREIGN.search(f[1])] or frames[-1:]
        function, line = ours[0]
        inside = "" if function == symbol else f"  in {short(symbol)}"
        functions[f"{file_of(line).rsplit(':', 1)[0]}  {short(function)}{inside}"] += hits[offset]
        callers = [f" < {short(f)}:{at.rsplit(':', 1)[1]}" for f, at in ours[1 : 1 + args.callers]]
        lines[f"{file_of(line)}  {short(function)}{''.join(callers)}"] += hits[offset]
    if not lines:
        print("functions of the build with the most samples")
        for symbol, n in symbols.most_common(args.top):
            print(f"{100 * n / count:9.2f}%  {symbol}")
        raise Stop(f"none of the {len(symbols)} functions of the build with samples has {args.symbol!r} in its name")

    whole, unit = (100, "%") if args.total is None else (args.total, "")
    print("binaries")
    for name, n in binaries.most_common(6):
        print(f"{whole * n / count:9.2f}{unit}  {name}")
    for title, table in (("functions", functions), ("lines", lines)):
        print(f"\n{title}")
        for name, n in table.most_common(args.top):
            print(f"{whole * n / count:9.2f}{unit}  {name}")
        if rest := sum(n for _, n in table.most_common()[args.top :]):
            print(f"{whole * rest / count:9.2f}{unit}  {len(table) - args.top} more")

    stats = output_of("perf", "report", "--stats", "--stdio", "-i", args.data)
    throttled = re.search(r"\bTHROTTLE events:\s+(\d+)", stats)
    findings = f"{len(samples)} samples of {count / 1e6:.1f}M {event}, "
    if throttled:
        findings += f"sampling stopped {throttled[1]} times as too frequent (a longer -c loses nothing), "
    named = f"functions named {args.symbol!r}" if args.symbol else "the build"
    return findings + f"{100 * sum(lines.values()) / count:.1f}% in {named}"


def positive(text: str) -> int:
    if (n := int(text)) < 1:
        raise argparse.ArgumentTypeError(f"{text} is not at least 1")
    return n


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("data", metavar="DATA")
    parser.add_argument("--symbol", metavar="PART", default="")
    parser.add_argument("--total", metavar="X", type=float)
    parser.add_argument("--top", metavar="N", type=positive, default=30)
    parser.add_argument("--callers", metavar="N", type=int, default=2)
    parser.add_argument("--event", metavar="NAME")
    try:
        found, status = report(parser.parse_args()), 0
    except Stop as e:
        found, status = str(e), 2
    print(f"\nprofile-lines: {found}; exit status {status}")
    return status


if __name__ == "__main__":
    raise SystemExit(main())
