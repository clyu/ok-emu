//! Locating where the JIT departs from the interpreter. Comparing whole frames tells that the
//! two engines differ; comparing after every dispatcher slice of a JIT without chaining tells
//! which instruction made them differ. Used by the differential tests and `ok-emu lockstep`.

use okfc_core::Nes;

use crate::{Jit, JitStats};

/// What a frame that differed means when [`run_frame_compared`] finds no difference in it.
pub const NOT_FOUND: &str = "no divergence of the CPU, RAM or board without chaining: the bug is chaining-specific, \
                             or in state compared only at frame ends (PPU, APU, PRG-RAM)";

/// Run a frame on `reference` with the interpreter and on `nes` with `jit`, from the same
/// state and input, comparing the CPU, the cycle count, RAM and the board after every
/// dispatcher slice. Returns a description of the first difference, with the interpreter's
/// trace of the slice.
///
/// `jit` must run without chaining: only then does it count the instructions of compiled code
/// exactly, which tells how far to step the interpreter.
pub fn run_frame_compared(reference: &mut Nes, nes: &mut Nes, jit: &mut Jit) -> Result<(), String> {
    let executed = |s: JitStats| s.interpreted + s.compiled_insns + s.skipped_insns;
    let mut done = executed(jit.stats());
    reference.bus.frame_done = false;
    nes.bus.frame_done = false;
    while !nes.bus.frame_done {
        let before_cpu = nes.cpu;
        let before = reference.trace_line();
        jit.step(nes);
        let now = executed(jit.stats());
        let mut trace = vec![before];
        for _ in done..now {
            reference.step();
            trace.push(reference.trace_line());
        }
        done = now;
        // What the PPU and time drive on a board runs lazily, and the trace has brought only one of the
        // PPUs up to now.
        reference.bus.catch_up();
        nes.bus.catch_up();
        let ram_diff = (0..0x800u16).find(|&a| reference.bus.peek(a) != nes.bus.peek(a));
        let (board_ref, board_jit) = (reference.bus.mapper.snapshot(), nes.bus.mapper.snapshot());
        if reference.cpu != nes.cpu
            || reference.cycles() != nes.cycles()
            || ram_diff.is_some()
            || board_ref != board_jit
        {
            return Err(format!(
                "first divergence after a slice starting at {before_cpu:?}\ninterpreter trace:\n{}\n\
                 jit cpu: {:?} cycles={}\nRAM diff at {ram_diff:04X?}\n{:?}\n\
                 board (interpreter): {board_ref:?}\nboard (jit): {board_jit:?}",
                trace.join("\n"),
                nes.cpu,
                nes.cycles(),
                jit.stats()
            ));
        }
    }
    Ok(())
}
