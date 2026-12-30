//! x86-64 backend: code cache, dispatcher, block linking.

mod emit;

use okfc_core::Nes;
use okfc_core::arena::{GUEST_PAGE_SHIFT, Region};
use okfc_core::cpu::{CpuBus, FLAG_I};

use crate::ctx::{ExitReason, JitCtx, NO_PC};
use crate::frontend::{BlockEnd, BlockKey, Buffers, PollLoop, STATUS_READ_CYCLE, build_block_in, poll_loop};
use crate::{JitConfig, JitError, JitStats};
use emit::{
    Emitted, Env, FILL_COUNT, FILL_CROSSES, FILL_UP, IO_INDEXED, IO_PAGE, IO_WRITE, LinkSite, emit_block, emit_call,
    emit_globals,
};
use ok_jit_x64::fault::{self, FaultTable, Registration, Site};
use ok_jit_x64::{CodeMemory, vec_ready};

type EnterFn = unsafe extern "sysv64" fn(*mut JitCtx, *const u8) -> u32;

/// How much of the code cache [`X64Jit::prepare`] has ready: more than all but one of 79
/// games had compiled 3000 frames after power-on, and all but two after 10800.
const READY: usize = 2 << 20;

/// How many places [`X64Jit::places`] has room for from the start, and half of the links that
/// [`X64Jit::links`] has: none of 79 games had more than 2878 places 3000 frames after power-on.
/// Half a megabyte.
const ROOM: usize = 1 << 12;

/// No index in [`X64Jit::places`].
const NONE: u32 = u32::MAX;

/// Entry of the PC → block table. Generated code reads `host` and `tag` to follow indirect
/// jumps without leaving; the dispatcher finds blocks through it.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct FastEntry {
    /// Block entry point, or 0 if the code is not compiled.
    host: u64,
    /// Mapping tag of the PC's page when the entry was made (`u32::MAX` matches no page).
    tag: u32,
    /// The first of the PC's places in [`X64Jit::places`], or [`NONE`]: the one that the entry
    /// was made for, unless the tag matches no page.
    index: u32,
}

impl FastEntry {
    const EMPTY: Self = Self { host: 0, tag: u32::MAX, index: NONE };
}

/// Code that the dispatcher came to: a block, code in PRG-ROM that is not to be compiled, or code
/// that ran once.
///
/// The places of a PC, one for each bank whose code ran there, are a list, which starts at the
/// PC's [`FastEntry`] with the last one looked up. The dispatcher goes through it when it comes
/// to code that is new to it, or when another bank had the entry. A hash table in its place took
/// 7% of a frame of Major League that compiles 524 blocks, in which it also had to grow.
#[derive(Debug)]
struct Place {
    key: BlockKey,
    /// The next place of the same PC, or [`NONE`].
    next: u32,
    code: Code,
}

#[derive(Debug)]
enum Code {
    Block(Block),
    /// The interpreter runs it: [`X64Jit::poll`] if it is a polling loop, whose reads the console
    /// can forecast.
    Interpret(Option<PollLoop>),
    /// The interpreter ran it, and it is compiled as the dispatcher comes to it again
    /// ([`X64Jit::interpret_new`]). Code in writable memory that is not compiled stays this.
    Seen,
}

#[derive(Debug)]
struct Block {
    /// Offset of the block's entry in the code cache.
    entry: usize,
    /// Size of the block's code (including its cold thunks).
    len: usize,
    max_cycles: u32,
    /// Link slots currently pointing at this block, if it lies in writable memory: only there does
    /// the code of a block change ([`X64Jit::invalidate_at`]).
    incoming: Vec<u32>,
}

#[derive(Debug, Clone, Copy)]
struct LinkSlot {
    /// Absolute cache offsets.
    tag_imm: usize,
    jmp: usize,
    target: u16,
}

/// Arena tables the generated code was compiled against. The window base is not among
/// them: it changes with bank switches, and generated code loads it from the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Binding {
    attrs: usize,
    tags: usize,
}

#[derive(Debug)]
pub struct X64Jit {
    /// First, as fields drop in order: the fault handler must stop matching the cache's range
    /// before `code` unmaps it and `faults` is freed. In between, another thread's new cache
    /// can be mapped over that range and fault, and the handler would take the fault for this
    /// cache's (find no site in the freed table, and pass it on as a crash).
    _registration: Registration,
    config: JitConfig,
    code: CodeMemory,
    faults: Box<FaultTable>,
    enter: EnterFn,
    exit: usize,
    /// The routines of [`emit_call`] for [`io_access`], [`status_access`] and [`fill_access`].
    io: usize,
    status: usize,
    fill: usize,
    globals_end: usize,
    places: Vec<Place>,
    links: Vec<LinkSlot>,
    fast_table: Box<[FastEntry]>,
    binding: Option<Binding>,
    ctx: Box<JitCtx>,
    /// What the last compilation emitted, in buffers that every compilation reuses.
    emitted: Emitted,
    /// Those that the last compilation decoded its block into, for the same reason.
    buffers: Buffers,
    /// The link slot of the jump that ends the last block compiled, if it always goes to the same
    /// address: [`X64Jit::compile_ahead`] goes on there.
    ahead: Option<u32>,
    /// The cycle of the event that the last block to be refused might have met: until then, no new
    /// code is compiled ([`X64Jit::interpret_refused`]).
    refused: u64,
    stats: JitStats,
}

/// Called by the routine of [`emit_call`] at the access that ends an instruction of an absolute
/// or absolute indexed mode and may reach something but memory: the read or write at `addr` that
/// `how` gives ([`IO_WRITE`], [`IO_INDEXED`], [`IO_PAGE`]), of the value `value`; it returns the
/// value read or written. The context has the CPU cycle after the instruction's fetches. The bus
/// goes there and does the access, after the dummy read if the instruction makes one, and all is
/// then as the interpreter would leave it at the instruction's end. What needs seeing to before
/// the next one has the next block's check of the deadline end compiled code
/// ([`JitCtx::stop`]).
///
/// Games make some 100 of these accesses a frame, and up to 650. The interpreter did them all at
/// first, which took games 6% more cycles, and up to 49%.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::step`], whose console
/// it holds.
unsafe extern "sysv64" fn io_access(ctx: *mut JitCtx, addr: u32, value: u32, how: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::step` put the console there, and leaves it to compiled code while it runs.
    let Nes { cpu, bus } = unsafe { &mut *(ctx.nes as *mut Nes) };
    let (addr, page, write) = (addr as u16, (how & IO_PAGE) as u16, how & IO_WRITE != 0);
    // The last fetch was the operand's high byte. The CPU's I flag, which the lines are sampled
    // with, is right: compiled code leaves it alone.
    bus.resume_at(ctx.cycles, (page >> 8) as u8);
    if how & IO_INDEXED != 0 && (write || addr & 0xFF00 != page) {
        cpu.read(bus, page | addr & 0x00FF);
    }
    let value = if write {
        cpu.write(bus, addr, value as u8);
        value
    } else {
        cpu.read(bus, addr).into()
    };
    ctx.cycles = bus.clock.cpu_cycles;
    ctx.fastmem = bus.arena.base() as u64;
    ctx.open_bus = bus.open_bus.into();
    (ctx.status_until, ctx.status_pc) = (0, NO_PC);
    let stop = bus.frame_done || cpu.nmi_detected || cpu.irq_asserted;
    debug_assert!(stop || !cpu.interrupt_pending(), "the access took back an interrupt that the dummy read raised");
    (ctx.stop, ctx.deadline) = if stop { (1, 0) } else { (0, bus.next_event_cycle()) };
    value
}

/// [`io_access`] for the write of a loop that fills VRAM ([`Fill`](crate::frontend::Fill)), which
/// does those of the iterations after it too, as long as nothing else happens meanwhile, and
/// returns how many it did. Compiled code goes on after the last of these writes, as if it had come
/// there itself. They leave everything that [`io_access`] saw to as it is.
///
/// # Safety
///
/// As [`io_access`].
unsafe extern "sysv64" fn fill_access(ctx: *mut JitCtx, addr: u32, value: u32, how: u32) -> u32 {
    // SAFETY: the caller's.
    unsafe { io_access(ctx, addr, value, how) };
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: as in `io_access`.
    let nes = unsafe { &mut *(ctx.nes as *mut Nes) };
    let count = (how >> FILL_COUNT) as u8;
    // The iterations after this one, which ends the loop if it brings the register to 0.
    let left = if how & FILL_UP != 0 { count.wrapping_neg() } else { count }.wrapping_sub(1);
    if ctx.stop != 0 {
        return 0;
    }
    debug_assert!(nes.bus.watch.is_none(), "the interpreter runs code whose accesses are watched");
    let period = 9 + u64::from(how & FILL_CROSSES != 0);
    let n = nes.bus.repeat_data_write(value as u8, left.into(), period) as u32;
    ctx.cycles = nes.bus.clock.cpu_cycles;
    ctx.filled += n;
    okfc_core::count!(ctx.filled_cycles += n * period as u32);
    n
}

/// Called by the routine of [`emit_call`] at the read of $2002, at its mirror `addr`, by the
/// instruction at `pc`, in the CPU cycle that the context has: the value read, when no read is
/// known to change nothing, or this one may see other flags ([`JitCtx::status_until`]).
///
/// If the read changed nothing, the reads after it see the same value and change nothing either
/// until the flags may change, provided that nothing else touches the PPU in between (see
/// [`okfc_core::system::SysBus::status_steady_until`]). Compiled code then takes the value from
/// the context instead of calling for each of them, until something is interpreted or accessed
/// through the bus.
///
/// Loops that wait for a flag while counting down a timeout run this way. Most reads of $2002,
/// though, come before writes to $2005 or $2006, which make the next read find nothing again:
/// only a read that comes round again with nothing else interpreted or accessed since, as in
/// such loops, is checked.
///
/// # Safety
///
/// As [`io_access`].
unsafe extern "sysv64" fn status_access(ctx: *mut JitCtx, addr: u32, _: u32, pc: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::step` put the console there, and leaves it to compiled code while it runs.
    let Nes { cpu, bus } = unsafe { &mut *(ctx.nes as *mut Nes) };
    let (before, deadline) = (bus.ppu.status_read_state(), bus.next_event_cycle());
    bus.resume_at(ctx.cycles, (addr >> 8) as u8);
    let value = cpu.read(bus, addr as u16).into();
    debug_assert!(
        bus.next_event_cycle() == deadline && !cpu.nmi_detected && !cpu.irq_asserted,
        "a read of $2002 moved the next event, or raised an interrupt"
    );
    let again = std::mem::replace(&mut ctx.status_pc, pc) == pc;
    ctx.status_until = 0;
    if again {
        ctx.status_pc = NO_PC;
        if bus.ppu.status_read_state() == before
            && let Some(until) = bus.status_steady_until()
        {
            (ctx.status_until, ctx.status_value) = (until, bus.ppu.peek_register(2).into());
        }
    }
    value
}

impl X64Jit {
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        if okfc_core::arena::Arena::host_stride_shift()? != 1 {
            // The code generator assumes 4 KiB pages (stride 2).
            return Err(JitError::Unsupported);
        }
        let mut code = CodeMemory::new("okfc-jit-code", config.cache_size)?;
        let globals = emit_globals(code.next_rx());
        let base = code.append(&globals.code).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base();
        // SAFETY: `enter` points at the entry trampoline just written, which follows the
        // System V calling convention declared by `EnterFn`.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + base + globals.enter) };
        let io = emit_call(code.next_rx(), io_access as usize, true);
        let io = rx + code.append(&io).ok_or(JitError::Unsupported)?;
        let status = emit_call(code.next_rx(), status_access as usize, false);
        let status = rx + code.append(&status).ok_or(JitError::Unsupported)?;
        let fill = emit_call(code.next_rx(), fill_access as usize, true);
        let fill = rx + code.append(&fill).ok_or(JitError::Unsupported)?;
        let faults = Box::new(FaultTable::new(rx, code.rw_base()));
        let registration = fault::register(rx, rx + code.size(), &*faults).ok_or(JitError::Memory(
            std::io::Error::other("too many JIT instances registered with the fault handler"),
        ))?;
        Ok(Self {
            config,
            globals_end: code.cursor(),
            exit: rx + base + globals.exit,
            io,
            status,
            fill,
            code,
            faults,
            _registration: registration,
            enter,
            places: Vec::new(),
            links: Vec::new(),
            fast_table: vec![FastEntry::EMPTY; 0x10000].into_boxed_slice(),
            binding: None,
            ctx: Box::new(JitCtx { status_pc: NO_PC, ..JitCtx::default() }),
            emitted: Emitted::default(),
            buffers: Buffers::default(),
            ahead: None,
            refused: 0,
            stats: JitStats::default(),
        })
    }

    /// [`crate::Jit::prepare`].
    pub fn prepare(&mut self) {
        self.code.populate(0..READY);
        vec_ready(&mut self.places, ROOM);
        vec_ready(&mut self.links, 2 * ROOM);
    }

    pub fn stats(&self) -> JitStats {
        JitStats { fastmem_faults: self.faults.faults(), ..self.stats }
    }

    /// Host address and machine code of the block compiled for `pc` under the current
    /// memory mapping, if any.
    pub fn host_code(&self, nes: &Nes, pc: u16) -> Option<(u64, Vec<u8>)> {
        let key = Self::key_at(nes, pc)?;
        let Code::Block(block) = &self.places_of(pc).map(|i| &self.places[i]).find(|p| p.key == key)?.code else {
            return None;
        };
        let addr = self.code.rx_base() + block.entry;
        // SAFETY: `[entry, entry + len)` was written by `append` and lies inside the mapped,
        // readable RX view of the code cache.
        let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, block.len) }.to_vec();
        Some((addr as u64, bytes))
    }

    /// Discard all compiled code.
    pub fn flush(&mut self) {
        self.places.clear();
        self.links.clear();
        self.ahead = None;
        self.fast_table.fill(FastEntry::EMPTY);
        self.faults.truncate(self.globals_end as u32);
        self.code.truncate(self.globals_end);
        self.stats.flushes += 1;
    }

    fn bind(&mut self, nes: &Nes) {
        let a = &nes.bus.arena;
        let b = Binding { attrs: a.attrs_ptr() as usize, tags: a.tags_ptr() as usize };
        if self.binding != Some(b) {
            if self.binding.is_some() {
                self.flush();
            }
            self.binding = Some(b);
        }
    }

    fn env(&self) -> Env {
        let b = self.binding.expect("bound");
        Env {
            attrs: b.attrs,
            tags: b.tags,
            fast_table: self.fast_table.as_ptr() as usize,
            exit: self.exit,
            io: self.io,
            status: self.status,
            fill: self.fill,
            chaining: self.config.chaining,
        }
    }

    fn interpret(&mut self, nes: &mut Nes) {
        nes.step();
        self.stats.interpreted += 1;
        // Anything but a read of $2002 that changes nothing may change what reads see.
        self.ctx.status_until = 0;
        self.ctx.status_pc = NO_PC;
    }

    /// Interpret an instruction of a block, or of a loop, that may not end before the next event.
    ///
    /// The interpreter then goes on to the event, for the most part through the rest of that block.
    /// To the dispatcher, each instruction there is new code, which it would compile a block from,
    /// only to find that this may not end in time either: 38 of 207 blocks, and 58% of the code, in
    /// a frame of Crisis Force that took 18% longer for it. So it leaves new code alone until the
    /// event has come.
    fn interpret_refused(&mut self, nes: &mut Nes) {
        self.refused = nes.bus.next_event_cycle();
        self.interpret(nes);
    }

    /// Interpret code that is new to the dispatcher, up to a jump. It is compiled the next time that
    /// the dispatcher comes to it, or compiled code goes on there.
    ///
    /// Compiling an instruction takes many times as long as interpreting it, and much of the code
    /// that runs for the first time as a game starts a scene does not run again soon: a frame of
    /// Zoda's Revenge took twice as long while its code was compiled at once, and one of Kaiketsu
    /// Yanchamaru half as long again. A frame that runs most of its new code more than once takes
    /// longer for it, 18% in the worst case of 79 games, in Battletoads; waiting for a third run
    /// made more of them do.
    fn interpret_new(&mut self, nes: &mut Nes) {
        let mut pc = nes.cpu.pc;
        if let Some(key) = Self::key_at(nes, pc) {
            self.add_place(nes, key, Code::Seen);
        }
        loop {
            self.interpret(nes);
            let from = std::mem::replace(&mut pc, nes.cpu.pc);
            if nes.bus.frame_done || !(1..=3).contains(&pc.wrapping_sub(from)) {
                return;
            }
        }
    }

    /// Forget the value of reads of $2002 that compiled code may take from the context (see
    /// [`status_access`]): the console may have changed since the last slice.
    /// Every run of slices starts with this, and nothing else may touch the console until the
    /// run ends.
    pub fn forget_status(&mut self) {
        self.ctx.status_until = 0;
    }

    /// Does compiled code take the value of reads of $2002 from the context?
    pub fn status_known(&self) -> bool {
        self.ctx.status_until != 0
    }

    /// One dispatcher slice.
    pub fn step(&mut self, nes: &mut Nes) {
        self.bind(nes);
        let cpu = &nes.cpu;
        // Interrupts are the interpreter's business: pending latches, but also inputs that will
        // latch during the next instruction (an asserted IRQ with I clear, e.g. right after CLI,
        // or a fresh NMI edge). Compiled code relies on the latches staying clear.
        if cpu.jammed
            || cpu.nmi_detected
            || cpu.nmi_polled
            || cpu.irq_asserted
            || cpu.irq_polled
            || (nes.bus.nmi_line() && !cpu.nmi_level)
            || (!cpu.flag(FLAG_I) && nes.bus.irq_line())
        {
            return self.interpret(nes);
        }
        let pc = cpu.pc;
        // Code in a page that is not readable through the fastmem window (disabled PRG-RAM,
        // read-protected ROM) is interpreted.
        if nes.bus.arena.attr(pc) & okfc_core::arena::ATTR_READ == 0 {
            return self.interpret(nes);
        }
        let mut place = self.known_place_at(nes, pc);
        if place.is_none_or(|index| matches!(self.places[index].code, Code::Seen))
            && self.refused != nes.bus.next_event_cycle()
        {
            if place.is_none() && !self.config.eager {
                return self.interpret_new(nes);
            }
            place = self.place_at(nes, pc);
        }
        if self.ahead.is_some() {
            self.compile_ahead(nes);
            // The place is another if the cache was flushed meanwhile.
            place = self.place_at(nes, pc);
        }
        let block = match place.map(|index| &self.places[index].code) {
            Some(Code::Block(block)) => block,
            Some(&Code::Interpret(Some(l))) => return self.poll(nes, l),
            _ => return self.interpret(nes),
        };
        let deadline = nes.bus.next_event_cycle();
        if nes.cycles().saturating_add(u64::from(block.max_cycles)) >= deadline {
            return self.interpret_refused(nes);
        }
        let entry = self.code.rx_base() + block.entry;

        let ctx = &mut *self.ctx;
        ctx.a = u32::from(cpu.a);
        ctx.x = u32::from(cpu.x);
        ctx.y = u32::from(cpu.y);
        ctx.s = u32::from(cpu.s);
        ctx.p = u32::from(cpu.p);
        ctx.cycles = nes.cycles();
        ctx.deadline = deadline;
        ctx.fastmem = nes.bus.arena.base() as u64;
        ctx.exit_insns = 0;
        ctx.open_bus = u32::from(nes.bus.open_bus);
        ctx.stop = 0;
        okfc_core::count!(let start = nes.cycles());
        ctx.nes = std::ptr::from_mut(nes) as u64;
        // SAFETY: `entry` is the start of a block compiled against the current arena binding;
        // generated code only accesses the arena window, the context, and the JIT's own tables,
        // all of which outlive this call, and the console through `io_access` and
        // `status_access`, which nothing else uses meanwhile.
        let reason = unsafe { (self.enter)(ctx, entry as *const u8) };
        let reason = ExitReason::from_u32(reason);
        // Only the interpreter, `io_access` and `status_access` update `Cpu::nmi_level`. It misses
        // no edge because the rest of compiled code leaves the line alone and ends before the next
        // event, which is what moves it otherwise.
        debug_assert!(
            nes.bus.nmi_line() == nes.cpu.nmi_level && ctx.cycles < nes.bus.next_event_cycle(),
            "compiled code may have passed a change of the NMI line: level {} -> {}, \
             cycle {} with the next event at {}",
            nes.cpu.nmi_level,
            nes.bus.nmi_line(),
            ctx.cycles,
            nes.bus.next_event_cycle(),
        );

        okfc_core::count!(self.stats.compiled_cycles += ctx.cycles - start);
        let cpu = &mut nes.cpu;
        cpu.a = ctx.a as u8;
        cpu.x = ctx.x as u8;
        cpu.y = ctx.y as u8;
        cpu.s = ctx.s as u8;
        cpu.p = ctx.p as u8;
        cpu.pc = ctx.exit_pc as u16;
        nes.bus.clock.cpu_cycles = ctx.cycles;
        nes.bus.open_bus = ctx.open_bus as u8;
        self.stats.dispatches += 1;
        self.stats.skipped_insns += 3 * u64::from(std::mem::take(&mut ctx.filled));
        okfc_core::count!({
            let filled = u64::from(std::mem::take(&mut ctx.filled_cycles));
            self.stats.compiled_cycles -= filled;
            self.stats.skipped_cycles += filled;
        });
        self.stats.compiled_insns += u64::from(ctx.exit_insns);
        let stopped = ctx.stop != 0;
        if stopped && nes.cpu.interrupt_pending() {
            // The last cycle but one of the last instruction raised it.
            nes.cpu.interrupt(&mut nes.bus);
        }

        match reason {
            // The deadline was 0, not near, and the frame may be over.
            ExitReason::Budget if stopped => {}
            ExitReason::Budget => self.interpret_refused(nes),
            ExitReason::Interpret => self.interpret(nes),
            ExitReason::Link => {
                let id = self.ctx.exit_id;
                if self.config.chaining
                    && (self.config.eager || self.known_place_at(nes, self.links[id as usize].target).is_some())
                {
                    self.link(nes, id);
                    self.compile_ahead(nes);
                }
            }
            ExitReason::Lookup => {}
            ExitReason::Waited => {
                self.stats.skipped_insns += u64::from(self.ctx.exit_id) * u64::from(self.ctx.exit_insns);
                okfc_core::count!({
                    self.stats.compiled_cycles -= u64::from(self.ctx.skipped);
                    self.stats.skipped_cycles += u64::from(self.ctx.skipped);
                });
                self.interpret_refused(nes);
            }
            ExitReason::SelfModified => {
                self.stats.self_modified += 1;
                let pc = self.ctx.exit_pc as u16;
                self.invalidate_at(nes, pc);
            }
        }
    }

    /// Run an iteration of the polling loop `l` at the PC through the interpreter. If it
    /// changed nothing but the time (registers, the PPU state a read can change and the open
    /// bus are as before), skip the iterations that do the same: those whose read comes
    /// before the value read may change, and that end before the next event. If it reads more than
    /// once, its last read is what has to come before. A skipped read of the board's counter only
    /// clocks it, which is done once for all of them.
    ///
    /// The iteration after the skipped ones sees the new value and so changes the registers;
    /// the one after it may then skip again. The first runs in the same call: calls would
    /// otherwise alternate between an iteration that changes something and one that skips,
    /// and the branch that tells them apart would be mispredicted in most of them, as the
    /// interpreter runs between two calls and the predictor's history does not reach back to
    /// the last one. Kaijuu Monogatari waits for 70 changes of the Namco 163's counter in
    /// each frame: with alternating calls, it took 170K more mispredictions in 3000 frames
    /// (7%) and 2% more cycles.
    ///
    /// The interrupt checks in [`X64Jit::step`] have passed, and each iteration ends before
    /// the next event, so no interrupt can be taken during it: only an event could raise an
    /// interrupt line, the read of $2002 can only lower NMI, and the loop leaves the I flag
    /// alone ([`poll_loop`]), so the checks still pass after it. Skipped iterations meet no
    /// event either, so they leave every line as it is: the counter's IRQ is an event.
    fn poll(&mut self, nes: &mut Nes, l: PollLoop) {
        let start = nes.cycles();
        if start + u64::from(l.max_cycles) >= nes.bus.next_event_cycle() || nes.bus.watch.is_some() {
            return self.interpret_refused(nes);
        }
        let (cpu, mark) = (nes.cpu, nes.bus.poll_mark());
        let (insns, read) = self.iterate(nes, l);
        if nes.cpu != cpu || nes.bus.poll_mark() != mark {
            return;
        }
        let Some(steady) = nes.bus.read_steady_until(l.addr, read) else { return };
        let now = nes.cycles();
        let period = now - start;
        // Iteration i (from 0) reads last in cycle read + (i + 1) * period, and the event comes at
        // the end of cycle `deadline - 1`.
        let before_flags = steady.saturating_sub(read + period).div_ceil(period);
        let before_event = (nes.bus.next_event_cycle() - 1 - now) / period;
        let skip = before_flags.min(before_event);
        if skip > 0 {
            nes.bus.skipped_reads(l.addr, read + skip * period);
        }
        nes.bus.clock.cpu_cycles += skip * period;
        self.stats.skipped_insns += skip * insns;
        okfc_core::count!(self.stats.skipped_cycles += skip * period);
        if nes.cycles() + u64::from(l.max_cycles) < nes.bus.next_event_cycle() {
            self.iterate(nes, l);
        }
    }

    /// Interpret an iteration of the polling loop `l` at the PC, until it is back at the start or has
    /// left the loop. Returns how many instructions that took, and the cycle of the last read.
    fn iterate(&mut self, nes: &mut Nes, l: PollLoop) -> (u64, u64) {
        let (start, mut read) = (nes.cpu.pc, 0);
        for n in 0..l.insns {
            if l.reads >> n & 1 != 0 {
                read = nes.cycles() + STATUS_READ_CYCLE;
            }
            self.interpret(nes);
            let at = nes.cpu.pc.wrapping_sub(start);
            if at == 0 || at >= u16::from(l.len) {
                return (u64::from(n) + 1, read);
            }
        }
        (u64::from(l.insns), read)
    }

    /// The place of the code at `pc` under the current memory mapping, whose block is compiled if
    /// the code is new, or ran once. `None` if the interpreter runs it and it lies in writable
    /// memory: that can change, so nothing is remembered of it but that it ran.
    fn place_at(&mut self, nes: &Nes, pc: u16) -> Option<usize> {
        let known = self.known_place_at(nes, pc);
        if known.is_some_and(|index| !matches!(self.places[index].code, Code::Seen)) {
            return known;
        }
        let key = Self::key_at(nes, pc)?;
        // Polling loops are skipped rather than compiled (see `poll`).
        let rom = key.region == Region::PrgRom;
        let polls = if rom { Self::poll_loop(nes, pc) } else { None };
        let compiled = if polls.is_some() { None } else { self.compile(nes, pc) };
        let code = match compiled {
            Some(block) => Code::Block(block),
            None if rom => Code::Interpret(polls),
            None => return None,
        };
        // The first of the list if there is one, unless the compilation discarded all code.
        let first = self.fast_table[usize::from(pc)].index;
        if known.is_none() || first == NONE {
            return Some(self.add_place(nes, key, code));
        }
        self.places[first as usize].code = code;
        Some(self.enter_place(nes, pc, first as usize))
    }

    /// Add a place for the code at the PC of `key`, which is that under the current memory mapping.
    fn add_place(&mut self, nes: &Nes, key: BlockKey, code: Code) -> usize {
        let next = self.fast_table[usize::from(key.pc)].index;
        self.places.push(Place { key, next, code });
        self.enter_place(nes, key.pc, self.places.len() - 1)
    }

    /// [`X64Jit::place_at`] for code that is not new; `None` if it is.
    fn known_place_at(&mut self, nes: &Nes, pc: u16) -> Option<usize> {
        // A block lies inside one guest page, so (pc, tag of its page) identifies the same
        // code as the full key: the fast table answers most lookups by itself.
        let fast = self.fast_table[usize::from(pc)];
        if fast.tag == nes.bus.arena.tag(usize::from(pc >> GUEST_PAGE_SHIFT)) {
            return Some(fast.index as usize);
        }
        let index = self.known_place(Self::key_at(nes, pc)?)?;
        Some(self.enter_place(nes, pc, index))
    }

    /// What code at `pc` is known by under the current memory mapping.
    fn key_at(nes: &Nes, pc: u16) -> Option<BlockKey> {
        let (region, offset) = nes.bus.arena.resolve(pc)?;
        Some(BlockKey { pc, region, offset: offset as u32 })
    }

    /// Have the entry of `pc` give the place `index`, the first of its list, for the current memory
    /// mapping. Another bank at the same address takes the entry over while it is mapped; switching
    /// back finds the place in the PC's list.
    fn enter_place(&mut self, nes: &Nes, pc: u16, index: usize) -> usize {
        let host = match &self.places[index].code {
            Code::Block(block) => (self.code.rx_base() + block.entry) as u64,
            Code::Interpret(_) | Code::Seen => 0,
        };
        let tag = nes.bus.arena.tag(usize::from(pc >> GUEST_PAGE_SHIFT));
        self.fast_table[usize::from(pc)] = FastEntry { host, tag, index: index as u32 };
        index
    }

    /// The indices of the places of `pc`, in the order of its list.
    fn places_of(&self, pc: u16) -> impl Iterator<Item = usize> {
        let place = |index: u32| (index != NONE).then_some(index as usize);
        std::iter::successors(place(self.fast_table[usize::from(pc)].index), move |&i| place(self.places[i].next))
    }

    /// The place with this key, if there is one. It becomes the first of its PC's list, which the
    /// caller has the PC's entry start with.
    fn known_place(&mut self, key: BlockKey) -> Option<usize> {
        let first = self.fast_table[usize::from(key.pc)].index;
        let (mut before, mut index) = (NONE, first);
        while index != NONE {
            let place = &mut self.places[index as usize];
            if place.key == key {
                if before != NONE {
                    let next = std::mem::replace(&mut place.next, first);
                    self.places[before as usize].next = next;
                }
                return Some(index as usize);
            }
            (before, index) = (index, place.next);
        }
        None
    }

    /// The polling loop at `pc` that [`X64Jit::poll`] can skip: one whose reads the console
    /// can forecast.
    fn poll_loop(nes: &Nes, pc: u16) -> Option<PollLoop> {
        poll_loop(&nes.bus.arena, pc).filter(|l| nes.bus.forecasts_reads(l.addr))
    }

    /// Compile the block at `pc`; `None` if its first instruction is not compiled.
    fn compile(&mut self, nes: &Nes, pc: u16) -> Option<Block> {
        let ir = build_block_in(&nes.bus.arena, pc, &mut self.buffers)?;
        let env = self.env();
        emit_block(&mut self.emitted, &ir, self.code.next_rx(), &env, self.links.len() as u32);
        let start = match self.code.append(&self.emitted.code) {
            Some(off) => off,
            None => {
                // Cache full: start over and assemble again at the new address.
                self.flush();
                emit_block(&mut self.emitted, &ir, self.code.next_rx(), &env, 0);
                self.code.append(&self.emitted.code)?
            }
        };
        let emitted = &self.emitted;
        // Without chaining there is no link.
        let follows = matches!(ir.end, BlockEnd::Static(_)) && !emitted.links.is_empty();
        self.ahead = follows.then_some(self.links.len() as u32);
        for &(site, thunk) in &emitted.sites {
            self.faults.push(Site { site: (start + site) as u32, thunk: (start + thunk) as u32 });
        }
        for &LinkSite { tag_imm, jmp, target } in &emitted.links {
            self.links.push(LinkSlot { tag_imm: start + tag_imm, jmp: start + jmp, target });
        }
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += emitted.code.len() as u64;
        let block = Block { entry: start, len: emitted.code.len(), max_cycles: ir.max_cycles, incoming: Vec::new() };
        self.buffers = ir.into();
        Some(block)
    }

    /// After a block was compiled, link it to the one that always follows it, compiling that if it
    /// is new, and then the one after it and so on, as far as they lie in PRG-ROM. They run next
    /// anyway, but for an interrupt, and compiled code would leave for the dispatcher at the end
    /// of each: 28% of the times that it did in a frame of Major League that compiles 524
    /// blocks, which took 5% longer. Code in writable memory may still change until it runs.
    fn compile_ahead(&mut self, nes: &Nes) {
        let flushes = self.stats.flushes;
        while let Some(id) = self.ahead.take() {
            let target = self.links[id as usize].target;
            if !matches!(nes.bus.arena.resolve(target), Some((Region::PrgRom, _))) {
                return;
            }
            self.link(nes, id);
            if self.stats.flushes != flushes {
                return; // The blocks may go round, in more code than the cache holds.
            }
        }
    }

    /// Patch static exit `id` to jump straight to its target block.
    fn link(&mut self, nes: &Nes, id: u32) {
        let flushes = self.stats.flushes;
        let Some(&slot) = self.links.get(id as usize) else { return };
        if nes.bus.arena.attr(slot.target) & okfc_core::arena::ATTR_READ == 0 {
            return;
        }
        let Some(target) = self.place_at(nes, slot.target) else { return };
        if self.stats.flushes != flushes {
            return; // The cache was flushed while compiling; the slot no longer exists.
        }
        let target = &mut self.places[target];
        let writable = target.key.region != Region::PrgRom;
        let Code::Block(target) = &mut target.code else { return };
        let tag = nes.bus.arena.tag(usize::from(slot.target >> GUEST_PAGE_SHIFT));
        let rel = (target.entry as i64 - (slot.jmp as i64 + 5)) as i32;
        self.code.patch(slot.tag_imm, &tag.to_le_bytes());
        self.code.patch(slot.jmp + 1, &rel.to_le_bytes());
        if writable {
            target.incoming.push(id);
        }
        self.stats.links += 1;
    }

    /// Drop the block compiled for `pc` under the current mapping (its code changed).
    fn invalidate_at(&mut self, nes: &Nes, pc: u16) {
        let Some(index) = Self::key_at(nes, pc).and_then(|key| self.known_place(key)) else { return };
        // Out of the list, of which it is the first now.
        self.fast_table[usize::from(pc)] = FastEntry { index: self.places[index].next, ..FastEntry::EMPTY };
        let Code::Block(block) = &mut self.places[index].code else { return };
        for id in std::mem::take(&mut block.incoming) {
            let slot = self.links[id as usize];
            self.code.patch(slot.tag_imm, &u32::MAX.to_le_bytes());
            self.code.patch(slot.jmp + 1, &0i32.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use okfc_core::arena::Access;
    use okfc_core::cart::Cartridge;

    use super::*;

    /// The dispatcher finds what it knows about the code at a PC as a hash table with the code's
    /// key would, whatever banks were there in between, after the code of some was dropped, and
    /// after all was. What was new before is compiled in the place that it has.
    #[test]
    fn places_are_found_as_in_a_hash_table() {
        const BANKS: usize = 9;
        const PCS: [u16; 4] = [0x8000, 0x8001, 0x8100, 0x8101];
        let mut image = b"NES\x1A\x10\x00\x20\x00".to_vec(); // UxROM, 256 KiB of PRG-ROM
        image.resize(16 + 0x40000, 0xEA);
        for bank in 0..BANKS {
            // NOP RTS, where a block starts at either, and SEI, which is not compiled.
            image[16 + bank * 0x4000..][..2].copy_from_slice(&[0xEA, 0x60]);
            image[16 + bank * 0x4000 + 0x100..][..2].copy_from_slice(&[0xEA, 0x78]);
        }
        let mut nes = Nes::new(&Cartridge::from_bytes(&image).unwrap()).unwrap();
        let mut jit = X64Jit::new(JitConfig::default()).unwrap();
        jit.bind(&nes);
        let mut known: HashMap<(u16, usize), usize> = HashMap::new();
        let mut random = 1u32;
        let mut next = |n: usize| {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 16) as usize % n
        };
        let (mut found, mut dropped, mut seen) = (0, 0, 0);
        for step in 0..20_000 {
            let (bank, pc) = (next(BANKS), PCS[next(PCS.len())]);
            nes.bus.arena.map(16, 8, Region::PrgRom, bank * 0x4000, Access::Read).unwrap();
            match next(400) {
                0 => {
                    jit.flush();
                    known.clear();
                }
                1..20 => {
                    jit.invalidate_at(&nes, pc);
                    dropped += u32::from(known.remove(&(pc, bank)).is_some());
                }
                20..60 => {
                    let place = jit.known_place_at(&nes, pc);
                    assert_eq!(place, known.get(&(pc, bank)).copied(), "step {step}: ${pc:04X} of bank {bank}");
                    if place.is_none() {
                        let key = X64Jit::key_at(&nes, pc).unwrap();
                        known.insert((pc, bank), jit.add_place(&nes, key, Code::Seen));
                        seen += 1;
                    }
                }
                _ => {
                    let index = jit.place_at(&nes, pc).unwrap();
                    let new = jit.places.len() - 1;
                    found += u32::from(known.contains_key(&(pc, bank)));
                    assert_eq!(index, *known.entry((pc, bank)).or_insert(new), "step {step}: ${pc:04X} of bank {bank}");
                    let host = match &jit.places[index].code {
                        Code::Block(block) => (jit.code.rx_base() + block.entry) as u64,
                        Code::Interpret(_) | Code::Seen => 0,
                    };
                    let fast = jit.fast_table[usize::from(pc)];
                    assert_eq!((fast.host, fast.tag), (host, nes.bus.arena.tag(16)), "step {step}: entry of ${pc:04X}");
                    assert_eq!(host == 0, pc == 0x8101, "step {step}: only SEI is not compiled");
                }
            }
            let mut listed: Vec<_> = jit.places_of(pc).collect();
            let mut expected: Vec<_> = known.iter().filter(|(k, _)| k.0 == pc).map(|(_, &i)| i).collect();
            listed.sort_unstable();
            expected.sort_unstable();
            assert_eq!(listed, expected, "step {step}: list of ${pc:04X}");
        }
        assert!(found > 10_000 && dropped > 500 && seen > 100, "{found} found, {dropped} dropped, {seen} seen");
    }
}
