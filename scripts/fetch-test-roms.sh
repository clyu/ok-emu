#!/usr/bin/env bash
# Download third-party NES test ROMs (blargg et al.) used by the extended test suite.
# They are not committed; they land in tests/roms/external/ (gitignored).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/tests/roms/external"
URL="https://github.com/christopherpow/nes-test-roms/archive/refs/heads/master.zip"
SUITES=(
  instr_test-v5/rom_singles
  instr_misc/rom_singles
  instr_timing/rom_singles
  cpu_interrupts_v2/rom_singles
  cpu_dummy_writes
  cpu_exec_space
  cpu_reset
  ppu_vbl_nmi/rom_singles
  ppu_open_bus
  oam_read
  oam_stress
  apu_test/rom_singles
  apu_reset
  sprdma_and_dmc_dma
)

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
echo "Downloading $URL"
curl -sSfL -o "$TMP/roms.zip" "$URL"
mkdir -p "$TMP/x"
unzip -q "$TMP/roms.zip" -d "$TMP/x"
SRC="$TMP/x/nes-test-roms-master"
rm -rf "$DEST"
# nestest (CPU trace reference): the ROM and its log, kept with the other visual ROMs.
mkdir -p "$DEST/visual/other"
cp "$SRC/other/nestest.nes" "$SRC/other/nestest.log" "$DEST/visual/other/"
for suite in "${SUITES[@]}"; do
  mkdir -p "$DEST/$suite"
  find "$SRC/$suite" -maxdepth 1 -iname '*.nes' -exec cp {} "$DEST/$suite/" \;
done
echo "Installed $(find "$DEST" -iname '*.nes' | wc -l) ROMs into $DEST"
