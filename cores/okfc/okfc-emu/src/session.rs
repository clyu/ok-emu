//! A session of OK-FC: `ok_run`'s, which every core's machine runs in, and what only this
//! console adds to it: stepping instructions, running to an address or a cycle, buttons held
//! on one controller, barcode cards.

use ok_run::Error;
use okfc_core::mapper::barcode::{self, BarcodeError};

use crate::movie::Barcode;
use crate::{BreakKind, Emulator, EngineKind, Outcome, RunOutcome, Stop};

/// An emulation session of OK-FC.
pub type Session = ok_run::Session<Emulator>;

/// Where [`SessionExt::run_until`] stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// The PC reaches this address (before the instruction there executes).
    Pc(u16),
    /// The CPU cycle counter reaches this value.
    Cycle(u64),
    /// The PPU frame counter reaches this value.
    Frame(u64),
    /// A breakpoint fires.
    Break,
}

/// Cycles below which `run_until(Cycle)` switches from whole frames to single instructions.
const FINE_STEP_CYCLES: u64 = 40_000;

/// What a session of OK-FC does besides what every core's does.
pub trait SessionExt {
    /// Switch the engine of the loaded ROM and of those loaded later.
    fn set_engine(&mut self, kind: EngineKind) -> Result<(), Error>;

    /// Hold `buttons` on controller `port` for `frames` frames (`None`: until changed).
    fn hold_buttons(&mut self, port: usize, buttons: u8, frames: Option<u64>);

    /// Pause and execute `n` instructions.
    fn step(&mut self, n: u64) -> Result<RunOutcome, Error>;

    /// Pause and run until `until` happens, a breakpoint fires or `max_frames` frames pass
    /// (then the result is [`RunOutcome::Frame`]).
    fn run_until(&mut self, until: Until, max_frames: u64) -> Result<RunOutcome, Error>;

    /// Swipe a barcode card past the reader of the Datach (mapper 157): `code` is its number,
    /// 13 (EAN-13) or 8 (EAN-8) digits, or 12 or 7, to which the check digit is added. The
    /// card reaches the reader when the next frame starts, which is where a movie being
    /// recorded stores it; a movie being played stops, since it did not swipe it. Returns the
    /// number with its check digit.
    fn swipe_barcode(&mut self, code: &str) -> Result<String, Error>;

    /// The card that [`SessionExt::swipe_barcode`] swipes when the next frame starts.
    fn pending_swipe(&self) -> Option<&str>;
}

/// Pause the session if `out` is a stop.
fn note_stop(session: &mut Session, out: &RunOutcome) {
    match out {
        RunOutcome::Break(b) => session.note_stop(&Outcome::Stopped(Stop::Break(b.clone()))),
        RunOutcome::Jammed => session.note_stop(&Outcome::Stopped(Stop::Jammed)),
        RunOutcome::MovieEnd => session.note_stop(&Outcome::MovieEnd),
        RunOutcome::Frame | RunOutcome::Stepped | RunOutcome::Reached => {}
    }
}

fn run_until_inner(s: &mut Session, until: Until, max_frames: u64, temp: Option<u32>) -> Result<RunOutcome, Error> {
    let mut frames = 0;
    loop {
        let emu = s.machine()?;
        match until {
            Until::Frame(f) if emu.nes.bus.ppu.frame >= f => return Ok(RunOutcome::Reached),
            Until::Cycle(c) => {
                let left = c.saturating_sub(emu.nes.cycles());
                if left == 0 {
                    return Ok(RunOutcome::Reached);
                }
                if left < FINE_STEP_CYCLES {
                    if let Some(end) = s.begin_frame()? {
                        return Ok(end.into());
                    }
                    let emu = s.machine()?;
                    while emu.nes.cycles() < c {
                        let out = emu.step(1);
                        if out != RunOutcome::Stepped {
                            note_stop(s, &out);
                            return Ok(out);
                        }
                    }
                    return Ok(RunOutcome::Reached);
                }
            }
            _ => {}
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
    fn set_engine(&mut self, kind: EngineKind) -> Result<(), Error> {
        self.config = kind;
        if let Some(emu) = &mut self.machine {
            emu.set_engine(kind).map_err(Error::machine)?;
        }
        Ok(())
    }

    fn hold_buttons(&mut self, port: usize, buttons: u8, frames: Option<u64>) {
        let mut input = [0; 2];
        input[port] = buttons;
        self.hold(port, input, frames);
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

    fn swipe_barcode(&mut self, code: &str) -> Result<String, Error> {
        if self.machine_ref()?.nes.bus.mapper.barcode_reader().is_none() {
            return Err(Error::Invalid(BarcodeError::NoReader.to_string()));
        }
        let code = barcode::complete(code).map_err(|e| Error::Invalid(e.to_string()))?;
        let card = Barcode::new(&code).expect("a completed number has 8 or 13 digits");
        self.post_event(card)?;
        Ok(code)
    }

    fn pending_swipe(&self) -> Option<&str> {
        self.pending_event().map(Barcode::as_str)
    }
}
