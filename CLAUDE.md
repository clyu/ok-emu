# OK-FC (Overkill FC)

NES/Famicom emulator in Rust: cycle-exact 6502 interpreter plus an x86-64 JIT with host-mapped
fastmem, dot-accurate PPU, Vulkan renderer, SDL3 frontend, and an MCP server for debugging.
The supported mappers are the arms of `Mapper::new` in `crates/okfc-core/src/mapper/mod.rs`,
whose documentation ends with what adding one touches besides its module (hooks that silently
default for boards they leave out, tests).

Crates: `okfc-core` (cartridge, CPU, PPU, APU, mappers, arena), `okfc-jit`, `okfc-emu`
(emulator facade, debugger, memory search, cheats, session), `okfc-gfx` (Vulkan),
`okfc-mcp` (MCP tools), `okfc` (binary: CLI, SDL3 window, headless runner).

This file is read at the start of every conversation, whatever its task; the tools' options
and output are in their `--help` and docstrings.

## Build and test

- Run `scripts/fetch-test-roms.sh` once after cloning; tests whose third-party ROMs are
  missing print "skipping" and pass.
- Full check: `scripts/full-check.py` (fmt, clippy, `cargo test --workspace` in release, then
  in dev for its overflow checks and debug assertions). It takes minutes, summarizes
  failures, diagnostics and skipped tests, and keeps every step's whole output in
  `target/full-check/`.
- `cargo build --profile quick` builds `target/quick/okfc`, and `cargo test --profile quick`
  runs the tests with it: after a change to okfc-core it rebuilds in seconds where release takes about two
  minutes. Like release, it has no overflow checks or debug assertions; plain `cargo test`
  uses dev, which does. Its `--hash` output is the same; it runs games about 10% slower, and
  its speed does not tell release's.
- Exactness of the fast paths: `okfc lockstep <rom>` runs the JIT, the interpreter and a PPU
  stepped dot by dot side by side and stops at the first frame in which they differ. The
  tests of the JIT and the batched PPU only cover small programs. From power-on it feeds
  pseudo-random input; `--play <movie>` checks a stretch of play.
- Equivalence of builds: `okfc run <rom> --headless --hash [--play <movie>]` prints hashes of
  every frame's picture and audio, the same with the JIT and the interpreter.
- Speed: `okfc bench <rom>` runs frames as the window does and nothing more. From power-on it
  mostly measures title and demo screens; `--play <movie>` measures play. Compare builds with
  `scripts/bench-compare.py`: it counts cycles in the kernel too, which does part of okfc's
  work (fastmem windows rebuilt with `mmap`, fastmem faults), and keeps the fewest of several
  runs, as runs vary by a few percent. Load on the other hardware thread of okfc's core
  doubles its cycles. Finding why a game is slow, or why a change made one slower, takes a
  profile, temporary counters in the code and rebuilds, dozens of tool calls: have a
  `profile-hotspot` agent do it.
- Checking a change for both: `scripts/check-regression.py --rom-path <dir>` builds the base
  (HEAD, plus a series' earlier patches with `--apply`) in a worktree of its own and the
  working tree, compares their `--hash` output on every ROM and movie, runs bench-compare and
  prints a summary. What it turns up (pictures or sound that differ, a slower build, movies
  that no longer load) means changing the code, after which a full check made before it has
  to run again. Doing so by hand has pitfalls, which its docstring explains.
- Whether a game looks right, which lockstep and `--hash` do not show: after a change to a
  mapper, the PPU or rendering, have `game-check` agents play the affected games and a
  `screen-debug` agent examine what they report as doubtful, a screen or a behaviour such as
  a return to the title or a save that did not come out (`game-check` reports doubts as
  faults on purpose, and most turn out to be the game's own), so that no screenshot is read
  and no trace or breakpoint investigation runs in the main conversation. Start one
  `screen-debug` per game, as soon as its `game-check` reports a doubt, and hand it the doubt
  as it was reported. Start the `game-check` agents in the background, one per
  ROM, as soon as a build loads it, and carry on with the checks above meanwhile. The movies
  they record go to `check-regression.py --movie`, which shows that a later build still draws
  what they looked at. Say in the summary what the games did not reach: a movie recorded with
  F6 gets the agents there.
- A later doubt, or any follow-up to a `game-check`, `screen-debug` or `profile-hotspot` agent,
  goes to a new agent, given the movie and the lines or figures of the old report that bear on
  it, unless the agent that has run is small and fresh: its finished notice shows under about
  80k `subagent_tokens` (its context size) and it finished less than 5 minutes ago. Then
  `SendMessage` reaches it with what it has learned still known (for `profile-hotspot`, its
  copy of the source too). Every call of an agent reads its whole conversation again, and an
  idle agent's cache is gone after 5 minutes.
- Code comments, logs and messages are written in English.

## MCP server

`okfc run [<rom>] --mcp stdio|http[:PORT]` serves the debugging tools; HTTP listens on
`http://127.0.0.1:PORT/mcp` (default port 6502). With `--headless` there is no window and
emulation starts paused.

- Call them with `scripts/okfc_mcp.py`, which connects only while a call runs and handles MCP
  sessions, SSE replies and images; from Python it also batches many calls, such as a whole
  memsearch loop. Its module docstring explains its commands, how it reads values and its
  Python interface.
- The native tools from `.mcp.json` (`okfc` on port 6502, `okfc-headless` over stdio) are
  usually turned off, as Claude Code connects enabled servers at startup. Use them when
  `mcp__okfc*` tools are present (screenshots come back inline), and otherwise the script.

Which instance to use:

- Port 6502 is normally the user's window: the game runs in real time and the user may be
  playing it (see below). If nothing listens there, ask the user to start it rather than
  opening a window on their desktop yourself.
- For anything that does not need the user's game, start a headless instance of your own
  (after `cargo build --release`) with `scripts/okfc_mcp.py start [<rom>]` and pass
  `--port 6503`; `okfc_mcp.py stop` ends it (a `pkill -f` pattern would also match the Bash
  tool's own shell). It keeps its own cheats and saved states, but shares the `.sav` files
  next to the ROM with the window (see below).
- To examine something the user saw in their game, ask them to record it (F6 starts and stops;
  the movie goes to `$XDG_DATA_HOME/okfc/movies/<sha1>.okmv`, default `~/.local/share/okfc/`)
  and start your instance with `okfc_mcp.py start <rom> --play <file>`. Emulation is
  deterministic, so it replays the input to the same moment; when the movie runs out, the
  input is yours.

### Working with a live session

- Pausing, stepping, `set_input` and memory writes change the game the user is playing. Ask
  first unless the user requested that change.
- Before experimenting, save a state with an explicit `path` and restore it afterwards. Never
  save without `path`: the default slot is the user's F5/F8 slot.
- Paths given to `save_state`, `load_state` and `load_rom` are resolved by the okfc process
  (relative to the directory the user started it in, usually the repository root), not by
  Claude's shell.
- `screenshot` returns the raw 256x240 picture. Garbage in the top and bottom 8 lines while
  scrolling vertically, and in the right 8 columns while scrolling horizontally with
  horizontal mirroring (e.g. Super Mario Bros. 3), is the game's own: TVs hid it, and the
  window crops it.

### Finding and changing game variables

- Narrow addresses down with `memsearch_start` / `memsearch_filter` while changing the value in
  game, then confirm one from the game's own code: `okfc disasm <rom> --writes 079F` lists the
  instructions in PRG-ROM that write it, with the two before each.
- `okfc disasm <rom>` disassembles PRG-ROM from the file, without a mapper: banks the game has
  not mapped in, and ROMs of boards okfc cannot run yet.
- Cheats added with `cheat_add` are saved per ROM and come back on the next start.
- Battery-backed PRG-RAM (in-game saves, e.g. Zelda) goes to a `.sav` file next to the ROM
  about a second after it changes and on quit. Writes to $6000-$7FFF on such cartridges, and
  loading a state, reach the user's save file.
