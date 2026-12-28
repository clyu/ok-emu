# ok-emu

Emulator of several consoles in Rust. Each console is a core, and shared code that names no
console runs the machine of any core:

- OK-FC (Overkill FC, `okfc`): the NES/Famicom. Its supported mappers are the arms of
  `Mapper::new` in `cores/okfc/okfc-core/src/mapper/mod.rs`, whose documentation ends with what
  adding one touches besides its module (hooks that silently default for boards they leave out,
  tests).
- OK-SFC (`oksfc`): the SNES/Super Famicom. The documentation of `oksfc-core` lists its cartridges'
  enhancement chips.
- OK-MD (`okmd`): the Mega Drive/Genesis, without EEPROM cartridges, Mega-CD or 32X.
- OK-PS (`okps`): the PlayStation, with a BIOS of its own in place of a dump of the console's. The
  documentation of `okps-core` lists what of the console it leaves out.

Each has a cycle-exact interpreter, an x86-64 JIT with host-mapped fastmem that gives the same
results, and MCP tools for debugging.

Shared crates, in `crates/`: `ok-emu` (binary: chooses the core by the extension of the ROM's
file name or `--core <name>` before the command, and the UI backend), `ok-api` (`Machine`, what
the shared code runs, and `Core`, what the binary lists), `ok-run` (session, input movies,
emulation thread, window, headless runner, benchmark: the `run` and `bench` commands of every
core), `ok-ui` (what a UI backend is), `ok-ui-sdl` (SDL3), `ok-gfx` (Vulkan), `ok-mcp` (MCP
transports), `ok-disc` (CDs: images of them, cue sheets and CHD files, which a thread reads ahead,
and the files on them), `ok-vmem` (host memory mapped at several places, for fastmem and JIT code),
`ok-jit-x64` (JIT code memory, the fastmem fault handler that backpatches accesses),
`ok-debug` (breakpoints and their conditions, trace, value search, watches), `ok-test` (what
tests share: `each` spreads independent ROMs or seeds over threads). What
adding a core takes is in the documentation of `ok_run::Console`, and a UI backend in that of
the `ok-ui` crate.

Each core, in `cores/<core>/`, has `<core>-core` (the console), `<core>-jit`, `<core>-emu`
(emulator facade as a `Machine`, debugger, memory search or spaces, cheats), `<core>-mcp` (MCP
tools) and `<core>` (its options, its own commands `info`, `trace`, `disasm` and `lockstep`, and
its part of the window).

## Build and test

- Run `scripts/fetch-test-roms.sh` once after cloning; tests whose third-party ROMs are
  missing print "skipping" and pass.
- Full check: `scripts/full-check.py` (fmt, clippy, and the tests in dev of the packages that
  the working tree's changes reach). It takes minutes and keeps every step's whole output in
  `target/full-check/`.
- While changing code, use dev, for long runs of `lockstep` too: `cargo build`
  (`target/debug/ok-emu`) and `cargo test -p <crate>`. It has overflow checks and debug
  assertions, shares `target/debug` with the full check's tests, and hashes as release does, but
  its speed does not tell release's.
- Exactness of the fast paths: `ok-emu lockstep <rom>` runs the JIT, the interpreter and (okfc)
  a PPU stepped dot by dot side by side and stops at the first frame in which they differ, from
  power-on with pseudo-random input or with `--play <movie>`. The tests of the JIT and the batched
  PPU only cover small programs.
- Equivalence of builds: `ok-emu run <rom> --headless --hash [--play <movie>]` prints hashes of
  every frame's picture and audio, the same with the JIT and the interpreter.
- Speed: `ok-emu bench <rom>` runs frames as the window does and nothing more. From power-on it
  mostly measures title and demo screens; `--play <movie>` measures play. Compare builds with
  `scripts/bench-compare.py`.
- Checking a change for both: `scripts/check-regression.py --rom-path <dir>` compares the
  working tree's build with the base's (HEAD, plus a series' earlier patches with `--apply`),
  in hashes on every ROM and movie and in speed. What it turns up means changing the code,
  after which a full check made before it has to run again. Doing so by hand has pitfalls,
  which its docstring explains.
- After a change to a mapper, a video chip or rendering, also look at the affected games: the
  checks above only show that builds and fast paths agree. Give the movies of what you played to
  `check-regression.py --movie`, which shows that a later build still draws what you looked at.
  Say in the summary what the games did not reach: a movie that the user records with F6 gets
  there.
- Code comments, logs and messages are written in English.

## MCP server

`ok-emu run [<rom>] --mcp stdio|http[:PORT]` serves the debugging tools of the ROM's core (default
port 6502). Call them with `scripts/ok_emu_mcp.py`, whose docstring tells how to run instances of
your own, explore a game and find its variables, or with the native tools (`mcp__ok-emu*`), which
are usually turned off, where they are present.

- Port 6502 is normally the user's window, with a game that they may be playing. If nothing
  listens there, ask them to start it rather than opening a window on their desktop. For anything
  that does not need their game, use an instance of your own.
- In that window, pausing, stepping, `set_input` and memory writes change the user's game: ask
  first unless they requested it, and save a state before and restore it afterwards.
- `save_state` without a `path` replaces the user's F5/F8 slot. Writes to battery-backed RAM, and
  loading a state, reach the `.sav` file next to the ROM, which holds the user's saves.
- To examine something that the user saw in their game, ask them to record it (F6 starts and
  stops) and replay the movie in an instance of your own.
