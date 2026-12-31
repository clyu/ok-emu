//! The console: the 68000 and everything on its bus.

use std::io;

use crate::bus::Bus;
use crate::cart::{Cartridge, Region};
use crate::fm;
use crate::io::Pad;
use crate::m68k::{self, State};
use crate::vdp;

/// A Mega Drive with a cartridge in it.
#[derive(Debug)]
pub struct MegaDrive {
    pub cpu: m68k::Cpu,
    pub bus: Bus,
    /// The SHA-1 of the cartridge's ROM, which save states name.
    pub rom_sha1: [u8; 20],
}

impl MegaDrive {
    /// Powers a console on with `cart`, one of `region` or, by default, of the region that the
    /// cartridge's header asks for. The tables that its chips look things up in are ready then: the
    /// one of the opcodes took two fifths of a first frame that had to work it out.
    pub fn new(cart: &Cartridge, region: Option<Region>, pads: [Pad; 2]) -> io::Result<Self> {
        m68k::decode::prepare();
        vdp::prepare();
        fm::prepare();
        let bus = Bus::new(cart, region.unwrap_or_else(|| cart.region()), pads)?;
        let mut console = Self { cpu: m68k::Cpu::default(), bus, rom_sha1: cart.sha1 };
        console.cpu.reset(&mut console.bus);
        Ok(console)
    }

    /// Presses the reset button.
    pub fn reset(&mut self) {
        self.bus.reset();
        self.cpu.reset(&mut self.bus);
    }

    /// Switches the power off and on: the console that [`MegaDrive::new`] builds with `cart`, of
    /// this one's region and with its controllers, and with the SRAM if a battery keeps it. Its
    /// memory is mapped elsewhere, so code compiled for this one no longer runs.
    pub fn power_cycle(&mut self, cart: &Cartridge) -> io::Result<()> {
        let mut console = Self::new(cart, Some(self.bus.region), self.bus.io.pads())?;
        if cart.header.sram.is_some_and(|s| s.battery) {
            console.bus.board.sram_bytes.copy_from_slice(&self.bus.board.sram_bytes);
        }
        console.bus.keep_settings(&mut self.bus);
        *self = console;
        Ok(())
    }

    /// What comes before the next instruction: the events that are due, and an interrupt or the
    /// wait of a processor that is stopped. Gives whether an instruction can run.
    #[inline]
    pub fn prepare(&mut self) -> bool {
        if self.bus.clock >= self.bus.deadline {
            self.bus.events();
        }
        if self.bus.irq > self.cpu.regs.mask() && self.cpu.regs.state != State::Halted {
            let level = self.bus.irq;
            self.cpu.interrupt(&mut self.bus, level);
            return false;
        }
        if self.cpu.regs.state != State::Running {
            self.bus.clock = self.bus.clock.max(self.bus.deadline);
            return false;
        }
        true
    }

    /// Runs one instruction, takes an interrupt, or waits for the next event if the processor
    /// is stopped.
    pub fn step(&mut self) {
        if self.prepare() {
            self.cpu.step(&mut self.bus);
        }
    }

    /// Runs up to the end of a frame's picture.
    pub fn run_frame(&mut self) {
        let frame = self.start_frame();
        while self.bus.vdp.frames == frame {
            self.step();
        }
        self.bus.end_frame();
    }

    /// The console runs up to the end of a frame's picture, before which nobody looks at it: how many pictures
    /// were done until now.
    pub fn start_frame(&mut self) -> u64 {
        self.bus.vdp.renderer.go_unseen();
        self.bus.vdp.frames
    }

    /// A line of a trace: the next instruction, the registers, and where the picture is.
    pub fn trace_line(&self) -> String {
        use std::fmt::Write;
        let r = &self.cpu.regs;
        let (text, _) = m68k::disassemble(r.pc, &mut |a| self.bus.peek16(a));
        let mut line = format!("{:06X}  {text:<32}", r.pc & 0xFF_FFFF);
        for (name, regs) in [('D', &r.d), ('A', &r.a)] {
            let _ = write!(line, " {name}:");
            for v in regs {
                let _ = write!(line, "{v:08X} ");
            }
        }
        let _ = write!(line, "SR:{:04X} V:{:<3} CYC:{}", r.sr(), self.bus.vdp.line, self.bus.clock);
        line
    }
}
