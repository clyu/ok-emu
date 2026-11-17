//! The S-CPU's bus (A-bus and B-bus) and its time: every access of the 65816 takes the
//! master cycles of the region it reaches, the lines and frames go by, and the events of a
//! line happen at their master cycle.
//!
//! Access times (fullsnes, "SNES Memory Map"): 8 master cycles for WRAM, SRAM and ROM, 6 for
//! ROM in banks $80-$FF with MEMSEL set, 6 for the B-bus ($2000-$3FFF) and most of the
//! S-CPU's registers ($4200-$5FFF), 12 for the joypad registers ($4000-$41FF); a cycle
//! without an access is 6. A read takes the data 4 master cycles before the end of its
//! cycle, a write at its end.

use crate::arena::{Arena, PAGE_SHIFT, PAGE_SIZE, PAGES, Region, WRAM_SIZE};
use crate::cart::{Board, CartTarget, Cartridge, Region as VideoRegion};
use crate::clock::Timing;
use crate::cpu::{self, Interrupt};

/// Master cycles of an access, by region.
pub const FAST: u64 = 6;
pub const SLOW: u64 = 8;
pub const XSLOW: u64 = 12;

/// Master cycle of a line at which the S-CPU stops for the DRAM refresh (5A22 version 2).
pub const REFRESH_AT: u64 = 538;
/// Master cycles the refresh takes.
pub const REFRESH_CYCLES: u64 = 40;

/// The bus and everything on it but the processor.
#[derive(Debug)]
pub struct SysBus {
    pub timing: Timing,
    pub board: Board,
    pub arena: Arena,
    /// Master cycles since power-on.
    pub clock: u64,
    /// The line and the master cycle at which it started.
    pub v: u16,
    pub line_start: u64,
    /// Master cycles of the line.
    pub line_cycles: u64,
    /// The field bit, which flips every frame.
    pub field: bool,
    /// Interlaced video (the PPU's SETINI).
    pub interlace: bool,
    /// Frames finished since power-on.
    pub frame: u64,
    /// The last line of the picture is done: a frame ends.
    pub frame_done: bool,
    /// The S-CPU's open bus: the last byte on the data bus.
    pub mdr: u8,
    /// ROM in banks $80-$FF takes 6 master cycles ($420D bit 0).
    pub memsel: bool,
    /// The WRAM port's address ($2181-$2183), 17 bits.
    pub wram_port: u32,
    /// Master cycle of this line's DRAM refresh, `u64::MAX` once it is done.
    refresh: u64,
    /// Master cycle of the next event: the earliest of the line's end and its refresh.
    next_event: u64,
}

impl SysBus {
    pub fn new(cart: &Cartridge, region: VideoRegion) -> std::io::Result<Self> {
        let board = cart.board();
        let mut arena = Arena::new(cart.rom.len(), board.sram_size)?;
        arena.region_mut(Region::Rom).copy_from_slice(&cart.rom);
        map_memories(&mut arena, &board)?;
        let timing = Timing::new(region);
        let mut bus = Self {
            timing,
            board,
            arena,
            clock: 0,
            v: 0,
            line_start: 0,
            line_cycles: timing.line_cycles(0, false, false),
            field: false,
            interlace: false,
            frame: 0,
            frame_done: false,
            mdr: 0,
            memsel: false,
            wram_port: 0,
            refresh: REFRESH_AT,
            next_event: 0,
        };
        bus.update_next_event();
        Ok(bus)
    }

    /// The line on which vblank starts: 225, or 240 with the PPU's overscan.
    pub fn vblank_line(&self) -> u16 {
        225
    }

    /// Master cycles since the line started.
    pub fn hcycle(&self) -> u64 {
        self.clock - self.line_start
    }

    /// Master cycles that an access to `addr` takes.
    pub fn speed(&self, addr: u32) -> u64 {
        speed(addr, self.memsel)
    }

    /// Let `cycles` master cycles pass.
    #[inline(always)]
    pub fn tick(&mut self, cycles: u64) {
        self.clock += cycles;
        if self.clock >= self.next_event {
            self.events();
        }
    }

    /// Whatever has come due.
    fn events(&mut self) {
        loop {
            if self.clock >= self.refresh {
                // The S-CPU stops while the DRAM refreshes, from the moment it is due.
                self.refresh = u64::MAX;
                self.clock += REFRESH_CYCLES;
            }
            if self.clock >= self.line_start + self.line_cycles {
                self.next_line();
                continue;
            }
            break;
        }
        self.update_next_event();
    }

    fn next_line(&mut self) {
        self.line_start += self.line_cycles;
        self.v += 1;
        if self.v == self.timing.lines(self.interlace, self.field) {
            self.v = 0;
            self.field = !self.field;
        }
        if self.v == self.vblank_line() {
            self.frame += 1;
            self.frame_done = true;
        }
        self.line_cycles = self.timing.line_cycles(self.v, self.interlace, self.field);
        self.refresh = self.line_start + REFRESH_AT;
    }

    fn update_next_event(&mut self) {
        self.next_event = self.refresh.min(self.line_start + self.line_cycles);
    }

    // ------------------------------------------------------------------ the bus

    /// Read `addr` without a cycle passing: memory, or the register there.
    pub fn read_access(&mut self, addr: u32) -> u8 {
        if let Some(v) = self.arena.read(addr) {
            return v;
        }
        self.read_slow(addr)
    }

    /// Write `addr` without a cycle passing.
    pub fn write_access(&mut self, addr: u32, value: u8) {
        if !self.arena.write(addr, value) {
            self.write_slow(addr, value);
        }
    }

    #[cold]
    fn read_slow(&mut self, addr: u32) -> u8 {
        // Memory that a watchpoint sends this way.
        if let Some((region, o)) = self.arena.resolve(addr) {
            return self.arena.region(region)[o];
        }
        let bank = addr >> 16;
        let a = addr & 0xFFFF;
        if bank & 0x40 == 0 && a < 0x6000 {
            return match a {
                0x2180 => {
                    let v = self.arena.region(Region::Wram)[self.wram_port as usize];
                    self.wram_port = (self.wram_port + 1) % WRAM_SIZE as u32;
                    v
                }
                _ => self.mdr,
            };
        }
        match self.board.target(addr) {
            Some(CartTarget::Rom(o)) => self.arena.region(Region::Rom)[o],
            // SRAM too small to fill a page.
            Some(CartTarget::Sram(o)) => self.arena.region(Region::Sram)[o],
            None => self.mdr,
        }
    }

    #[cold]
    fn write_slow(&mut self, addr: u32, value: u8) {
        if let Some((region, o)) = self.arena.resolve(addr) {
            if region != Region::Rom && region != Region::Patch {
                self.arena.region_mut(region)[o] = value;
            }
            return;
        }
        let bank = addr >> 16;
        let a = addr & 0xFFFF;
        if bank & 0x40 == 0 && a < 0x6000 {
            match a {
                0x2180 => {
                    self.arena.region_mut(Region::Wram)[self.wram_port as usize] = value;
                    self.wram_port = (self.wram_port + 1) % WRAM_SIZE as u32;
                }
                0x2181 => self.wram_port = (self.wram_port & 0x1FF00) | u32::from(value),
                0x2182 => self.wram_port = (self.wram_port & 0x100FF) | u32::from(value) << 8,
                0x2183 => self.wram_port = (self.wram_port & 0x0FFFF) | u32::from(value & 1) << 16,
                0x420D => self.memsel = value & 1 != 0,
                _ => {}
            }
            return;
        }
        if let Some(CartTarget::Sram(o)) = self.board.target(addr) {
            self.arena.region_mut(Region::Sram)[o] = value;
        }
    }

    /// The byte at `addr` as a debugger sees it: memory, or open bus for the registers, which
    /// are not read (reading some has effects).
    pub fn peek(&self, addr: u32) -> u8 {
        if let Some((region, o)) = self.arena.resolve(addr) {
            return self.arena.region(region)[o];
        }
        match self.board.target(addr) {
            Some(CartTarget::Rom(o)) => self.arena.region(Region::Rom)[o],
            Some(CartTarget::Sram(o)) => self.arena.region(Region::Sram)[o],
            None => self.mdr,
        }
    }
}

impl cpu::Bus for SysBus {
    #[inline(always)]
    fn read(&mut self, addr: u32) -> u8 {
        let speed = self.speed(addr);
        self.tick(speed - 4);
        let v = self.read_access(addr);
        self.mdr = v;
        self.tick(4);
        v
    }

    #[inline(always)]
    fn write(&mut self, addr: u32, value: u8) {
        let speed = self.speed(addr);
        self.tick(speed);
        self.mdr = value;
        self.write_access(addr, value);
    }

    #[inline(always)]
    fn idle(&mut self) {
        self.tick(FAST);
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        None
    }
}

/// Master cycles that an access to `addr` takes, with MEMSEL as given.
pub fn speed(addr: u32, memsel: bool) -> u64 {
    let bank = addr >> 16;
    let a = addr & 0xFFFF;
    let rom = if bank & 0x80 != 0 && memsel { FAST } else { SLOW };
    if bank & 0x40 != 0 {
        // $40-$7F: WRAM and ROM; $C0-$FF: ROM.
        return if bank & 0x80 != 0 { rom } else { SLOW };
    }
    match a {
        0x0000..=0x1FFF => SLOW,
        0x2000..=0x3FFF => FAST,
        0x4000..=0x41FF => XSLOW,
        0x4200..=0x5FFF => FAST,
        0x6000..=0x7FFF => SLOW,
        _ => rom,
    }
}

/// Map WRAM and the cartridge's memories into the arena: WRAM in banks $7E-$7F and its first
/// 8 KiB at $0000-$1FFF of banks $00-$3F and $80-$BF; ROM and SRAM where the board puts them,
/// a page at a time where a page's bytes are one page of the memory.
fn map_memories(arena: &mut Arena, board: &Board) -> std::io::Result<()> {
    for page in 0..PAGES {
        let addr = (page << PAGE_SHIFT) as u32;
        let bank = addr >> 16;
        let a = addr & 0xFFFF;
        let target = if bank == 0x7E || bank == 0x7F {
            Some((Region::Wram, (addr - 0x7E_0000) as usize, true))
        } else if bank & 0x40 == 0 && a < 0x2000 {
            Some((Region::Wram, a as usize, true))
        } else if bank & 0x40 == 0 && a < 0x6000 {
            None
        } else {
            let last = addr + PAGE_SIZE as u32 - 1;
            match (board.target(addr), board.target(last)) {
                (Some(CartTarget::Rom(o)), Some(CartTarget::Rom(e))) if e == o + PAGE_SIZE - 1 => {
                    Some((Region::Rom, o, false))
                }
                (Some(CartTarget::Sram(o)), Some(CartTarget::Sram(e))) if e == o + PAGE_SIZE - 1 => {
                    Some((Region::Sram, o, true))
                }
                _ => None,
            }
        };
        if let Some((region, offset, writable)) = target {
            arena.map(page, Some((region, offset)), writable)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::MapMode;
    use crate::cpu::Bus as _;

    /// A LoROM cartridge of 512 KiB with 8 KiB of SRAM, each byte of ROM its offset's low
    /// byte.
    pub(crate) fn cart() -> Cartridge {
        let mut rom: Vec<u8> = (0..0x8_0000u32).map(|i| i as u8).collect();
        let h = 0x7FC0;
        rom[h..h + 21].copy_from_slice(b"OKSFC BUS TEST       ");
        rom[h + 0x15] = 0x20;
        rom[h + 0x16] = 0x02;
        rom[h + 0x17] = 0x09;
        rom[h + 0x18] = 0x03;
        rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
        rom[0] = 0x78;
        Cartridge::from_bytes(&rom).unwrap()
    }

    #[test]
    fn accesses_take_their_region_s_time() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        assert_eq!(bus.board.map, MapMode::LoRom);
        let took = |bus: &mut SysBus, addr: u32| {
            let before = bus.clock;
            bus.read(addr);
            bus.clock - before
        };
        assert_eq!(took(&mut bus, 0x00_0000), 8, "WRAM");
        assert_eq!(took(&mut bus, 0x00_2100), 6, "B-bus");
        assert_eq!(took(&mut bus, 0x00_4016), 12, "joypads");
        assert_eq!(took(&mut bus, 0x00_4210), 6);
        assert_eq!(took(&mut bus, 0x80_8000), 8, "ROM without MEMSEL");
        bus.write(0x00_420D, 1);
        assert_eq!(took(&mut bus, 0x80_8000), 6, "ROM with MEMSEL");
        assert_eq!(took(&mut bus, 0x00_8000), 8, "banks $00-$7F stay slow");
        assert_eq!(took(&mut bus, 0x7E_0000), 8, "WRAM");
        assert_eq!(took(&mut bus, 0xC0_0000), 6);
    }

    #[test]
    fn memories_are_where_the_board_puts_them() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        assert_eq!(bus.read(0x80_8123), 0x23);
        assert_eq!(bus.read(0x01_8001), 0x01, "bank $01 is the ROM's second 32 KiB");
        bus.write(0x7E_1FFF, 0xAB);
        assert_eq!(bus.read(0x80_1FFF), 0xAB, "low WRAM in every system bank");
        bus.write(0x70_0005, 0x5A);
        assert_eq!(bus.read(0xF0_2005), 0x5A, "8 KiB of SRAM repeat");
        bus.write(0x00_8000, 0x99);
        assert_eq!(bus.read(0x00_8000), 0x78, "ROM ignores writes");
    }

    #[test]
    fn unmapped_reads_see_the_last_byte_on_the_bus() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.read(0x00_8042);
        assert_eq!(bus.read(0x00_2000), 0x42);
        bus.write(0x7E_0000, 0x17);
        assert_eq!(bus.read(0x00_5000), 0x17);
    }

    #[test]
    fn the_wram_port_steps_through_wram() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        for (reg, v) in [(0x2181, 0xFE), (0x2182, 0xFF), (0x2183, 0x01)] {
            bus.write(reg, v);
        }
        bus.write(0x2180, 1);
        bus.write(0x2180, 2);
        bus.write(0x2180, 3);
        assert_eq!(bus.peek(0x7F_FFFE), 1);
        assert_eq!(bus.peek(0x7F_FFFF), 2);
        assert_eq!(bus.peek(0x7E_0000), 3, "the address wraps at 128 KiB");
        bus.write(0x2181, 0xFE);
        bus.write(0x2182, 0xFF);
        bus.write(0x2183, 1);
        assert_eq!(bus.read(0x2180), 1);
        assert_eq!(bus.read(0x2180), 2);
    }

    #[test]
    fn frames_take_their_lines_and_refreshes() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // Idle cycles from power-on to the end of the first and the third frame.
        let run = |bus: &mut SysBus| {
            bus.frame_done = false;
            while !bus.frame_done {
                bus.idle();
            }
        };
        run(&mut bus);
        let (v, h) = (bus.v, bus.hcycle());
        assert_eq!(v, 225);
        assert!(h < 6, "the frame ends as the line starts");
        let start = bus.clock - h;
        run(&mut bus);
        run(&mut bus);
        let two = bus.clock - bus.hcycle() - start;
        assert_eq!(two, 2 * 262 * 1364 - 4, "one of two frames has a short line");
        // A line of idle cycles: 1364 master cycles, 40 of them the refresh's.
        let line = bus.v;
        let mut idles = 0;
        while bus.v == line {
            bus.idle();
            idles += 1;
        }
        assert!(((1364 - 40) / 6..=(1364 - 40) / 6 + 2).contains(&idles), "{idles} idle cycles in a line");
    }
}
