//! A session of OK-SFC: `ok_run`'s, which every core's machine runs in, and what only this
//! console adds to it: stepping instructions of the S-CPU or the SA-1, running to an address
//! of either or a frame, buttons held on one controller, the Super Scope held in port 2.

use ok_run::{Error, Outcome};
use oksfc_core::scope::{ScopeInput, buttons};

use crate::{BreakKind, Emulator, EngineKind, Processor, RunOutcome, SnesInput, Stop};

/// The slots of [`ok_run::Session::hold`] of the Super Scope, plugged in, aimed and with its
/// switch set, and of its buttons, which may be let go first; those of the controllers are
/// their ports, 0 and 1.
pub const SCOPE_SLOTS: [usize; 2] = [2, 3];

/// An emulation session of OK-SFC.
pub type Session = ok_run::Session<Emulator>;

/// Where [`SessionExt::run_until`] stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// The processor's next instruction is at this address (24 bits, of its space).
    Pc(Processor, u32),
    /// The frame counter reaches this value.
    Frame(u64),
    /// A breakpoint stops it.
    Break,
}

/// What a session of OK-SFC does besides what every core's does.
pub trait SessionExt {
    /// Switch the engine of the ROM loaded and of those loaded later.
    fn set_engine(&mut self, kind: EngineKind) -> Result<(), Error>;

    /// Hold `buttons` on controller `port` for `frames` frames (`None`: until changed).
    fn hold_buttons(&mut self, port: usize, buttons: u16, frames: Option<u64>);

    /// Plug the Super Scope into port 2, aimed and with its switch set as `scope` has them
    /// until changed, and hold its buttons for `frames` frames (`None`: until changed); with
    /// `None`, let go of it, which leaves port 2 to the window's choice.
    fn hold_scope(&mut self, scope: Option<ScopeInput>, frames: Option<u64>);

    /// Pause and run `n` instructions.
    fn step(&mut self, n: u64) -> Result<RunOutcome, Error>;

    /// Pause and run `n` instructions of the SA-1 ([`Emulator::step_sa1`]).
    fn step_sa1(&mut self, n: u64) -> Result<RunOutcome, Error>;

    /// Pause and run until `until` happens, a breakpoint stops it or `max_frames` frames have
    /// passed (then the result is [`RunOutcome::Frame`]). The SA-1 reaches an address as it
    /// meets an exec breakpoint ([`Emulator::add_breakpoint`]), and stays there.
    fn run_until(&mut self, until: Until, max_frames: u64) -> Result<RunOutcome, Error>;
}

/// Pause the session if `out` is a stop.
fn note_stop(session: &mut Session, out: &RunOutcome) {
    match out {
        RunOutcome::Break(b) => session.note_stop(&Outcome::Stopped(Stop::Break(b.clone()))),
        RunOutcome::MovieEnd => session.note_stop(&Outcome::MovieEnd),
        RunOutcome::Frame
        | RunOutcome::Stepped
        | RunOutcome::Sa1Stepped { .. }
        | RunOutcome::Reached
        | RunOutcome::Sa1Reached { .. } => {}
    }
}

fn run_until_inner(s: &mut Session, until: Until, max_frames: u64, temp: Option<u32>) -> Result<RunOutcome, Error> {
    let mut frames = 0;
    loop {
        if let Until::Frame(f) = until
            && s.machine()?.snes.bus.frame >= f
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
                return Ok(match b.processor {
                    Processor::Cpu => RunOutcome::Reached,
                    Processor::Sa1 => RunOutcome::Sa1Reached { ran_on: b.ran_on },
                });
            }
            Outcome::Frame => {}
            other => return Ok(other.into()),
        }
    }
}

impl SessionExt for Session {
    fn set_engine(&mut self, kind: EngineKind) -> Result<(), Error> {
        self.config.engine = kind;
        if let Some(emu) = &mut self.machine {
            emu.set_engine(kind);
        }
        Ok(())
    }

    fn hold_buttons(&mut self, port: usize, buttons: u16, frames: Option<u64>) {
        let mut input = SnesInput::default();
        input.pads[port] = buttons;
        self.hold(port, input, frames);
    }

    fn hold_scope(&mut self, scope: Option<ScopeInput>, frames: Option<u64>) {
        let held = |scope| SnesInput { pads: [0; 2], scope };
        let (plugged, pressed) = match scope {
            None => (None, None),
            Some(ScopeInput { aim, buttons }) => {
                let pressed = buttons & !buttons::TURBO;
                let plugged = ScopeInput { aim, buttons: buttons & buttons::TURBO };
                (Some(plugged), (pressed != 0).then_some(ScopeInput { aim: None, buttons: pressed }))
            }
        };
        self.hold(SCOPE_SLOTS[0], held(plugged), None);
        self.hold(SCOPE_SLOTS[1], held(pressed), frames);
    }

    fn step(&mut self, n: u64) -> Result<RunOutcome, Error> {
        self.paused = true;
        if let Some(end) = self.begin_frame()? {
            return Ok(end.into());
        }
        self.apply_input();
        let out = self.machine()?.step(n);
        note_stop(self, &out);
        Ok(out)
    }

    fn step_sa1(&mut self, n: u64) -> Result<RunOutcome, Error> {
        self.machine()?.need_sa1().map_err(Error::machine)?;
        self.paused = true;
        if let Some(end) = self.begin_frame()? {
            return Ok(end.into());
        }
        self.apply_input();
        let out = self.machine()?.step_sa1(n).map_err(Error::machine)?;
        note_stop(self, &out);
        Ok(out)
    }

    fn run_until(&mut self, until: Until, max_frames: u64) -> Result<RunOutcome, Error> {
        self.paused = true;
        let temp = match until {
            Until::Pc(processor, pc) => {
                Some(self.machine()?.add_breakpoint(processor, BreakKind::Exec, pc, pc, None).map_err(Error::machine)?)
            }
            _ => None,
        };
        let result = run_until_inner(self, until, max_frames, temp);
        if let (Some(id), Some(emu)) = (temp, self.machine.as_mut()) {
            emu.remove_breakpoint(id).map_err(Error::machine)?;
        }
        result
    }
}
