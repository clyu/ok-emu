//! The S-SMP: the SPC700 with its 64 KiB of RAM (shared with the S-DSP, [`crate::dsp`]), its
//! three timers, the four ports to the S-CPU and the IPL ROM it starts from.
//!
//! References: fullsnes ("SNES APU Main CPU Communication Port", "SNES APU SPC700 I/O
//! Ports"), the SNESdev wiki ("S-SMP").

use serde::{Deserialize, Serialize};

use crate::dsp::Dsp;
use crate::savestate::bytes;
use crate::smp::{SmpBus, Spc700};

/// The 64-byte boot ROM at $FFC0-$FFFF: it clears the zero page, signals $BBAA on ports 0
/// and 1, and takes blocks of data from the S-CPU through the ports until told to jump.
pub const IPL_ROM: [u8; 64] = [
    0xCD, 0xEF, 0xBD, 0xE8, 0x00, 0xC6, 0x1D, 0xD0, 0xFC, 0x8F, 0xAA, 0xF4, 0x8F, 0xBB, 0xF5, 0x78, //
    0xCC, 0xF4, 0xD0, 0xFB, 0x2F, 0x19, 0xEB, 0xF4, 0xD0, 0xFC, 0x7E, 0xF4, 0xD0, 0x0B, 0xE4, 0xF5, //
    0xCB, 0xF4, 0xD7, 0x00, 0xFC, 0xD0, 0xF3, 0xAB, 0x01, 0x10, 0xEF, 0x7E, 0xF4, 0x10, 0xEB, 0xBA, //
    0xF6, 0xDA, 0x00, 0xBA, 0xF4, 0xC4, 0xF4, 0xDD, 0x5D, 0xD0, 0xDB, 0x1F, 0x00, 0x00, 0xC0, 0xFF, //
];

/// S-SMP cycles of a stage of timers 0 and 1 (8 kHz) and of timer 2 (64 kHz).
pub const SLOW_TIMER: u64 = 128;
pub const FAST_TIMER: u64 = 16;
/// S-SMP cycles of a sample of the S-DSP.
pub const SAMPLE_CYCLES: u64 = 32;

/// One of the three timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Timer {
    pub enabled: bool,
    /// $FA-$FC: stages per count, 0 for 256.
    pub target: u8,
    /// The stages since the last count.
    pub stage: u8,
    /// $FD-$FF: the counts since it was last read, 4 bits.
    pub counter: u8,
}

impl Timer {
    fn tick(&mut self) {
        if !self.enabled {
            return;
        }
        self.stage = self.stage.wrapping_add(1);
        if self.stage == self.target {
            self.stage = 0;
            self.counter = (self.counter + 1) & 0x0F;
        }
    }
}

/// Everything of the S-SMP but its processor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmpMemory {
    #[serde(with = "bytes")]
    pub ram: Box<[u8; 0x1_0000]>,
    /// $F0 TEST and $F1 CONTROL as last written.
    pub test: u8,
    pub control: u8,
    /// $F2: the S-DSP register that $F3 reaches.
    pub dsp_addr: u8,
    /// The S-DSP, whose registers $F2-$F3 reach.
    pub dsp: Dsp,
    /// What the S-CPU wrote to ports 0-3 ($2140-$2143), which the S-SMP reads at $F4-$F7.
    pub from_cpu: [u8; 4],
    /// What the S-SMP wrote to $F4-$F7, which the S-CPU reads at $2140-$2143.
    pub to_cpu: [u8; 4],
    /// $F8-$F9.
    pub aux: [u8; 2],
    pub timers: [Timer; 3],
    /// S-SMP cycles since power-on.
    pub cycles: u64,
    /// Samples made, two (left, right) each, since they were last taken: output, which
    /// states do not keep.
    #[serde(skip)]
    pub samples: Vec<i16>,
}

impl SmpMemory {
    fn new() -> Self {
        Self {
            ram: Box::new([0; 0x1_0000]),
            test: 0x0A,
            control: 0xB0,
            dsp_addr: 0,
            dsp: Dsp::new(),
            from_cpu: [0; 4],
            to_cpu: [0; 4],
            aux: [0; 2],
            timers: [Timer::default(); 3],
            cycles: 0,
            samples: Vec::new(),
        }
    }

    /// The IPL ROM shows at $FFC0-$FFFF ($F1 bit 7).
    fn ipl(&self) -> bool {
        self.control & 0x80 != 0
    }

    /// One cycle passes: the timers count, the S-DSP makes its samples.
    #[inline(always)]
    fn cycle(&mut self) {
        self.cycles += 1;
        if self.cycles.is_multiple_of(FAST_TIMER) {
            self.timers[2].tick();
            if self.cycles.is_multiple_of(SLOW_TIMER) {
                self.timers[0].tick();
                self.timers[1].tick();
            }
        }
        if self.cycles.is_multiple_of(SAMPLE_CYCLES) {
            let sample = self.dsp.sample(&mut self.ram);
            self.samples.extend_from_slice(&sample);
        }
    }

    /// The byte at `addr` as the processor would read it, without effects.
    pub fn peek(&self, addr: u16) -> u8 {
        match addr {
            0x00F0..=0x00FF => match addr {
                0xF2 => self.dsp_addr,
                0xF3 => self.dsp.read(self.dsp_addr),
                0xF4..=0xF7 => self.from_cpu[usize::from(addr - 0xF4)],
                0xF8 | 0xF9 => self.aux[usize::from(addr - 0xF8)],
                0xFD..=0xFF => self.timers[usize::from(addr - 0xFD)].counter,
                // TEST, CONTROL and the timer targets read as 0.
                _ => 0,
            },
            0xFFC0.. if self.ipl() => IPL_ROM[usize::from(addr - 0xFFC0)],
            _ => self.ram[usize::from(addr)],
        }
    }

    fn write_io(&mut self, addr: u16, v: u8) {
        match addr {
            0xF0 => self.test = v,
            0xF1 => {
                for (i, t) in self.timers.iter_mut().enumerate() {
                    let on = v & 1 << i != 0;
                    if on && !t.enabled {
                        t.stage = 0;
                        t.counter = 0;
                    }
                    t.enabled = on;
                }
                if v & 0x10 != 0 {
                    self.from_cpu[0] = 0;
                    self.from_cpu[1] = 0;
                }
                if v & 0x20 != 0 {
                    self.from_cpu[2] = 0;
                    self.from_cpu[3] = 0;
                }
                self.control = v;
            }
            0xF2 => self.dsp_addr = v,
            0xF3 => self.dsp.write(self.dsp_addr, v),
            0xF4..=0xF7 => self.to_cpu[usize::from(addr - 0xF4)] = v,
            0xF8 | 0xF9 => self.aux[usize::from(addr - 0xF8)] = v,
            0xFA..=0xFC => self.timers[usize::from(addr - 0xFA)].target = v,
            _ => {}
        }
    }
}

impl SmpBus for SmpMemory {
    fn read(&mut self, addr: u16) -> u8 {
        self.cycle();
        let v = self.peek(addr);
        if let 0xFD..=0xFF = addr {
            // Reading a counter clears it.
            self.timers[usize::from(addr - 0xFD)].counter = 0;
        }
        v
    }

    fn write(&mut self, addr: u16, value: u8) {
        self.cycle();
        // Writes reach RAM under the registers and the IPL ROM too.
        self.ram[usize::from(addr)] = value;
        if (0xF0..=0xFF).contains(&addr) {
            self.write_io(addr, value);
        }
    }

    fn idle(&mut self) {
        self.cycle();
    }
}

/// The S-SMP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Apu {
    pub smp: Spc700,
    pub mem: SmpMemory,
}

impl Default for Apu {
    fn default() -> Self {
        Self::new()
    }
}

impl Apu {
    /// Powered on: running the IPL ROM.
    pub fn new() -> Self {
        let mut apu = Self { smp: Spc700::default(), mem: SmpMemory::new() };
        apu.reset();
        apu
    }

    /// The reset of the S-SMP, which the console's reset button makes too: the IPL ROM shows
    /// and runs again; RAM keeps what it holds.
    pub fn reset(&mut self) {
        let m = &mut self.mem;
        m.control = 0xB0;
        m.test = 0x0A;
        m.from_cpu = [0; 4];
        m.to_cpu = [0; 4];
        // The S-DSP's soft reset, muted, without echo writes.
        m.dsp.write(0x6C, 0xE0);
        for t in &mut m.timers {
            t.enabled = false;
        }
        let mut peek = Peek(m);
        self.smp.reset(&mut peek);
    }

    /// Run the S-SMP until it has run `cycles` cycles since power-on.
    pub fn run_until(&mut self, cycles: u64) {
        if cycles > self.mem.cycles {
            let n = cycles - self.mem.cycles;
            self.smp.run(&mut self.mem, n);
        }
    }

    /// The S-CPU reads port `port` ($2140-$2143).
    pub fn cpu_read(&self, port: usize) -> u8 {
        self.mem.to_cpu[port & 3]
    }

    /// The S-CPU writes port `port`.
    pub fn cpu_write(&mut self, port: usize, v: u8) {
        self.mem.from_cpu[port & 3] = v;
    }
}

/// Reads of the reset vector, which take no cycle.
struct Peek<'a>(&'a mut SmpMemory);

impl SmpBus for Peek<'_> {
    fn read(&mut self, addr: u16) -> u8 {
        self.0.peek(addr)
    }

    fn write(&mut self, _: u16, _: u8) {}

    fn idle(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ipl_rom_signals_that_it_is_ready() {
        let mut apu = Apu::new();
        assert_eq!(apu.smp.r.pc, 0xFFC0);
        // It clears $00-$EF first, which takes a few thousand cycles.
        apu.run_until(10_000);
        assert_eq!([apu.cpu_read(0), apu.cpu_read(1)], [0xAA, 0xBB]);
    }

    #[test]
    fn timers_count_their_stages() {
        let mut m = SmpMemory::new();
        m.write(0xFC, 4);
        m.write(0xF1, 0x04);
        // Timer 2: a stage every 16 cycles, a count every 4 stages.
        let start = m.cycles;
        while m.cycles < start + 16 * 4 * 3 + 16 {
            m.idle();
        }
        assert_eq!(m.read(0xFF), 3);
        assert_eq!(m.read(0xFF), 0, "reading clears it");
    }

    #[test]
    fn an_s_smp_stopped_inside_an_instruction_is_as_however_it_ran_there() {
        // The IPL ROM's wait for port 0, a CMP of four reads and a BNE of two.
        for end in 10_000..10_040 {
            let mut at_once = Apu::new();
            at_once.run_until(end);
            let mut in_two = Apu::new();
            in_two.run_until(end - 1);
            in_two.run_until(end);
            assert_eq!(at_once.smp, in_two.smp, "to cycle {end}");
        }
    }
}
