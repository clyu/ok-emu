# OK-FC (Overkill FC)

NES/Famicom emulator in Rust: cycle-exact 6502 interpreter plus an x86-64 JIT with host-mapped
fastmem, dot-accurate PPU, Vulkan renderer, SDL3 frontend, and an MCP server for debugging.
Supported mappers: 0 (NROM), 1 (MMC1), 2 (UxROM), 3 (CNROM), 4 (MMC3; not MMC6), 5 (MMC5),
7 (AxROM), 9 (MMC2), 10 (MMC4), 16 (Bandai FCG-1/2 and LZ93D50 with 24C02 EEPROM), 19 (Namco
129/163 with audio), 21, 22, 23 and 25 (VRC2a-c and VRC4a-f), 24 and 26 (VRC6a/b), 65 (Irem
H3001), 66 (GxROM), 69 (Sunsoft FME-7, 5A and 5B), 73 (VRC3), 75 (VRC1) and 85 (VRC7a/b). What
adding a mapper touches besides its module (hooks that silently default for boards they leave
out, the lists of supported mappers, tests) is listed at the end of the documentation of
`crates/okfc-core/src/mapper/mod.rs`.

Crates: `okfc-core` (cartridge, CPU, PPU, APU, mappers, arena), `okfc-jit`, `okfc-emu`
(emulator facade, debugger, memory search, cheats, session), `okfc-gfx` (Vulkan),
`okfc-mcp` (MCP tools), `okfc` (binary: CLI, SDL3 window, headless runner).

## Build and test

- Run `scripts/fetch-test-roms.sh` once after cloning. It puts third-party test ROMs,
  including `nestest.nes` and `nestest.log`, into `tests/roms/external/` (gitignored); tests
  that need them print "skipping" without them.
- Full check: `scripts/full-check.py` runs `cargo fmt --all --check`, `cargo clippy --workspace
  --all-targets -- -D warnings` and `cargo test --workspace --release`, keeps each one's whole
  output in `target/full-check/` and prints a summary: failed tests with their messages,
  compiler diagnostics, the tests that printed "skipping". The tests take minutes (more than
  Bash's default timeout), and runs filtered through grep or tail kept being run again, even
  twice in one command, to see what the filter had dropped: search the logs instead, and run
  the check again only after a change. Arguments after `--` take the place of `--workspace`
  (`scripts/full-check.py --steps test -- -p okfc-jit --test differential h3001`).
- Exactness of the fast paths: `okfc lockstep <rom> [--play <movie>] [--frames N]` runs the
  JIT, the interpreter and a PPU stepped dot by dot side by side, and stops at the first frame
  in which they differ, naming the fields that do and, for the JIT, the instruction. Changes to
  the JIT or the batched PPU must keep them alike, and the tests only cover small programs. It
  feeds pseudo-random input from power-on; to check a stretch of play, such as one where a
  game goes wrong, record it (F6) and pass it with `--play`. With `--save-movie <file>` it
  writes the run from the frame that differs on, which checks again in a moment and loads into
  an MCP instance (`--play`) at the start of that frame.
- Speed of builds: `okfc bench <rom> [--play <movie>] [--repeat N]`. It measures how fast
  okfc can emulate, so it runs frames as the window does and nothing more: checks that would
  slow it, such as hashing every frame, belong in other commands. Use it rather than a
  temporary benchmark program, which easily differs from what the window does (one that never
  took the audio paid for shifting the full buffer every frame).
  - It runs from power-on without input, which mostly measures title and demo screens; to
    measure play, record a movie (F6, or `okfc run <rom> --headless --record <file> --press
    ...`) and pass it with `--play`.
  - It reports wall, user and system time. Single runs vary by a few percent, so compare the
    fastest of several (`--repeat`), or `perf stat -e cycles:u,cycles:k`, and copy each
    build's binary aside, as the next build replaces `target/release/okfc`. Cycles leave out
    the time okfc waits for the CPU. Count the kernel's too: bank switches that rebuild a
    fastmem window call `mmap`, and fastmem accesses fault into a signal handler, so a change
    can show mostly there (keeping 64 fastmem windows cut one game's cycles by 36%, 29 points
    of it in the kernel).
  - `scripts/bench-compare.py --old <okfc> --new <okfc> --rom-path <dir>` compares two builds
    over every `.nes` in a directory. It counts `okfc bench` under `perf stat` with the builds
    taking turns, keeps each build's fewest cycles of `--repeat` runs, and reports the change
    in cycles, split into user space and kernel, and in user-space instructions, marking ROMs
    that take more than `--threshold` (3%) more cycles; its docstring explains why. It needs
    `kernel.perf_event_paranoid` at most 1, runs from power-on only, and leaves save files
    alone, so the user's ROM directory will do.
    - Cycles still double while another program runs on the other hardware thread of okfc's
      core, and the fewest of several runs only gets past load that comes and goes: run
      nothing heavy alongside, such as a build.
    - Its results vary by a percent or two, so measure a marked ROM again before believing
      it. Instructions barely vary: a change in user cycles without one in instructions comes
      from caches, branch prediction or code alignment, or from noise.
- Equivalence of builds: `okfc run <rom> --headless --hash [--play <movie>] [--frames N]`
  prints hashes of every frame's picture and audio. A change that must not alter emulation,
  such as an optimization, has to leave them unchanged on several ROMs and movies; the JIT
  and the interpreter give the same ones.
- Checking a change for both: `scripts/check-regression.py --rom-path <dir> [--base <rev>]
  [--apply <patch>...] [--movie <file or dir>...] [--no-bench]` builds the base (HEAD by
  default, with the patches of a series' earlier changes applied) in a worktree of its own,
  and the working tree, then compares their `--hash` output on every ROM and movie and runs
  bench-compare, printing only a summary. Prefer it to doing so by hand: the base need not be
  built before the change is made, an unchanged base is not built again, and the pitfalls of
  building it elsewhere are handled (its docstring explains them). A change meant to alter
  emulation still lists its ROMs as differing: check that they are the ones expected.
- Looking at games: the `game-check` agent (`.claude/agents/game-check.md`, a small model)
  plays a ROM headless, reports what its screens show and records the play as a movie for
  `lockstep` and `--hash`. Use it after a change that can alter pictures, such as a new
  mapper, rather than playing in this conversation: getting past title screens and menus
  takes dozens of turns, each rereading the whole conversation. Tell it what changed and
  which scenes use it, and give it a movie that reaches them if there is one, as it may not
  find its way in a game. It reports doubtful screens as faults on purpose, so look at the
  screenshots it names before believing either verdict; on King Kong 2 it caught a wrong CHR
  bank and a wrong mirroring, and called a correct build doubtful because its field never
  scrolled.
- Code comments, logs and messages are written in English.

## MCP server

`okfc run [<rom>] --mcp stdio|http[:PORT]` serves the debugging tools; HTTP listens on
`http://127.0.0.1:PORT/mcp` (default port 6502). With `--headless` there is no window and
emulation starts paused (load a ROM with `load_rom` if none was given). Two ways to call them:

- `scripts/okfc_mcp.py` (stdlib Python, run through Bash) connects only while a call runs, so
  use it whenever you need the emulator; nothing has to be enabled first. One Python script
  can also batch many calls, such as a whole memsearch loop, in a single step.
  - `scripts/okfc_mcp.py [--port N] tools [NAME...]` lists tool signatures; with names, it
    prints their full schemas.
  - `scripts/okfc_mcp.py [--port N] call TOOL key=value ...` reads each value by the type of
    its parameter: addresses and register values (`hex` in the list of tools) are hex, so
    `address=6000` is $6000 (leave out the `$`, which the shell takes for a variable unless
    quoted); lists take names joined by `+` or `,` (`buttons=a+right`); other values are JSON
    when they parse (`count=16`, `hard=true`) and strings otherwise. Images (`screenshot`,
    `render_*`) are saved under `target/okfc-mcp/` and their paths printed; view them with Read.
  - From Python: `sys.path.insert(0, "scripts")`, `from okfc_mcp import Client`, then
    `with Client(port=N) as c: c.text("get_status")`. `c.call("step_frame", count=2)` (or with
    a dict of arguments) returns the content blocks and raises `ToolError`, also for an unknown
    tool or argument. It writes images to files under `target/okfc-mcp/` and gives their
    `path` in place of the base64 data, which would flood the context when a result is printed.
    `c.save_images(blocks, stem)` renames them after `stem`, which may include a directory, and
    returns their paths.
  - Prefer it to hand-written curl or JSON-RPC: it already handles MCP sessions, SSE replies
    and images.
- Native tools from `.mcp.json` (`okfc` on port 6502, `okfc-headless` over stdio). Claude Code
  connects enabled servers at startup, so they are usually turned off. When `mcp__okfc*` tools
  are present, use them (screenshots come back inline); otherwise use the script rather than
  asking the user to enable them.

Which instance to use:

- Port 6502 is normally the user's window (`okfc run <rom> --mcp http`): the game runs in real
  time and the user may be playing it (see below). If nothing listens there, ask the user to
  start it rather than opening a window on their desktop yourself.
- For experiments and anything that does not need the user's game, start your own headless
  instance (after `cargo build --release`) with `scripts/okfc_mcp.py start [<rom>]`, then pass
  `--port 6503`. It keeps its state between calls and leaves the user's game alone. `start`
  waits until it answers, runs it apart from the window's cheat lists and saved states, and
  replaces the one it started before, as after a build; `okfc_mcp.py stop` ends it when done,
  by the PID `start` saved (a `pkill -f` pattern would also match the Bash tool's own shell,
  whose command line contains it). While it runs, calls without a port are refused rather
  than sent to the window. It still shares the `.sav` files next to the ROM with the window
  (see below), so load a copy of a battery-backed ROM if you will write its PRG-RAM.
- To examine something the user saw in their game, ask them to record it (F6 starts and stops;
  the movie goes to `$XDG_DATA_HOME/okfc/movies/<sha1>.okmv`, default `~/.local/share/okfc/`)
  and start your instance with `okfc_mcp.py start <rom> --play <file>`. Emulation is
  deterministic, so it loads the movie's start state and replays the input to the same moment;
  `get_status` shows the movie frame, and `outcome.stop` is `movie_end` when it runs out (then
  the input is yours).

### Working with a live session

- Pausing, stepping, `set_input` and memory writes change the game the user is playing. Ask
  first unless the user requested that change.
- Before experimenting, save a state with an explicit `path` and restore it afterwards. Never
  save without `path`: the default slot is the user's F5/F8 slot.
- Paths given to `save_state`, `load_state` and `load_rom` are resolved by the okfc process
  (relative to the directory the user started it in, usually the repository root), not by
  Claude's shell.
- Addresses and register values in tool arguments: JSON integers are decimal, strings are hex
  (`"C000"`, `"$C000"`, `"0xC000"`). Counts and frame and cycle numbers are plain integers.
  Addresses in results are `$XXXX` strings.
- `screenshot` returns the raw 256x240 PPU output (no overscan or side crop); use `scale: 2`
  to read small text. Garbage in the top and bottom 8 lines while scrolling vertically, and in
  the right 8 columns while scrolling horizontally with horizontal mirroring (e.g. Super Mario
  Bros. 3), is normal game behaviour that TVs hid; the window crops both (`--overscan`,
  default 8 lines; side crop of 8 columns unless `--full-width`).

### Finding and changing game variables

- Narrow addresses down with `memsearch_start` / `memsearch_filter` while changing the value in
  game (`set_input` + `step_frame`), then confirm with `read_memory`.
- Prefer confirming an address from the game's own code instead of memory: `okfc disasm <rom>
  --writes 079F` lists the instructions in all of PRG-ROM that write it, with the two before
  each. Example (Super Mario Bros., star power): `LDA #$23; STA $079F; LDA #$40; STA $FB`.
- `disassemble` shows what the CPU sees in the running game. For banks the game has not
  mapped in, and for a ROM okfc cannot run yet (one of a board being added), `okfc disasm
  <rom>` reads PRG-ROM from the file: `--offset` and `--origin` place a bank, `--start irq`
  starts at a vector, and `--writes 8000-FFFF` shows how the game writes the board's
  registers. Which bytes are code is not known, so a wide range also lists some writes that
  are data.
- Cheats added with `cheat_add` are saved per ROM (`$XDG_DATA_HOME/okfc/cheats/<sha1>.json`,
  default `~/.local/share/okfc/cheats/`) and come back on the next start; for one-off changes
  use `write_memory` instead.
- Battery-backed PRG-RAM (in-game saves, e.g. Zelda) is written to a `.sav` file next to the
  ROM, named after it, about a second after it changes and on quit (`save_file` in
  `get_status`). Writes to $6000-$7FFF on such cartridges, and loading a state,
  therefore reach the user's save file: restore your state before leaving the session.
- Breakpoints and tracing make execution use the interpreter instruction by instruction, which
  is slower; remove them when done.
