//! The console: the S-CPU's processor and everything on its bus.

use thiserror::Error;

use crate::bus::{FAST, SLOW, SysBus};
use crate::cart::{Cartridge, DspChip, Region};
use crate::cpu::Cpu;
use crate::cpu::disasm::Decoded;
use crate::scope::ScopeInput;

/// What keeps a console from being built.
#[derive(Debug, Error)]
pub enum SnesError {
    #[error("cannot map the console's memory: {0}")]
    Memory(#[from] std::io::Error),
    #[error(
        "the cartridge has a {0}, whose firmware was not found: {this}.bin (8 KiB, its program then its \
         data){that}, next to the ROM or in a directory `bios` there, in the current directory or in \
         ~/.config/ok-emu ($XDG_CONFIG_HOME/ok-emu)",
        this = .0.file_stem(),
        that = .0.other().map(|c| format!(" or {}.bin, the other revision's", c.file_stem())).unwrap_or_default()
    )]
    NoFirmware(DspChip),
}

/// Master cycles from the release of /RESET, as the PPU's counters start at H=0 V=0 of a frame
/// whose field bit is clear, to the S-CPU's first opcode fetch: 186, or on some resets 188.
/// jonasquinn's irq.smc and nmi.smc, whose results depend on it modulo the 52 of their polling
/// loops, compare them with those of a console that took 186.
pub const RESET_TO_CODE: u64 = 186;

/// Master cycles of the 65816's reset sequence on the S-CPU's bus: 2 internal cycles, 3 reads
/// of the stack in WRAM and 2 of the vector in bank $00's ROM.
const RESET_SEQUENCE: u64 = 2 * FAST + 5 * SLOW;

/// A SNES with a cartridge in it.
#[derive(Debug)]
pub struct Snes {
    pub cpu: Cpu,
    pub bus: SysBus,
    /// The SHA-1 of the cartridge's ROM, which save states name.
    pub rom_sha1: [u8; 20],
}

impl Snes {
    /// Power the console on with `cart`, with the timing of `region` (by default the one the
    /// cartridge's header asks for).
    pub fn new(cart: &Cartridge, region: Option<Region>) -> Result<Self, SnesError> {
        if let Some(dsp) = &cart.dsp
            && dsp.firmware.is_none()
        {
            return Err(SnesError::NoFirmware(dsp.chip));
        }
        let bus = SysBus::new(cart, region.unwrap_or_else(|| cart.region()))?;
        let mut snes = Self { cpu: Cpu::default(), bus, rom_sha1: cart.sha1 };
        snes.reset_cpu();
        Ok(snes)
    }

    /// Press the reset button.
    pub fn reset(&mut self) {
        self.bus.reset();
        self.reset_cpu();
    }

    /// The S-CPU's reset: it waits until its reset sequence ends [`RESET_TO_CODE`] master
    /// cycles from now.
    fn reset_cpu(&mut self) {
        self.bus.tick(RESET_TO_CODE - RESET_SEQUENCE);
        self.cpu.reset(&mut self.bus);
    }

    /// Switch the power off and on: the console that [`Snes::new`] builds with `cart`, of
    /// this one's region, with the SRAM if the cartridge's battery keeps it, and the clock of
    /// a board with an RTC-4513 or an S-RTC, which its battery keeps running. Its memory is
    /// mapped elsewhere, so code compiled for this one no longer runs. The counts of the
    /// PPU's work ([`crate::counters`]) go on.
    pub fn power_cycle(&mut self, cart: &Cartridge) -> Result<(), SnesError> {
        let mut snes = Self::new(cart, Some(self.bus.timing.region))?;
        if cart.header.battery {
            let sram = crate::arena::Region::Sram;
            snes.bus.arena.region_mut(sram).copy_from_slice(self.bus.arena.region(sram));
        }
        if let (Some(rtc), Some(chip)) = (self.bus.rtc_after_power_cycle(), snes.bus.spc7110.as_deref_mut()) {
            chip.rtc = Some(rtc);
        }
        if let (Some(clock), Some(chip)) = (self.bus.srtc_after_power_cycle(), snes.bus.srtc.as_deref_mut()) {
            *chip = clock;
        }
        crate::count!(snes.bus.ppu.counters = self.bus.ppu.counters);
        *self = snes;
        Ok(())
    }

    /// What the controllers in the two ports hold (see [`crate::io::buttons`]).
    pub fn set_pads(&mut self, pads: [u16; 2]) {
        self.bus.pads = pads;
    }

    /// The Super Scope in port 2 and what its user does, or a controller there (`None`; see
    /// [`SysBus::set_scope`]).
    pub fn set_scope(&mut self, scope: Option<ScopeInput>) {
        self.bus.set_scope(scope);
    }

    /// Run one instruction (or take an interrupt). A processor that waits for an interrupt
    /// (WAI) or has stopped (STP) idles up to the cycle in which the next event comes
    /// ([`Snes::idle`]).
    pub fn step(&mut self) {
        self.idle();
        self.cpu.step(&mut self.bus);
    }

    /// What [`Snes::step`] does first: a processor that waits for an interrupt or has stopped
    /// idles up to the cycle in which the next event comes, if only an event can change what
    /// it does ([`SysBus::skip_idle`]). Nothing else changes until then: a debugger has what
    /// runs behind the S-CPU catch up to there before the step.
    #[inline]
    pub fn idle(&mut self) {
        let c = &self.cpu;
        if c.stopped || c.waiting && c.pending.is_none() {
            self.bus.skip_idle(c.stopped);
        }
    }

    /// A line of a trace: the next instruction, the registers and where the picture is (the
    /// line and the master cycle in it); see [`Cpu::trace_line`].
    pub fn trace_line(&self) -> String {
        let c = &self.cpu;
        let op = Decoded::decode(c.pc24(), c.m8(), c.x8(), |a| self.bus.peek(a));
        c.trace_line(&op, self.bus.v, self.bus.hcycle())
    }

    /// Run until the picture of a frame is done.
    pub fn run_frame(&mut self) {
        self.bus.frame_done = false;
        while !self.bus.frame_done {
            self.step();
        }
        self.bus.sync_apu();
    }
}
