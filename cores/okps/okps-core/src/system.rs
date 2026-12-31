//! The console: the processor and everything on its bus.

use std::io;
use std::sync::Arc;

use ok_disc::Disc;

use crate::bios;
use crate::bus::{Board, Parts, ROM_SIZE};
use crate::cdrom::{Cdrom, Region};
use crate::cpu::{Cpu, REGISTER_NAMES, disassemble, sr};
use crate::exe::Exe;
use crate::memcard::{self, MemoryCard};
use crate::pad::{Pad, PadKind};
use crate::sio::Controllers;

/// Where the BIOS starts its shell, the program with the logo and the menu, once the kernel is
/// ready. When that returns, the kernel starts what is on the disc.
const SHELL: u32 = 0x8003_0000;

/// What goes into a console.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    /// A dump of its BIOS; without one, [`crate::bios`] takes its place.
    pub bios: Option<Box<[u8; ROM_SIZE]>>,
    /// The characters of that one.
    pub font: bios::Font,
    pub region: Region,
    /// The discs of a game, of which the first is in the drive.
    pub discs: Vec<Arc<Disc>>,
    /// A program that the console starts instead of what is on the disc.
    pub program: Option<Arc<Exe>>,
    /// Have the BIOS leave its shell out.
    pub skip_shell: bool,
    pub pads: [PadKind; 2],
    /// What is on the memory cards.
    pub cards: [Option<Box<[u8; memcard::SIZE]>>; 2],
}

/// A PlayStation.
#[derive(Debug)]
pub struct PlayStation {
    pub cpu: Cpu,
    pub bus: Board,
    /// What it was built from. The cards are as they were then.
    setup: Setup,
    /// The number of the disc in the drive,
    pub(crate) disc: Option<usize>,
    /// and of the one that is in it or was last.
    pub(crate) last_disc: usize,
    /// The SHA-1 of the program or the first disc, or of the BIOS if it runs alone, which save states
    /// name.
    pub sha1: [u8; 20],
    /// The SHA-1 of the BIOS.
    pub bios_sha1: [u8; 20],
}

impl PlayStation {
    /// Switches a console on.
    pub fn new(setup: Setup) -> io::Result<Self> {
        let sha1 = match (&setup.program, setup.discs.first()) {
            (Some(program), _) => sha1_smol::Sha1::from(&program.code).digest().bytes(),
            (None, Some(disc)) => {
                // Before the hash, for which all cores load what is expected, and once more after it: what was read
                // to find the program is read again in the first frame, and the hash leaves other blocks in memory.
                let expect = || setup.bios.is_none().then(|| bios::expect_program(disc));
                expect();
                let sha1 = disc.sha1();
                expect();
                sha1
            }
            (None, None) => setup.bios.as_ref().map_or([0; 20], |rom| sha1_smol::Sha1::from(&rom[..]).digest().bytes()),
        };
        Self::build(setup, sha1)
    }

    fn build(setup: Setup, sha1: [u8; 20]) -> io::Result<Self> {
        let disc = setup.discs.first().cloned();
        let bus = Board::new(Parts {
            rom: setup.bios.clone(),
            font: setup.font.clone(),
            region: setup.region,
            cdrom: Cdrom::new(setup.region, disc),
            controllers: Controllers::new(
                setup.pads.map(Pad::new),
                setup.cards.each_ref().map(|card| card.clone().map(MemoryCard::new)),
            ),
            program: setup.program.clone(),
        })?;
        let bios_sha1 = match &setup.bios {
            Some(rom) => sha1_smol::Sha1::from(&rom[..]).digest().bytes(),
            None => bios::sha1(),
        };
        let disc = (!setup.discs.is_empty()).then_some(0);
        let mut console = Self { cpu: Cpu::default(), bus, setup, disc, last_disc: 0, sha1, bios_sha1 };
        console.bus.shell_awaited = !console.bus.has_replacement();
        Ok(console)
    }

    /// Has the pages of its memories ready: the first frames would otherwise wait for the host to map each as
    /// they first use it, which takes it several times as long for one page as for each of many. Where the host
    /// cannot, they do.
    pub fn populate(&mut self) {
        let bus = &mut self.bus;
        let _ = bus.arena.populate().and_then(|()| bus.gpu.populate());
        let _ = ok_vmem::populate(&mut bus.spu.ram_mut()[..]);
    }

    /// Presses the reset button: RAM keeps what it has.
    pub fn reset(&mut self) -> io::Result<()> {
        self.restart(true)
    }

    /// Switches the power off and on. The disc, the controllers and the cards stay.
    pub fn power_cycle(&mut self) -> io::Result<()> {
        self.restart(false)
    }

    /// Memory is mapped elsewhere after this: code compiled before no longer runs.
    fn restart(&mut self, keep_ram: bool) -> io::Result<()> {
        let mut console = Self::build(self.setup.clone(), self.sha1)?;
        if keep_ram {
            console.bus.arena.ram_mut().copy_from_slice(self.bus.arena.ram());
        }
        for (new, old) in console.bus.controllers.pads.iter_mut().zip(&self.bus.controllers.pads) {
            *new = Pad::new(old.kind);
            new.hold(old.input);
        }
        for (new, old) in console.bus.controllers.cards.iter_mut().zip(&self.bus.controllers.cards) {
            *new = old.as_ref().map(|card| {
                let mut new = MemoryCard::new(card.data.clone());
                new.writes = card.writes;
                new
            });
        }
        (console.disc, console.last_disc) = (self.disc, self.last_disc);
        console.bus.cdrom = Cdrom::new(self.setup.region, self.disc.map(|n| self.setup.discs[n].clone()));
        console.bus.keep_settings(&mut self.bus);
        *self = console;
        Ok(())
    }

    /// The discs, and the number of the one in the drive.
    pub fn discs(&self) -> (&[Arc<Disc>], Option<usize>) {
        (&self.setup.discs, self.disc)
    }

    pub fn region(&self) -> Region {
        self.setup.region
    }

    /// Opens the drive's lid.
    pub fn open_drive(&mut self) {
        let bus = &mut self.bus;
        bus.cdrom.open(&mut bus.irq, &mut bus.sched, bus.clock);
        self.disc = None;
    }

    /// Closes the lid over disc `n`, or over none.
    pub fn close_drive(&mut self, n: Option<usize>) {
        self.disc = n.filter(|&n| n < self.setup.discs.len());
        self.last_disc = self.disc.unwrap_or(self.last_disc);
        self.bus.cdrom.close(self.disc.map(|n| self.setup.discs[n].clone()));
    }

    /// The number of the disc that comes after the one that is in the drive or was last.
    pub fn next_disc(&self) -> Option<usize> {
        (self.last_disc + 1).checked_rem(self.setup.discs.len())
    }

    /// What comes before the next instruction: the events that are due, and an interrupt. Once
    /// more, it does nothing: a debugger can stop between this and the instruction, except that it
    /// has to keep [`Cpu::hold`].
    #[inline(always)]
    pub fn prepare(&mut self) {
        if self.bus.clock >= self.bus.sched.deadline() {
            self.bus.events();
        }
        // An interrupt looks at the instruction that it comes before, which takes time.
        if self.cpu.take_interrupt(&mut self.bus) && self.bus.clock >= self.bus.sched.deadline() {
            self.bus.events();
        }
    }

    /// Whether something else than the program's instruction may happen at `pc`: compiled code
    /// leaves these addresses to [`PlayStation::step`].
    #[inline(always)]
    pub fn is_hooked(pc: u32) -> bool {
        pc & 0x1FFF_FFEF == 0xA0 || pc == SHELL
    }

    /// Runs one instruction.
    #[inline(always)]
    pub fn step(&mut self) {
        self.prepare();
        self.execute();
    }

    /// The instruction itself, after [`PlayStation::prepare`].
    #[inline(always)]
    pub fn execute(&mut self) {
        if Self::is_hooked(self.cpu.pc) {
            self.hook();
        }
        self.cpu.step(&mut self.bus);
    }

    /// Whether anything else happens at the next instruction, which is hooked.
    pub fn hooks(&self) -> bool {
        self.cpu.pc == SHELL || self.prints_character()
    }

    /// Whether the call of the kernel at the next instruction is of a function that prints a character.
    fn prints_character(&self) -> bool {
        let is_a = self.cpu.pc & 0x10 == 0;
        self.cpu.register(9) == if is_a { 0x3C } else { 0x3D }
    }

    #[cold]
    fn hook(&mut self) {
        if self.cpu.pc == SHELL {
            if std::mem::take(&mut self.bus.shell_awaited) {
                self.enter_shell();
            }
            return;
        }
        // A call of the kernel: what prints a character shows what the program says, which is
        // sent nowhere otherwise.
        if self.prints_character() {
            let c = self.cpu.register(4) as u8;
            self.bus.print(&[c]);
        }
    }

    /// The BIOS is ready: starts the program that the console has, or goes on to the disc's.
    fn enter_shell(&mut self) {
        if let Some(program) = self.setup.program.clone() {
            let (cpu, bus) = (&mut self.cpu, &mut self.bus);
            bus.store_bytes(program.header.address, &program.code);
            let (clear, len) = program.header.clear;
            bus.store_bytes(clear, &vec![0; len.min(0x20_0000) as usize]);
            bus.cache.tags.fill(0);
            cpu.set_register(4, 1);
            cpu.set_register(5, 0);
            cpu.set_register(28, program.header.gp);
            let stack = if program.header.stack != 0 { program.header.stack } else { 0x801F_FF00 };
            cpu.set_register(29, stack);
            cpu.set_register(30, stack);
            cpu.jump(program.header.pc);
        } else if self.setup.skip_shell && self.disc.is_some() {
            self.cpu.jump(self.cpu.register(31));
        }
    }

    /// Runs up to the end of a frame's picture.
    pub fn run_frame(&mut self) {
        let frame = self.start_frame();
        while self.bus.gpu.frames == frame {
            self.step();
        }
        self.end_frame();
    }

    /// The console runs up to the end of a frame's picture, before which nobody looks at it: how many pictures
    /// were done until now.
    pub fn start_frame(&mut self) -> u64 {
        self.bus.gpu.go_unseen();
        self.bus.gpu.frames
    }

    /// The frame's sound is made up to here.
    pub fn end_frame(&mut self) {
        self.bus.run_spu();
    }

    /// A line of a trace: the next instruction, the registers, and where the picture is.
    pub fn trace_line(&self) -> String {
        use std::fmt::Write;
        let cpu = &self.cpu;
        let op = self.bus.peek_code(cpu.pc);
        let mut line = format!("{:08X}  {op:08X}  {:<32}", cpu.pc, disassemble(cpu.pc, op));
        for (n, name) in REGISTER_NAMES.iter().enumerate().skip(1) {
            let _ = write!(line, " {name}:{:08X}", cpu.register(n));
        }
        let ie = if cpu.cop0.sr & sr::IEC != 0 { "I" } else { "-" };
        let _ = write!(
            line,
            " hi:{:08X} lo:{:08X} {ie} V:{:<3} CYC:{}",
            cpu.hi, cpu.lo, self.bus.gpu.video.line, self.bus.clock
        );
        line
    }
}

#[cfg(test)]
mod tests {
    use ok_disc::When;
    use ok_disc::testing::iso;

    use super::*;
    use crate::asm::{Asm, reg::*};
    use crate::cdrom::DATA_MODE;
    use crate::exe::Header;

    fn console(build: impl FnOnce(&mut Asm)) -> PlayStation {
        let mut a = Asm::new(0x8001_0000);
        build(&mut a);
        let code: Vec<u8> = a.finish().0.into_iter().flat_map(u32::to_le_bytes).collect();
        let header = Header { pc: 0x8001_0000, address: 0x8001_0000, size: code.len() as u32, ..Header::default() };
        let setup = Setup {
            program: Some(Arc::new(Exe { header, code })),
            pads: [PadKind::Digital, PadKind::None],
            cards: [Some(MemoryCard::formatted()), None],
            ..Setup::default()
        };
        PlayStation::new(setup).unwrap()
    }

    /// Calls a function of the kernel, whose arguments are set but for those here.
    fn call(a: &mut Asm, table: u32, n: u32, arguments: &[u32]) {
        for (i, &v) in arguments.iter().enumerate() {
            a.li(A0 + i as u32, v);
        }
        a.li(T2, table).jalr(RA, T2).li(T1, n);
    }

    fn string(a: &mut Asm, label: &str, text: &str) {
        a.label(label);
        let mut bytes = text.as_bytes().to_vec();
        bytes.resize((bytes.len() + 4) / 4 * 4, 0);
        for w in bytes.chunks_exact(4) {
            a.word(u32::from_le_bytes(w.try_into().unwrap()));
        }
    }

    fn output(console: &mut PlayStation, frames: u32) -> String {
        (0..frames).for_each(|_| console.run_frame());
        String::from_utf8(std::mem::take(&mut console.bus.tty)).unwrap()
    }

    #[test]
    fn a_program_prints_by_way_of_the_kernel() {
        let mut console = console(|a| {
            a.addiu(SP, SP, -0x20).la(A0, "format").li(A1, 42u32.wrapping_neg()).la(A2, "name").li(A3, 0xBEEF);
            a.li(T0, 7).sw(T0, 0x10, SP);
            call(a, 0xA0, 0x3F, &[]);
            call(a, 0xA0, 0x3C, &[u32::from(b'!')]);
            call(a, 0xB0, 0x3D, &[u32::from(b'\n')]);
            a.label("end").b("end").nop();
            string(a, "format", "%5d|%-6s|%08x|%c%%\t%03u");
            string(a, "name", "okps");
        });
        assert_eq!(output(&mut console, 1), "  -42|okps  |0000beef|\u{7}%\t<NULL>!\n".replace("<NULL>", "000"));
    }

    #[test]
    fn a_dumped_bios_starts_a_program_of_any_size_at_once() {
        let clock_after_start = |size: usize| {
            let code = |a: Asm| a.finish().0.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
            // The BIOS goes to its shell without doing anything else.
            let mut a = Asm::new(0xBFC0_0000);
            a.li(T0, SHELL).jr(T0).nop();
            let mut rom = code(a);
            rom.resize(ROM_SIZE, 0);
            // The program reads from RAM, which waits for the stores before.
            let mut a = Asm::new(0x8001_0000);
            a.lui(T0, 0x8000).lw(T1, 0x7000, T0).label("end").b("end").nop();
            let mut program = code(a);
            program.resize(size, 0);
            let header = Header { pc: 0x8001_0000, address: 0x8001_0000, size: size as u32, ..Header::default() };
            let setup = Setup {
                bios: Some(rom.into_boxed_slice().try_into().unwrap()),
                program: Some(Arc::new(Exe { header, code: program })),
                ..Setup::default()
            };
            let mut console = PlayStation::new(setup).unwrap();
            (0..20).for_each(|_| console.step());
            assert!((0x8001_0008..0x8001_0010).contains(&console.cpu.pc), "{:08X}", console.cpu.pc);
            console.bus.clock
        };
        assert_eq!(clock_after_start(0x800), clock_after_start(0x10_0000));
    }

    /// The one that the replacement for the BIOS reads in its first instruction; a dump has the drive read it.
    #[test]
    fn the_program_on_the_disc_is_loaded_ahead() {
        let expected = |file: &str, change: fn(&mut Setup)| {
            let files = [("SYSTEM.CNF", &b"BOOT = cdrom:\\MAIN.EXE;1"[..]), (file, &[0x5A; 5000])];
            let disc = Arc::new(Disc::from_bytes(iso(&files), DATA_MODE).unwrap());
            let mut setup = Setup { discs: vec![disc.clone()], ..Setup::default() };
            change(&mut setup);
            PlayStation::new(setup).unwrap();
            (disc.find_file(file).unwrap().0, disc.expected(When::Later))
        };
        let (first, sectors) = expected("MAIN.EXE", |_| {});
        assert_eq!(sectors, first..first + 3);
        assert_eq!(expected("OTHER.EXE", |_| {}).1, 0..0);
        assert_eq!(expected("MAIN.EXE", |setup| setup.bios = Some(bios::rom(&setup.font))).1, 0..0);
        let program =
            |setup: &mut Setup| setup.program = Some(Arc::new(Exe { header: Header::default(), code: vec![] }));
        assert_eq!(expected("MAIN.EXE", program).1, 0..0);
    }

    /// The file of the image holds other data by the time that the console is switched on.
    #[test]
    fn nothing_of_a_program_waits_for_the_image() {
        let mut program = vec![0x5A; crate::exe::HEADER + 5000];
        program[..8].copy_from_slice(b"PS-X EXE");
        for (at, v) in [(0x10, 0x8001_0000), (0x18, 0x8001_0000), (0x1C, 5000)] {
            program[at..at + 4].copy_from_slice(&u32::to_le_bytes(v));
        }
        // The hash reads the program, which lies apart from what leads to it, and more than stays in memory.
        let (before, after) = (vec![1; 0x4_0000], vec![2; 0x40_0000]);
        let start = &b"BOOT = cdrom:\\MAIN.EXE;1"[..];
        let image = iso(&[("SYSTEM.CNF", start), ("BEFORE", &before), ("MAIN.EXE", &program), ("AFTER", &after)]);
        let path = std::env::temp_dir().join(format!("okps-image-{}.iso", std::process::id()));
        std::fs::write(&path, &image).unwrap();
        let disc = Arc::new(Disc::open(&path, DATA_MODE).unwrap());
        let mut console = PlayStation::new(Setup { discs: vec![disc], ..Setup::default() }).unwrap();
        std::fs::write(&path, vec![0; image.len()]).unwrap();
        console.step();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(console.cpu.pc, 0x8001_0000);
        assert!(console.bus.arena.ram()[0x1_0000..][..5000].iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn a_program_on_the_disc_takes_the_time_of_the_drive() {
        // Reading so large a file each time that the kernel asks whether it is done takes over a
        // minute.
        const SIZE: usize = 0x10_0000;
        let mut a = Asm::new(0x8008_0000);
        a.mov(S0, SP).label("end").b("end").nop();
        let mut file = vec![0; crate::exe::HEADER];
        file[..8].copy_from_slice(b"PS-X EXE");
        for (at, v) in [(0x10, 0x8008_0000), (0x18, 0x8008_0000), (0x1C, SIZE as u32)] {
            file[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        file.extend(a.finish().0.into_iter().flat_map(u32::to_le_bytes));
        file.resize(crate::exe::HEADER + SIZE, 0x5A);
        let mut console = console(|a| {
            a.la(A0, "file").li(A1, 0x801F_FF00).li(A2, 0);
            call(a, 0xA0, 0x51, &[]);
            string(a, "file", "cdrom:\\MAIN.EXE;1");
        });
        let disc = Disc::from_bytes(iso(&[("MAIN.EXE", &file)]), DATA_MODE).unwrap();
        console.bus.cdrom.set_disc(Some(Arc::new(disc)));
        // 513 sectors at 150 a second.
        output(&mut console, 190);
        assert_eq!(console.bus.ram_word(0x8_0000), 0, "the drive still reads");
        output(&mut console, 30);
        assert_eq!(console.cpu.r[S0 as usize], 0x801F_FF00);
        assert_eq!(console.bus.ram_word(0x8_0000 + SIZE as u32 - 4), 0x5A5A_5A5A);
    }

    #[test]
    fn what_is_no_program_does_not_load() {
        let mut program = vec![0; crate::exe::HEADER];
        program[..8].copy_from_slice(b"PS-X EXE");
        program[0x10..0x14].copy_from_slice(&0x8008_0000u32.to_le_bytes());
        let mut console = console(|a| {
            for (i, (n, file)) in [(0x41, "text"), (0x42, "text"), (0x41, "program")].into_iter().enumerate() {
                a.la(A0, file).li(A1, 0x8002_0000 + 0x100 * i as u32);
                call(a, 0xA0, n, &[]);
                a.mov(S0 + i as u32, V0);
            }
            a.label("end").b("end").nop();
            string(a, "text", "cdrom:\\SYSTEM.CNF;1");
            string(a, "program", "cdrom:\\MAIN.EXE;1");
        });
        let files = [("SYSTEM.CNF", &b"BOOT = cdrom:\\MAIN.EXE;1"[..]), ("MAIN.EXE", &program)];
        console.bus.cdrom.set_disc(Some(Arc::new(Disc::from_bytes(iso(&files), DATA_MODE).unwrap())));
        console.bus.arena.ram_mut()[0x2_0000..0x2_0300].fill(0xEE);
        output(&mut console, 30);
        assert_eq!(console.cpu.r[S0 as usize..][..3], [0, 0, 1]);
        let ram = console.bus.arena.ram();
        assert!(ram[0x2_0000..0x2_0200].iter().all(|&b| b == 0xEE), "only a program's header is copied");
        assert_eq!(ram[0x2_0200..][..8], [0, 0, 8, 0x80, 0, 0, 0, 0]);
        assert_eq!(ram[0x2_023B..][..2], [0, 0xEE]);
    }

    #[test]
    fn a_program_draws_with_question_marks() {
        let mut console = console(|a| {
            for (i, (n, code)) in [(0x51, 0x889F), (0x51, 0x41), (0x53, 0x8260)].into_iter().enumerate() {
                call(a, 0xB0, n, &[code]);
                a.mov(S0 + i as u32, V0);
            }
            a.lw(S3, 0, S0).lw(S4, 8, S0).label("end").b("end").nop();
        });
        output(&mut console, 1);
        // Two lines of dots each, the first byte the lowest.
        assert_eq!(console.cpu.r[S0 as usize..][..5], [0xBFC6_9D68, u32::MAX, 157, 0xE003_0000, 0x1800_180C]);
    }

    #[test]
    fn events_follow_interrupts() {
        let mut console = console(|a| {
            a.li(A0, 2).syscall().li(S0, 0);
            call(a, 0xB0, 0x08, &[0xF200_0003, 2, 0x1000]);
            // The function that the event calls counts, and a second one is only marked.
            a.nop().la(A3, "handler").li(A0, 0xF200_0003).li(A1, 2).li(A2, 0x1000);
            call(a, 0xB0, 0x08, &[]);
            a.mov(A0, V0);
            call(a, 0xB0, 0x0C, &[]);
            call(a, 0xB0, 0x08, &[0xF200_0003, 2, 0x2000, 0]);
            a.mov(S1, V0).mov(A0, V0);
            call(a, 0xB0, 0x0C, &[]);
            call(a, 0xB0, 0x04, &[3]);
            a.label("next").mov(A0, S1);
            call(a, 0xB0, 0x0A, &[]);
            a.addiu(S0, S0, 1).b("next").nop();
            a.label("handler").lui(T0, 0x8000).lw(T1, 0x7000, T0).nop().addiu(T1, T1, 1).jr(RA).sw(T1, 0x7000, T0);
        });
        output(&mut console, 5);
        // The first interrupt has waited since before the program.
        assert!((5..=6).contains(&console.cpu.r[S0 as usize]), "{}", console.cpu.r[S0 as usize]);
        assert_eq!(console.bus.ram_word(0x7000), console.cpu.r[S0 as usize]);
    }

    #[test]
    fn critical_sections_and_threads() {
        let mut console = console(|a| {
            a.li(A0, 2).syscall();
            a.li(A0, 1).syscall().mov(S0, V0).li(A0, 1).syscall().mov(S1, V0).li(A0, 2).syscall();
            a.li(A0, 1).syscall().mov(S2, V0);
            a.la(A0, "other").li(A1, 0x8010_0000).li(A2, 0);
            call(a, 0xB0, 0x0E, &[]);
            a.mov(S3, V0).li(S4, 5).mov(A0, V0);
            call(a, 0xB0, 0x10, &[]);
            a.addiu(S4, S4, 100).label("end").b("end").nop();
            a.label("other").li(S4, 77).li(A0, 0xFF00_0000);
            call(a, 0xB0, 0x10, &[]);
        });
        output(&mut console, 1);
        assert_eq!(console.cpu.r[S0 as usize..][..5], [1, 0, 1, 0xFF00_0001, 105]);
    }

    #[test]
    fn searches_and_sorts_call_the_program() {
        let mut console = console(|a| {
            a.li(S0, 0x8002_0000);
            for (i, v) in [30, 10, 50, 20, 40, 60].into_iter().enumerate() {
                a.li(T0, v).sw(T0, 4 * i as i32, S0);
            }
            a.addiu(SP, SP, -0x20).mov(A0, S0).li(A1, 6).li(A2, 4).la(A3, "compare");
            call(a, 0xA0, 0x31, &[]);
            for (register, n, key) in [(S1, 0x36, 50), (S2, 0x36, 10), (S3, 0x35, 40), (S4, 0x36, 45)] {
                a.li(T0, key).sw(T0, 0x18, SP).addiu(A0, SP, 0x18).mov(A1, S0).li(A2, 6).li(A3, 4);
                a.la(T0, "compare").sw(T0, 0x10, SP);
                call(a, 0xA0, n, &[]);
                a.mov(register, V0);
            }
            a.label("end").b("end").nop();
            a.label("compare").lw(V0, 0, A0).lw(V1, 0, A1).nop().jr(RA).subu(V0, V0, V1);
        });
        output(&mut console, 1);
        let sorted: Vec<u32> = (0..6).map(|i| console.bus.ram_word(0x2_0000 + 4 * i)).collect();
        assert_eq!(sorted, [10, 20, 30, 40, 50, 60]);
        assert_eq!(console.cpu.r[S1 as usize..][..4], [0x8002_0010, 0x8002_0000, 0x8002_000C, 0]);
    }

    #[test]
    fn controllers_and_cards_are_there() {
        let mut console = console(|a| {
            a.li(A0, 2).syscall();
            call(a, 0xB0, 0x12, &[0x8002_0000, 0x22, 0x8002_0022, 0x22]);
            call(a, 0xB0, 0x13, &[]);
            call(a, 0xB0, 0x4A, &[1]);
            call(a, 0xB0, 0x4B, &[]);
            // A file of one block, its first frame written and read back by its name.
            a.la(A0, "file").li(A1, 0x1_0202);
            call(a, 0xB0, 0x32, &[]);
            a.mov(S0, V0).mov(A0, V0).la(A1, "data").li(A2, 0x80);
            call(a, 0xB0, 0x35, &[]);
            a.mov(S1, V0).mov(A0, S0);
            call(a, 0xB0, 0x36, &[]);
            a.la(A0, "pattern").li(A1, 0x8003_0000);
            call(a, 0xB0, 0x42, &[]);
            a.mov(S2, V0).la(A0, "file").li(A1, 1);
            call(a, 0xB0, 0x32, &[]);
            a.mov(A0, V0).li(A1, 0x8003_0100).li(A2, 0x80);
            call(a, 0xB0, 0x34, &[]);
            a.mov(S3, V0).label("end").b("end").nop();
            string(a, "file", "bu00:BASLUS-00000TEST");
            string(a, "pattern", "bu00:BASLUS*");
            string(a, "data", "SC and what follows");
        });
        console.bus.controllers.pads[0].hold(crate::pad::PadInput { buttons: 0x4000, ..Default::default() });
        // The kernel waits for the card for 46 of its frames, which take two of the picture each: the first that opens a
        // file reads the whole directory, as the card is new.
        output(&mut console, 95);
        // The last one ended while the kernel asked the controllers.
        while !(0x8001_0000..0x8002_0000).contains(&console.cpu.pc) {
            console.step();
        }
        assert_eq!(console.cpu.r[S0 as usize..][..4], [2, 0x80, 0x8003_0000, 0x80]);
        let ram = console.bus.arena.ram();
        assert_eq!(ram[0x2_0000..][..4], [0, 0x41, 0xFF, 0xBF]);
        assert_eq!(ram[0x2_0022], 0xFF, "nothing is in the second port");
        assert_eq!(ram[0x3_0000..][..16], *b"BASLUS-00000TEST");
        assert_eq!(ram[0x3_0100..][..19], *b"SC and what follows");
    }
}
