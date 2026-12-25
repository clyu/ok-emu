//! The JIT against the interpreter, block by block: where `ok-emu lockstep` finds that a frame
//! differs, this finds the block of compiled code after which the processor's registers, the
//! clock or the memory first differ.

use okmd_core::arena::Region;
use okmd_core::m68k::{self, Regs};
use okmd_core::system::MegaDrive;

use crate::Jit;
use crate::ctx::ExitReason;
use crate::frontend::{Block, decode_block};

/// What [`run_frame_compared`] finds when nothing differs after any block.
pub const NOT_FOUND: &str = "no block leaves the registers, the clock or the RAM otherwise than the interpreter; \
     the difference is in what compiled code does not do itself";

/// Runs a frame of `console` with `jit`, which must not link its blocks
/// ([`crate::JitConfig::linking`]), and of `reference` with the interpreter, both from the same
/// state, comparing them after each block run by compiled code and each instruction run by the
/// interpreter. The error names the first block or instruction after which they differ, and how.
pub fn run_frame_compared(reference: &mut MegaDrive, console: &mut MegaDrive, jit: &mut Jit) -> Result<(), String> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        let frame = reference.bus.vdp.frames;
        let mut before = reference.cpu.regs.clone();
        jit.inner.drive(console, |console, run| {
            // A block left before its first instruction: nothing ran but the events that were due,
            // which the reference has with its next instruction.
            let ran = |reason| matches!(reason, ExitReason::Next | ExitReason::Skipped);
            if matches!(run, Some((pc, reason)) if !ran(reason) && pc == console.cpu.regs.pc) {
                return Ok(());
            }
            while reference.bus.clock < console.bus.clock && reference.bus.vdp.frames == frame {
                reference.step();
            }
            if let Some(found) = differences(reference, console) {
                let what = match run {
                    Some((pc, ExitReason::Skipped)) => {
                        format!("after skipped iterations of the polling loop at {:06X}", pc & 0xFF_FFFF)
                    }
                    Some((pc, reason)) => format!(
                        "after the compiled block at {:06X}:\n  {}",
                        pc & 0xFF_FFFF,
                        block_listing(console, pc, reason).join("\n  ")
                    ),
                    None => format!("after the interpreter's instruction at {:06X}", before.pc & 0xFF_FFFF),
                };
                return Err(format!(
                    "{what}\nstarting from {}\nthe interpreter, then the JIT, differ in:\n  {}",
                    registers(&before),
                    found.join("\n  ")
                ));
            }
            before.clone_from(&console.cpu.regs);
            Ok(())
        })?;
        reference.bus.end_frame();
        Ok(())
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        let _ = (reference, console, jit);
        Err("the JIT is not supported on this platform".to_owned())
    }
}

/// The registers, as a trace line shows them.
fn registers(r: &Regs) -> String {
    let all = |regs: &[u32; 8]| regs.iter().map(|v| format!("{v:08X}")).collect::<Vec<_>>().join(" ");
    format!("{:08X} D:{} A:{} SR:{:04X}", r.pc, all(&r.d), all(&r.a), r.sr())
}

/// What differs between `a` and `b` in what compiled code changes; `None` if nothing.
fn differences(a: &MegaDrive, b: &MegaDrive) -> Option<Vec<String>> {
    let mut out = Vec::new();
    if a.cpu != b.cpu {
        let (x, y) = (&a.cpu.regs, &b.cpu.regs);
        out.push(format!("registers: {}\n             vs {}", registers(x), registers(y)));
        if (x.ir, x.irc, x.other_sp, x.state) != (y.ir, y.irc, y.other_sp, y.state) {
            out.push(format!("processor state: {x:X?} vs {y:X?}"));
        }
    }
    if a.bus.clock != b.bus.clock {
        out.push(format!("cycle: {} vs {}", a.bus.clock, b.bus.clock));
    }
    if (a.bus.deadline, a.bus.irq) != (b.bus.deadline, b.bus.irq) {
        out.push(format!(
            "next event at cycle {} vs {}, interrupt requested: {} vs {}",
            a.bus.deadline, b.bus.deadline, a.bus.irq, b.bus.irq
        ));
    }
    if a.bus.open != b.bus.open {
        out.push(format!("the bus's last word: ${:04X} vs ${:04X}", a.bus.open, b.bus.open));
    }
    let (x, y) = (a.bus.arena.region(Region::Ram), b.bus.arena.region(Region::Ram));
    if x != y {
        let differ: Vec<usize> = (0..x.len()).filter(|&i| x[i] != y[i]).collect();
        let first = differ[0];
        out.push(format!(
            "RAM: {} bytes, the first at $FF{first:04X}: ${:02X} vs ${:02X}",
            differ.len(),
            x[first],
            y[first]
        ));
    }
    if a.bus.board != b.bus.board {
        out.push("the cartridge's SRAM or registers".to_owned());
    }
    (!out.is_empty()).then_some(out)
}

/// The instructions of a block, a line each, up to the one at `stop` if it has it.
pub(crate) fn listing(console: &MegaDrive, block: &Block, stop: Option<u32>) -> Vec<String> {
    let ran = block.insns.iter().position(|i| Some(i.pc) == stop).unwrap_or(block.insns.len());
    block.insns[..ran]
        .iter()
        .map(|i| {
            let words: Vec<String> = i.words[..i.count as usize].iter().map(|w| format!("{w:04X}")).collect();
            let (text, _) = m68k::disassemble(i.pc, &mut |a| console.bus.peek16(a));
            format!("{:06X}  {:<24}  {text}", i.pc & 0xFF_FFFF, words.join(" "))
        })
        .collect()
}

/// The instructions of the block at `pc` that ran before it ended for `reason`.
fn block_listing(console: &MegaDrive, pc: u32, reason: ExitReason) -> Vec<String> {
    let block = decode_block(&console.bus.arena, pc);
    let at = console.cpu.regs.pc;
    let mut lines = listing(console, &block, Some(at));
    let at = format!("{:06X}", at & 0xFF_FFFF);
    lines.push(match reason {
        ExitReason::Next => format!("(went on at {at})"),
        ExitReason::Interpret => format!("(left the instruction at {at} to the interpreter)"),
        ExitReason::Budget => format!("(left the instruction at {at} to the interpreter, before the next event)"),
        ExitReason::Modified => format!("(its code had changed: compiled anew at {at})"),
        ExitReason::Skipped => format!("(went on at {at} after the iterations)"),
    });
    lines
}
