---
name: check-screen
description: What an emulation fault looks like on the NES, SNES, Mega Drive and PlayStation, what is normal there, and how to trace a doubtful screen or behaviour to the game or to the core. Use it when checking that games look right after a change, or when a screen looks wrong.
---

## Reaching the scenes

The docstring of `scripts/ok_emu_mcp.py` tells how to explore a game from saved states with
`batch`. Write to `target/check-screen/<game>/`.

- Look at the title, the start of play and the scenes that the change reaches, while the screen
  scrolls and when it changes (a new area, a cut scene, a menu): that is when games switch
  graphics banks and mirroring. 2000 to 5000 frames of play usually do.
- `batch`'s step `sheet` shows a stretch of the game, or a whole movie, in one or a few pictures,
  and the command `sheet` puts those of two builds side by side; the docstring explains both.
- Games ignore input while a screen fades or loads, and often a button still held from the
  previous screen: press when a screenshot shows the screen waiting, for about 5 frames, with 30
  between taps. Holding Start for long pauses many games.
- `--press power@N` keeps the battery's saves, so a save made before it shows after it (a
  continue option on the title, the game resumed where it was saved).
- Keep the list of presses that got somewhere and record it (`--record`): the movie brings a
  doubtful frame back, and `lockstep --play` and `check-regression.py --movie` take it.

## Signs of a fault

When a screen looks wrong, take a few more around it to tell a fault from a transition. Noise
where a logo or text should be, a playfield of one repeated tile, or a pattern too regular for
scenery is a doubt to trace, not something to explain away as the artist's intention.

- Blocks of noise, checkerboards or stripes, letters or pieces of other graphics in the scenery,
  sprites made of wrong pieces: usually a wrong graphics bank or tile address, so it tends to
  cover the whole background, all the sprites, or one of them.
- Scenery that vanishes, repeats or changes as the screen scrolls, or a playfield much plainer
  than the rest of the game: wrong nametable mirroring or tilemap size. A few frames apart, the
  scene should slide, not jump.
- A status bar that shakes, or a split screen cut at the wrong line: interrupt timing.
- A layer missing, or covering what it should be behind (scenery over the characters).
- The right shapes in wrong colours, or the right colours in wrong shapes: a wrong palette or
  number of colours per tile.
- A screen that stays black or one colour, or a game that stops responding: a crash.

Normal, as screenshots are the raw picture:

- All: sprites missing in one screenshot (games flicker them when there are many), black frames
  between screens, a demo that starts by itself on the title screen.
- NES: garbage in the top and bottom 8 lines while scrolling vertically, and in the right 8
  columns while scrolling horizontally (e.g. Super Mario Bros. 3), which TVs hid; a blank left 8
  columns.
- SNES: line 0 black, and lines 225-239 in games that use 224 lines.
- Mega Drive: 8 lines above and 8 below the picture in one colour, with dots of other colours in
  them (a game changing the palette); a left column of 16 dots that does not follow the rest
  when columns scroll vertically apart.
- PlayStation: textures that bend and swim and edges that jump by a dot, as polygons have neither
  perspective nor fractions of a dot; seams of a dot between polygons; a dither pattern; black
  borders of a picture smaller than the screen; blocks around what moves in a movie.

## The game's own, or a fault

Most doubts turn out to be the game's own. That rests on its data: the tiles, attributes and
palette it wrote are what the screen shows, and nothing in the board or the video chip made the
screen differ from them. That a picture looks like scenery is no evidence. A fault is the first
place where the core does something else than the hardware does. If `lockstep` over the movie finds
no difference, it lies in logic that the engines share (the board, the video chip's model), not in
a fast path.

Establish what the game wrote, and on which line, with write breakpoints, and what the board and
the video chip made of it:

- NES: the nametables, attributes, palette, OAM and scroll come through $2000-$2007 and $4014,
  the board's registers are usually at $8000-$FFFF; the stop's `ppu` is where each write fell.
  `render_nametables`, `render_pattern_tables`, `get_ppu_state` and the mapper in `get_status`
  show the state at the stop. Follow a wrong tile from its id, through the CHR bank mapped on
  that line, to its pattern bytes, and its attribute, through the palette, to its colours.
  `ok-emu disasm <rom> --start irq` shows the IRQ handler, `--writes <addr>` who writes an
  address.
- SNES: VRAM, CGRAM, OAM and the registers $2100-$2133, which games often change from line to line
  with HDMA or an IRQ; breakpoints on $002100-$002133 also stop at the writes of DMA and HDMA,
  and one on $802100-$802133 at those of code that writes them through bank $80.
  `get_ppu_state`, `get_dma_state`, `render_bg_layer`, `render_tiles` (with the BG's bits per dot
  and tile address) and `render_palette` show them, `read_memory` the vram, cgram and oam spaces.
- Mega Drive: VRAM (tiles, the maps of planes A and B and the window, the tables of sprites and
  horizontal scroll), CRAM, VSRAM and the VDP's registers, all written through $C00000-$C00007 and
  by DMA. Breakpoints there give the 68000's writes, not DMA's words: for those, break on writes
  to the RAM that DMA took them from. `get_vdp_state`, `get_sprites` (in the order the VDP goes
  through them), `render_plane`, `render_tiles` and `render_palette` show them, and `silence`
  leaves layers out of the picture.
- PlayStation: the picture is a part of VRAM (`display` in `get_gpu_state`), where the game draws
  and keeps its textures and palettes. `render_vram` shows any of it, with `bits` and `palette` as a
  polygon takes its texture. If a texture is wrong in VRAM, look at what put it there: a write
  breakpoint on $1F801810 stops at the processor's commands, not at those that DMA channel 2 sends,
  for which break on writes to the RAM it took them from. If it is right, look at the commands that
  drew with it. Points at wrong places come from the GTE (`get_gte_state`), whose flag register
  tells of what went out of range.

For a behaviour (a return to the title, a hang, a save that does not come out), find the path the
code took: stop shortly before it, record with `get_trace enable=N`, which keeps the last N
instructions from then on, and follow the jumps back to the variable or register that decided it.
It is the game's own if the values that path read are what the hardware would give.

`batch` starts an emulator per call, so for a long trace use a session from Python (`StdioClient`),
and print the values that decide rather than hundreds of lines.
