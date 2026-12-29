#!/usr/bin/env python3
"""Make of a Japanese bitmap font the characters of okps's own BIOS.

Usage:
    okps-font.py FONT OUTPUT

PlayStation games draw text with the characters in the BIOS's ROM. okps's own BIOS, which it runs
without a dump of the console's, takes them from OUTPUT: `ok-emu run GAME --font OUTPUT`, or without
the option if OUTPUT lies next to the game or in a directory `bios` there, in the current directory
or in ~/.config/ok-emu, under any name (.okft is one that git ignores here). Without a font each
character is a question mark.

FONT is a BDF file (or .bdf.gz) of 16 dots or less whose characters go by JIS X 0208, JIS X 0213
(plane 1) or Unicode. The console's are 15 lines high and leave the 16th column free, so a font that
is drawn on 15x15 dots, like the console's own, loses nothing. Two in the public domain:
  * Izumi 16, on 15x15 dots: izmg16-2004-1.bdf (Gothic) and izlm16-2004-1.bdf (Mincho) from
    https://github.com/yu-izumiyama/izumi-bitmap-font
  * Shinonome 16, on 16x16: bdf/shnmk16.bdf (Gothic) and bdf/shnmk16min.bdf (Mincho) from
    http://openlab.ring.gr.jp/efont/shinonome/

A character that is 16 lines high has the two neighbouring lines drawn as one that differ the least.
One that FONT lacks becomes its question mark.

OUTPUT has the magic "OKPSFONT", the format's version (1) as a little-endian 32-bit number, and the
characters in the order of cores/okps/okps-core/src/bios/font.rs, which describes them.

Exit status: 0 with OUTPUT written, 2 without. The last line gives the findings and the exit status.
"""

from __future__ import annotations

import argparse
import gzip
import re
from collections.abc import Callable, Iterator
from itertools import islice
from pathlib import Path
from typing import NamedTuple

MAGIC = b"OKPSFONT"
VERSION = 1
LINES = 15
COLUMNS = 16
# The codes of Shift JIS that the console's characters have: those of JIS X 0208 up to its Cyrillic
# letters and lines, and the kanji of its level 1.
CODES = (range(0x8140, 0x84BF), range(0x889F, 0x9873))
COUNT = 3489
QUESTION_MARK = 0x8148


class Stop(Exception):
    """What keeps the font from being made."""


def codes() -> list[int]:
    """The codes of the characters, in their order in ROM."""

    def is_one(code: int) -> bool:
        try:
            code.to_bytes(2, "big").decode("shift_jis")
        except UnicodeDecodeError:
            return False
        return code & 0xFF >= 0x40

    found = [code for part in CODES for code in part if is_one(code)]
    assert len(found) == COUNT
    return found


def jis(code: int) -> list[int]:
    """The code of JIS X 0208, and of JIS X 0213's plane 1, of a code of Shift JIS."""
    lead, trail = divmod(code, 0x100)
    row, column = divmod(trail - 0x40 - (trail >= 0x80), 94)
    return [(0x21 + 2 * (lead - 0x81) + row) << 8 | 0x21 + column]


def unicode(code: int) -> list[int]:
    """The characters of Unicode that a code of Shift JIS stands for: some symbols have two."""
    return [ord(code.to_bytes(2, "big").decode(codec)) for codec in ("shift_jis", "cp932")]


CHARSETS: dict[str, Callable[[int], list[int]]] = {
    r"jisx0208\.\d+-0": jis,
    r"jisx0213\.\d+-1": jis,
    r"iso10646-1": unicode,
}


class Character(NamedTuple):
    """What a BDF file says of a character. The dots that it draws are `columns` wide and start at
    `left` and `top` in the character's box, which is `width` wide."""

    width: int
    columns: int
    left: int
    top: int
    # The rightmost dot in bit 0.
    lines: list[int]


class Font:
    """A BDF file."""

    def __init__(self, path: Path) -> None:
        data = path.read_bytes()
        if data[:2] == b"\x1f\x8b":
            data = gzip.decompress(data)
        lines = iter(data.decode("latin-1").splitlines())
        if not next(lines, "").startswith("STARTFONT"):
            raise Stop(f"{path} is no BDF font")
        header = {}
        for line in lines:
            key, _, value = line.partition(" ")
            if key == "CHARS":
                break
            header[key] = value.strip().strip('"')
        try:
            # The name ends in the character set, for a font without the properties.
            named = header.get("FONT", "").rsplit("-", 2)[-2:]
            properties = [header.get("CHARSET_REGISTRY"), header.get("CHARSET_ENCODING")]
            self.charset = "-".join(properties if all(properties) else named).lower()
            width, height, _, bottom = map(int, header["FONTBOUNDINGBOX"].split())
            self.ascent = int(header.get("FONT_ASCENT", height + bottom))
            self.height = self.ascent + int(header.get("FONT_DESCENT", -bottom))
            self.characters = dict(self.read(lines, width))
        except (KeyError, ValueError, StopIteration) as e:
            raise Stop(f"{path} is damaged: {e!r}") from e

    def read(self, lines: Iterator[str], width: int) -> Iterator[tuple[int, Character]]:
        code, box = -1, (0, 0, 0, 0)
        for line in lines:
            key, *values = line.split() or [""]
            if key == "ENCODING":
                code = int(values[0])
            elif key == "DWIDTH":
                width = int(values[0])
            elif key == "BBX":
                box = tuple(map(int, values))
            elif key == "BITMAP":
                columns, count, left, bottom = box
                texts = [text.strip() for text in islice(lines, count)]
                dots = [int(text, 16) >> 4 * len(text) - columns for text in texts]
                yield code, Character(width, columns, left, self.ascent - bottom - count, dots)


def drawn(character: Character, height: int) -> tuple[bytes, bool]:
    """A character of a font of this height as the console has it, and whether two of its lines
    became one."""
    width, columns, left, top, lines = character
    all_dots = 0
    for line in lines:
        all_dots |= line
    if not all_dots:
        return bytes(2 * LINES), False
    while not lines[0]:
        top, lines = top + 1, lines[1:]
    while not lines[-1]:
        lines = lines[:-1]
    first = left + columns - all_dots.bit_length()
    end = left + columns - (all_dots & -all_dots).bit_length() + 1
    if end - first > COLUMNS or len(lines) > LINES + 1:
        raise Stop(f"a character has {end - first}x{len(lines)} dots; {COLUMNS}x{LINES + 1} are the most that fit")
    joined = len(lines) > LINES
    if joined:
        # Of pairs that differ as little, the one in the middle, away from the ends of strokes.
        pairs = range(len(lines) - 1)
        n = min(pairs, key=lambda n: ((lines[n] ^ lines[n + 1]).bit_count(), abs(2 * n - len(pairs))))
        lines = [*lines[:n], lines[n] | lines[n + 1], *lines[n + 2 :]]
    # The box goes in the middle of 15x15 dots, half a dot to the left and down, unless dots get lost.
    right = min(max((COLUMNS - 1 - width) // 2, -first), COLUMNS - end)
    top = min(max(top + (LINES + 1 - height) // 2, 0), LINES - len(lines))
    # From the font's bit 0 to the console's.
    shift = COLUMNS - left - columns - right
    placed = [0] * top + [line << shift if shift >= 0 else line >> -shift for line in lines]
    placed += [0] * (LINES - len(placed))
    return b"".join(line.to_bytes(2, "big") for line in placed), joined


def convert(source: Path, output: Path) -> str:
    font = Font(source)
    in_font = next((f for name, f in CHARSETS.items() if re.fullmatch(name, font.charset)), None)
    if in_font is None:
        raise Stop(f"the characters go by {font.charset}, not JIS X 0208, JIS X 0213 (plane 1) or Unicode")
    if font.height > LINES + 1:
        raise Stop(f"the font is {font.height} lines high; {LINES + 1} are the most that fit")
    found = {code: next((c for c in in_font(code) if c in font.characters), None) for code in codes()}
    if found[QUESTION_MARK] is None:
        raise Stop("the font has no full-width question mark: is it a Japanese one?")
    missing = [code for code, c in found.items() if c is None]
    shown = [font.characters[found[QUESTION_MARK] if c is None else c] for c in found.values()]
    characters = [drawn(character, font.height) for character in shown]
    output.write_bytes(MAGIC + VERSION.to_bytes(4, "little") + b"".join(data for data, _ in characters))
    if missing:
        names = "".join(code.to_bytes(2, "big").decode("shift_jis") for code in missing[:40])
        print(f"not in the font: {names}{'...' if len(missing) > 40 else ''}")
    joined = sum(joined for _, joined in characters)
    return (
        f"{output} written with {COUNT} characters, {len(missing)} of them missing in the font, "
        f"{joined} with two lines joined to fit"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("font", metavar="FONT", type=Path)
    parser.add_argument("output", metavar="OUTPUT", type=Path)
    args = parser.parse_args()
    try:
        result, status = convert(args.font, args.output), 0
    except (Stop, OSError) as e:
        result, status = str(e), 2
    print(f"okps-font: {result}; exit status {status}")
    return status


if __name__ == "__main__":
    raise SystemExit(main())
