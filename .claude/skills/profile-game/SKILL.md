---
name: profile-game
description: How to find why ok-emu runs a game slowly, or why a change made one slower, and to prototype an optimisation - perf on ok-emu and its JIT, counting the work, and the pitfalls of measuring it.
---

`scripts/bench-compare.py` compares builds, and its docstring explains what moves cycle counts
although the code did not change. `scripts/slowest-frames.py` finds the games and frames to look
at. This is about finding the cause.

## Builds

- Profile and time release builds: dev inlines differently. The next build replaces
  `target/release/ok-emu`, so copy each one you measure, the unchanged one first, to a name of its
  own in `target/profile-game/`.
- `cargo build --release -q && cp target/release/ok-emu target/profile-game/<name>` prints only
  warnings and errors. Piped to `tail`, a build that fails counts as done, and `cp` gives the old
  build the new name.
- cargo builds a crate again only when a source is newer than its last build: `touch` a file that
  `rsync -a`, `cp -a` or `mv` put back, which keep its old time.
- What `ok-emu bench` reports, for each frame with `--frame-log <file>`, is documented in each
  core's `counters.rs` and in the `JitStats` of its JIT. Count with a build that has `--features
  counters`, and time with one that has not: the counters take up to 0.4% more instructions.
- `ok-emu run <rom> --headless --frames N --screenshot <file>` shows which scene a slow frame is in.

## Measuring

- Seconds mislead on a CPU whose clock follows load and heat: count with `perf stat -e
  cycles:u,instructions:u -- <command>`, on a machine that is otherwise quiet.
- `perf record -F max --call-graph lbr -o <data> -- <command>`, then `perf report -i <data>
  --no-children --no-inline --stdio`. Release builds keep line tables but no frame pointers: `-g`
  gives callers like `0xf8000000f8`, and DWARF unwinding loses them too. Without `--no-inline`,
  `perf report` and `perf script` look up what was inlined at each address of the chains: over a
  minute in place of 0.5 s for 23K samples.
- `perf report ... -S <symbol> --call-graph graph,0.5,callee` lists who calls a hot function, and
  `perf annotate -i <data> --stdio -s <symbol>` shows its instructions: both want the symbol's whole
  name, and print nothing for a part of it. `perf diff` compares the profiles of two builds.
- Without `-F max`, perf takes 4000 samples a second, 1500 in 3000 frames of the NES. A fixed period
  (`-c`) that asks for more than the kernel allows loses the rest: `-c 10007` kept 14% of a frame's
  cycles. The event count of `perf report`, next to that of `perf stat`, tells.
- Samples show where the time goes, not a difference of a percent between builds: 40K of them missed
  0.2% more instructions. Count such differences: instructions with `perf stat`, calls with
  counters or gdb.
- A movie that starts from a state starts without compiled code, so its first frame takes
  longer than in a run from power-on.
- Compiled guest code appears as addresses in `memfd:<core>-jit-code (deleted)`, without symbols,
  and that of the SA-1, the GSU, the Cx4 and the Mega Drive's Z80 in one of its own each
  (`memfd:oksfc-sa1-jit-code`). What the JIT leaves to the interpreter runs in `okfc_core::cpu`,
  `oksfc_core::cpu` (the SA-1's too), `okmd_core::m68k`, `okmd_core::z80` and `okps_core::cpu`.

## Finding the cause

A profile tells where the time goes, not why: a hot function does more per call than it needs, or
is called more often than it needs. Where bench's counters do not tell which, add temporary ones
(atomic statics, printed with `eprintln!` at a given frame) in a dev build, and count the calls per
frame, the work of each (lines, iterations), the frames they come in, and for a cache how often it
misses and which part of its key changed.

In High Speed (USA), `Ppu::a12_irq_time` took 35% of the time. Counters showed 220 calls a frame,
each replaying about 110 lines: its forecast was cached, but keyed on the board's state, which
changes on every line, while the forecast stays valid. Dropping that part of the key took a third of
the game's cycles away. The documentation of the code concerned states what each cache and fast path
rests on, and code doing something alike shows what the core already relies on.

- Where the time is spread evenly, divide a frame's instructions by the work done in it: 750 for
  each word that Toy Story writes to VRAM showed that the VDP did far more than move the word.
- What the interpreter still runs with the JIT, counted at a slow frame by opcode and by why it was
  not compiled, shows what to compile: two opcodes took a quarter off a frame of Sonic 3.
- `scripts/profile-lines.py <data>` splits the functions of the build into those inlined into them
  and into source lines, in percent or in instructions for each unit of that work.
- Cycles that change while instructions do not are a matter of where the code lies. `perf record -e
  br_misp_retired.all_branches:upp -c 500` and `perf report --sort symoff` show the mispredicted
  branches. `setarch -R <ok-emu> ...` loads ok-emu at a fixed address, `setarch -R
  /lib64/ld-linux-x86-64.so.2 <ok-emu> ...` at another, which repeats such a difference.
- The functions whose size differs between two builds, those that a change reached with inlining
  included: `f() { nm -C -S "$1" | awk '$3 ~ /^[tT]$/' | cut -d' ' -f2- | grep -v ' anon\.' | sort;
  }; diff <(f A) <(f B)`.
- gdb counts the calls of a function in a build as it is: a breakpoint with `commands`, `silent`,
  `continue`, `end`, then `info breakpoints`. The JIT's fastmem accesses fault on purpose, so
  first `handle SIGSEGV nostop noprint pass`, and the same for SIGBUS.

## Trying an idea

Count first whether the case that it is for occurs in the slow frame. Then try it in a small
program: a release build of ok-emu takes two minutes after any change, one of the console alone
10 to 30 s.

- It is a package outside the workspace with path dependencies on `<core>-core` and `<core>-jit`,
  an empty `[workspace]`, ok-emu's `[profile.release]` and a copy of its `Cargo.lock`, built from
  the repository's root: `cargo build --release --offline --manifest-path <package>/Cargo.toml
  --target-dir <one of its own>`.
- For a frame, it runs the console from power-on with `Jit::run_frame`, takes the audio after each
  frame as ok-emu does, and reads counters of `perf_event_open` (user mode only) before and after
  the frames in question. The least of three runs repeats a frame's instructions to 0.1% and its
  cycles to 1%. To sample one frame alone, run it under `perf record -F max -D -1 --control
  fifo:<ctl>,<ack>` with two pipes of `mkfifo`, write `enable\n` to the first before the frame and
  `disable\n` after it, and read 5 bytes from the second each time.
- For a function, it runs the old and the new one on the same random input, and compares their
  results and times. The old one is a second dependency on the same package, `old = { package =
  "<core>-core", path = ... }`, in a copy of HEAD whose `Cargo.toml` gives the workspace another
  `version`, without which cargo refuses the two.
- Values to choose, such as a threshold, it reads from environment variables: one build tries all.
- It is inlined differently from ok-emu, so compare it with a base built as it is, and measure what
  you keep in release builds of ok-emu: the figures of the two agreed to within 5%.

## The change

Equal hashes in `check-regression.py` are not enough: those of all games and test programs were
alike with a change that let the VDP fetch twice in one slot. Keep the code that you replace in a
test, as the reference on random input, which shares no code with what it checks.

Find what the change rests on and which code changes that, and take each safeguard out once to see
that a test fails without it: `scripts/mutate.py` does that in a copy of the tree.
