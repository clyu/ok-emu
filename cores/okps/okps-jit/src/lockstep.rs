//! The JIT against the interpreter, block by block: where `ok-emu lockstep` finds that a frame
//! differs, this finds the block of compiled code after which the processor's registers, the clock
//! or the memory first differ.

use okps_core::cpu::{Cpu, REGISTER_NAMES, disassemble};
use okps_core::system::PlayStation;

use crate::frontend::{Block, decode_block};
use crate::{ExitReason, Jit};

/// What [`run_frame_compared`] finds when nothing differs after any block.
pub const NOT_FOUND: &str = "no block leaves the registers, the clock or the RAM otherwise than the interpreter; \
     the difference is in what compiled code does not do itself";

/// Runs a frame of `console` with `jit`, which must not link its blocks
/// ([`crate::JitConfig::linking`]), and of `reference` with the interpreter, both from the same
/// state, comparing them after each block run by compiled code and each instruction run by the
/// interpreter. The error names the first block or instruction after which they differ, and how.
///
/// With `memory`, RAM is compared each time too, which takes most of a minute for a frame.
pub fn run_frame_compared(
    reference: &mut PlayStation,
    console: &mut PlayStation,
    jit: &mut Jit,
    memory: bool,
) -> Result<(), String> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        let mut before = reference.cpu.settled();
        jit.inner.drive(console, |console, run| {
            while reference.bus.clock < console.bus.clock {
                reference.step();
            }
            // Compiled code that had the cache's line filled and then left the instruction to the
            // interpreter is in the middle of it.
            if matches!(run, Some((_, ExitReason::Undone))) && reference.bus.clock > console.bus.clock {
                return Ok(());
            }
            if let Some(found) = differences(reference, console, memory && run.is_some()) {
                let what = match run {
                    Some((key, reason)) => format!(
                        "after the compiled block at {:08X}:\n  {}",
                        key.pc(),
                        block_listing(console, key.pc(), reason).join("\n  ")
                    ),
                    None => format!("after the interpreter's instruction at {:08X}", before.pc),
                };
                return Err(format!(
                    "{what}\nstarting from\n  {}\nthe interpreter, then the JIT, differ in:\n  {}",
                    registers(&before),
                    found.join("\n  ")
                ));
            }
            before = console.cpu.settled();
            Ok(())
        })?;
        reference.end_frame();
        Ok(())
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        let _ = (reference, console, jit, memory);
        Err("the JIT is not supported on this platform".to_owned())
    }
}

/// The registers, as a trace line shows them.
fn registers(cpu: &Cpu) -> String {
    let all = REGISTER_NAMES.iter().zip(cpu.r).skip(1).map(|(name, v)| format!(" {name}:{v:08X}"));
    let all: String = all.collect();
    format!("{:08X}{all} hi:{:08X} lo:{:08X} sr:{:08X}", cpu.pc, cpu.hi, cpu.lo, cpu.cop0.sr)
}

/// What differs between `a` and `b` in what compiled code changes; `None` if nothing.
fn differences(a: &PlayStation, b: &PlayStation, memory: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let (x, y) = (a.cpu.settled(), b.cpu.settled());
    if x != y {
        out.push(format!("registers: {}\n             vs {}", registers(&x), registers(&y)));
        let rest = |c: &Cpu| (c.next_pc, c.delay, c.hold, c.product_ready, c.gte_ready);
        if rest(&x) != rest(&y) {
            out.push(format!(
                "next PC, delay slot, held interrupt, times of the product and the GTE: {:X?} vs {:X?}",
                rest(&x),
                rest(&y)
            ));
        }
        if x.gte != y.gte {
            out.push(format!("the GTE: {:X?}\n      vs {:X?}", x.gte, y.gte));
        }
    }
    if a.bus.clock != b.bus.clock {
        out.push(format!("cycle: {} vs {}", a.bus.clock, b.bus.clock));
    }
    let stored = |c: &PlayStation| c.bus.stored.max(c.bus.clock);
    if stored(a) != stored(b) {
        out.push(format!("RAM has the last store at cycle {} vs {}", stored(a), stored(b)));
    }
    if a.bus.cache.tags != b.bus.cache.tags {
        let line = (0..a.bus.cache.tags.len()).find(|&i| a.bus.cache.tags[i] != b.bus.cache.tags[i]).unwrap_or(0);
        let tag = |c: &PlayStation| c.bus.cache.tags[line];
        out.push(format!("the cache's line {line:02X}: {:08X} vs {:08X}", tag(a), tag(b)));
    }
    if a.bus.sched.deadline() != b.bus.sched.deadline() {
        out.push(format!("next event at cycle {} vs {}", a.bus.sched.deadline(), b.bus.sched.deadline()));
    }
    out.extend(bytes_that_differ("the scratchpad", 0x1F80_0000, a.bus.arena.scratchpad(), b.bus.arena.scratchpad()));
    if memory {
        out.extend(bytes_that_differ("RAM", 0x8000_0000, a.bus.arena.ram(), b.bus.arena.ram()));
    }
    (!out.is_empty()).then_some(out)
}

/// In how many bytes `x` and `y`, the memory called `name` that starts at `start`, differ, and the
/// first; `None` if in none.
fn bytes_that_differ(name: &str, start: usize, x: &[u8], y: &[u8]) -> Option<String> {
    // Mostly none does, after each block.
    if x == y {
        return None;
    }
    let differ: Vec<usize> = (0..x.len()).filter(|&i| x[i] != y[i]).collect();
    let first = differ[0];
    let (count, at) = (differ.len(), start + first);
    Some(format!("{name}: {count} bytes, the first at {at:08X}: {:02X} vs {:02X}", x[first], y[first]))
}

/// The instructions of a block, a line each.
pub(crate) fn listing(block: &Block) -> Vec<String> {
    block.insns.iter().map(|i| format!("{:08X}  {:08X}  {}", i.pc, i.word, disassemble(i.pc, i.word))).collect()
}

/// The instructions of the block at `pc` and why it ended. All are listed: a branch may have left it, and
/// it may have ended sooner, where another block starts.
fn block_listing(console: &PlayStation, pc: u32, reason: ExitReason) -> Vec<String> {
    let block = decode_block(&console.bus, pc, |_| false);
    let mut lines = listing(&block);
    let at = format!("{:08X}", console.cpu.pc);
    lines.push(match reason {
        ExitReason::Next | ExitReason::Jumped => format!("(went on at {at})"),
        ExitReason::Interpret | ExitReason::Undone => format!("(left the instruction at {at} to the interpreter)"),
        ExitReason::Budget => format!("(stopped at {at}, as the next event is too near)"),
        ExitReason::Event => format!("(stopped at {at} for an event, an interrupt or changed code)"),
        ExitReason::Came => format!("(stopped for an event, then the interpreter came to {at})"),
        ExitReason::Skipped => "(skipped iterations of the loop there, in which the program waits)".to_owned(),
    });
    lines
}
