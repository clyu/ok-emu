# ok-emu

Emulator of several consoles in Rust: each console is a core, and shared code that names no
console runs the machine of any core. OK-FC (Overkill FC, `okfc`), for the NES/Famicom, has a
cycle-exact 6502 interpreter plus an x86-64 JIT with host-mapped fastmem, a dot-accurate PPU,
and MCP tools for debugging. OK-SFC (`oksfc`), for the SNES/Super Famicom with cartridges
without enhancement chips or with the SA-1, the DSP-1 or the SPC7110, has a cycle-exact 65816
interpreter plus an x86-64 JIT with host-mapped fastmem for native-mode code in ROM and WRAM, the
S-SMP kept in step with it cycle by cycle, the SA-1's 65816 interpreted as it catches up with it,
the DSP-1's µPD77C25 running its firmware as it catches up with it, a PPU that draws a line at
a time, or up to a register write in its middle (BG modes 0-7 with hi-res and interlace,
sprites, windows, colour math and mosaic), the S-DSP making a sample at a time, and the same
kinds of MCP tools. okfc's supported mappers are
the arms of `Mapper::new` in `cores/okfc/okfc-core/src/mapper/mod.rs`, whose documentation ends
with what adding one touches besides its module (hooks that silently default for boards they
leave out, tests).

Shared crates, in `crates/`: `ok-emu` (binary: chooses the core by the extension of the ROM's
file name or `--core <name>` before the command, and the UI backend), `ok-api` (`Machine`, what
the shared code runs, and `Core`, what the binary lists), `ok-run` (session, input movies,
emulation thread, window, headless runner, benchmark: the `run` and `bench` commands of every
core), `ok-ui` (what a UI backend is), `ok-ui-sdl` (SDL3), `ok-gfx` (Vulkan), `ok-mcp` (MCP
transports), `ok-vmem` (host memory mapped at several places, for fastmem and JIT code),
`ok-jit-x64` (JIT code memory, the fastmem fault handler that backpatches accesses),
`ok-debug` (breakpoints and their conditions, trace, value search, watches). What
adding a core takes is in the documentation of `ok_run::Console`, and a UI backend in that of
the `ok-ui` crate.

The okfc core, in `cores/okfc/`: `okfc-core` (cartridge, CPU, PPU, APU, mappers, arena),
`okfc-jit`, `okfc-emu` (emulator facade as a `Machine`, debugger, memory search, cheats),
`okfc-mcp` (MCP tools), `okfc` (its options, its own commands `info`, `trace`, `disasm` and
`lockstep`, and its part of the window).

The oksfc core, in `cores/oksfc/`: `oksfc-core` (cartridge, 65816, S-CPU bus with DMA, PPU,
S-SMP, SA-1, DSP-1's µPD77C25, SPC7110, arena, save states, watched accesses, ROM patches),
`oksfc-emu` (emulator facade as a `Machine`, debugger, memory spaces, cheats), `oksfc-jit`,
`oksfc-mcp` (MCP tools), `oksfc` (its options, its own commands `info`, `trace`, `disasm` and
`lockstep`, and its part of the window).

This file is read at the start of every conversation, whatever its task; the tools' options
and output are in their `--help` and docstrings.

## Build and test

- Run `scripts/fetch-test-roms.sh` once after cloning; tests whose third-party ROMs are
  missing print "skipping" and pass.
- Full check: `scripts/full-check.py` (fmt, clippy in dev's and in release's configuration,
  then, only when they pass, the tests in dev, whose overflow checks and debug assertions
  catch what the tests in release would, of the packages that the working tree's changes
  reach). It takes minutes, summarizes failures, diagnostics and skipped tests, and keeps
  every step's whole output in `target/full-check/`.
- While changing code, use dev: `cargo build` (`target/debug/ok-emu`) and `cargo test -p
  <crate>`. It builds incrementally, has overflow checks and debug assertions, and shares
  `target/debug` with the full check's tests; another profile compiles what a change reaches
  once more. It runs games at about 55% of release's speed (SNES games still some ten times
  as fast as the console). `--profile quick` (`target/quick/ok-emu`) has release's
  configuration and runs them about 10% slower than release: for long runs, such as
  `lockstep` over a long movie. Both hash as release does; the speed of neither tells
  release's.
- Exactness of the fast paths: `ok-emu lockstep <rom>` runs the JIT, the interpreter and (okfc)
  a PPU stepped dot by dot side by side and stops at the first frame in which they differ. The
  tests of the JIT and the batched PPU only cover small programs. From power-on it feeds
  pseudo-random input; `--play <movie>` checks a stretch of play.
- Equivalence of builds: `ok-emu run <rom> --headless --hash [--play <movie>]` prints hashes of
  every frame's picture and audio, the same with the JIT and the interpreter.
- Speed: `ok-emu bench <rom>` runs frames as the window does and nothing more. From power-on it
  mostly measures title and demo screens; `--play <movie>` measures play. Compare builds with
  `scripts/bench-compare.py`: it counts cycles in the kernel too, which does part of ok-emu's
  work (fastmem windows rebuilt with `mmap`, fastmem faults), and keeps the fewest of several
  runs, as runs vary by a few percent. Load on the other hardware thread of ok-emu's core
  doubles its cycles. Finding why a game is slow, or why a change made one slower, takes a
  profile, temporary counters in the code and rebuilds, dozens of tool calls: have a
  `profile-hotspot` agent do it.
- Checking a change for both: `scripts/check-regression.py --rom-path <dir>` builds the base
  (HEAD, plus a series' earlier patches with `--apply`) in a worktree of its own and the
  working tree, compares their `--hash` output on every ROM and movie, runs bench-compare and
  prints a summary. What it turns up (pictures or sound that differ, a slower build, movies
  that no longer load) means changing the code, after which a full check made before it has
  to run again. Doing so by hand has pitfalls, which its docstring explains.
- After a change to a mapper, the PPU or rendering, check that the affected games look right:
  have `game-check` agents play them, and one `screen-debug` per game examine each doubt they
  report, so that no screenshot is read and no trace or breakpoint investigation runs in the
  main conversation. Meanwhile, carry on with the checks above, `check-regression.py` with
  `--no-bench`, as their emulators would disturb its timing; measure speed once they end. The
  movies they record go to `check-regression.py --movie`, which shows that a later build still
  draws what they looked at. Say in the summary what the games did not reach: a movie recorded with F6 gets the
  agents there.
- A later doubt, or any follow-up to a `game-check`, `screen-debug` or `profile-hotspot` agent,
  goes to a new agent, given the movie and the lines or figures of the old report that bear on
  it, unless the agent that has run is small and fresh: its finished notice shows under about
  80k `subagent_tokens` (its context size) and it finished less than 5 minutes ago. Then
  `SendMessage` reaches it with what it has learned still known (for `profile-hotspot`, its
  copy of the source too). Every call of an agent reads its whole conversation again, and an
  idle agent's cache is gone after 5 minutes.
- Code comments, logs and messages are written in English.

## MCP server

`ok-emu run [<rom>] --mcp stdio|http[:PORT]` serves the debugging tools of the ROM's core
(without a ROM, of the core that `--core <name>` names); HTTP listens on
`http://127.0.0.1:PORT/mcp` (default port 6502). With `--headless` there is no window and
emulation starts paused.

- Call them with `scripts/ok_emu_mcp.py`, which connects only while a call runs and handles MCP
  sessions, SSE replies and images; from Python it also batches many calls, such as a whole
  memsearch loop. Its module docstring explains its commands, how it reads values and its
  Python interface.
- The native tools from `.mcp.json` (`ok-emu` on port 6502, `ok-emu-headless` and
  `ok-emu-sfc-headless` over stdio) are
  usually turned off, as Claude Code connects enabled servers at startup. Use them when
  `mcp__ok-emu*` tools are present (screenshots come back inline), and otherwise the script.

Which instance to use:

- Port 6502 is normally the user's window: the game runs in real time and the user may be
  playing it (see below). If nothing listens there, ask the user to start it rather than
  opening a window on their desktop yourself.
- For anything that does not need the user's game, start a headless instance of your own
  (after `cargo build`) with `scripts/ok_emu_mcp.py start [<rom>]` and pass
  `--port 6503`; `ok_emu_mcp.py stop` ends it. It keeps its own cheats and saved states, but
  shares the `.sav` files next to the ROM with the window (see below).
- To examine something the user saw in their game, ask them to record it (F6 starts and stops;
  the movie goes to `$XDG_DATA_HOME/ok-emu/<core>/movies/<sha1>.okmv`, default
  `~/.local/share/ok-emu/`) and start your instance with
  `ok_emu_mcp.py start <rom> --play <file>`. Emulation is deterministic, so it replays the
  input to the same moment; when the movie runs out, the input is yours.

### Working with a live session

- Pausing, stepping, `set_input` and memory writes change the game the user is playing. Ask
  first unless the user requested that change.
- Before experimenting, save a state with an explicit `path` and restore it afterwards. Never
  save without `path`: the default slot is the user's F5/F8 slot.
- Paths given to `save_state`, `load_state` and `load_rom` are resolved by the ok-emu process
  (relative to the directory the user started it in, usually the repository root), not by
  Claude's shell.
- `screenshot` returns the raw 256x240 picture. On the NES, garbage in the top and bottom 8
  lines while scrolling vertically, and in the right 8 columns while scrolling horizontally
  with horizontal mirroring (e.g. Super Mario Bros. 3), is the game's own: TVs hid it, and the
  window crops it. On the SNES, line 0 is never drawn, and games without the PPU's overscan
  draw lines 1-224, which the window shows.

### Finding and changing game variables

- Narrow addresses down with `memsearch_start` / `memsearch_filter` while changing the value in
  game, then confirm one from the game's own code: for an NES game, `ok-emu disasm <rom>
  --writes 079F` lists the instructions in PRG-ROM that write it, with the two before each.
- `ok-emu disasm <rom>` disassembles ROM from the file: okfc's without a mapper (banks the game
  has not mapped in, and ROMs of boards okfc cannot run yet), oksfc's as the board maps it.
- Cheats added with `cheat_add` are saved per ROM and come back on the next start.
- Battery-backed PRG-RAM or SRAM (in-game saves, e.g. Zelda) goes to a `.sav` file next to
  the ROM about a second after it changes and on quit. Writes to it (NES: $6000-$7FFF on such
  cartridges; SNES: the `sram` space or its addresses in the cpu space), and loading a state,
  reach the user's save file.
