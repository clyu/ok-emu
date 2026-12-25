#!/usr/bin/env python3
"""Run the full check once, keep each step's whole output and print a summary.

Usage:
    full-check.py [--steps STEP,...] [--workspace] [--log-dir DIR] [-- CARGO_TEST_ARGS...]

The steps, all but `test` by default (`--steps fmt,clippy,clippy-release,test-dev`):
  fmt             cargo fmt --all --check
  clippy          cargo clippy --workspace --all-targets -- -D warnings
  clippy-release  cargo clippy --profile quick --workspace --all-targets -- -D warnings
  test            cargo test --release --no-fail-fast -p PACKAGE... -- --show-output
  test-dev        cargo test --no-fail-fast -p PACKAGE... -- --show-output
A test step has cargo build the tests and runs several of the test binaries at once.
The test steps test the packages that the working tree's changes against HEAD (untracked
files included) can reach: those holding a changed file and those that depend on them, tests
included. A change to a workspace file (Cargo.toml, Cargo.lock, .cargo/ and the like) or to
a file under crates/ or cores/ outside every package (test ROMs) reaches them all, as does
`--workspace`, and so does a tree without changes, which tests HEAD. Changes elsewhere
(scripts/, documents) reach none, and the test steps then do not run. A line before the
steps names the changed packages and counts those tested.
Arguments after `--` take the place of the packages in both test steps, to run some of the
tests the same way, one binary after the other, by cargo:
`full-check.py --steps test-dev -- -p okfc-jit --test differential h3001`.
When fmt or a clippy step fails, the test steps after it do not run; `--steps test-dev` runs
them regardless.

Each step's output goes whole to DIR/<step>.log (target/full-check/ by default, overwritten
by the next run). The summary gives every step's result and time, the compiler's errors and
warnings, the files rustfmt would change, each failed test with its output (the panic
message, a proptest's minimal input), test binaries that crashed, and the tests that printed
"skipping". It exits with status 1 if a step failed. The last line gives the steps that
failed, those that did not run, how many packages the tests covered and the exit status
again, for a reader that keeps only the end of the output or pipes it: the failures'
details come after the steps' results, and a pipeline's status is its last command's.

It also compares the working tree (every file git does not ignore, except patches/, which no
step reads) as it was when the check started with the tree at its end. If a file changed in
between, the results cover neither version: the summary names the files, says to run the check
again, and the exit status is 1 even when every step passed.

Why it runs this way:
  * The tests take minutes. Run by hand through grep, tail or head, they showed too little
    (only counts, or a line that matched without the message under it), and were run again,
    in the same command or in the next turn, to see what the filter had left out.
  * fmt and the clippy steps all run even when another fails, and so do test and test-dev, so
    that one run shows everything to fix. A formatting diff used to stop the chain after a
    second, and clippy's warnings then came only in the next run.
  * The tests do not run after fmt or a clippy step failed. Fixing what those report
    changes the tree, and the whole check ran again after it every time, even when
    `cargo fmt --all` alone had made the change: the minutes the tests had taken in the
    first run were lost.
  * libtest captures what passing tests print, so a test that returns early because its ROMs
    or a Vulkan device are missing ("skipping: ...") looks like one that checked something.
    --show-output keeps that output in the log, from which the summary lists them.
  * Files edited while a step runs end up in some steps and not in others, and the results
    then read as the check of a tree that never existed. The changed files are named so that
    the reader can tell an edit that matters from one that does not (a document), at the cost
    of running again after the second kind too.
  * The tests run in the dev profile, whose overflow checks and debug assertions catch what a
    run in release would: an integer overflow that panics there wraps in release, and a test
    can pass in release that fails in dev (two of okfc-core's did; none has failed only in
    release). Building them in release, as ok-emu is built to be played (thin LTO and one
    codegen unit, which every test binary repeats when it links), took 9.5 minutes after a
    change to okfc-core, and running them 2.3 minutes: `--steps test` still does. What
    release does compile differently, the code under `cfg(not(debug_assertions))` (okfc-core's
    counters), clippy-release checks, with the quick profile, which has release's
    configuration and needs no code generated. ok-emu as played is checked by
    scripts/check-regression.py, which compares its release build on every ROM and movie.
  * The cores' packages do not depend on each other, and a change to oksfc's alone reached
    the tests of okfc's packages only to run them: 115 s of the 137 s that the tests took in
    release, 174 s of 204 in dev. Cargo links and runs the tests of the packages it is given,
    and builds what those depend on, so the tests of the packages a change reaches are those
    whose results it can change. clippy runs on the whole workspace: cargo checks again only
    the packages a change reaches, which takes seconds.
  * clippy-release repeats the warnings of clippy for code both configurations compile; its
    summary leaves those out and gives only how many there were. The two do not run at the
    same time, which would save some 10 s: when a change reaches every package, they left
    0.6 GB of 8 free.
  * cargo test runs one test binary after the other, and most of the 120 have a few short
    tests or one long one, so that it kept 2 of 8 hardware threads busy. The binaries do not
    depend on each other (their temporary files' names have their process ID, their ports are
    free ones), so TEST_BINARIES of them run at once, with as many threads each as libtest
    gives them: those that have work left use the whole machine. The ones that took longest in
    the last run (DIR/test-times.json) start first, so that none is left running alone at the
    end. cargo itself runs the documentation tests, meanwhile.
"""

import argparse
import hashlib
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

COMMANDS = {
    "fmt": ["cargo", "fmt", "--all", "--check"],
    "clippy": ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
    "clippy-release": [
        "cargo", "clippy", "--profile", "quick", "--workspace", "--all-targets", "--", "-D",
        "warnings",
    ],
    "test": ["cargo", "test", "--release", "--no-fail-fast"],
    "test-dev": ["cargo", "test", "--no-fail-fast"],
}
DEFAULT_STEPS = ("fmt", "clippy", "clippy-release", "test-dev")
# The steps that run cargo test, which take the arguments after `--`.
TESTS = ("test", "test-dev")
# The steps whose failure keeps the test steps after them from running.
LINTS = ("fmt", "clippy", "clippy-release")
# How many test binaries run at once.
TEST_BINARIES = 4

# Limits that keep one bad change (a broken macro, a proptest's long input) from flooding the
# summary; the logs have everything.
MAX_DIAGNOSTICS = 8
MAX_FAILURES = 10
MAX_LINES = 25
MAX_LINE_LEN = 300

DIAGNOSTIC = re.compile(r"^(error|warning)(\[\w+\])?: ")
# Lines cargo adds after the diagnostics themselves, which say nothing new.
CARGO_NOISE = re.compile(
    r"^(warning: `[^`]+` \(.*\) generated \d+ warnings?|error: could not compile|"
    r"warning: build failed|error: test failed, to rerun pass|error: \d+ targets? failed)"
)
# A crate's own tests run as `Running unittests src/lib.rs (target/...)`, two words before the
# path; integration tests as `Running tests/vrc7.rs (target/...)`.
RUNNING = re.compile(r"^\s+(Running (.+?) \(([^)]*)\)|Doc-tests (\S+))")
RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored")
FAILED_TEST = re.compile(r"^test (\S+) \.\.\. FAILED$")
SECTION = re.compile(r"^---- (\S+) stdout ----$")
FMT_DIFF = re.compile(r"^Diff in (\S+?)(?::| at line )(\d+):?$")


def tree_state():
    """File name -> digest of its content (None if it cannot be read) for the working tree."""
    listing = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=ROOT, stdout=subprocess.PIPE, check=True,
    ).stdout
    state = {}
    for raw in listing.split(b"\0"):
        name = os.fsdecode(raw)
        if not name or name.startswith("patches/"):
            continue
        try:
            state[name] = hashlib.sha1((ROOT / name).read_bytes()).hexdigest()
        except OSError:  # in the index but deleted, or a directory (a submodule)
            state[name] = None
    return state


# Files whose change reaches the build of every package. Changes elsewhere outside the
# packages, but under crates/ or cores/ (test ROMs that tests reach through
# CARGO_MANIFEST_DIR), also count for every package; other files (scripts, documents) no
# build or test reads.
WORKSPACE_FILES = (
    "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", "rustfmt.toml",
    ".rustfmt.toml", "clippy.toml", ".clippy.toml",
)
WORKSPACE_DIRS = (".cargo/", "crates/", "cores/")
WHOLE = "the whole workspace"


def git_paths(*args):
    out = subprocess.run(["git", *args, "-z"], cwd=ROOT, stdout=subprocess.PIPE, check=True).stdout
    return {os.fsdecode(raw) for raw in out.split(b"\0") if raw}


def workspace_packages():
    """Package name -> (its directory relative to ROOT, the workspace packages it depends on,
    tests and build scripts included, whether it has a library)."""
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT, stdout=subprocess.PIPE, check=True,
    ).stdout
    meta = json.loads(out)
    names = {p["name"] for p in meta["packages"]}
    return {
        p["name"]: (
            Path(p["manifest_path"]).parent.relative_to(ROOT).as_posix(),
            {d["name"] for d in p["dependencies"] if d["name"] in names},
            any("lib" in t["kind"] for t in p["targets"]),
        )
        for p in meta["packages"]
    }


def test_scope():
    """The packages whose tests the changes against HEAD can reach (None: the whole
    workspace), how many in a few words, and a line that says why."""
    changed = git_paths("diff", "HEAD", "--name-only", "--no-renames")
    changed |= git_paths("ls-files", "--others", "--exclude-standard")
    changed = {p for p in changed if not p.startswith("patches/")}
    if not changed:
        return None, WHOLE, f"{WHOLE}, as the working tree has no changes against HEAD"
    packages = workspace_packages()
    owners = {}
    for path in sorted(changed):
        owner = max(
            (name for name, (d, _, _) in packages.items() if path.startswith(d + "/")),
            key=lambda name: len(packages[name][0]),
            default=None,
        )
        if owner:
            owners.setdefault(owner, path)
        elif path in WORKSPACE_FILES or path.startswith(WORKSPACE_DIRS):
            return None, WHOLE, f"{WHOLE}, as {path} changed, which no package holds"
    if not owners:
        return [], "no package", "none, as the changes against HEAD reach no package"
    reached, todo = set(owners), list(owners)
    while todo:
        name = todo.pop()
        for other, (_, deps, _) in packages.items():
            if name in deps and other not in reached:
                reached.add(other)
                todo.append(other)
    tested = sorted(reached, key=lambda n: packages[n][0])
    short = f"{len(tested)} of {len(packages)} packages, those the changes reach"
    why = f"{len(tested)} of {len(packages)} packages: {listed(sorted(owners))} changed"
    if len(tested) > len(owners):
        why += f", and the rest depend on {'it' if len(owners) == 1 else 'them'}"
    left = len(packages) - len(tested)
    return tested, short, f"{why}; {left} that no change reaches are not tested" if left else why


def changed_files(before, after):
    """The files that differ between two tree_state() results, each with what happened to it."""
    out = []
    for name in sorted(before.keys() | after.keys()):
        if before.get(name) == after.get(name):
            continue
        if name not in before or before[name] is None:
            out.append(f"{name} (added)")
        elif name not in after or after[name] is None:
            out.append(f"{name} (removed)")
        else:
            out.append(f"{name} (edited)")
    return out


def count(n, what):
    return f"{n} {what}{'' if n == 1 else 's'}"


def listed(names):
    """`a`, `a and b`, `a, b and c`."""
    return " and ".join(filter(None, [", ".join(names[:-1]), names[-1]]))


def clip(line):
    return line if len(line) <= MAX_LINE_LEN else line[:MAX_LINE_LEN] + " ..."


def block(lines, indent="    "):
    out = [indent + clip(line) for line in lines[:MAX_LINES]]
    if len(lines) > MAX_LINES:
        out.append(f"{indent}({len(lines) - MAX_LINES} more lines in the log)")
    return out


def relative(path):
    try:
        return str(Path(path).relative_to(ROOT))
    except ValueError:
        return path


def diagnostics(lines):
    """The compiler's errors and warnings, each with the lines under it, without repeats."""
    found, current = [], None
    for line in lines:
        if DIAGNOSTIC.match(line) and not CARGO_NOISE.match(line):
            current = [line]
            found.append(current)
        elif current is not None:
            if line.strip():
                current.append(line)
            else:
                current = None
    unique = []
    for d in found:
        if d not in unique:
            unique.append(d)
    return unique


# --- running the steps ---


def run_logged(cmd, env, log):
    """Run cmd with its whole output in the file `log`; returns its exit status."""
    with open(log, "w") as f:
        f.write(f"$ {shlex.join(cmd)}\n")
        f.flush()
        return subprocess.run(cmd, cwd=ROOT, env=env, stdout=f, stderr=subprocess.STDOUT).returncode


def test_binaries(messages, packages):
    """The test binaries among cargo's JSON messages: (package, how cargo names the binary's
    target in its output, and in arguments, the executable, the package's directory)."""
    names = {ROOT / d: name for name, (d, _, _) in packages.items()}
    found = []
    for line in messages.splitlines():
        m = json.loads(line)
        if m["reason"] != "compiler-artifact" or not m["executable"] or not m["profile"]["test"]:
            continue
        target, directory = m["target"], Path(m["manifest_path"]).parent
        kind, source = target["kind"][0], Path(target["src_path"]).relative_to(directory)
        if kind == "test":
            running, args = str(source), f"--test {target['name']}"
        else:
            running = f"unittests {source}"
            args = f"--bin {target['name']}" if kind == "bin" else "--lib"
        found.append((names[directory], running, args, m["executable"], directory))
    return found


def run_tests(step, tested, env, log, times_file):
    """Do what `cargo test` does for the packages `tested` (None: the whole workspace), several
    test binaries at once, with the output it would have in the file `log`, each binary's in
    one piece; returns the exit status."""
    packages = workspace_packages()
    base = COMMANDS[step]
    scope = ["--workspace"] if tested is None else [a for name in tested for a in ("-p", name)]
    build = [*base, *scope, "--no-run", "--message-format=json-render-diagnostics"]
    with open(log, "w") as f:
        f.write(f"$ {shlex.join(build)}\n")
        f.flush()
        built = subprocess.run(build, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=f, text=True)
    if built.returncode:
        return built.returncode
    try:
        times = json.loads(times_file.read_text())
    except (OSError, ValueError):
        times = {}
    lock = threading.Lock()
    failed = []

    def finished(text):
        with lock, open(log, "a") as f:
            f.write(text if text.endswith("\n") else text + "\n")

    def key(binary):
        return f"{step} {binary[0]} {binary[2]}"

    def run_binary(binary):
        package, running, args, executable, directory = binary
        start = time.monotonic()
        p = subprocess.run(
            [executable, "--show-output"], cwd=directory, stdin=subprocess.DEVNULL,
            env={**env, "CARGO_MANIFEST_DIR": str(directory)},
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace",
        )
        times[key(binary)] = round(time.monotonic() - start, 2)
        text = f"     Running {running} ({relative(executable)})\n{p.stdout}"
        if p.returncode:
            failed.append(binary)
            text += f"\nerror: test failed, to rerun pass `-p {package} {args}`\n"
        if p.returncode not in (0, 101):  # not libtest's status for failed tests
            how = f"exit status: {p.returncode}"
            if p.returncode < 0:
                how = f"signal: {-p.returncode}, {signal.Signals(-p.returncode).name}"
            text += f"\nCaused by:\n  process didn't exit successfully: `{executable}` ({how})\n"
        finished(text)

    def run_docs():
        # cargo refuses --doc when none of the packages has a library.
        if not any(packages[n][2] for n in tested or packages):
            return 0
        # The packages that the tests were built with: others, such as only those with a
        # library, give the dependencies other features, with which cargo builds all again.
        cmd = [*base, *scope, "--doc", "--", "--show-output"]
        p = subprocess.run(
            cmd, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True, errors="replace",
        )
        finished(p.stdout)
        return p.returncode

    binaries = test_binaries(built.stdout, packages)
    binaries.sort(key=lambda b: times.get(key(b), float("inf")), reverse=True)
    with ThreadPoolExecutor(TEST_BINARIES) as pool, ThreadPoolExecutor(1) as docs:
        doc_status = docs.submit(run_docs)
        list(pool.map(run_binary, binaries))
    times_file.write_text(json.dumps(times, indent=0, sort_keys=True))
    return 101 if failed else doc_status.result()


# --- the summary ---


def fmt_report(lines):
    files = {}
    for line in lines:
        m = FMT_DIFF.match(line)
        if m:
            files.setdefault(relative(m.group(1)), []).append(m.group(2))
    if not files:
        return block(lines[1:], "  ") if len(lines) > 1 else []
    out = [f"  {f}: {count(len(n), 'diff')}, from line {n[0]}" for f, n in files.items()]
    return out + [
        "  `cargo fmt --all` makes these changes, which alter no behaviour; edits made by hand can",
        "  alter anything",
    ]


def test_report(lines):
    """Counts, failures with their output, crashes and skips from cargo test's output."""
    binary = "?"
    binaries = passed = failed = ignored = 0
    failed_tests = []  # (name, binary)
    outputs = {}  # (binary, name) -> lines a test printed
    region, section = None, None
    crashes, rerun = [], []
    for i, line in enumerate(lines):
        m = RUNNING.match(line)
        if m:
            binary = m.group(2) or f"doc-tests {m.group(4)}"
            if m.group(3):
                deps = Path(m.group(3)).name.rsplit("-", 1)[0]
                if m.group(2).startswith("unittests"):
                    binary = f"{deps} {m.group(2).split()[-1]}"
            region = section = None
            continue
        m = RESULT.match(line)
        if m:
            binaries += 1
            passed += int(m.group(1))
            failed += int(m.group(2))
            ignored += int(m.group(3))
            region = section = None
            continue
        m = FAILED_TEST.match(line)
        if m:
            failed_tests.append((m.group(1), binary))
            continue
        if line in ("failures:", "successes:"):
            region, section = line[:-1], None
            continue
        m = SECTION.match(line)
        if m and region:
            section = outputs.setdefault((binary, m.group(1)), [])
            continue
        if "process didn't exit successfully" in line:
            crashes.append(f"{binary}: {line.rsplit('` ', 1)[-1].strip('()')}")
        elif line.startswith("error: test failed, to rerun pass"):
            rerun.append(line)
        if section is not None and not line.startswith("note: run with `RUST_BACKTRACE"):
            section.append(line)

    def trimmed(out):
        while out and not out[-1].strip():
            out = out[:-1]
        while out and not out[0].strip():
            out = out[1:]
        return out

    tests = "test binary" if binaries == 1 else "test binaries"
    summary = f"{passed} passed, {failed} failed, {ignored} ignored in {binaries} {tests}"
    if not binaries:
        summary = "no tests ran"
    details = []
    if failed_tests:
        details.append("failed tests:")
        for name, where in failed_tests[:MAX_FAILURES]:
            details.append(f"  {name} ({where})")
            details += block(trimmed(outputs.get((where, name), [])))
        if len(failed_tests) > MAX_FAILURES:
            details.append(f"  ({len(failed_tests) - MAX_FAILURES} more failed tests in the log)")
    if crashes:
        details.append("test binaries that did not finish:")
        details += [f"  {c}" for c in crashes]
    if rerun:
        details += rerun
    skipped = [
        f"  {name} ({where}): {next(l for l in out if 'skipping' in l).strip()}"
        for (where, name), out in outputs.items()
        if (name, where) not in failed_tests and any("skipping" in l for l in out)
    ]
    if skipped:
        details.append('tests that printed "skipping" (they passed without checking):')
        details += skipped
    return summary, details


def main():
    argv = sys.argv[1:]
    test_args = None
    if "--" in argv:
        split = argv.index("--")
        argv, test_args = argv[:split], argv[split + 1 :]
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--steps", default=",".join(DEFAULT_STEPS), help="default: %(default)s")
    parser.add_argument("--workspace", action="store_true",
                        help="test the whole workspace, whatever the changes reach")
    parser.add_argument("--log-dir", type=Path, default=ROOT / "target" / "full-check")
    opts = parser.parse_args(argv)
    steps, log_dir = opts.steps.split(","), opts.log_dir
    if any(s not in COMMANDS for s in steps):
        parser.error(f"--steps takes some of {','.join(COMMANDS)}")

    log_dir.mkdir(parents=True, exist_ok=True)
    tree_before = tree_state()
    # The packages the test steps test (None: the whole workspace), unless `--` names them.
    tested, scope = None, ""
    if test_args is None and any(s in TESTS for s in steps):
        if opts.workspace:
            scope, why = WHOLE, f"{WHOLE} (--workspace)"
        else:
            tested, scope, why = test_scope()
        print(f"tests: {why}", flush=True)
    env = {**os.environ, "CARGO_TERM_COLOR": "never"}
    failed, not_run, sections = [], [], []
    unreached = []  # the test steps not run, as no change reaches a package
    clippy_found = []  # clippy's diagnostics, which clippy-release repeats

    def timed(run, *args):
        start = time.monotonic()
        return run(*args), time.monotonic() - start

    for step in steps:
        log = log_dir / f"{step}.log"
        lints_failed = [s for s in failed if s in LINTS]
        if step in TESTS and lints_failed:
            # Replaces an earlier run's log, which would otherwise read as this run's.
            log.write_text(f"not run: {listed(lints_failed)} failed\n")
            not_run.append(step)
            print(f"{step:14} {'not run':16} {'':6}  {listed(lints_failed)} failed", flush=True)
            continue
        if step in TESTS and tested == []:
            log.write_text("not run: the changes reach no package\n")
            unreached.append(step)
            print(f"{step:14} {'not run':16} {'':6}  the changes reach no package", flush=True)
            continue
        if step in LINTS:
            code, seconds = timed(run_logged, COMMANDS[step], env, log)
        elif test_args is None:
            code, seconds = timed(run_tests, step, tested, env, log, log_dir / "test-times.json")
        else:
            args = list(test_args)
            if "--" in args:
                args.insert(args.index("--") + 1, "--show-output")
            else:
                args += ["--", "--show-output"]
            code, seconds = timed(run_logged, COMMANDS[step] + args, env, log)
        lines = log.read_text(errors="replace").splitlines()
        if step in TESTS:
            # The build's output ends where the first test binary starts; what tests print
            # after it can look like a diagnostic.
            built = next((i for i, l in enumerate(lines) if RUNNING.match(l)), len(lines))
            found = diagnostics(lines[:built])
        else:
            found = diagnostics(lines) if step != "fmt" else []
        warnings = sum(d[0].startswith("warning") for d in found)
        if step in TESTS:
            # clippy shows the same warnings, with its own on top; only errors stop the tests.
            found = [d for d in found if d[0].startswith("error")]
        repeated = 0
        if step == "clippy":
            clippy_found = found
        elif step == "clippy-release" and clippy_found:
            repeated = sum(d in clippy_found for d in found)
            found = [d for d in found if d not in clippy_found]
        summary, details = "", []
        if step == "fmt" and code:
            details = fmt_report(lines)
        elif step in TESTS:
            summary, details = test_report(lines)
        errors = sum(d[0].startswith("error") for d in found)
        if errors or warnings:
            summary = f"{summary}; " if summary else ""
            summary += f"{count(errors, 'error')}, {count(warnings, 'warning')}"
        if found:
            shown = [l for d in found[:MAX_DIAGNOSTICS] for l in block(d, "  ")]
            if len(found) > MAX_DIAGNOSTICS:
                shown.append(f"  ({len(found) - MAX_DIAGNOSTICS} more in the log)")
            details = shown + details
        if repeated:
            details.append(f"  (and {count(repeated, 'diagnostic')} of clippy's, shown under it)")
        if code and not details:
            details = ["  (no summary: read the log)"] + block(lines[-15:], "  ")
        if code:
            failed.append(step)
        status = "ok" if code == 0 else f"FAILED (exit {code})"
        print(f"{step:14} {status:16} {seconds:5.0f}s  {summary}".rstrip(), flush=True)
        if details:
            sections.append((step, details))

    ran = [s for s in steps if s not in not_run and s not in unreached]
    names = ran[0] if len(ran) == 1 else f"{{{','.join(ran)}}}"
    print(f"logs: {relative(str(log_dir))}/{names}.log (each step's whole output; running the"
          " check again without a change gives the same)")
    for step, details in sections:
        print(f"\n{step}:")
        print("\n".join(details))
    changed = changed_files(tree_before, tree_state())
    if changed:
        shown = changed[:MAX_DIAGNOSTICS]
        more = len(changed) - len(shown)
        print("\nSTOP: the working tree changed while the check ran, so its results cover neither"
              " the tree it started with nor the one it ended with; run it again:")
        print("\n".join(f"  {c}" for c in shown) + (f"\n  ({more} more)" if more else ""))
    exit_status = 1 if failed or changed else 0
    outcome = f"FAILED: {', '.join(failed)}" if failed else "all steps ok"
    if not_run:
        lints_failed = listed([s for s in failed if s in LINTS])
        outcome += (f"; {', '.join(not_run)} not run, as fixing what {lints_failed} found"
                    " changes the tree they would test")
    if unreached:
        outcome += f"; {', '.join(unreached)} not run, as the changes reach no package"
    elif scope and any(s in TESTS for s in ran):
        outcome += f"; tests of {scope}"
    if changed:
        outcome += f"; {count(len(changed), 'file')} changed during the run, so run it again"
    print(f"\nfull-check: {outcome}; exit status {exit_status}")
    return exit_status


if __name__ == "__main__":
    sys.exit(main())
