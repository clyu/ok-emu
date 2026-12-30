"""The ROMs and input movies of the cores, for the scripts that run every one in a directory."""

from __future__ import annotations

import os
import re
from collections.abc import Collection
from pathlib import Path

# The extensions of each core's ROMs (`extensions` of its machine) and the magic number of its
# input movies (`MOVIE_MAGIC`), by the core's directory under cores/.
CORES = {
    "okfc": ((".nes",), b"OKFCMOVI"),
    "oksfc": ((".sfc", ".smc"), b"OKSFCMOV"),
    # A .bin may also be the firmware of a chip in a SNES cartridge, see is_rom.
    "okmd": ((".md", ".gen", ".smd", ".bin"), b"OKMDMOVI"),
    # An .exe may also be a program of another system, see is_rom.
    "okps": ((".cue", ".chd", ".m3u", ".iso", ".img", ".exe", ".psexe", ".ps-exe", ".psx"), b"OKPSMOVI"),
}
ROM_SUFFIXES = tuple(s for suffixes, _ in CORES.values() for s in suffixes)
MOVIE_MAGICS = tuple(magic for _, magic in CORES.values())


def is_rom(path: Path) -> bool:
    """Whether a file with an extension of ROM_SUFFIXES holds a ROM. A .bin does if its bytes 4
    to 7, where the Mega Drive's 68000 starts, give an even address within it: those of the
    SNES chips' firmware do not, nor do the tracks of a PlayStation disc, and not every test
    program has the header with "SEGA". An .exe does if it is a PlayStation's."""
    if path.suffix.lower() == ".exe":
        with path.open("rb") as f:
            return f.read(8) == b"PS-X EXE"
    if path.suffix.lower() != ".bin":
        return True
    with path.open("rb") as f:
        start = int.from_bytes(f.read(8)[4:], "big") & 0xFFFFFF
    return start % 2 == 0 and 8 <= start < path.stat().st_size


def roms_in(directory: Path, suffixes: Collection[str] = ROM_SUFFIXES) -> list[Path]:
    """The ROMs directly in `directory` with one of the extensions `suffixes`, by name."""
    files = [p for p in directory.iterdir() if p.is_file() and p.suffix.lower() in suffixes]
    return sorted(filter(is_rom, files), key=lambda p: p.name.lower())


def companions(rom: Path, cwd: Path = Path()) -> list[Path]:
    """The files besides `rom` that its core reads when ok-emu runs in the directory `cwd`: the
    firmware of the SNES's DSP chips, and for a PlayStation game the files that its cue sheet or
    playlist names, their .sbi files and the dumps of the console's BIOS and fonts of okps's own.
    Firmware, BIOS and fonts lie next to the game or in a directory `bios`: there, in `cwd` or in
    ok-emu's configuration directory."""
    config = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    places = (rom.parent, *(d / "bios" for d in (rom.parent, cwd, config / "ok-emu")))
    files = [p for p in dict.fromkeys(p for d in places for p in d.glob("*")) if p.is_file()]
    found = [p for p in files if p.match("dsp*.bin") and p != rom]
    if rom.suffix.lower() not in CORES["okps"][0]:
        return found
    sheets, seen = [rom], {rom}
    for sheet in sheets:
        named = [sheet.with_suffix(".sbi")]
        if sheet.suffix.lower() in (".cue", ".m3u"):
            text = sheet.read_text(encoding="utf-8", errors="replace").lstrip("\ufeff")
            if sheet.suffix.lower() == ".cue":
                names = [a or b for a, b in re.findall(r'^\s*FILE\s+(?:"([^"]*)"|(\S+))', text, re.M | re.I)]
            else:
                lines = (line.strip().split("|")[0] for line in text.splitlines())
                names = [line for line in lines if line and not line.startswith("#")]
            named += [sheet.parent / name.replace("\\", "/") for name in names]
        new = [p for p in named if p.is_file() and p not in seen]
        seen.update(new)
        sheets += new
    # The sizes of a dump and of what okps-font.py makes.
    bios = [p for p in files if p.stat().st_size in (1 << 19, 104682)]
    return found + sheets[1:] + [p for p in bios if p not in seen]
