"""The ROMs and input movies of the cores, for the scripts that run every one in a directory."""

from __future__ import annotations

from collections.abc import Collection
from pathlib import Path

# The extensions of each core's ROMs (`extensions` of its machine) and the magic number of its
# input movies (`MOVIE_MAGIC`), by the core's directory under cores/.
CORES = {
    "okfc": ((".nes",), b"OKFCMOVI"),
    "oksfc": ((".sfc", ".smc"), b"OKSFCMOV"),
    # A .bin may also be the firmware of a chip in a SNES cartridge, see is_rom.
    "okmd": ((".md", ".gen", ".smd", ".bin"), b"OKMDMOVI"),
}
ROM_SUFFIXES = tuple(s for suffixes, _ in CORES.values() for s in suffixes)
MOVIE_MAGICS = tuple(magic for _, magic in CORES.values())


def is_rom(path: Path) -> bool:
    """Whether a file with an extension of ROM_SUFFIXES holds a ROM. A .bin does if its bytes 4
    to 7, where the Mega Drive's 68000 starts, give an even address within it: those of the
    SNES chips' firmware do not, and not every test program has the header with "SEGA"."""
    if path.suffix.lower() != ".bin":
        return True
    with path.open("rb") as f:
        start = int.from_bytes(f.read(8)[4:], "big") & 0xFFFFFF
    return start % 2 == 0 and 8 <= start < path.stat().st_size


def roms_in(directory: Path, suffixes: Collection[str] = ROM_SUFFIXES) -> list[Path]:
    """The ROMs directly in `directory` with one of the extensions `suffixes`, by name."""
    files = [p for p in directory.iterdir() if p.is_file() and p.suffix.lower() in suffixes]
    return sorted(filter(is_rom, files), key=lambda p: p.name.lower())
