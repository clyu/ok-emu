# OK-FC (Overkill FC)

NES/Famicom emulator in Rust: cycle-exact 6502 interpreter plus an x86-64 JIT with host-mapped
fastmem, dot-accurate PPU, Vulkan renderer, SDL3 frontend, and an MCP server for debugging.
Supported mappers: 0 (NROM), 1 (MMC1), 2 (UxROM) and 4 (MMC3; not MMC6).

Crates: `okfc-core` (cartridge, CPU, PPU, APU, mappers, arena), `okfc-jit`, `okfc-emu`
(emulator facade, debugger, memory search, cheats, session), `okfc-gfx` (Vulkan),
`okfc-mcp` (MCP tools), `okfc` (binary: CLI, SDL3 window, headless runner).

## Build and test

- Run `scripts/fetch-test-roms.sh` once after cloning. It puts third-party test ROMs,
  including `nestest.nes` and `nestest.log`, into `tests/roms/external/` (gitignored); tests
  that need them print "skipping" without them.
- Full check: `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace --release`
- JIT vs interpreter on any ROM, frame by frame:
  `OKFC_LOCKSTEP_ROM=<rom> cargo test --release -p okfc-jit --test differential -- lockstep_user_rom`
- Code comments, logs and messages are written in English.

## MCP server

`.mcp.json` defines two servers:

- `okfc` (HTTP, `http://127.0.0.1:6502/mcp`): attaches to a windowed instance the user started
  with `okfc run <rom> --mcp http`. The game runs in real time and the user may be playing.
- `okfc-headless` (stdio): Claude Code starts `./target/release/okfc run --headless --mcp stdio`
  (needs `cargo build --release` first). It starts paused with no ROM; use `load_rom`.

If the okfc tools are not available, ask the user to enable or reconnect the server with `/mcp`
(and, for `okfc`, to start the window with `--mcp http`). Do not work around it with curl or hand-written
JSON-RPC.

### Working with a live session

- Pausing, stepping, `set_input` and memory writes change the game the user is playing. Ask
  first unless the user requested that change.
- Before experimenting, save a state with an explicit `path` and restore it afterwards. Never
  save without `path`: the default slot is the user's F5/F8 slot.
- Paths given to `save_state`, `load_state` and `load_rom` are resolved by the okfc process
  (relative to the directory the user started it in, usually the repository root), not by
  Claude's shell.
- Numbers in tool arguments: JSON integers are decimal, strings are hex (`"C000"`, `"$C000"`,
  `"0xC000"`). Addresses in results are `$XXXX` strings.
- `screenshot` returns the raw 256x240 PPU output (no overscan or side crop); use `scale: 2`
  to read small text. Garbage in the top and bottom 8 lines while scrolling vertically, and in
  the right 8 columns while scrolling horizontally with horizontal mirroring (e.g. Super Mario
  Bros. 3), is normal game behaviour that TVs hid; the window crops both (`--overscan`,
  default 8 lines; side crop of 8 columns unless `--full-width`).

### Finding and changing game variables

- Narrow addresses down with `memsearch_start` / `memsearch_filter` while changing the value in
  game (`set_input` + `step_frame`), then confirm with `read_memory`.
- Prefer confirming an address from the game's own code instead of memory: read the
  `prg_rom` space, search for the store instruction and `disassemble` around it. Example (Super
  Mario Bros., star power): `LDA #$23; STA $079F; LDA #$40; STA $FB`.
- Cheats added with `cheat_add` are saved per ROM (`$XDG_DATA_HOME/okfc/cheats/<sha1>.json`,
  default `~/.local/share/okfc/cheats/`) and come back on the next start; for one-off changes
  use `write_memory` instead.
- Battery-backed PRG-RAM (in-game saves, e.g. Zelda) is written to a `.sav` file next to the
  ROM, named after it, about a second after it changes and on quit (`save_file` in
  `get_status`). Writes to $6000-$7FFF on such cartridges, and loading a state,
  therefore reach the user's save file: restore your state before leaving the session.
- Breakpoints and tracing make execution use the interpreter instruction by instruction, which
  is slower; remove them when done.
