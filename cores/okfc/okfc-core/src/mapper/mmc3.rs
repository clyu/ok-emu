//! Mapper 4: MMC3 (TxROM boards: TLROM, TSROM, TKROM, TGROM, TVROM, ...) and MMC6 (HKROM,
//! below); mapper 118: the TxSROM boards (TLSROM, TKSROM), which take the mirroring from the
//! CHR banks; mapper 119: TQROM, which has CHR-RAM besides its CHR-ROM; mapper 47: NES-QJ,
//! which holds two games; and mapper 37: PAL-ZZ, which holds three (all below).
//!
//! * $8000-$9FFF: bank select (even) / bank data (odd). Bank registers R0-R1 select 2 KiB CHR
//!   banks, R2-R5 1 KiB CHR banks, R6-R7 8 KiB PRG banks. Bank select bit 6 swaps the PRG
//!   windows at $8000 and $C000, bit 7 swaps the two CHR halves.
//! * $A000-$BFFF: mirroring (even), PRG-RAM enable and write protect (odd).
//! * $C000-$DFFF: IRQ latch (even), IRQ reload (odd).
//! * $E000-$FFFF: IRQ disable and acknowledge (even), IRQ enable (odd).
//! * $E000-$FFFF always shows the last 8 KiB PRG bank, and one of $8000/$C000 the
//!   second-to-last.
//!
//! # Scanline counter
//!
//! The IRQ counter is clocked by rising edges of PPU address line A12 that follow a long
//! enough low period; the MMC3 filters out the short pulses of ordinary tile fetches. With
//! the usual layout (background tiles from $0000, sprites from $1000) A12 rises once per
//! rendered scanline, at the first sprite pattern fetch. The PPU reports every A12 change
//! with [`Mmc3::ppu_a12`], including the ones caused by CPU accesses to $2006/$2007.
//!
//! The PPU runs lazily, so the console also asks the board how many more counted rises it
//! takes to raise the IRQ ([`Mmc3::a12_forecast`]) and lets the PPU predict the dot at which
//! that happens. It catches the PPU up exactly there, so the CPU sees the IRQ on the right
//! cycle.
//!
//! Submapper 4 selects the IRQ behaviour of the MMC3A and NEC chips: an IRQ is raised only
//! when the counter becomes 0 by decrementing or by a $C001 reload, so a latch of 0 gives one
//! IRQ instead of one per scanline. Submapper 3 selects Acclaim's MC-ACC and submapper 1 the
//! MMC6 (both below). Every other submapper behaves like the Sharp MMC3B/C. The T9552 boards
//! (submapper 5) are rejected.
//!
//! # MC-ACC
//!
//! Acclaim's MC-ACC has the MMC3's registers, but its counter is clocked through a prescaler
//! instead of the A12 filter. The prescaler counts every fall of A12, short pulses included,
//! and clocks the counter with the first of every eight; a $C001 write restarts it, so the
//! next fall clocks the counter (KRIKzz's measurements of MC-ACC cartridges, nesdev forums,
//! 2019; the NESdev wiki's MMC3 page). With the usual layout, background tiles from $0000 and
//! sprites from $1000, a rendered line has eight falls, one after each sprite pattern fetch,
//! so the counter is clocked once per line. After a $C001 write outside the sprite fetches it
//! is clocked at the first fall, 4 dots after the rise that clocks the MMC3 (James's
//! measurement of the IRQ on a cartridge, nesdev forums, 2013). The IRQ follows the Sharp
//! MMC3B/C: a test that took over Alien 3's IRQ handler counted 241 IRQs per frame on an
//! MC-ACC cartridge with a latch of 0, and 120 with a latch of 1 (lidnariq, run by BootGod).
//! The prescaler's power-on state is unknown; it starts at 0 here.
//!
//! Falls caused by CPU accesses count too. In Alien 3's intro the NMI handler writes $C001
//! while A12 is high (its palette writes leave $3F20 on the bus), then lowers A12 through
//! $2006: that fall reloads the counter, and from then on the eighth sprite fall of each line
//! clocks it, 56 dots after the first, so the IRQ comes one line earlier than an MMC3's would.
//! The measurements above do not cover this case.
//!
//! # MMC6
//!
//! The MMC6 (submapper 1, the HKROM board of StarTropics and Zoda's Revenge: StarTropics II)
//! has the MMC3's registers, but instead of PRG-RAM on the board 1 KiB of RAM inside the chip,
//! at $7000-$73FF and repeated through $7FFF; $6000-$6FFF is open bus. Its two 512-byte halves
//! have enables of their own in $A001, and bit 5 of $8000 enables the RAM as a whole:
//!
//! * $8000 bit 5: while it is clear, the chip holds $A001 at 0 and ignores writes to it.
//! * $A001 bits 5 and 4: reads and writes of $7000-$71FF; bits 7 and 6: of $7200-$73FF. A half
//!   is written only while it can also be read. While neither half can be read, $7000-$7FFF
//!   is open bus; while one can, the other reads as 0.
//!
//! (NESdev wiki, MMC6.) The games write $8000 with bit 5 set and switch $A001 between $30 (the
//! first half read and written, the second reading 0), $B0 and $F0 around their saves: 48
//! times in the first three minutes of Zoda's Revenge, in which it read the RAM about 47 times
//! a frame and wrote it about 10 times.
//!
//! The RAM lives with the board: the header's PRG-RAM sizes stand for it, and a battery keeps
//! it ([`super::Mapper::board_nvram`]). At power-on it holds zeros unless a battery keeps it.
//! The arena maps memory in 2 KiB pages, which cannot show 1 KiB repeated or a half as zeros,
//! so the board keeps $7000-$7FFF as the CPU reads it in [`Region::BoardView`] and maps that
//! read-only while a half can be read: reads take the fast path, and writes reach the board,
//! which updates both. It fills the view again when the read enables change and in
//! [`Mmc3::apply_mappings`]; while neither half can be read, the slow path gives the open bus.
//! In those three minutes, reading the view took 4% fewer cycles than reading the RAM through
//! the slow path, which leaves compiled code at every access.
//!
//! The IRQ follows the Sharp MMC3B/C, as the NES 2.0 submapper list has it for submapper 1;
//! the NESdev wiki's MMC3 page notes that the MMC6 may raise a single IRQ for a latch of 0, as
//! the MMC3A does, and that this is still being investigated. The games never load the latch
//! with 0.
//!
//! # TxSROM
//!
//! The TLSROM and TKSROM boards (mapper 118) connect the MMC3's CHR A17 output to CIRAM A10
//! instead of to the CHR-ROM, and leave its mirroring output unconnected: bit 7 of the bank
//! register that maps a 1 KiB window of the pattern tables selects the CIRAM page of the
//! nametable at the same place in $2000-$2FFF, and $A000 does nothing. The MMC3 computes its
//! CHR outputs from PPU A10-A12 whatever A13 says, so with the 2 KiB banks at $0000 R0 holds
//! the page of $2000 and $2400 and R1 that of $2800 and $2C00, and with them inverted R2-R5
//! each hold one nametable's. $3000-$3EFF, where A12 is high, takes its pages from the banks
//! of $1000-$1FFF. CHR-ROM ends at 128 KiB (NESdev wiki, TxSROM and mapper 118).
//!
//! # TQROM
//!
//! TQROM (mapper 119) has 8 KiB of CHR-RAM besides up to 64 KiB of CHR-ROM. The MMC3's CHR
//! A16 output, bit 6 of a CHR bank number, enables the RAM and disables the ROM, so each bank
//! register selects the RAM (bit 6 set) or the ROM on its own. CHR A10-A15 (bits 0-5) address
//! the ROM, and A10-A12 (bits 0-2) the RAM, which therefore repeats through bits 3-5; A17
//! (bit 7) is not connected. Written to through $2007, the ROM ignores the write. High Speed and Pin-Bot use
//! the board (NESdev wiki, mapper 119 and MMC3 with CHR ROM and CHR RAM). Headers that give
//! no CHR-RAM size (iNES 1.0) get the board's 8 KiB.
//!
//! # NES-QJ
//!
//! The NES-QJ board (mapper 47) holds two games, Super Spike V'Ball and Nintendo World Cup, of
//! 128 KiB of PRG-ROM and 128 KiB of CHR-ROM each. The MMC3 addresses one of these blocks
//! through its PRG A13-A16 and CHR A10-A16 outputs, and bit 0 of a register at $6000-$7FFF
//! selects the block; its fixed banks are the last two of the block. The board has no PRG-RAM:
//! the register takes the writes the MMC3 lets through to its PRG-RAM, only while $A001
//! enables the RAM and leaves it writable (bits 7-6 = 10), and it cannot be read, so reads of
//! $6000-$7FFF are open bus (NESdev wiki, mapper 47 and MMC3). Both blocks hold the same
//! routine, the game's only write to the register, which it copies to RAM and runs there:
//! $A001 = $80, the block, $A001 = $40.
//!
//! The wiki does not say what clears the register. Nintendo's other MMC3 multicart, PAL-ZZ
//! (below), clears its block register with the CIC's reset line, so that the reset button
//! returns to the menu (NESdev wiki, mapper 37). Here the menu is in block 0, and power-on and
//! reset clear the register. The MMC3 itself does not see the reset button and keeps its
//! registers; the fixed last bank of block 0 holds the menu's reset vector.
//!
//! # PAL-ZZ
//!
//! The PAL-ZZ board (mapper 37) holds three games, Super Mario Bros., Tetris and Nintendo
//! World Cup, in 256 KiB of PRG-ROM and 256 KiB of CHR-ROM. Its block register takes the place
//! of the PRG-RAM as on NES-QJ, takes writes the same way and cannot be read either, but has
//! three bits, Q (bit 2) and BB (bits 0-1). Q drives PRG A17 and CHR A17; the MMC3's PRG
//! A13-A15 and CHR A10-A16 pass through; PRG A16 is high while BB is 3, else the MMC3's A16
//! while Q is set, else low. The block of PRG-ROM is 64 KiB, or 128 KiB for 4-6, and its last
//! two banks are the MMC3's fixed ones:
//!
//! | Register | PRG-ROM       | CHR-ROM       |
//! |----------|---------------|---------------|
//! | 0-2      | $00000-$0FFFF | $00000-$1FFFF |
//! | 3        | $10000-$1FFFF | $00000-$1FFFF |
//! | 4-6      | $20000-$3FFFF | $20000-$3FFFF |
//! | 7        | $30000-$3FFFF | $20000-$3FFFF |
//!
//! The CIC's reset line clears the register, so that power-on and the reset button return to
//! the menu, in block 0 (NESdev wiki, mapper 37, which infers the logic from the board, a
//! 74HC161 and a 74HC00 under epoxy). The menu enables the PRG-RAM ($A001 = $80). Tetris shares
//! block 0 with it, and the menu jumps to it without writing the register; for Super Mario
//! Bros. (block 3) and World Cup (block 4) it copies to RAM and runs a routine that writes the
//! block, $A001 = $80 and jumps through the reset vector. World Cup write-protects the PRG-RAM
//! ($A001 = $40) at reset, as on NES-QJ; the other two games do not write $A001 (`ok-emu disasm
//! --writes A001`), so the register stays writable while they run.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_RAM_PAGE, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::{A12Forecast, ChrView, MapperError, MapperSnapshot, Nametable, ciram_nametable};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};
use crate::ppu::A12Line;

/// A rise of A12 clocks the counter only if A12 was low for at least this many PPU dots.
///
/// The hardware counts M2 cycles while A12 is low (about three). What matters for emulation
/// is which low periods of a rendered scanline pass: fetches from one pattern table leave A12
/// low for at most 9 dots (between the last fetch of a scanline and the first fetch of the
/// next one), while alternating between the tables (8x16 sprites) leaves it low for 12 dots
/// or more. 10 dots tells the two apart on NTSC and PAL alike.
pub const MIN_LOW_DOTS: u64 = 10;

/// Bytes of RAM inside the MMC6.
pub const MMC6_RAM_LEN: usize = 0x400;

/// Bytes of the MMC6's [`Region::BoardView`]: $7000-$7FFF, which shows the RAM four times.
pub const MMC6_VIEW_LEN: usize = 0x1000;

/// NES-QJ: 8 KiB PRG-ROM banks in a block, which the MMC3's PRG A13-A16 address.
const QJ_PRG_BANKS: usize = 16;

/// The multicarts: 1 KiB CHR-ROM banks in a block, which the MMC3's CHR A10-A16 address.
const BLOCK_CHR_BANKS: usize = 128;

/// Nintendo's MMC3 multicarts, whose block register at $6000-$7FFF, where the PRG-RAM would
/// be, selects the part of each ROM that the MMC3 addresses (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Multicart {
    /// The other boards, which have no block register.
    None,
    /// NES-QJ (mapper 47).
    Qj,
    /// PAL-ZZ (mapper 37).
    Zz,
}

impl Multicart {
    /// The bits of the block register.
    fn bits(self) -> u8 {
        match self {
            Multicart::None => 0,
            Multicart::Qj => 1,
            Multicart::Zz => 7,
        }
    }

    /// The bit of the block register that drives CHR A17.
    fn chr_bit(self) -> u8 {
        match self {
            Multicart::None => 0,
            Multicart::Qj => 1,
            Multicart::Zz => 4,
        }
    }
}

/// Registers and IRQ state: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mmc3State {
    /// $8000: target register (bits 0-2), PRG mode (bit 6), CHR A12 inversion (bit 7).
    pub bank_select: u8,
    /// Bank registers R0-R7.
    pub banks: [u8; 8],
    /// $A000 bit 0: horizontal mirroring.
    pub horizontal: bool,
    /// $A001: PRG-RAM enable (bit 7) and write protect (bit 6). On the MMC6, the read and
    /// write enables of the halves of its RAM (bits 4-7), held at 0 while $8000 bit 5 is clear.
    pub prg_ram_ctl: u8,
    pub irq_latch: u8,
    pub irq_counter: u8,
    /// Set by a $C001 write: the next clock reloads the counter from the latch.
    pub irq_reload: bool,
    pub irq_enabled: bool,
    /// IRQ output, held until $E000 is written.
    pub irq_pending: bool,
    /// A12 level last reported by the PPU, and the PPU dot at which it last went low.
    pub a12_high: bool,
    pub a12_fall: u64,
}

impl Mmc3State {
    fn power_on(horizontal: bool) -> Self {
        Self {
            bank_select: 0,
            // The power-on contents are undefined; these values (used by most emulators) give a
            // linear CHR layout and PRG banks 0, 1 at $8000/$A000.
            banks: [0, 2, 4, 5, 6, 7, 0, 1],
            horizontal,
            // Undefined as well; games that never write $A001 expect working RAM.
            prg_ram_ctl: 0x80,
            irq_latch: 0,
            irq_counter: 0,
            irq_reload: false,
            irq_enabled: false,
            irq_pending: false,
            a12_high: false,
            a12_fall: 0,
        }
    }
}

/// The MMC6's RAM.
#[derive(Debug, Clone)]
struct Mmc6Ram {
    bytes: [u8; MMC6_RAM_LEN],
    /// A battery keeps it while the console is off.
    battery: bool,
}

/// MMC3 board.
#[derive(Debug, Clone)]
pub struct Mmc3 {
    /// Number of 8 KiB PRG-ROM banks. This, `chr_banks` and `prg_ram_len` are `u32`s to leave
    /// room for `mmc6`, `multicart` and `block` without making the struct, the largest variant
    /// of [`super::Mapper`], larger: see `chr_ram_banks`.
    prg_banks: u32,
    /// Number of 1 KiB CHR-ROM banks (of CHR-RAM, on boards that have no CHR-ROM).
    chr_banks: u32,
    /// PRG-RAM at $6000-$7FFF in bytes (0 on the MMC6, whose RAM is `mmc6`).
    prg_ram_len: u32,
    pub(super) chr: Chr,
    four_screen: bool,
    /// MMC3A / NEC IRQ behaviour (submapper 4).
    alt_irq: bool,
    /// MC-ACC (submapper 3): A12 falls through a prescaler clock the counter.
    acc: bool,
    /// MC-ACC: A12 falls since the counter was last clocked, modulo 8; the fall that finds it
    /// at 0 clocks the counter. Saved besides `s`, whose encoding the MMC3's save states pin.
    prescaler: u8,
    /// TxSROM (mapper 118): CHR A17 selects the CIRAM page of the nametables.
    txsrom: bool,
    /// TQROM (mapper 119): 1 KiB banks of CHR-RAM (at most 64), which follows the `chr_banks`
    /// of CHR-ROM in `chr` and which bank numbers with bit 6 set select; 0 on the other
    /// boards. A `u8` fits beside the flags, where a `usize` made the [`super::Mapper`] enum
    /// larger, which costs games of every board instructions (see [`Chr`]).
    chr_ram_banks: u8,
    /// NES-QJ (mapper 47) and PAL-ZZ (mapper 37): the block register selects the part of each
    /// ROM that the MMC3 addresses.
    multicart: Multicart,
    /// The multicarts: the block register (its [`Multicart::bits`]); 0 on the other boards.
    /// Saved besides `s`, whose encoding the MMC3's save states pin.
    block: u8,
    /// Mirroring at power-on (from the header).
    initial_horizontal: bool,
    /// The MMC6 (submapper 1): its RAM; `None` on the other chips.
    mmc6: Option<Box<Mmc6Ram>>,
    s: Mmc3State,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
    /// TxSROM: CHR A17 of each 1 KiB window of $0000-$1FFF, bit `w` for window `w`: the
    /// CIRAM page of PPU addresses whose A10-A12 select that window (derived from `s`).
    ciram_a10: u8,
    /// Where each of the four nametables starts in CIRAM (derived from `s`).
    nt_offsets: [usize; 4],
}

impl Mmc3 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let txsrom = h.mapper == 118;
        let tqrom = h.mapper == 119;
        let multicart = match h.mapper {
            47 => Multicart::Qj,
            37 => Multicart::Zz,
            _ => Multicart::None,
        };
        // Mappers 37, 47, 118 and 119 have no submappers; these belong to mapper 4.
        let submapper = if h.mapper == 4 { h.submapper } else { 0 };
        if submapper == 5 {
            return Err(MapperError::Invalid("T9552 (mapper 4, submapper 5) is not supported"));
        }
        let mmc6 = submapper == 1;
        if h.prg_rom_size < 0x4000 || !h.prg_rom_size.is_multiple_of(0x2000) {
            return Err(MapperError::Invalid("MMC3 PRG-ROM must be a multiple of 8 KiB (at least 16 KiB)"));
        }
        let chr = if tqrom {
            if cart.chr_rom.is_empty() || cart.chr_rom.len() > 0x10000 {
                return Err(MapperError::Invalid("TQROM CHR-ROM must be 1-64 KiB"));
            }
            // The board's 8 KiB, unless the header gives the size.
            let ram_len = match h.total_chr_ram() {
                0 => 0x2000,
                n => n,
            };
            if !ram_len.is_power_of_two() || !(0x400..=0x10000).contains(&ram_len) {
                return Err(MapperError::Invalid("TQROM CHR-RAM must be a power of two of 1-64 KiB"));
            }
            Chr::rom_and_ram(cart, ram_len)?
        } else {
            Chr::new(cart)?
        };
        if chr.len() < 0x400 {
            return Err(MapperError::Invalid("MMC3 CHR memory must be at least 1 KiB"));
        }
        let chr_rom_len = if tqrom { chr.ram_start() } else { chr.len() };
        let initial_horizontal = h.mirroring == Mirroring::Horizontal;
        let mut m = Self {
            prg_banks: (h.prg_rom_size / 0x2000) as u32,
            chr_banks: (chr_rom_len / 0x400) as u32,
            // The header's PRG-RAM is the MMC6's own; the multicarts have none, whatever an
            // iNES 1.0 header implies.
            prg_ram_len: if mmc6 || multicart != Multicart::None { 0 } else { prg_ram_len(cart)? as u32 },
            chr_ram_banks: ((chr.len() - chr_rom_len) / 0x400) as u8,
            chr,
            // Of these boards only TxROM ones (TVROM, TR1ROM) carry RAM for the other two
            // nametables.
            four_screen: h.mirroring == Mirroring::FourScreen && h.mapper == 4,
            alt_irq: submapper == 4,
            acc: submapper == 3,
            prescaler: 0,
            txsrom,
            multicart,
            block: 0,
            initial_horizontal,
            mmc6: mmc6.then(|| Box::new(Mmc6Ram { bytes: [0; MMC6_RAM_LEN], battery: h.battery })),
            s: Mmc3State::power_on(initial_horizontal),
            chr_map: [0; 8],
            ciram_a10: 0,
            nt_offsets: [0; 4],
        };
        m.power_on();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.txsrom {
            118
        } else if self.is_tqrom() {
            119
        } else {
            match self.multicart {
                Multicart::Qj => 47,
                Multicart::Zz => 37,
                Multicart::None => 4,
            }
        }
    }

    pub fn name(&self) -> &'static str {
        if self.acc {
            "MC-ACC"
        } else if self.is_mmc6() {
            "MMC6"
        } else if self.txsrom {
            "TxSROM"
        } else if self.is_tqrom() {
            "TQROM"
        } else {
            match self.multicart {
                Multicart::Qj => "NES-QJ",
                Multicart::Zz => "PAL-ZZ",
                Multicart::None => "MMC3",
            }
        }
    }

    /// Is this a TxSROM board (mapper 118), whose CHR banks select the nametables?
    #[inline(always)]
    pub fn is_txsrom(&self) -> bool {
        self.txsrom
    }

    /// Is this a TQROM board (mapper 119), whose CHR banks select CHR-ROM or CHR-RAM?
    pub fn is_tqrom(&self) -> bool {
        self.chr_ram_banks != 0
    }

    /// Is this one of the multicarts, NES-QJ (mapper 47) or PAL-ZZ (mapper 37), whose block
    /// register at $6000-$7FFF selects the part of each ROM that the MMC3 addresses?
    pub fn is_multicart(&self) -> bool {
        self.multicart != Multicart::None
    }

    /// The multicarts: the block register, 0-1 on NES-QJ and 0-7 on PAL-ZZ (`None` on the
    /// other boards).
    pub fn block(&self) -> Option<u8> {
        self.is_multicart().then_some(self.block)
    }

    /// What window `w` (0-7) of $0000-$1FFF shows: whether it is CHR-RAM, on TQROM (other
    /// boards have one kind of CHR memory, given as ROM), and its 1 KiB bank in that memory.
    pub fn chr_window(&self, w: usize) -> (bool, usize) {
        let bank = self.chr_map[w & 7] / 0x400;
        let rom_banks = self.chr_banks as usize;
        if bank >= rom_banks { (true, bank - rom_banks) } else { (false, bank) }
    }

    /// Is this the MMC6, with RAM of its own at $7000-$7FFF?
    pub fn is_mmc6(&self) -> bool {
        self.mmc6.is_some()
    }

    /// MMC6: what the CPU can do with each half of the RAM, $7000-$71FF and $7200-$73FF
    /// ([`Access::Read`] if it is read but not written); `None` on the other chips. A half it
    /// cannot read reads as 0, unless it can read neither.
    pub fn mmc6_ram_access(&self) -> Option<[Access; 2]> {
        self.mmc6.as_ref().map(|_| [0, 1].map(|half| self.mmc6_half(half)))
    }

    /// MMC6: what the CPU can do with half `half` (0 or 1) of the RAM.
    fn mmc6_half(&self, half: usize) -> Access {
        // Read enable in the upper bit, write enable in the lower one.
        match self.s.prg_ram_ctl >> (4 + 2 * half) & 3 {
            2 => Access::Read,
            3 => Access::ReadWrite,
            _ => Access::None,
        }
    }

    /// MMC6: the byte of the RAM that a CPU access to `addr` reaches, and what the CPU can do
    /// with its half; `None` outside $7000-$7FFF and on the other chips.
    fn mmc6_byte(&self, addr: u16) -> Option<(usize, Access)> {
        if self.mmc6.is_none() || addr & 0xF000 != 0x7000 {
            return None;
        }
        let off = usize::from(addr) & (MMC6_RAM_LEN - 1);
        Some((off, self.mmc6_half(off / (MMC6_RAM_LEN / 2))))
    }

    /// MMC6: the RAM, if a battery keeps it.
    pub fn nvram(&self) -> &[u8] {
        match &self.mmc6 {
            Some(ram) if ram.battery => &ram.bytes,
            _ => &[],
        }
    }

    pub fn nvram_mut(&mut self) -> &mut [u8] {
        match &mut self.mmc6 {
            Some(ram) if ram.battery => &mut ram.bytes,
            _ => &mut [],
        }
    }

    /// Registers and IRQ state.
    pub fn state(&self) -> &Mmc3State {
        &self.s
    }

    /// The MC-ACC's prescaler: A12 falls since the counter was last clocked, modulo 8 (`None`
    /// on the other chips).
    pub fn prescaler(&self) -> Option<u8> {
        self.acc.then_some(self.prescaler)
    }

    /// Power-on register state; the battery keeps the MMC6's RAM.
    pub fn power_on(&mut self) {
        self.s = Mmc3State::power_on(self.initial_horizontal);
        self.prescaler = 0;
        self.block = 0;
        if let Some(ram) = &mut self.mmc6 {
            // $8000 bit 5 is clear, which holds $A001 at 0.
            self.s.prg_ram_ctl = 0;
            if !ram.battery {
                ram.bytes.fill(0);
            }
        }
        self.update_chr();
    }

    /// The console's reset button, which only the multicarts notice: the CIC's reset clears
    /// their block register (see the module docs). The caller re-applies the mappings.
    pub fn reset(&mut self) {
        if self.block != 0 {
            self.block = 0;
            self.update_chr();
        }
    }

    // ------------------------------------------------------------------ banking

    /// The 8 KiB PRG-ROM banks that the MMC3 addresses: the first and how many. All of PRG-ROM,
    /// except on the multicarts, where the block register selects 64 or 128 KiB. The banks
    /// past the end of a smaller PRG-ROM wrap around it, as [`Mmc3::prg_bank`] gives them.
    fn prg_block(&self) -> (usize, usize) {
        let block = usize::from(self.block);
        match self.multicart {
            Multicart::None => (0, self.prg_banks as usize),
            Multicart::Qj => (block * QJ_PRG_BANKS, QJ_PRG_BANKS),
            // PRG A17 is Q (bit 2). PRG A16 is high while BB (bits 0-1) is 3, else the MMC3's
            // while Q is set, else low: 64 KiB, or 128 KiB.
            Multicart::Zz => match (block >> 2, block & 3) {
                (q, 3) => (q * 16 + 8, 8),
                (0, _) => (0, 8),
                _ => (16, 16),
            },
        }
    }

    /// The 1 KiB CHR-ROM banks that the MMC3 addresses, as [`Mmc3::prg_block`] gives the PRG
    /// banks: on the multicarts, the 128 KiB that CHR A17 selects.
    fn chr_block(&self) -> (usize, usize) {
        if self.multicart == Multicart::None {
            return (0, self.chr_banks as usize);
        }
        let a17 = self.block & self.multicart.chr_bit() != 0;
        (usize::from(a17) * BLOCK_CHR_BANKS, BLOCK_CHR_BANKS)
    }

    /// PRG bank (8 KiB units) shown in window `slot` (0 = $8000 ... 3 = $E000).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let (first, banks) = self.prg_block();
        let last = banks - 1;
        let swapped = self.s.bank_select & 0x40 != 0;
        let r6 = usize::from(self.s.banks[6]);
        let r7 = usize::from(self.s.banks[7]);
        let bank = match (slot, swapped) {
            (0, false) | (2, true) => r6,
            (0, true) | (2, false) => last - 1,
            (1, _) => r7,
            _ => last,
        };
        (first + bank % banks) % self.prg_banks as usize
    }

    /// Derive the CHR windows and the nametables from the registers.
    fn update_chr(&mut self) {
        let r = &self.s.banks;
        let banks = [r[0] & 0xFE, r[0] | 1, r[1] & 0xFE, r[1] | 1, r[2], r[3], r[4], r[5]];
        // Inversion swaps the 2 KiB pair ($0000-$0FFF) with the 1 KiB banks ($1000-$1FFF).
        let flip = if self.s.bank_select & 0x80 != 0 { 4 } else { 0 };
        let (first, rom_banks) = self.chr_block();
        self.ciram_a10 = 0;
        for (i, &b) in banks.iter().enumerate() {
            self.chr_map[i ^ flip] = if self.chr_ram_banks != 0 && b & 0x40 != 0 {
                // TQROM: CHR-RAM.
                (self.chr_banks as usize + usize::from(b) % usize::from(self.chr_ram_banks)) * 0x400
            } else {
                (first + usize::from(b) % rom_banks) % self.chr_banks as usize * 0x400
            };
            self.ciram_a10 |= (b >> 7) << (i ^ flip);
        }
        self.update_nametables();
    }

    fn update_nametables(&mut self) {
        self.nt_offsets = std::array::from_fn(|t| match self.nametable(t as u16) {
            Nametable::Ciram(page) => usize::from(page) * 0x400,
            Nametable::Board => unreachable!("MMC3 nametables are in CIRAM"),
        });
    }

    fn prg_ram_access(&self) -> Access {
        match self.s.prg_ram_ctl & 0xC0 {
            0x80 => Access::ReadWrite,
            0xC0 => Access::Read,
            _ => Access::None,
        }
    }

    fn map_prg(&self, arena: &mut Arena) -> io::Result<()> {
        (0..4).try_for_each(|slot| self.map_prg_slot(arena, slot))
    }

    /// Map PRG-ROM window `slot` (0 = $8000 ... 3 = $E000).
    fn map_prg_slot(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    /// Map $6000-$7FFF: the PRG-RAM, or on the MMC6 nothing at $6000-$6FFF and the view of
    /// its RAM at $7000-$7FFF while the CPU can read a half of it.
    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        if self.mmc6.is_none() {
            return map_prg_ram_with(arena, self.prg_ram_len as usize, self.prg_ram_access());
        }
        arena.unmap(PRG_RAM_PAGE, 2)?;
        // Read enables: bits 5 and 7.
        if self.s.prg_ram_ctl & 0xA0 == 0 {
            arena.unmap(PRG_RAM_PAGE + 2, 2)
        } else {
            arena.map(PRG_RAM_PAGE + 2, 2, Region::BoardView, 0, Access::Read)
        }
    }

    /// MMC6: write what reads of $7000-$7FFF return while the CPU can read a half of the RAM
    /// to [`Region::BoardView`]: the RAM four times over, with a half it cannot read as zeros.
    fn fill_view(&self, arena: &mut Arena) {
        let Some(ram) = &self.mmc6 else { return };
        for (off, &byte) in ram.bytes.iter().enumerate() {
            let v = if self.mmc6_half(off / (MMC6_RAM_LEN / 2)) == Access::None { 0 } else { byte };
            for at in (off..MMC6_VIEW_LEN).step_by(MMC6_RAM_LEN) {
                arena.region_write(Region::BoardView, at, v);
            }
        }
    }

    /// MMC6: write the enables of the halves of the RAM ($A001), and show the CPU what it now
    /// reads. Writes take the slow path whatever the write enables say.
    fn set_mmc6_ctl(&mut self, arena: &mut Arena, value: u8) {
        let changed = self.s.prg_ram_ctl ^ value;
        self.s.prg_ram_ctl = value;
        if changed & 0xA0 != 0 {
            self.fill_view(arena);
            self.remap(arena, true);
        }
    }

    /// Map $6000-$FFFF from the registers. On the MMC6 also fill the view of the RAM: power-on
    /// and loading a state or battery data change the RAM or its read enables without a CPU
    /// write.
    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.fill_view(arena);
        self.map_prg_ram(arena)?;
        self.map_prg(arena)
    }

    /// Re-apply the PRG-ROM windows (`ram` false) or the PRG-RAM mapping (`ram` true) after a
    /// register write.
    fn remap(&self, arena: &mut Arena, ram: bool) {
        Self::switched(if ram { self.map_prg_ram(arena) } else { self.map_prg(arena) });
    }

    /// Stop on a bank switch that failed: only if the host refuses to mmap, from which there
    /// is nothing sensible to recover.
    fn switched(result: io::Result<()>) {
        if let Err(e) = result {
            panic!("MMC3 bank switch failed: {e}");
        }
    }

    // ------------------------------------------------------------------ CPU side

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        match addr & 0xE001 {
            0x8000 => {
                let changed = s.bank_select ^ value;
                s.bank_select = value;
                if changed & 0x80 != 0 {
                    self.update_chr();
                }
                if changed & 0x40 != 0 {
                    self.remap(arena, false);
                }
                if self.mmc6.is_some() && value & 0x20 == 0 {
                    // The MMC6's RAM disabled: $A001 is held at 0.
                    self.set_mmc6_ctl(arena, 0);
                }
            }
            0x8001 => {
                let r = usize::from(s.bank_select & 7);
                let old = std::mem::replace(&mut s.banks[r], value);
                if r < 6 {
                    self.update_chr();
                } else if old != value {
                    // Only the window that the register selects changes: R7 selects $A000, R6
                    // $8000, or $C000 in the swapped mode. Mapping all four windows again, each
                    // with the two divisions of `prg_bank`, took Super Mario Bros. 3 1.3% of
                    // its time: it writes R6 or R7 18 times a frame, 5 of them with the bank
                    // the register already holds.
                    let slot = match (r, s.bank_select & 0x40 != 0) {
                        (7, _) => 1,
                        (_, false) => 0,
                        (_, true) => 2,
                    };
                    Self::switched(self.map_prg_slot(arena, slot));
                }
            }
            0xA000 => {
                s.horizontal = value & 1 != 0;
                self.update_nametables();
            }
            // The MMC6 ignores it while $8000 bit 5 is clear.
            0xA001 if self.mmc6.is_some() => {
                if s.bank_select & 0x20 != 0 {
                    self.set_mmc6_ctl(arena, value);
                }
            }
            0xA001 => {
                s.prg_ram_ctl = value;
                self.remap(arena, true);
            }
            0xC000 => s.irq_latch = value,
            0xC001 => {
                s.irq_counter = 0;
                s.irq_reload = true;
                // Restarts the MC-ACC's prescaler (unused on the other chips).
                self.prescaler = 0;
            }
            0xE000 => {
                s.irq_enabled = false;
                s.irq_pending = false;
            }
            0xE001 => s.irq_enabled = true,
            // The multicarts: the block register, where the PRG-RAM would be.
            0x6000 | 0x6001 if self.multicart != Multicart::None => {
                if let Some(block) = Self::block_write(self.multicart, s.prg_ram_ctl, self.block, value) {
                    self.block = block;
                    self.update_chr();
                    self.remap(arena, false);
                }
            }
            // $6000-$7FFF writes that the page protection rejected (RAM disabled or
            // write-protected), and all of them on the MMC6, whose RAM the arena shows
            // read-only.
            _ => {
                if let Some((off, Access::ReadWrite)) = self.mmc6_byte(addr)
                    && let Some(ram) = &mut self.mmc6
                {
                    ram.bytes[off] = value;
                    // A half the CPU writes it also reads.
                    for at in (off..MMC6_VIEW_LEN).step_by(MMC6_RAM_LEN) {
                        arena.region_write(Region::BoardView, at, value);
                    }
                }
            }
        }
    }

    /// The multicarts: the block register that writing `value` to it leaves, while $A001
    /// holds `prg_ram_ctl`, if that changes it from `block`. The MMC3 lets the write through
    /// while the PRG-RAM is enabled and not write-protected.
    fn block_write(multicart: Multicart, prg_ram_ctl: u8, block: u8, value: u8) -> Option<u8> {
        let new = value & multicart.bits();
        (prg_ram_ctl & 0xC0 == 0x80 && new != block).then_some(new)
    }

    /// See [`super::Mapper::write_reaches_ppu`].
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        match addr & 0xE001 {
            // CHR inversion changes; the PRG mode and the target register do not show.
            0x8000 => (value ^ self.s.bank_select) & 0x80 != 0,
            // R0-R5 are CHR banks, R6-R7 PRG banks.
            0x8001 => self.s.bank_select & 7 < 6,
            // The multicarts: the block register, which selects the CHR block too.
            0x6000 | 0x6001 if self.multicart != Multicart::None => {
                Self::block_write(self.multicart, self.s.prg_ram_ctl, self.block, value)
                    .is_some_and(|block| (block ^ self.block) & self.multicart.chr_bit() != 0)
            }
            // PRG-RAM protection, and protected PRG-RAM writes ($6000-$7FFF).
            0xA001 | 0x6000 | 0x6001 => false,
            // The mirroring output, which TxSROM boards leave unconnected.
            0xA000 if self.txsrom => false,
            // Mirroring and the IRQ registers.
            _ => true,
        }
    }

    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    /// The MMC6's RAM; open bus elsewhere.
    pub fn cpu_peek(&self, addr: u16, _open_bus: u8) -> Option<u8> {
        let (off, access) = self.mmc6_byte(addr)?;
        // Open bus while neither half can be read (read enables: bits 5 and 7).
        if self.s.prg_ram_ctl & 0xA0 == 0 {
            return None;
        }
        let ram = self.mmc6.as_ref()?;
        Some(if access == Access::None { 0 } else { ram.bytes[off] })
    }

    // ------------------------------------------------------------------ PPU side

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        self.chr_map[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF)
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        let off = self.chr_offset(addr);
        self.chr.write_at(off, value);
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        self.chr.view(self.chr_map)
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    /// The arrangement of the nametables; on TxSROM the closest standard one, and FourScreen
    /// for any other ([`Mmc3::nametable`] gives them).
    pub fn mirroring(&self) -> Mirroring {
        if self.txsrom {
            return match self.ciram_a10 & 0x0F {
                0b0000 => Mirroring::SingleScreenLow,
                0b1111 => Mirroring::SingleScreenHigh,
                0b1100 => Mirroring::Horizontal,
                0b1010 => Mirroring::Vertical,
                _ => Mirroring::FourScreen,
            };
        }
        if self.four_screen {
            Mirroring::FourScreen
        } else if self.s.horizontal {
            Mirroring::Horizontal
        } else {
            Mirroring::Vertical
        }
    }

    /// Where nametable `table` lives (see [`super::Mapper::nametable`]). TxSROM boards decode
    /// PPU A10-A12 (`table & 7`) as for a pattern-table address.
    #[inline]
    pub fn nametable(&self, table: u16) -> Nametable {
        if self.txsrom {
            Nametable::Ciram(self.ciram_a10 >> (table & 7) & 1)
        } else {
            ciram_nametable(self.mirroring(), table)
        }
    }

    /// Where each of the four nametables starts in CIRAM (see
    /// [`super::Mapper::ciram_offsets`]).
    #[inline(always)]
    pub fn ciram_offsets(&self) -> [usize; 4] {
        self.nt_offsets
    }

    // ------------------------------------------------------------------ IRQ

    pub fn irq_line(&self) -> bool {
        self.s.irq_pending
    }

    /// PPU address line A12 is now `high` (PPU dot `dot` since power-on).
    #[inline]
    pub fn ppu_a12(&mut self, high: bool, dot: u64) {
        if high == self.s.a12_high {
            return;
        }
        self.s.a12_high = high;
        if !high {
            self.s.a12_fall = dot;
            if self.acc && self.prescale(1) != 0 {
                self.clock_counter();
            }
        } else if dot.saturating_sub(self.s.a12_fall) >= MIN_LOW_DOTS && !self.acc {
            self.clock_counter();
        }
    }

    /// A fully rendered scanline that starts at PPU dot `start` drives A12 as `line` says:
    /// the same as reporting each of its changes to [`Mmc3::ppu_a12`].
    #[inline]
    pub fn ppu_a12_line(&mut self, line: A12Line, start: u64) {
        let effect = line.effect(self.s.a12_high, start.saturating_sub(self.s.a12_fall), MIN_LOW_DOTS);
        let clocks = if self.acc { self.prescale(effect.falls) } else { effect.counted };
        for _ in 0..clocks {
            self.clock_counter();
        }
        self.s.a12_high = false;
        if let Some(dot) = effect.fall {
            self.s.a12_fall = start + u64::from(dot);
        }
    }

    /// MC-ACC: `falls` falls of A12 through the prescaler; returns how many of them clock the
    /// counter.
    fn prescale(&mut self, falls: u32) -> u32 {
        // The first of them that clocks it.
        let first = u32::from(8 - self.prescaler) & 7;
        self.prescaler = ((u32::from(self.prescaler) + falls) & 7) as u8;
        if falls > first { (falls - first - 1) / 8 + 1 } else { 0 }
    }

    fn clock_counter(&mut self) {
        let s = &mut self.s;
        let before = s.irq_counter;
        let reload = s.irq_reload;
        if before == 0 || reload {
            s.irq_counter = s.irq_latch;
        } else {
            s.irq_counter -= 1;
        }
        s.irq_reload = false;
        if s.irq_counter == 0 && s.irq_enabled && (!self.alt_irq || before != 0 || reload) {
            s.irq_pending = true;
        }
    }

    /// Counted A12 rises until the IRQ asserts, if nothing else changes; `None` if no number
    /// of rises can raise it (IRQ disabled or already asserted).
    fn clocks_until_irq(&self) -> Option<u32> {
        let s = &self.s;
        if !s.irq_enabled || s.irq_pending {
            return None;
        }
        if s.irq_counter != 0 && !s.irq_reload {
            return Some(u32::from(s.irq_counter));
        }
        // The next clock reloads the counter from the latch.
        match s.irq_latch {
            // A reload from 0 to 0 raises no IRQ on the MMC3A, and nothing changes after it.
            0 if self.alt_irq && !s.irq_reload => None,
            0 => Some(1),
            n => Some(1 + u32::from(n)),
        }
    }

    pub fn a12_forecast(&self) -> Option<A12Forecast> {
        let mut clocks = self.clocks_until_irq()?;
        if self.acc {
            // Falls up to the one that next clocks the counter, then eight per clock.
            clocks = (u32::from(8 - self.prescaler) & 7) + 1 + 8 * (clocks - 1);
        }
        Some(A12Forecast {
            high: self.s.a12_high,
            fall: self.s.a12_fall,
            min_low: MIN_LOW_DOTS,
            falls: self.acc,
            clocks,
        })
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        let (state, chr_ram) = (self.s.clone(), self.chr.snapshot());
        let block = self.block;
        if let Some(ram) = &self.mmc6 {
            MapperSnapshot::Mmc6 { state, ram: ram.bytes.to_vec(), chr_ram }
        } else if self.multicart == Multicart::Qj {
            MapperSnapshot::Qj { state, block, chr_ram }
        } else if self.multicart == Multicart::Zz {
            MapperSnapshot::Zz { state, block, chr_ram }
        } else if self.acc {
            MapperSnapshot::McAcc { state, prescaler: self.prescaler, chr_ram }
        } else {
            MapperSnapshot::Mmc3 { state, chr_ram }
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        // The multicarts are mappers 37 and 47, which have no submappers: neither the MC-ACC nor
        // the MMC6.
        let multicart = self.multicart;
        let (state, prescaler, block, ram, chr_ram) = match (snap, self.acc, self.mmc6.is_some(), multicart) {
            (MapperSnapshot::Mmc3 { state, chr_ram }, false, false, Multicart::None) => (state, 0, 0, None, chr_ram),
            (MapperSnapshot::McAcc { state, prescaler, chr_ram }, true, false, Multicart::None) => {
                (state, *prescaler, 0, None, chr_ram)
            }
            (MapperSnapshot::Mmc6 { state, ram, chr_ram }, false, true, Multicart::None)
                if ram.len() == MMC6_RAM_LEN =>
            {
                (state, 0, 0, Some(ram), chr_ram)
            }
            (MapperSnapshot::Qj { state, block, chr_ram }, false, false, Multicart::Qj)
            | (MapperSnapshot::Zz { state, block, chr_ram }, false, false, Multicart::Zz) => {
                (state, 0, *block, None, chr_ram)
            }
            _ => return Err(MapperError::StateMismatch),
        };
        self.chr.restore(chr_ram.as_ref())?;
        if let (Some(ram), Some(board)) = (ram, &mut self.mmc6) {
            board.bytes.copy_from_slice(ram);
        }
        self.s = state.clone();
        self.prescaler = prescaler & 7;
        self.block = block & multicart.bits();
        self.update_chr();
        Ok(())
    }
}
