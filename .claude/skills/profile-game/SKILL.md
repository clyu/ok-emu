---
name: profile-game
description: How to find why ok-emu runs a game slowly, or why a change made one slower - perf on ok-emu and its JIT, counting the work, and the pitfalls of measuring it.
---

`scripts/bench-compare.py` compares builds, and its docstring explains what moves cycle counts
although the code did not change. `scripts/slowest-frames.py` finds the games and frames to look
at. This is about finding the cause.

## Builds

- Profile and time release builds: dev inlines differently. The next build replaces
  `target/release/ok-emu`, so copy each one you measure, the unchanged one first, to a name of its
  own in `target/profile-game/`.
- A build that fails leaves the last one's `target/release/ok-emu` in place, and `cargo build |
  tail` exits with `tail`'s status, so that `cp` after it, by `&&` too, gives the old build the new
  name. `set -o pipefail; cargo build --release 2>&1 | tail -1 && cp target/release/ok-emu
  target/profile-game/<name>` copies only what was built.
- cargo builds a crate again only when a source is newer than its last build. `rsync -a`, `cp -a`
  and `mv` put a file back with its old time, and the build of what it replaced stays. `cp`, `git
  checkout` and writing the contents give it the present time.
- What `ok-emu bench` reports per frame (compiled and interpreted cycles, skipped polling loops, how
  the video chip caught up, fastmem remaps) is documented in each core's `counters.rs` and in the
  `JitStats` of its JIT. Most of it is only kept by dev builds and by those with `--features
  counters`, which emulate the same but run some 0.5% more instructions: count with such a build,
  time with one without.
- `ok-emu run <rom> --headless --frames N --screenshot <file>` shows which scene a slow frame is in.

## Measuring

- Seconds mislead on a CPU whose clock follows load and heat: count with `perf stat -e
  cycles:u,instructions:u -- <command>`, on a machine that is otherwise quiet.
- `perf record -o <data> --call-graph lbr -- <command>`, then `perf report -i <data> --no-children
  --stdio`. Release builds keep line tables but no frame pointers: `-g` gives callers like
  `0xf8000000f8`, and DWARF unwinding loses them too. `-S <symbol> --call-graph
  graph,0.5,callee` lists who calls a hot function, `perf annotate -i <data> --stdio -s <symbol>`
  shows its instructions, and `perf diff` compares the profiles of two builds.
- The kernel caps the sampling rate, so a run of 3000 frames (some 0.3 s on the NES) holds about
  1500 samples: enough to see where the time goes, not a difference of a percent between builds.
  40K samples over `bench --repeat 25` missed 0.2% more instructions, and put 100 samples too many
  on a function that had not changed. Count such differences: instructions with `perf stat`,
  calls with counters or gdb.
- Compiled guest code appears as addresses in `memfd:<core>-jit-code (deleted)`, without symbols;
  the JIT's `interpret` is the interpreter running code that the JIT left to it.

## Finding the cause

A profile tells where the time goes, not why: a hot function does more per call than it needs, or
is called more often than it needs. Where bench's counters do not tell which, add temporary ones
(atomic statics, printed with `eprintln!` at a given frame) in a dev build, and count the calls per
frame, the work of each (lines, iterations), the frames they come in, and for a cache how often it
misses and which part of its key changed.

In High Speed (USA), `Ppu::a12_irq_time` took 35% of the time, spread evenly over its instructions.
Counters showed 220 calls a frame, each replaying about 110 lines: its forecast was cached, but
keyed on the board's state, which changes on every line as the PPU catches up. The forecast is an
absolute time that stays valid meanwhile; dropping that part of the key took a third of the game's
cycles away. The documentation of the code concerned states what each cache and fast path rests
on, and code doing something alike shows what the core already relies on.

- Cycles that change while instructions do not are a matter of where the code lies. `perf record -e
  br_misp_retired.all_branches:upp -c 500` and `perf report --sort symoff` show the mispredicted
  branches; `perf record -b` and `perf script -F brstacksym` one branch's rate (`/M/` mispredicted,
  `/P/` predicted). `setarch -R <ok-emu> ...` loads ok-emu at a fixed address, `setarch -R
  /lib64/ld-linux-x86-64.so.2 <ok-emu> ...` at another, which repeats such a difference.
- The functions whose size differs between two builds, those that a change reached with inlining
  included: `f() { nm -C -S "$1" | awk '$3 ~ /^[tT]$/' | cut -d' ' -f2- | grep -v ' anon\.' | sort;
  }; diff <(f A) <(f B)`.
- gdb counts the calls of a function in a build as it is: a breakpoint with `commands`, `silent`,
  `continue`, `end`, then `info breakpoints`. The JIT's fastmem accesses fault on purpose, so
  first `handle SIGSEGV nostop noprint pass`, and the same for SIGBUS.

## The change

It emulates exactly as before: `ok-emu run --headless --hash` alike with both builds and with
`--engine interp`. Find what it rests on and which code changes that, and take each safeguard out
once to see that a test fails without it: `scripts/mutate.py` does that in a copy of the tree.
