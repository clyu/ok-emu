#!/usr/bin/env bash
# Download the third-party test ROMs that the cores' extended tests use: fetch-test-roms.sh
# [--large] [CORE...], every core's by default. They are not committed; each core's land in
# cores/<core>/tests/roms/external/ (gitignored), which the download replaces. --large also
# fetches the whole of the suites that take gigabytes (the SingleStepTests of the 65816, the
# 68000 and the Z80), of which the tests use a sample otherwise.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LARGE=0
if [[ "${1:-}" == --large ]]; then
  LARGE=1
  shift
fi
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# okfc: NES test ROMs (blargg et al.).
fetch_okfc() {
local DEST="$ROOT/cores/okfc/tests/roms/external" suite
local URL="https://github.com/christopherpow/nes-test-roms/archive/refs/heads/master.zip"
local SUITES=(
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
  mmc3_test_2/rom_singles
  # CNROM: reads CHR through $2007 across CHR bank switches.
  ppu_read_buffer
  # The combined multi-test ROMs of the suites above run every test in one MMC1 image, which
  # switches PRG banks between the tests.
  instr_test-v5
  instr_misc
  instr_timing
  cpu_interrupts_v2
  ppu_vbl_nmi
  apu_test
)
# Suites without the $6000 result protocol. They are only used for equivalence tests (JIT vs
# interpreter, fast vs dot-by-dot PPU) and land in visual/. Only images for supported mappers (0
# NROM, 1 MMC1, 2 UxROM, 3 CNROM, 4 MMC3, 5 MMC5, 7 AxROM, 9 MMC2, 10 MMC4, 13 CPROM, 16 Bandai
# FCG, 18 Jaleco SS88006, 19 Namco 163, 21/22/23/25 VRC2/VRC4, 24/26 VRC6, 32 Irem G-101, 33
# Taito TC0190, 34 BNROM/NINA-001, 37 PAL-ZZ, 47 NES-QJ, 48 Taito TC0690, 65 Irem H3001, 66
# GxROM, 67 Sunsoft-3, 68 Sunsoft-4, 69 FME-7, 70/152 Bandai 74161/32, 72/92 Jaleco JF-17/JF-19,
# 73 VRC3, 75 VRC1, 76 Namco 108 with 2 KiB CHR banks, 77 Irem LROG017, 78 Irem 74HC161/32,
# 80/207 Taito X1-005, 82/552 Taito X1-017, 85 VRC7, 86 Jaleco JF-13, 87 J87, 88/206 Namco 108,
# 89/93 Sunsoft-2, 94 UN1ROM, 95 Namco 108 with CHR-selected nametables, 97 Irem TAM-S1, 105
# NES-EVENT, 118 TxSROM, 119 TQROM, 140 Jaleco JF-11/JF-14, 153 Bandai LZ93D50 with WRAM, 154
# Namco 108 with one-screen mirroring, 155 MMC1A, 157 Bandai Datach, 159 Bandai LZ93D50 with an
# X24C01, 180 UxROM with the first bank fixed, 184 Sunsoft-1, 185 CNROM with CHR enable, 210
# Namco 175/340) are kept.
local VISUAL=(
  sprite_hit_tests_2005.10.05
  sprite_overflow_tests
  blargg_ppu_tests_2005.09.15b
  spritecans-2011
  scanline
  nmi_sync
  full_palette
  other
  MMC1_A12
  scrolltest
  # MMC5: code running from ExRAM, and CHR banking (8x16 sprites, $2007 reads, ExRAM modes).
  exram
  mmc5test
  mmc5test_v2
)

echo "Downloading $URL"
curl -sSfL -o "$TMP/okfc.zip" "$URL"
mkdir -p "$TMP/okfc"
unzip -q "$TMP/okfc.zip" -d "$TMP/okfc"
local SRC="$TMP/okfc/nes-test-roms-master"
rm -rf "$DEST"
# nestest (CPU trace reference): the ROM and its log, kept with the other visual ROMs.
mkdir -p "$DEST/visual/other"
cp "$SRC/other/nestest.nes" "$SRC/other/nestest.log" "$DEST/visual/other/"
for suite in "${SUITES[@]}"; do
  mkdir -p "$DEST/$suite"
  find "$SRC/$suite" -maxdepth 1 -iname '*.nes' -exec cp {} "$DEST/$suite/" \;
done
for suite in "${VISUAL[@]}"; do
  mkdir -p "$DEST/visual/$suite"
  find "$SRC/$suite" -maxdepth 1 -iname '*.nes' -print0 | while IFS= read -r -d '' rom; do
    [[ "$(head -c 4 "$rom" | od -An -tx1 | tr -d ' ')" == "4e45531a" ]] || continue
    read -r b6 b7 b8 < <(od -An -tu1 -j6 -N3 "$rom")
    mapper=$(( b6 >> 4 | (b7 & 0xF0) ))
    # NES 2.0 headers give bits 8-11 in byte 8.
    if (( (b7 & 0x0C) == 0x08 )); then mapper=$(( mapper | (b8 & 0x0F) << 8 )); fi
    case $mapper in
      0 | 1 | 2 | 3 | 4 | 5 | 7 | 9 | 10 | 13 | 16 | 18 | 19 | 21 | 22 | 23 | 24 | 25 | 26 | 32 | 33 | 34 | 37 | 47 | 48 | 65 | 66 | 67 | 68 | 69 | 70 | 72 | 73 | 75 | 76 | 77 | 78 | 80 | 82 | 85 | 86 | 87 | 88 | 89 | 92 | 93 | 94 | 95 | 97 | 105 | 118 | 119 | 140 | 152 | 153 | 154 | 155 | 157 | 159 | 180 | 184 | 185 | 206 | 207 | 210 | 552) cp "$rom" "$DEST/visual/$suite/" ;;
    esac
  done
done
echo "okfc: installed $(find "$DEST" -iname '*.nes' | wc -l) ROMs into $DEST"
}

# oksfc: SNES test suites.
fetch_oksfc() {
local DEST="$ROOT/cores/oksfc/tests/roms/external"
rm -rf "$DEST"
# SingleStepTests 65816 (MIT): 10,000 instructions of each opcode in each mode, as JSON with
# every bus cycle. The whole set is 2.7 GB; without --large only the start of each file, which
# the tests cut at its last whole instruction.
local SST="https://raw.githubusercontent.com/SingleStepTests/65816/main/v1"
mkdir -p "$DEST/singlestep/65816"
local config="$TMP/oksfc-65816.curl" op mode
for op in $(seq 0 255); do
  for mode in e n; do
    printf 'url = "%s/%02x.%s.json"\noutput = "%s/singlestep/65816/%02x.%s.json"\n' \
      "$SST" "$op" "$mode" "$DEST" "$op" "$mode" >> "$config"
  done
done
echo "Downloading SingleStepTests 65816$( ((LARGE)) || echo ' (the first 256 KiB of each file)')"
if ((LARGE)); then
  curl -sSf --parallel --parallel-max 16 -K "$config"
else
  curl -sSf --parallel --parallel-max 16 -r 0-262143 -K "$config"
fi
# SingleStepTests SPC700 (MIT): 84 MB, all of it.
local SPC="https://raw.githubusercontent.com/SingleStepTests/spc700/main/v1"
mkdir -p "$DEST/singlestep/spc700"
config="$TMP/oksfc-spc700.curl"
for op in $(seq 0 255); do
  printf 'url = "%s/%02x.json"\noutput = "%s/singlestep/spc700/%02x.json"\n' "$SPC" "$op" "$DEST" "$op" >> "$config"
done
echo "Downloading SingleStepTests SPC700"
curl -sSf --parallel --parallel-max 16 -K "$config"
# gilyon/snes-tests v1.4 (MIT): cputest runs every 65816 instruction in every addressing
# mode, spctest every SPC700 instruction; each shows "Success" or "Failed" on BG1.
echo "Downloading gilyon/snes-tests"
curl -sSfL -o "$TMP/gilyon.zip" https://github.com/gilyon/snes-tests/releases/download/v1.4/snes-tests.zip
unzip -q "$TMP/gilyon.zip" -d "$TMP/gilyon"
mkdir -p "$DEST/gilyon"
cp "$TMP/gilyon/LICENSE" "$TMP/gilyon/cputest/cputest-full.sfc" "$TMP/gilyon/cputest/cputest-basic.sfc" \
  "$TMP/gilyon/spctest/spctest.sfc" "$DEST/gilyon/"
# PeterLemon/SNES CPUTest (no license stated: fetched, never committed): groups of 65816 and
# SPC700 instructions, each test showing PASS or FAIL on BG1.
local LEMON="https://raw.githubusercontent.com/PeterLemon/SNES/master/CPUTest" t
mkdir -p "$DEST/peterlemon"
config="$TMP/oksfc-peterlemon.curl"
for t in ADC AND ASL BIT BRA CMP DEC EOR INC JMP LDR LSR MOV MSC ORA PHL PSR RET ROL ROR SBC STR TRN; do
  printf 'url = "%s/CPU/%s/CPU%s.sfc"\noutput = "%s/peterlemon/CPU%s.sfc"\n' "$LEMON" "$t" "$t" "$DEST" "$t" >> "$config"
done
for t in ADC AND DEC EOR INC ORA SBC; do
  printf 'url = "%s/SPC700/%s/SPC700%s.sfc"\noutput = "%s/peterlemon/SPC700%s.sfc"\n' "$LEMON" "$t" "$t" "$DEST" "$t" >> "$config"
done
echo "Downloading PeterLemon/SNES CPUTest"
curl -sSf --parallel --parallel-max 16 -K "$config"
# paulb-nl/sfx_speed_test (no license stated: fetched, never committed): the Super FX's
# instructions timed by the S-CPU, each count shown in hex on BG1.
echo "Downloading paulb-nl/sfx_speed_test"
mkdir -p "$DEST/superfx"
curl -sSf -o "$DEST/superfx/SuperFX.sfc" \
  https://raw.githubusercontent.com/paulb-nl/sfx_speed_test/b9df23f310ca94346f6720ff4729832d4f336ea5/SuperFX.sfc
# Overload's cx4test (no license stated: fetched, never committed): the Cx4's RAM, ports and
# registers as the S-CPU sees them, each of seven checks showing PASS or FAIL on BG3.
echo "Downloading cx4test"
mkdir -p "$DEST/cx4test"
curl -sSf -o "$DEST/cx4test/cx4test.sfc" \
  https://gitlab.com/higan/snes-test-roms/-/raw/8223a0807f2b467a9923bbe455917c51d10aa26e/jonasquinn-test-roms/cx4test/cx4test.sfc
echo "oksfc: installed $(find "$DEST" -type f | wc -l) files into $DEST"
}

# okmd: Mega Drive test suites.
fetch_okmd() {
local DEST="$ROOT/cores/okmd/tests/roms/external"
rm -rf "$DEST"
# SingleStepTests 680x0 (MIT): 8,065 instructions of each operation of the 68000, as JSON with
# every bus cycle, compressed. The whole set takes 1 GB; without --large only the start of each
# file, which the tests cut at its last whole instruction.
local SST="https://raw.githubusercontent.com/SingleStepTests/680x0/main/68000/v1" name
mkdir -p "$DEST/singlestep/68000" "$DEST/singlestep/z80" "$TMP/okmd-68000"
local config="$TMP/okmd-68000.curl"
for name in ABCD ADD.b ADD.l ADD.w ADDA.l ADDA.w ADDX.b ADDX.l ADDX.w AND.b AND.l AND.w ANDItoCCR ANDItoSR \
  ASL.b ASL.l ASL.w ASR.b ASR.l ASR.w BCHG BCLR BSET BSR BTST Bcc CHK CLR.b CLR.l CLR.w CMP.b CMP.l CMP.w \
  CMPA.l CMPA.w DBcc DIVS DIVU EOR.b EOR.l EOR.w EORItoCCR EORItoSR EXG EXT.l EXT.w JMP JSR LEA LINK LSL.b \
  LSL.l LSL.w LSR.b LSR.l LSR.w MOVE.b MOVE.l MOVE.q MOVE.w MOVEA.l MOVEA.w MOVEM.l MOVEM.w MOVEP.l MOVEP.w \
  MOVEfromSR MOVEfromUSP MOVEtoCCR MOVEtoSR MOVEtoUSP MULS MULU NBCD NEG.b NEG.l NEG.w NEGX.b NEGX.l NEGX.w \
  NOP NOT.b NOT.l NOT.w OR.b OR.l OR.w ORItoCCR ORItoSR PEA RESET ROL.b ROL.l ROL.w ROR.b ROR.l ROR.w \
  ROXL.b ROXL.l ROXL.w ROXR.b ROXR.l ROXR.w RTE RTR RTS SBCD SUB.b SUB.l SUB.w SUBA.l SUBA.w SUBX.b SUBX.l \
  SUBX.w SWAP Scc TAS TRAP TRAPV TST.b TST.l TST.w UNLINK; do
  printf 'url = "%s/%s.json.gz"\noutput = "%s/%s.json.gz"\n' "$SST" "$name" "$TMP/okmd-68000" "$name" >> "$config"
done
echo "Downloading SingleStepTests 680x0$( ((LARGE)) || echo ' (the first 256 KiB of each file)')"
if ((LARGE)); then
  curl -sSf --parallel --parallel-max 16 -K "$config"
else
  curl -sSf --parallel --parallel-max 16 -r 0-262143 -K "$config"
fi
for name in "$TMP"/okmd-68000/*.gz; do
  # A cut file ends in the middle of a block: gunzip gives what there is, and complains.
  gunzip -c "$name" > "$DEST/singlestep/68000/$(basename "$name" .gz)" 2> /dev/null || ((!LARGE))
done
# SingleStepTests Z80 (MIT): 1,000 instructions of each opcode, with every clock cycle.
SST="https://raw.githubusercontent.com/SingleStepTests/z80/main/v1"
config="$TMP/okmd-z80.curl"
local prefix op
z80() {
  local file="$1"
  printf 'url = "%s/%s.json"\noutput = "%s/singlestep/z80/%s.json"\n' "$SST" "${file// /%20}" "$DEST" \
    "${file// /_}" >> "$config"
}
for op in $(seq 0 255); do
  op=$(printf %02x "$op")
  case $op in cb | dd | ed | fd) ;; *) z80 "$op"; z80 "dd $op"; z80 "fd $op" ;; esac
  z80 "cb $op"
  for prefix in dd fd; do z80 "$prefix cb __ $op"; done
  case $op in [4-7]? | [ab][0-389ab]) z80 "ed $op" ;; esac
done
echo "Downloading SingleStepTests Z80$( ((LARGE)) || echo ' (the first 64 KiB of each file)')"
if ((LARGE)); then
  curl -sSf --parallel --parallel-max 16 -K "$config"
else
  curl -sSf --parallel --parallel-max 16 -r 0-65535 -K "$config"
fi
# Programs of the console's homebrew scene (most state no license: fetched, never committed):
# tests that show what fails, and others and two demos, which the JIT is compared with the
# interpreter on.
local ROMS=(
  vdpfifo:19vQuo8diG5OQMD5ythejtJByFzOwIl4i
  spritemask:14qAO4_EKKN2bcumExkv-RgTcl9H_Auzq
  bcd:1EgwX-T4g9bUcsGc6FywO_-4Irxjo1Vgn
  opsizes:1VGTj6ZTLS7eVzqXuiCXmkdBBVnZ6KfJQ
  illegal:1NKagoNVmUEZB9DojKcmXSsSlJY96xS8-
  memtest:1btAFafip50yCpAV74R6hh0QOjN0XBv-L
  test1536:1h5JZkMaq_43X4XTq5uYfBWIJg-cKtMrV
  vctest:1OULXRZwJd11D4Y5vVtEX11EugzuUELqf
  testreg:1W08doQKWZPEx7xJX4KlVgBsNMS--zzU3
  shadow:1bmO4bE1NeDfIC1jxrC4GZc17xggthT3J
  window:169ZUeEMrfYFLiKz1jpb53zJQJg1Wba00
  winbug:1nDITsbkmo3BYRve6NX35Aqt7jo7FWtqP
  cramflicker:1-FZqLceTxBnzJv8AR4bBTAUZqS_pyjT-
  directcolor:1YdzJFkB4IrMxCwFfmunIb_hIHPvNZA_Y
  fm_test:1QcnghG6jWM2MrxBbIuSrJvyvV0U1Pqtc
  gems:1346VcpZgnOS7vBGPZzs1UxMaC7dpaSxr
  gfx_joy:1WEbbh3S_oZ-T2TTULZd6EMCwI6k0TYWZ
  io_sample:1NWsPdBrlWuVbmcLjfXZsWHpo-v92GawD
  overdrive:1MLB7IJgmCf0UobsEke_9bwRVkDz9LHT6
  overdrive2:1RAHRinL6gWFgD-RmmxAZJAc1UCcAqOHU
)
mkdir -p "$DEST/programs" "$TMP/okmd"
config="$TMP/okmd-programs.curl"
for name in "${ROMS[@]}"; do
  printf 'url = "https://drive.usercontent.google.com/download?id=%s&export=download&confirm=t"\noutput = "%s/%s.zip"\n' \
    "${name#*:}" "$TMP/okmd" "${name%%:*}" >> "$config"
done
echo "Downloading the homebrew programs"
curl -sSfL --parallel --parallel-max 6 -K "$config"
for name in "${ROMS[@]%%:*}"; do
  mkdir "$TMP/okmd/$name"
  unzip -q "$TMP/okmd/$name.zip" -d "$TMP/okmd/$name"
  find "$TMP/okmd/$name" -type f \( -iname '*.bin' -o -iname '*.gen' -o -iname '*.md' \) -size +1000c | LC_ALL=C sort | head -1 |
    xargs -d '\n' -I{} cp {} "$DEST/programs/$name.bin"
done
# The site of the forum lets browsers download only.
echo "okmd: installed $(find "$DEST" -type f | wc -l) files into $DEST; for the test of the 68000's speed" \
  "put test_inst_speed.bin, from https://gendev.spritesmind.net/forum/viewtopic.php?t=3321, into $DEST/programs too"
}

# okps: tests of the console's processor and chips, and small programs.
fetch_okps() {
local DEST="$ROOT/cores/okps/tests/roms/external"
rm -rf "$DEST"
mkdir -p "$DEST"/{singlestep,ps1-tests,amidog,programs} "$TMP/okps"
# SingleStepTests R3000 (MIT): 1,000 instructions of each kind, encoded in binary.
local SST="https://raw.githubusercontent.com/SingleStepTests/r3000/HEAD/v1" name
local config="$TMP/okps-r3000.curl"
for name in ADD ADDI ADDIU ADDU AND ANDI BCondZ BEQ BGTZ BLEZ BNE BREAK DIV DIVU J JAL JALR JR LB LBU LH LHU LUI LW \
  LWL LWR MFHI MFLO MTHI MTLO MULT MULTU NOR OR ORI SB SHL SLL SLLV SLT SLTI SLTIU SLTU SRA SRAV SRL SRLV SUB SUBU SW \
  SWL SWR SYSCALL XOR XORI; do
  printf 'url = "%s/%s.json.bin"\noutput = "%s/singlestep/%s.bin"\n' "$SST" "$name" "$DEST" "$name" >> "$config"
done
echo "Downloading SingleStepTests R3000"
curl -sSf --parallel --parallel-max 16 -K "$config"
# Programs that test the console, with what they said and drew on one (MIT).
echo "Downloading ps1-tests, amidog's tests and small programs"
curl -sSfL "https://github.com/JaCzekanski/ps1-tests/releases/download/build-158/tests.zip" -o "$TMP/okps/ps1-tests.zip"
unzip -q "$TMP/okps/ps1-tests.zip" -d "$DEST/ps1-tests"
# Tools for other computers.
rm -rf "$DEST/ps1-tests/tools"
# Tests of the processor and the GTE that show what fails (they state no license: fetched, never
# committed).
for name in cpu cpx gte; do
  curl -sSfL "https://psx.amidog.se/lib/exe/fetch.php?media=psx:download:psxtest_$name.zip" -o "$TMP/okps/$name.zip"
  unzip -q -j "$TMP/okps/$name.zip" '*.exe' -d "$DEST/amidog"
done
# Small programs that draw, play and compute, for the comparison of the JIT and the interpreter
# (no license stated either).
curl -sSfL "https://github.com/PeterLemon/PSX/archive/refs/heads/master.zip" -o "$TMP/okps/programs.zip"
unzip -q -j -o "$TMP/okps/programs.zip" '*.exe' -d "$DEST/programs"
echo "okps: installed $(find "$DEST" -type f | wc -l) files into $DEST"
}

CORES=(okfc oksfc okmd okps)
for core in "${@:-${CORES[@]}}"; do
  case " ${CORES[*]} " in
    *" $core "*) "fetch_$core" ;;
    *) echo "fetch-test-roms: no core is named '$core'; the cores are: ${CORES[*]}" >&2; exit 2 ;;
  esac
done
