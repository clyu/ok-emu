# OK-FC (Overkill FC)

NES/Famicom emulator in Rust: cycle-exact 6502 interpreter plus an x86-64 JIT with host-mapped
fastmem, dot-accurate PPU, Vulkan renderer, SDL3 frontend, and an MCP server for debugging.
The supported mappers are the arms of `Mapper::new` in `crates/okfc-core/src/mapper/mod.rs`,
whose documentation ends with what adding one touches besides its module (hooks that silently
default for boards they leave out, tests).

Crates: `okfc-core` (cartridge, CPU, PPU, APU, mappers, arena), `okfc-jit`, `okfc-emu`
(emulator facade, debugger, memory search, cheats, session), `okfc-gfx` (Vulkan),
`okfc-mcp` (MCP tools), `okfc` (binary: CLI, SDL3 window, headless runner).

This file is read at the start of every conversation, whatever its task: it says which tools
exist and when to use them, and what goes wrong without knowing it. Their options and output
belong in their `--help` and docstrings, read when they are used.

## Build and test

- Run `scripts/fetch-test-roms.sh` once after cloning; tests whose third-party ROMs are
  missing print "skipping" and pass.
- Full check: `scripts/full-check.py` (fmt, clippy, `cargo test --workspace --release`). It
  takes minutes, keeps every step's output in `target/full-check/` and summarizes failures,
  diagnostics and skipped tests. Runs filtered through grep or tail kept being repeated to see
  what the filter had dropped: search the logs instead, and run it again only after a change.
- Exactness of the fast paths: `okfc lockstep <rom>` runs the JIT, the interpreter and a PPU
  stepped dot by dot side by side and stops at the first frame in which they differ. Changes
  to the JIT or the batched PPU must keep them alike, and the tests only cover small programs.
  To check a stretch of play, such as one where a game goes wrong, record it (F6) and pass it
  with `--play`.
- Equivalence of builds: `okfc run <rom> --headless --hash [--play <movie>]` prints hashes of
  every frame's picture and audio. A change that must not alter emulation, such as an
  optimization, has to keep them on several ROMs and movies; the JIT and the interpreter give
  the same ones.
- Speed: `okfc bench <rom>` runs frames as the window does and nothing more. Use it rather than
  a temporary benchmark program, which easily differs from the window (one paid for shifting
  the full audio buffer every frame). From power-on it mostly measures title and demo screens:
  to measure play, record a movie and pass it with `--play`. Compare builds with
  `scripts/bench-compare.py`: it counts cycles in the kernel too, which does part of okfc's
  work (fastmem windows rebuilt with `mmap`, fastmem faults), and keeps the fewest of several
  runs, as runs vary by a few percent. Load on the other hardware thread of okfc's core
  doubles its cycles, so run nothing heavy, such as a build, alongside, and measure a ROM it
  marks again before believing it.
- Checking a change for both: `scripts/check-regression.py --rom-path <dir>` builds the base
  (HEAD, plus a series' earlier patches with `--apply`) in a worktree of its own and the
  working tree, compares their `--hash` output on every ROM and movie, runs bench-compare and
  prints a summary. Prefer it to doing so by hand, whose pitfalls its docstring explains. A
  change meant to alter emulation still lists its ROMs as differing: check that they are the
  ones expected.
- Looking at games: the `game-check` agent, rather than playing in this conversation, where
  getting past title screens and menus takes dozens of turns that each reread the whole
  conversation. Look at the screenshots it names before believing its verdict either way: it
  reports doubtful screens as faults on purpose, and on King Kong 2 it caught a wrong CHR bank
  and a wrong mirroring, but called a correct build doubtful because its field never scrolled.
- Code comments, logs and messages are written in English.

## MCP server

`okfc run [<rom>] --mcp stdio|http[:PORT]` serves the debugging tools; HTTP listens on
`http://127.0.0.1:PORT/mcp` (default port 6502). With `--headless` there is no window and
emulation starts paused.

- Call them with `scripts/okfc_mcp.py`, which connects only while a call runs, rather than with
  curl or JSON-RPC by hand: it handles MCP sessions, SSE replies and images.
  - `okfc_mcp.py [--port N] tools [NAME...]` lists tool signatures, or the schemas of those
    named.
  - `okfc_mcp.py [--port N] call TOOL key=value ...` reads each value by its parameter's type:
    addresses and register values are hex, so `address=6000` is $6000 (leave out the `$`,
    which the shell expands); lists join names with `+` (`buttons=a+right`); other values are
    JSON when they parse (`count=16`). Images are saved under `target/okfc-mcp/` and their
    paths printed; view them with Read.
  - From Python, to batch many calls such as a whole memsearch loop: `sys.path.insert(0,
    "scripts")`, `from okfc_mcp import Client`, `with Client(port=N) as c: c.text(...)`. Its
    module docstring has the rest.
- The native tools from `.mcp.json` (`okfc` on port 6502, `okfc-headless` over stdio) are
  usually turned off, as Claude Code connects enabled servers at startup. Use them when
  `mcp__okfc*` tools are present (screenshots come back inline), and otherwise the script,
  without asking the user to enable them.

Which instance to use:

- Port 6502 is normally the user's window: the game runs in real time and the user may be
  playing it (see below). If nothing listens there, ask the user to start it rather than
  opening a window on their desktop yourself.
- For anything that does not need the user's game, start a headless instance of your own
  (after `cargo build --release`) with `scripts/okfc_mcp.py start [<rom>]` and pass
  `--port 6503`; `okfc_mcp.py stop` ends it (a `pkill -f` pattern would also match the Bash
  tool's own shell). It keeps its own cheats and saved states, but shares the `.sav` files
  next to the ROM with the window (see below): load a copy of a battery-backed ROM if you will
  write its PRG-RAM.
- To examine something the user saw in their game, ask them to record it (F6 starts and stops;
  the movie goes to `$XDG_DATA_HOME/okfc/movies/<sha1>.okmv`, default `~/.local/share/okfc/`)
  and start your instance with `okfc_mcp.py start <rom> --play <file>`. Emulation is
  deterministic, so it replays the input to the same moment; `outcome.stop` is `movie_end`
  when the movie runs out, and the input is then yours.

### Working with a live session

- Pausing, stepping, `set_input` and memory writes change the game the user is playing. Ask
  first unless the user requested that change.
- Before experimenting, save a state with an explicit `path` and restore it afterwards. Never
  save without `path`: the default slot is the user's F5/F8 slot.
- Paths given to `save_state`, `load_state` and `load_rom` are resolved by the okfc process
  (relative to the directory the user started it in, usually the repository root), not by
  Claude's shell.
- In tool arguments, JSON integers are decimal and strings are hex (`"C000"`, `"$C000"`);
  counts and frame and cycle numbers are plain integers.
- `screenshot` returns the raw 256x240 picture; use `scale: 2` to read small text. Garbage in
  the top and bottom 8 lines while scrolling vertically, and in the right 8 columns while
  scrolling horizontally with horizontal mirroring (e.g. Super Mario Bros. 3), is the game's
  own: TVs hid it, and the window crops it.

### Finding and changing game variables

- Narrow addresses down with `memsearch_start` / `memsearch_filter` while changing the value in
  game, then confirm one from the game's own code: `okfc disasm <rom> --writes 079F` lists the
  instructions in PRG-ROM that write it, with the two before each (Super Mario Bros., star
  power: `LDA #$23; STA $079F`).
- `okfc disasm <rom>` disassembles PRG-ROM from the file, without a mapper: banks the game has
  not mapped in, and ROMs of boards okfc cannot run yet. Which bytes are code is not known, so
  a wide `--writes` range also lists some writes that are data.
- Cheats added with `cheat_add` are saved per ROM and come back on the next start; use
  `write_memory` for one-off changes.
- Battery-backed PRG-RAM (in-game saves, e.g. Zelda) goes to a `.sav` file next to the ROM
  about a second after it changes and on quit. Writes to $6000-$7FFF on such cartridges, and
  loading a state, therefore reach the user's save file: restore your state before leaving
  the session.
- Breakpoints and tracing make execution use the interpreter instruction by instruction, which
  is slower; remove them when done.
