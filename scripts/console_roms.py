"""The ROMs and input movies of the cores, for the scripts that run every one in a directory."""

from __future__ import annotations

from collections.abc import Collection
from pathlib import Path

# The extensions of each core's ROMs (`extensions` of its machine) and the magic number of its
# input movies (`MOVIE_MAGIC`), by the core's directory under cores/.
CORES = {
    "okfc": ((".nes",), b"OKFCMOVI"),
    "oksfc": ((".sfc", ".smc"), b"OKSFCMOV"),
    # Without .bin, which the core takes too: that may be a chip's firmware.
    "okmd": ((".md", ".gen", ".smd"), b"OKMDMOVI"),
}
ROM_SUFFIXES = tuple(s for suffixes, _ in CORES.values() for s in suffixes)
MOVIE_MAGICS = tuple(magic for _, magic in CORES.values())


def roms_in(directory: Path, suffixes: Collection[str] = ROM_SUFFIXES) -> list[Path]:
    """The ROMs directly in `directory` with one of the extensions `suffixes`, by name."""
    roms = [p for p in directory.iterdir() if p.is_file() and p.suffix.lower() in suffixes]
    return sorted(roms, key=lambda p: p.name.lower())
