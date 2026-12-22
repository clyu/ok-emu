//! The JIT against the interpreter, block by block: where `ok-emu lockstep` finds that a frame
//! differs, this finds the block of compiled code after which the processor's registers, the
//! clock, the multiplier and divider or the RAM first differ.

use oksfc_core::Snes;
use oksfc_core::arena::Region;
use oksfc_core::cpu::Cpu;

use crate::Jit;
use crate::ctx::ExitReason;
use crate::frontend::{BlockKey, code_byte, decode_block};

/// What [`run_frame_compared`] finds when nothing differs after any block.
pub const NOT_FOUND: &str = "no block leaves the registers, the clock or the RAM otherwise than the interpreter; \
     the difference is in what compiled code does not do itself";

/// Run a frame of `snes` with `jit`, which must not link its blocks
/// ([`crate::JitConfig::linking`]), and of `reference` with the interpreter, both from the
/// same state, comparing them after each block run by compiled code and each instruction run
/// by the interpreter. The error names the first block or instruction after which they differ,
/// and how.
pub fn run_frame_compared(reference: &mut Snes, snes: &mut Snes, jit: &mut Jit) -> Result<(), String> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        let inner = &mut jit.inner;
        reference.bus.frame_done = false;
        let mut before = reference.cpu.clone();
        inner.drive(snes, |snes, run| {
            while reference.bus.clock < snes.bus.clock && !reference.bus.frame_done {
                reference.step();
            }
            // Compiled code may have had the HDMA of a line run before an instruction that it
            // then left to the interpreter ([`oksfc_core::bus::SysBus::hdma_before`]), which
            // the reference has run with it: they are alike again once that has run it.
            let left = matches!(run, Some((_, ExitReason::Interpret)));
            if left && reference.bus.clock > snes.bus.clock {
                return Ok(());
            }
            // An instruction that compiled code leaves to the interpreter may have put bytes on
            // the bus before leaving; the interpreter runs it next, whose first access, the
            // fetch of its opcode, puts another there.
            if let Some(found) = differences(reference, snes, !left) {
                let what = match run {
                    Some((key, reason)) => format!(
                        "after the {} at {:02X}:{:04X} ({}-bit A, {}-bit X and Y):\n  {}",
                        if reason == ExitReason::Skipped {
                            "skipped iterations of the polling loop"
                        } else {
                            "compiled block"
                        },
                        key.pc >> 16,
                        key.pc & 0xFFFF,
                        if key.m8 { 8 } else { 16 },
                        if key.x8 { 8 } else { 16 },
                        block_listing(snes, key, snes.cpu.pc24(), reason).join("\n  ")
                    ),
                    None => format!("after the interpreter's instruction at {:02X}:{:04X}", before.pb, before.pc),
                };
                return Err(format!(
                    "{what}\nstarting from {}\nthe interpreter, then the JIT, differ in:\n  {}",
                    registers(&before),
                    found.join("\n  ")
                ));
            }
            before = snes.cpu.clone();
            Ok(())
        })?;
        reference.bus.sync_apu();
        Ok(())
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        let _ = (reference, snes, jit);
        Err("the JIT is not supported on this platform".to_owned())
    }
}

/// The registers of `c`, as a trace line shows them.
fn registers(c: &Cpu) -> String {
    format!(
        "{:02X}:{:04X} A:{:04X} X:{:04X} Y:{:04X} S:{:04X} D:{:04X} DB:{:02X} P:{:02X}",
        c.pb, c.pc, c.a, c.x, c.y, c.s, c.d, c.db, c.p
    )
}

/// What differs between `a` and `b` in what compiled code changes: the processor, the clock,
/// the open bus (if `open_bus`), the multiplier and divider and the RAM; `None` if nothing.
///
/// Where the polling loop of the S-CPU that it goes past reads SFR, the JIT has the SA-1 or
/// the GSU run ahead of the interpreter's ([`oksfc_core::bus::SysBus::sa1_polled`],
/// [`oksfc_core::bus::SysBus::gsu_polled`]), by instructions that the S-CPU's next read of SFR
/// has the interpreter's run: if `b`'s SA-1 is ahead of `a`'s, it is compared with `a`'s run
/// as far, and BW-RAM with what that leaves. Either's GSU may have run ahead too, looking for
/// its STOP: the GSU as each S-CPU sees it ([`oksfc_core::bus::SysBus::gsu_seen`]), the one
/// behind run as far as the other, stopping before a STOP as both do, and their RAM so left,
/// are compared.
fn differences(a: &Snes, b: &Snes, open_bus: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut sram = None;
    let rom = a.bus.arena.region(Region::Rom);
    let ahead = match (a.bus.sa1.as_deref(), b.bus.sa1.as_deref()) {
        (Some(x), Some(y)) if y.r.clock > x.r.clock => {
            let (mut x, mut bwram) = (x.clone(), a.bus.arena.region(Region::Sram).to_vec());
            x.run_until(y.r.clock, rom, &mut bwram);
            sram = Some((bwram, b.bus.arena.region(Region::Sram).to_vec()));
            Some(x)
        }
        _ => None,
    };
    let gsus = match (a.bus.gsu_seen(), b.bus.gsu_seen()) {
        (Some((mut x, mut x_ram)), Some((mut y, mut y_ram))) => {
            if y.clock > x.clock {
                x.run_before_stop(y.clock, rom, &mut x_ram, None);
            } else if x.clock > y.clock {
                y.run_before_stop(x.clock, rom, &mut y_ram, None);
            }
            sram = Some((x_ram, y_ram));
            Some((x, y))
        }
        _ => None,
    };
    if a.cpu != b.cpu {
        out.push(format!("registers: {} vs {}", registers(&a.cpu), registers(&b.cpu)));
        if (a.cpu.e, a.cpu.waiting, a.cpu.stopped, a.cpu.pending)
            != (b.cpu.e, b.cpu.waiting, b.cpu.stopped, b.cpu.pending)
        {
            out.push(format!("processor state: {:?} vs {:?}", a.cpu, b.cpu));
        }
    }
    if a.bus.clock != b.bus.clock {
        out.push(format!("master clock: {} vs {}", a.bus.clock, b.bus.clock));
    }
    if open_bus && a.bus.mdr != b.bus.mdr {
        out.push(format!("open bus: ${:02X} vs ${:02X}", a.bus.mdr, b.bus.mdr));
    }
    if let (Some(x), Some(y)) = (ahead.as_ref().or(a.bus.sa1.as_deref()), b.bus.sa1.as_deref())
        && x != y
    {
        let (p, q) = (&x.cpu, &y.cpu);
        out.push(format!(
            "the SA-1: {} at master cycle {} vs {} at {}{}",
            registers(p),
            x.r.clock,
            registers(q),
            y.r.clock,
            if x.iram != y.iram { ", and its I-RAM" } else { "" }
        ));
    }
    if let (Some(x), Some(y)) = (a.bus.upd77c25.as_deref(), b.bus.upd77c25.as_deref())
        && x != y
    {
        let (p, q) = (&x.r, &y.r);
        out.push(format!(
            "the µPD77C25: PC ${:03X} A:{:04X} B:{:04X} at its cycle {} vs PC ${:03X} A:{:04X} B:{:04X} at {}",
            p.pc, p.a, p.b, p.cycles, q.pc, q.a, q.b, q.cycles
        ));
    }
    if let (Some(x), Some(y)) = (a.bus.spc7110.as_deref(), b.bus.spc7110.as_deref())
        && x != y
    {
        let (p, q) = (&x.port, &y.port);
        out.push(format!(
            "the SPC7110: data port at ${:06X}+${:04X}, banks {:?} vs ${:06X}+${:04X}, banks {:?}{}{}",
            p.base,
            p.offset,
            x.banks,
            q.base,
            q.offset,
            y.banks,
            if x.decompressor != y.decompressor { ", and its decompressor" } else { "" },
            if x.rtc != y.rtc { ", and its clock" } else { "" }
        ));
    }
    if let (Some(x), Some(y)) = (a.bus.sdd1.as_deref(), b.bus.sdd1.as_deref())
        && x != y
    {
        out.push(format!(
            "the S-DD1: $4800 ${:02X} $4801 ${:02X} banks {:02X?} vs $4800 ${:02X} $4801 ${:02X} banks {:02X?}",
            x.dma_enable, x.dma_next, x.banks, y.dma_enable, y.dma_next, y.banks
        ));
    }
    if let (Some(x), Some(y)) = (a.bus.srtc.as_deref(), b.bus.srtc.as_deref())
        && x != y
    {
        out.push(format!("the S-RTC: {x:?} vs {y:?}"));
    }
    if a.bus.scope != b.bus.scope {
        out.push(format!("the Super Scope: {:?} vs {:?}", a.bus.scope, b.bus.scope));
    }
    if let (Some(x), Some(y)) = (a.bus.cx4.as_deref(), b.bus.cx4.as_deref()) {
        // Either may have caught up further, as far as an access or the event of its IRQ took it.
        let (mut x, mut y) = (x.clone(), y.clone());
        let to = x.r.cycles.max(y.r.cycles);
        x.run_until(to, rom);
        y.run_until(to, rom);
        if x != y {
            let (p, q) = (&x.r, &y.r);
            out.push(format!(
                "the Cx4: PC ${:02X} of cache page {} A:{:06X} at its cycle {} vs PC ${:02X} of cache page {} A:{:06X} at {}{}",
                p.pc,
                p.cache_page,
                p.a,
                p.cycles,
                q.pc,
                q.cache_page,
                q.a,
                q.cycles,
                if p.ram != q.ram { ", and its RAM" } else { "" }
            ));
        }
    }
    if let Some((x, y)) = &gsus
        && x != y
    {
        out.push(format!(
            "the GSU: R15 ${:02X}:{:04X} SFR ${:04X} at master cycle {} vs R15 ${:02X}:{:04X} SFR ${:04X} at {}{}",
            x.pbr,
            x.r[15],
            x.sfr,
            x.clock,
            y.pbr,
            y.r[15],
            y.sfr,
            y.clock,
            if x.r != y.r { ", and its registers" } else { "" }
        ));
    }
    if a.bus.io != b.bus.io {
        let (x, y) = (&a.bus.io, &b.bus.io);
        out.push(format!(
            "the S-CPU's registers of $4200-$421F: RDDIV ${:04X} RDMPY ${:04X}, {:?} vs RDDIV ${:04X} RDMPY ${:04X}, {:?}",
            x.rddiv, x.rdmpy, x, y.rddiv, y.rdmpy, y
        ));
    }
    if a.bus.cart_irq != b.bus.cart_irq {
        out.push(format!("the cartridge's IRQ: {} vs {}", a.bus.cart_irq, b.bus.cart_irq));
    }
    for (region, name, bank) in [(Region::Wram, "WRAM", 0x7E_0000), (Region::Sram, "SRAM", 0)] {
        let (x, y) = match &sram {
            Some((x, y)) if region == Region::Sram => (&x[..], &y[..]),
            _ => (a.bus.arena.region(region), b.bus.arena.region(region)),
        };
        if x == y {
            continue;
        }
        let differ: Vec<usize> = (0..x.len()).filter(|&i| x[i] != y[i]).collect();
        if let Some(&first) = differ.first() {
            let at = if bank != 0 { format!("${:06X}", bank + first) } else { format!("offset ${first:X}") };
            out.push(format!(
                "{name}: {} bytes, the first at {at}: ${:02X} vs ${:02X}",
                differ.len(),
                x[first],
                y[first]
            ));
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The instructions of the block for `key`, as the JIT decodes them, up to the one at `stop`
/// (where the run went on, for `reason`) if the block has it.
fn block_listing(snes: &Snes, key: BlockKey, stop: u32, reason: ExitReason) -> Vec<String> {
    let block = decode_block(key, |addr| code_byte(snes, addr));
    let ran = block.insns.iter().position(|i| i.pc == stop).unwrap_or(block.insns.len());
    let mut lines: Vec<String> = block.insns[..ran]
        .iter()
        .map(|i| format!("{:02X}:{:04X}  {}", i.pc >> 16, i.pc & 0xFFFF, i.d.text(i.pc)))
        .collect();
    let at = format!("{:02X}:{:04X}", stop >> 16, stop & 0xFFFF);
    lines.push(match reason {
        ExitReason::Next => format!("(went on at {at})"),
        ExitReason::Interpret => format!("(left the instruction at {at} to the interpreter)"),
        ExitReason::Budget => format!("(left the instruction at {at} to the interpreter, before the next event)"),
        ExitReason::Modified => format!("(its code had changed: compiled anew at {at})"),
        ExitReason::Skipped => format!("(went on at {at} after the iterations)"),
    });
    lines
}
