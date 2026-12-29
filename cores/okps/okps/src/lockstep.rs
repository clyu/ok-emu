//! `ok-emu lockstep`: consoles run the same input side by side, and the run stops at the first
//! frame in which they differ, telling which of them and in what. `--hash` compares builds;
//! this compares the ways one build can emulate, which must not differ:
//!
//! - `jit`: the JIT, as the window runs;
//! - `interpreter`: the interpreter, the reference for the JIT.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::bail;
use ok_api::FrameCommand;
use ok_debug::Differences;
use ok_run::movie::MovieHeader;
use okps_core::pad::{PadInput, button};
use okps_core::system::{PlayStation, Setup};
use okps_emu::machine::{DriveEvent, Pads};
use okps_emu::movie::{FrameInput, Movie};
use okps_emu::{Config, Emulator, loading};
use okps_jit::{Jit, JitConfig, lockstep};

use crate::cli::sha1_hex;

/// Options of a lockstep run.
#[derive(Debug, Clone)]
pub struct LockstepOptions {
    pub rom: PathBuf,
    /// The console, besides its engine.
    pub config: Config,
    pub play: Option<PathBuf>,
    /// Frames to run (`None`: 3600, or the whole movie).
    pub frames: Option<u64>,
    /// Where to write a movie of the run from the frame in which the consoles differ.
    pub save_movie: Option<PathBuf>,
}

/// The input of a run: a movie's, or pseudo-random input on controller 1.
enum Input {
    Movie(Vec<FrameInput>),
    Random,
}

impl Input {
    fn get(&self, frame: u64) -> Option<FrameInput> {
        match *self {
            Input::Movie(ref frames) => usize::try_from(frame).ok().and_then(|i| frames.get(i)).copied(),
            // Held 8 frames at a time, long enough for games to act on; never two opposite
            // directions at once, which a d-pad cannot press.
            Input::Random => {
                let random = (frame / 8).wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes();
                let mut buttons = u32::from(u16::from_be_bytes([random[0], random[1]]));
                if buttons & button::UP != 0 {
                    buttons &= !button::DOWN;
                }
                if buttons & button::LEFT != 0 {
                    buttons &= !button::RIGHT;
                }
                let sticks = [random[2], random[3], random[4], random[5]];
                Some(FrameInput {
                    input: Pads([PadInput { buttons, sticks }, PadInput::default()]),
                    ..FrameInput::default()
                })
            }
        }
    }
}

/// One of the consoles.
struct Console {
    ps: PlayStation,
    jit: Option<Jit>,
}

impl Console {
    fn new(setup: &Setup, start: &[u8], jit: Option<Jit>) -> anyhow::Result<Self> {
        let mut ps = PlayStation::new(setup.clone())?;
        ps.load_state(start)?;
        Ok(Self { ps, jit })
    }

    fn run_frame(&mut self, input: FrameInput) -> anyhow::Result<()> {
        begin_frame(&mut self.ps, input, self.jit.as_mut())?;
        match &mut self.jit {
            Some(jit) => jit.run_frame(&mut self.ps),
            None => self.ps.run_frame(),
        }
        // Nobody listens.
        self.ps.bus.spu.samples.clear();
        Ok(())
    }
}

/// Perform the frame's console command, do what it does to the drive and set its input, as movie
/// playback does. Starting the console again discards what `jit` compiled.
fn begin_frame(ps: &mut PlayStation, input: FrameInput, jit: Option<&mut Jit>) -> anyhow::Result<()> {
    match input.command {
        FrameCommand::None => {}
        FrameCommand::Reset => ps.reset()?,
        FrameCommand::PowerCycle => ps.power_cycle()?,
    }
    if let (Some(jit), false) = (jit, input.command == FrameCommand::None) {
        jit.flush();
    }
    match input.event {
        None => {}
        Some(DriveEvent::Open) => ps.open_drive(),
        Some(DriveEvent::Next) => ps.close_drive(ps.next_disc()),
        Some(DriveEvent::Insert(n)) => ps.close_drive(Some(n.into())),
    }
    for (pad, held) in ps.bus.controllers.pads.iter_mut().zip(input.input.0) {
        pad.hold(held);
    }
    Ok(())
}

/// Run the consoles and report the first frame in which they differ.
pub fn run(opts: &LockstepOptions) -> anyhow::Result<()> {
    if !Jit::supported() {
        bail!("the JIT is not supported on this platform, so there is nothing to compare");
    }
    if opts.frames == Some(0) {
        bail!("--frames must be at least 1");
    }
    let setup = loading::setup(&opts.rom, &opts.config)?;
    let console = PlayStation::new(setup.clone())?;
    let sha1 = sha1_hex(&console.sha1);
    let (start, input) = match &opts.play {
        Some(path) => movie_start(&sha1, path)?,
        None => (console.save_state(), Input::Random),
    };
    let frames = opts.frames.unwrap_or(if opts.play.is_some() { u64::MAX } else { 3600 });
    let mut jit = Console::new(&setup, &start, Some(Jit::new(JitConfig::default())?))?;
    let mut interp = Console::new(&setup, &start, None)?;
    let mut frame_start = start.clone();
    let t0 = Instant::now();
    let mut frame = 0;
    while frame < frames {
        let Some(frame_input) = input.get(frame) else { break };
        for console in [&mut jit, &mut interp] {
            console.run_frame(frame_input)?;
        }
        let state = interp.ps.save_state();
        if jit.ps.save_state() != state {
            println!("frame {frame} (counted from 0) differs; values are the interpreter's, then the other's");
            // Written first, as finding the block can take long.
            match &opts.save_movie {
                Some(path) => {
                    let rest = (frame..frames).map_while(|f| input.get(f)).collect();
                    save_movie(path, &opts.rom, sha1, frame_start.clone(), rest)?;
                    println!(
                        "movie of the run from this frame on written to {} (it starts with nothing compiled: a \
                         difference that takes code compiled earlier may not show in it)",
                        path.display()
                    );
                }
                None => println!("(--save-movie <file> writes a movie of the run from this frame on)"),
            }
            println!("jit differs from interpreter:");
            println!("{}", Differences::between(&interp.ps.state_contents(), &jit.ps.state_contents())?);
            println!("{}", locate_in_jit(&setup, &start, &frame_start, &input, frame)?);
            bail!("the consoles differ in frame {frame}");
        }
        frame_start = state;
        frame += 1;
    }
    if frame == 0 {
        bail!("the movie has no frames");
    }
    let secs = t0.elapsed().as_secs_f64();
    println!("frames    : {frame} alike in {secs:.3} s ({:.1} fps)", frame as f64 / secs);
    if let Some(jit) = &jit.jit {
        let s = jit.stats();
        println!(
            "jit stats : blocks_compiled: {}, stopping_blocks: {}, code_bytes: {}, dispatches: {}, interpreted: {}, \
             skipped: {}, links: {}, fastmem_faults: {}, self_modified: {}, moved: {}, evicted: {}, flushes: {}",
            s.blocks_compiled,
            s.stopping_blocks,
            s.code_bytes,
            s.dispatches,
            s.interpreted,
            s.skipped,
            s.links,
            s.fastmem_faults,
            s.self_modified,
            s.moved,
            s.evicted,
            s.flushes
        );
    }
    Ok(())
}

/// The start state and input of the movie in `path`.
fn movie_start(sha1: &str, path: &Path) -> anyhow::Result<(Vec<u8>, Input)> {
    let movie = Movie::read(path)?;
    if movie.header.rom_sha1 != sha1 {
        bail!(
            "{} was recorded with another game ({}, SHA-1 {})",
            path.display(),
            movie.header.rom,
            movie.header.rom_sha1
        );
    }
    if !movie.header.cheats.is_empty() {
        // The consoles still run alike; the game only goes otherwise than it was recorded.
        tracing::warn!(
            "{} was recorded with the cheats {:?}, which are not applied here",
            path.display(),
            movie.header.cheats
        );
    }
    Ok((movie.state, Input::Movie(movie.frames)))
}

/// Write a movie that starts from `state` and plays `frames`. The consoles ran without cheats,
/// so it lists none.
fn save_movie(path: &Path, rom: &Path, sha1: String, state: Vec<u8>, frames: Vec<FrameInput>) -> anyhow::Result<()> {
    let name = rom.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let header = MovieHeader::new::<Emulator>(name, sha1, Vec::new());
    Movie { header, state, frames }.write(path)?;
    Ok(())
}

/// Find the block of compiled code after which the JIT departs from the interpreter in
/// `frame`, which starts in `frame_start`.
fn locate_in_jit(
    setup: &Setup,
    run_start: &[u8],
    frame_start: &[u8],
    input: &Input,
    frame: u64,
) -> anyhow::Result<String> {
    let unlinked = |eager| Jit::new(JitConfig { linking: false, eager, ..JitConfig::default() });
    let at_frame_start = || -> anyhow::Result<PlayStation> {
        let mut ps = PlayStation::new(setup.clone())?;
        ps.load_state(frame_start)?;
        begin_frame(&mut ps, input.get(frame).expect("frames run so far have input"), None)?;
        Ok(ps)
    };
    // From the start of the frame, with all code compiled anew, the first time it runs, as the
    // frame may run it but once: quick, and enough unless the code compiled before the frame
    // matters. The RAM is compared only if the registers do not tell, as it takes long.
    for memory in [false, true] {
        let mut jit = unlinked(true)?;
        if let Err(detail) =
            lockstep::run_frame_compared(&mut at_frame_start()?, &mut at_frame_start()?, &mut jit, memory)
        {
            return Ok(detail);
        }
    }
    // With the code compiled since the start of the run.
    let mut console = Console::new(setup, run_start, Some(unlinked(false)?))?;
    for f in 0..frame {
        console.run_frame(input.get(f).expect("frames run so far have input"))?;
    }
    if console.ps.save_state() != frame_start {
        return Ok("the JIT without links differs from the interpreter before this frame".to_owned());
    }
    let mut jit = console.jit.take().expect("the console has a JIT");
    begin_frame(&mut console.ps, input.get(frame).expect("frames run so far have input"), Some(&mut jit))?;
    Ok(match lockstep::run_frame_compared(&mut at_frame_start()?, &mut console.ps, &mut jit, true) {
        Err(detail) => format!("with the code compiled since the start of the run, {detail}"),
        Ok(()) => lockstep::NOT_FOUND.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random input never presses opposite directions together.
    #[test]
    fn random_input_presses_what_a_pad_can() {
        for frame in (0..8000).step_by(8) {
            let pad = Input::Random.get(frame).unwrap().input.0[0].buttons;
            assert_ne!(pad & (button::UP | button::DOWN), button::UP | button::DOWN);
            assert_ne!(pad & (button::LEFT | button::RIGHT), button::LEFT | button::RIGHT);
            assert_eq!(pad & button::ANALOG, 0);
        }
    }
}
