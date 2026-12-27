//! The DMA controller: blocks of words between RAM and the devices, during which the processor
//! stands still.

use serde::{Deserialize, Serialize};

use crate::arena::RAM_SIZE;
use crate::bus::Board;
use crate::sched::{Event, Irq, Line, NEVER};

/// The channels.
pub const MDEC_IN: usize = 0;
pub const MDEC_OUT: usize = 1;
pub const GPU: usize = 2;
pub const CDROM: usize = 3;
pub const SPU: usize = 4;
pub const OTC: usize = 6;

/// Bits of a channel's control register.
mod control {
    pub const FROM_RAM: u32 = 1 << 0;
    pub const BACKWARD: u32 = 1 << 1;
    pub const CHOPPED: u32 = 1 << 8;
    pub const START: u32 = 1 << 24;
    pub const FORCED: u32 = 1 << 28;
    pub const WRITABLE: u32 = 0x7177_0703;
    pub const OTC_WRITABLE: u32 = 0x5100_0000;
}

/// Cycles between two looks at a device that is not ready.
const RETRY: u64 = 256;
/// Cycles that the processor gets between two blocks, or two entries of a list.
const BLOCK_GAP: u64 = 10;
const ENTRY_GAP: u64 = 10;
/// The same for each word of a block that the SPU gets or gives, until its buffer is ready for the
/// next one. How long that really takes is not known, only that the processor gets some time.
const SPU_GAP: u64 = 12;
/// Cycles that go to the processor at least once so many are due.
const LONG_GAPS: u64 = 128;
/// Cycles that the processor gets beside those that a chopped transfer leaves it.
const WINDOW_GAP: u64 = 6;
/// Cycles that the head of a list's entry takes.
const ENTRY: u64 = 6;
/// Cycles of work that the GPU takes in advance, as its buffer lets it.
const GPU_LEAD: u64 = 256;
/// Cycles that go at most without looking at anything else.
const SLICE: u64 = 1000;

/// The end of a list: an address with this bit is none in RAM.
const LIST_END: u32 = 0x80_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Channel {
    address: u32,
    blocks: u32,
    control: u32,
    /// The cycle from which it goes on.
    next: u64,
    /// A transfer is under way: the forced start has done its work.
    begun: bool,
    /// All words were moved, and it ends at `next`.
    ending: bool,
}

/// The controller's registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dma {
    channels: [Channel; 7],
    priorities: u32,
    /// The interrupt register's bits that a program writes, and the flags of the channels.
    interrupts: u32,
}

impl Default for Dma {
    fn default() -> Self {
        let mut channels = [Channel::default(); 7];
        channels[OTC].control = control::BACKWARD;
        Self { channels, priorities: 0x0765_4321, interrupts: 0 }
    }
}

impl Dma {
    fn interrupt_flag(&self) -> bool {
        let v = self.interrupts;
        v & 1 << 15 != 0 || v & 1 << 23 != 0 && v & 0x7F00_0000 != 0
    }

    /// Reads the word at `offset` from $1F801080.
    pub fn read(&self, offset: u32) -> u32 {
        match (offset >> 4, offset & 0xC) {
            (n @ 0..7, r) => {
                let c = &self.channels[n as usize];
                match r {
                    0 => c.address,
                    4 => c.blocks,
                    _ => c.control,
                }
            }
            (_, 0) => self.priorities,
            (_, 4) => self.interrupts | u32::from(self.interrupt_flag()) << 31,
            (_, 8) => 0x7FFA_C68B,
            _ => 0x00FF_FFF7,
        }
    }

    /// The register of block counts takes parts of a word, unlike the others.
    pub fn write_part(&mut self, offset: u32, v: u32, mask: u32) -> bool {
        let is_count = offset >> 4 < 7 && offset & 0xC == 4;
        if is_count {
            let c = &mut self.channels[(offset >> 4) as usize];
            c.blocks = c.blocks & !mask | v & mask;
        }
        is_count
    }

    /// Writes the word at `offset`; whether a channel may have something to do.
    pub fn write(&mut self, offset: u32, v: u32, now: u64, irq: &mut Irq) -> bool {
        match (offset >> 4, offset & 0xC) {
            (n @ 0..7, r) => {
                if r == 8 && self.channels[n as usize].ending {
                    // The device has all words, which is what the program may have looked at instead
                    // of the channel.
                    self.finish(n as usize, irq);
                }
                let c = &mut self.channels[n as usize];
                match r {
                    0 => c.address = v & 0xFF_FFFF,
                    4 => c.blocks = v,
                    _ => {
                        let was = c.control & control::START != 0;
                        c.control = if n as usize == OTC {
                            v & control::OTC_WRITABLE | control::BACKWARD
                        } else {
                            v & control::WRITABLE
                        };
                        if !was || c.control & control::START == 0 {
                            (c.begun, c.ending) = (false, false);
                            c.next = now;
                        }
                        return true;
                    }
                }
                false
            }
            (_, 0) => {
                self.priorities = v;
                true
            }
            (_, 4) => {
                let was = self.interrupt_flag();
                self.interrupts = v & 0x00FF_803F | self.interrupts & !v & 0x7F00_0000;
                if self.interrupt_flag() && !was {
                    irq.raise(Line::Dma);
                }
                false
            }
            _ => false,
        }
    }

    fn enabled(&self, n: usize) -> bool {
        self.channels[n].control & control::START != 0 && self.priorities >> (4 * n + 3) & 1 != 0
    }

    /// The channels that have something to do, the most urgent first.
    fn order(&self) -> impl Iterator<Item = usize> + use<> {
        let mut order: [(u32, usize); 7] = std::array::from_fn(|i| {
            let n = 6 - i;
            (if self.enabled(n) { self.priorities >> (4 * n) & 7 } else { u32::MAX }, n)
        });
        order.sort_by_key(|&(priority, _)| priority);
        order.into_iter().take_while(|&(priority, _)| priority != u32::MAX).map(|(_, n)| n)
    }

    /// When a channel next has something to do.
    fn next(&self) -> u64 {
        (0..7).filter(|&n| self.enabled(n)).map(|n| self.channels[n].next).min().unwrap_or(NEVER)
    }

    fn flag(&mut self, n: usize, irq: &mut Irq) {
        let was = self.interrupt_flag();
        if self.interrupts >> (16 + n) & 1 != 0 && self.interrupts & 1 << 23 != 0 {
            self.interrupts |= 1 << (24 + n);
        }
        if self.interrupt_flag() && !was {
            irq.raise(Line::Dma);
        }
    }

    /// Channel `n` moved a part of its transfer, which some programs want an interrupt for.
    fn moved(&mut self, n: usize, irq: &mut Irq) {
        if self.interrupts >> n & 1 != 0 {
            self.flag(n, irq);
        }
    }

    fn finish(&mut self, n: usize, irq: &mut Irq) {
        let c = &mut self.channels[n];
        c.control &= !(control::START | control::FORCED);
        (c.begun, c.ending) = (false, false);
        self.flag(n, irq);
    }
}

impl Board {
    /// The channels' event, and what follows a write to their registers.
    pub(crate) fn run_dma(&mut self) {
        for n in self.dma.order() {
            if self.dma.channels[n].next <= self.clock {
                self.run_channel(n);
            }
        }
        self.schedule_dma();
    }

    pub(crate) fn schedule_dma(&mut self) {
        self.sched.set(Event::Dma, self.dma.next());
    }

    fn run_channel(&mut self, n: usize) {
        let c = self.dma.channels[n];
        if c.ending {
            return self.dma.finish(n, &mut self.irq);
        }
        let from_ram = c.control & control::FROM_RAM != 0;
        if n == OTC {
            if c.control & control::FORCED != 0 {
                self.clear_list();
            }
            // Without the forced start, nothing ever starts it.
            self.dma.channels[n].next = NEVER;
            return;
        }
        let forced = c.control & control::FORCED != 0 && !c.begun;
        if !forced && !self.device_ready(n, from_ram) {
            let look = match n {
                GPU => self.gpu.busy_until().saturating_sub(GPU_LEAD),
                MDEC_OUT => self.mdec.next_output().unwrap_or(0),
                _ => 0,
            };
            self.dma.channels[n].next = look.max(self.clock + if look > self.clock { 1 } else { RETRY });
            return;
        }
        self.dma.channels[n].begun = true;
        match c.control >> 9 & 3 {
            0 => self.move_at_once(n, from_ram),
            1 => self.move_blocks(n, from_ram),
            2 if n == GPU => self.walk_list(),
            _ => self.dma.channels[n].next = NEVER,
        }
    }

    /// Whether the device asks for a block.
    fn device_ready(&mut self, n: usize, from_ram: bool) -> bool {
        let now = self.clock;
        match n {
            MDEC_IN => self.mdec.wants_input(now),
            MDEC_OUT => {
                let words = (self.dma.channels[n].blocks & 0xFFFF) as usize;
                self.mdec.has_output(now, if words == 0 { usize::MAX } else { words })
            }
            GPU => self.gpu.dma_direction != 0 && self.gpu.busy_until() <= now + GPU_LEAD,
            CDROM => self.cdrom.has_data(),
            SPU => {
                self.run_spu();
                self.spu.wants_dma(from_ram)
            }
            _ => false,
        }
    }

    /// Cycles of `words` words of channel `n`.
    fn transfer_time(&self, n: usize, from_ram: bool, words: u32) -> u64 {
        let words = u64::from(words);
        match n {
            GPU if !from_ram => words + words / 2 + words / 16,
            CDROM => words * self.memctrl.cdrom_word_time(),
            SPU => words * 4 + words / 32,
            _ => words + words / 16,
        }
    }

    /// Moves `count` words between RAM from `address` on and the device.
    fn move_words(&mut self, n: usize, from_ram: bool, address: u32, count: u32, backward: bool) {
        let step = if backward { 4u32.wrapping_neg() } else { 4 };
        let mut buffer = [0u32; 64];
        let mut address = address & !3;
        let mut left = count as usize;
        while left > 0 {
            let words = &mut buffer[..left.min(64)];
            left -= words.len();
            if from_ram {
                for w in words.iter_mut() {
                    *w = self.ram_word(address);
                    address = address.wrapping_add(step);
                }
            }
            let now = self.clock;
            match (n, from_ram) {
                (MDEC_IN, true) => words.iter().for_each(|&w| self.mdec.write(w, now)),
                (MDEC_OUT, false) => {
                    for _ in 0..words.len() {
                        let (w, place) = self.mdec.read_placed(now);
                        self.set_ram_word(address.wrapping_add_signed(4 * place), w);
                        address = address.wrapping_add(step);
                    }
                    continue;
                }
                (GPU, true) => {
                    for &w in words.iter() {
                        if self.gpu.write_gp0(w, now) {
                            self.irq.raise(Line::Gpu);
                        }
                    }
                }
                (GPU, false) => words.iter_mut().for_each(|w| *w = self.gpu.read_gp0()),
                (CDROM, false) => self.cdrom.dma_out(words),
                (SPU, _) => {
                    self.run_spu();
                    if if from_ram { self.spu.dma_in(words) } else { self.spu.dma_out(words) } {
                        self.irq.raise(Line::Spu);
                    }
                }
                _ => words.fill(u32::MAX),
            }
            if !from_ram {
                for &w in words.iter() {
                    // Addresses past RAM's 8 MiB are none.
                    if address & LIST_END == 0 {
                        self.set_ram_word(address, w);
                    }
                    address = address.wrapping_add(step);
                }
            }
        }
    }

    /// The transfer without blocks: all words, or as many as a window has.
    fn move_at_once(&mut self, n: usize, from_ram: bool) {
        let c = self.dma.channels[n];
        let backward = c.control & control::BACKWARD != 0;
        let words = (c.blocks & 0xFFFF).wrapping_sub(1) % 0x1_0000 + 1;
        if c.control & control::CHOPPED == 0 {
            self.move_words(n, from_ram, c.address, words, backward);
            self.clock += self.transfer_time(n, from_ram, words);
            return self.dma.finish(n, &mut self.irq);
        }
        let window = 1 << (c.control >> 16 & 7);
        let gap = WINDOW_GAP + (1 << (c.control >> 20 & 7));
        let mut left = words;
        let mut address = c.address;
        let mut wait = 0;
        while left > 0 && wait < SLICE {
            wait += gap;
            let now = window.min(left);
            self.move_words(n, from_ram, address, now, backward);
            self.clock += self.transfer_time(n, from_ram, now);
            address = address.wrapping_add(if backward { (4 * now).wrapping_neg() } else { 4 * now }) & 0xFF_FFFF;
            left -= now;
        }
        let c = &mut self.dma.channels[n];
        c.address = address;
        c.blocks = c.blocks & !0xFFFF | left & 0xFFFF;
        c.next = self.clock + wait;
        if left == 0 {
            // The gaps were between the windows.
            c.next -= gap;
            c.ending = true;
        }
    }

    /// The transfer by blocks, each when the device asks for it.
    fn move_blocks(&mut self, n: usize, from_ram: bool) {
        let started = self.clock;
        let mut gaps = 0;
        loop {
            let c = self.dma.channels[n];
            let backward = c.control & control::BACKWARD != 0;
            let size = (c.blocks & 0xFFFF).wrapping_sub(1) % 0x1_0000 + 1;
            self.move_words(n, from_ram, c.address, size, backward);
            self.clock += self.transfer_time(n, from_ram, size);
            let gap = BLOCK_GAP + if n == SPU { SPU_GAP * u64::from(size) } else { 0 };
            gaps += gap;
            let c = &mut self.dma.channels[n];
            let step = if backward { (4 * size).wrapping_neg() } else { 4 * size };
            c.address = c.address.wrapping_add(step) & 0xFF_FFFC;
            c.blocks = c.blocks.wrapping_sub(0x1_0000);
            c.next = self.clock + gaps;
            if c.blocks >> 16 == 0 {
                c.next = self.clock + gaps - gap;
                c.ending = true;
                return;
            }
            self.dma.moved(n, &mut self.irq);
            if self.clock - started >= SLICE || gaps >= LONG_GAPS || !self.device_ready(n, from_ram) {
                return;
            }
        }
    }

    /// Sends the commands of a list to the GPU, up to what it can draw soon.
    fn walk_list(&mut self) {
        let started = self.clock;
        let mut gaps = 0;
        let mut address = self.dma.channels[GPU].address;
        loop {
            if address & LIST_END != 0 {
                self.dma.channels[GPU].address = address;
                return self.dma.finish(GPU, &mut self.irq);
            }
            let head = self.ram_word(address);
            let words = head >> 24;
            self.clock += ENTRY + self.transfer_time(GPU, true, words);
            self.move_words(GPU, true, address.wrapping_add(4), words, false);
            address = head & 0xFF_FFFF;
            gaps += ENTRY_GAP;
            self.dma.moved(GPU, &mut self.irq);
            if self.clock - started >= SLICE / 2 || self.gpu.busy_until() > self.clock + GPU_LEAD {
                break;
            }
        }
        let c = &mut self.dma.channels[GPU];
        c.address = address;
        c.next = (self.clock + gaps).max(self.gpu.busy_until().saturating_sub(GPU_LEAD));
    }

    /// Fills RAM with an empty list that goes backward.
    fn clear_list(&mut self) {
        let c = self.dma.channels[OTC];
        let words = (c.blocks & 0xFFFF).wrapping_sub(1) % 0x1_0000 + 1;
        let mut address = c.address & 0xFF_FFFC;
        for i in 0..words {
            let next = address.wrapping_sub(4) & 0xFF_FFFF;
            if address & LIST_END == 0 {
                self.set_ram_word(address, if i + 1 == words { 0xFF_FFFF } else { next & (RAM_SIZE as u32 * 4 - 1) });
            }
            address = next;
        }
        self.clock += self.transfer_time(OTC, false, words);
        self.dma.finish(OTC, &mut self.irq);
    }
}
