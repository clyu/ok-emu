//! A session of OK-PS: `ok_run`'s, which every core's machine runs in, and what only this console
//! adds to it: stepping instructions, running to an address or a frame, and buttons held on one
//! controller.

use ok_run::{Error, Outcome};
use okps_core::pad::PadInput;

use crate::machine::Pads;
use crate::{BreakKind, Emulator, EngineKind, RunOutcome, Stop};

/// An emulation session of OK-PS.
pub type Session = ok_run::Session<Emulator>;

/// Where [`SessionExt::run_until`] stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// The processor's next instruction is at this address.
    Pc(u32),
    /// The frame counter reaches this value.
    Frame(u64),
    /// A breakpoint stops it.
    Break,
}

/// What a session of OK-PS does besides what every core's does.
pub trait SessionExt {
    /// Switch the engine of the ROM loaded and of those loaded later.
    fn set_engine(&mut self, kind: EngineKind);

    /// Holds `input` on controller `port` for `frames` frames (`None`: until changed).
    fn hold_pad(&mut self, port: usize, input: PadInput, frames: Option<u64>);

    /// Pause and run `n` instructions.
    fn step(&mut self, n: u64) -> Result<RunOutcome, Error>;

    /// Pause and run until `until` happens, a breakpoint stops it or `max_frames` frames have
    /// passed (then the result is [`RunOutcome::Frame`]).
    fn run_until(&mut self, until: Until, max_frames: u64) -> Result<RunOutcome, Error>;
}

fn run_until_inner(s: &mut Session, until: Until, max_frames: u64, temp: Option<u32>) -> Result<RunOutcome, Error> {
    let mut frames = 0;
    loop {
        if let Until::Frame(f) = until
            && s.machine()?.ps.bus.gpu.frames >= f
        {
            return Ok(RunOutcome::Reached);
        }
        if frames == max_frames {
            return Ok(RunOutcome::Frame);
        }
        frames += 1;
        match s.run_frame()? {
            Outcome::Stopped(Stop::Break(b)) if Some(b.breakpoint) == temp => {
                s.last_stop = None;
                return Ok(RunOutcome::Reached);
            }
            Outcome::Frame => {}
            other => return Ok(other.into()),
        }
    }
}

impl SessionExt for Session {
    fn set_engine(&mut self, kind: EngineKind) {
        self.config.engine = kind;
        if let Some(emu) = &mut self.machine {
            emu.set_engine(kind);
        }
    }

    fn hold_pad(&mut self, port: usize, input: PadInput, frames: Option<u64>) {
        let mut pads = Pads::default();
        pads.0[port] = input;
        self.hold(port, pads, frames);
    }

    fn step(&mut self, n: u64) -> Result<RunOutcome, Error> {
        self.paused = true;
        if let Some(end) = self.begin_frame()? {
            return Ok(end.into());
        }
        self.apply_input();
        let out = self.machine()?.step(n);
        if let RunOutcome::Break(b) = &out {
            self.note_stop(&Outcome::Stopped(Stop::Break(b.clone())));
        }
        Ok(out)
    }

    fn run_until(&mut self, until: Until, max_frames: u64) -> Result<RunOutcome, Error> {
        self.paused = true;
        let temp = match until {
            Until::Pc(pc) => {
                Some(self.machine()?.add_breakpoint(BreakKind::Exec, pc, pc, None).map_err(Error::machine)?)
            }
            _ => None,
        };
        let result = run_until_inner(self, until, max_frames, temp);
        if let (Some(id), Some(emu)) = (temp, self.machine.as_mut()) {
            emu.remove_breakpoint(id);
        }
        result
    }
}
