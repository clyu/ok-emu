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
use ok_run::movie::MovieHeader;
use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;
use oksfc_core::io::buttons;
use oksfc_core::scope::{self, ScopeInput};
use oksfc_emu::movie::{FrameInput, Movie};
use oksfc_emu::{Emulator, SnesInput};
use oksfc_jit::{Jit, JitConfig, lockstep};
use serde_json::Value;

/// Options of a lockstep run.
#[derive(Debug, Clone)]
pub struct LockstepOptions {
    pub rom: PathBuf,
    pub play: Option<PathBuf>,
    /// Frames to run (`None`: 3600, or the whole movie).
    pub frames: Option<u64>,
    /// Where to write a movie of the run from the frame in which the consoles differ.
    pub save_movie: Option<PathBuf>,
}

/// Differences listed per pair of consoles; the rest are only counted.
const SHOWN: usize = 16;

/// The input of a run: a movie's, or pseudo-random input on controller 1, and on the Super
/// Scope in port 2 for a game played with it.
enum Input {
    Movie(Vec<FrameInput>),
    Random { scope: bool },
}

impl Input {
    fn get(&self, frame: u64) -> Option<FrameInput> {
        match *self {
            Input::Movie(ref frames) => usize::try_from(frame).ok().and_then(|i| frames.get(i)).copied(),
            // Held 8 frames at a time, long enough for games to act on; never two opposite
            // directions at once, which a d-pad cannot press.
            Input::Random { scope } => {
                let bits = (frame / 8).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut pad = (bits >> 48) as u16 & 0xFFF0;
                if pad & buttons::UP != 0 {
                    pad &= !buttons::DOWN;
                }
                if pad & buttons::LEFT != 0 {
                    pad &= !buttons::RIGHT;
                }
                // The gun aims at a line of the picture, or off it 1 time in 8, with Fire,
                // Cursor and Pause in any mix and the switch at turbo half the time.
                let scope = scope.then(|| {
                    let (x, y, held) = ((bits >> 8) as u8, (bits >> 16) as u8 % 224 + 1, (bits >> 24) as u8);
                    let aim = (held & 0xE0 != 0).then_some((x, y));
                    let all =
                        scope::buttons::FIRE | scope::buttons::CURSOR | scope::buttons::TURBO | scope::buttons::PAUSE;
                    ScopeInput { aim, buttons: held & all }
                });
                Some(FrameInput { input: SnesInput { pads: [pad, 0], scope }, ..FrameInput::default() })
            }
        }
    }
}

/// One of the consoles.
struct Console {
    snes: Snes,
    jit: Option<Jit>,
}

impl Console {
    fn new(cart: &Cartridge, start: &[u8], jit: Option<Jit>) -> anyhow::Result<Self> {
        let mut snes = Snes::new(cart, None)?;
        snes.load_state(start)?;
        Ok(Self { snes, jit })
    }

    fn run_frame(&mut self, cart: &Cartridge, input: FrameInput) -> anyhow::Result<()> {
        begin_frame(&mut self.snes, cart, input, self.jit.as_mut())?;
        match &mut self.jit {
            Some(jit) => jit.run_frame(&mut self.snes),
            None => self.snes.run_frame(),
        }
        Ok(())
    }
}

/// Perform the frame's console command and set its input, as movie playback does. A power
/// cycle discards what `jit` compiled for the console it replaces.
fn begin_frame(snes: &mut Snes, cart: &Cartridge, input: FrameInput, jit: Option<&mut Jit>) -> anyhow::Result<()> {
    match input.command {
        FrameCommand::None => {}
        FrameCommand::Reset => snes.reset(),
        FrameCommand::PowerCycle => {
            snes.power_cycle(cart)?;
            if let Some(jit) = jit {
                jit.flush();
            }
        }
    }
    snes.set_pads(input.input.pads);
    snes.set_scope(input.input.scope);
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
    let cart = crate::load_cart(&opts.rom)?;
    let (start, input) = match &opts.play {
        Some(path) => movie_start(&cart, path)?,
        None => {
            (Snes::new(&cart, None)?.save_state(), Input::Random { scope: scope::is_scope_game(&cart.header.title) })
        }
    };
    let frames = opts.frames.unwrap_or(if opts.play.is_some() { u64::MAX } else { 3600 });
    let mut jit = Console::new(&cart, &start, Some(Jit::new(JitConfig::default())?))?;
    let mut interp = Console::new(&cart, &start, None)?;
    let mut frame_start = start.clone();
    let t0 = Instant::now();
    let mut frame = 0;
    while frame < frames {
        let Some(frame_input) = input.get(frame) else { break };
        for console in [&mut jit, &mut interp] {
            console.run_frame(&cart, frame_input)?;
        }
        let state = interp.snes.save_state();
        if jit.snes.save_state() != state {
            println!("frame {frame} (counted from 0) differs; values are the interpreter's, then the other's");
            // Written first, as finding the block can take long.
            match &opts.save_movie {
                Some(path) => {
                    let rest = (frame..frames).map_while(|f| input.get(f)).collect();
                    save_movie(path, &opts.rom, &cart, frame_start.clone(), rest)?;
                    println!("movie of the run from this frame on written to {}", path.display());
                }
                None => println!("(--save-movie <file> writes a movie of the run from this frame on)"),
            }
            println!("jit differs from interpreter:");
            print_differences(&interp.snes, &jit.snes)?;
            println!("{}", locate_in_jit(&cart, &start, &frame_start, &input, frame)?);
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
            "jit stats : blocks_compiled: {}, code_bytes: {}, dispatches: {}, interpreted: {}, skipped: {}, \
             links: {}, fastmem_faults: {}, self_modified: {}, flushes: {}",
            s.blocks_compiled,
            s.code_bytes,
            s.dispatches,
            s.interpreted,
            s.skipped,
            s.links,
            s.fastmem_faults,
            s.self_modified,
            s.flushes
        );
        let g = s.gsu;
        if g.runs > 0 {
            println!(
                "gsu jit   : blocks_compiled: {}, code_bytes: {}, runs: {}, entries_failed: {}, declined: {}, links: {}, \
                 flushes: {}",
                g.blocks_compiled, g.code_bytes, g.runs, g.entries_failed, g.declined, g.links, g.flushes
            );
        }
        let a = s.sa1;
        if a.runs > 0 {
            println!(
                "sa1 jit   : blocks_compiled: {}, code_bytes: {}, runs: {}, links: {}, self_modified: {}, flushes: {}, \
                 remaps: {}",
                a.blocks_compiled, a.code_bytes, a.runs, a.links, a.self_modified, a.flushes, a.remaps
            );
        }
        let c = s.cx4;
        if c.runs > 0 {
            println!(
                "cx4 jit   : pages_compiled: {}, code_bytes: {}, runs: {}, declined: {}, flushes: {}",
                c.pages_compiled, c.code_bytes, c.runs, c.declined, c.flushes
            );
        }
    }
    Ok(())
}

/// The start state and input of the movie in `path`.
fn movie_start(cart: &Cartridge, path: &Path) -> anyhow::Result<(Vec<u8>, Input)> {
    let movie = Movie::read(path)?;
    if movie.header.rom_sha1 != cart.sha1_hex() {
        bail!(
            "{} was recorded with another ROM ({}, SHA-1 {})",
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
fn save_movie(
    path: &Path,
    rom: &Path,
    cart: &Cartridge,
    state: Vec<u8>,
    frames: Vec<FrameInput>,
) -> anyhow::Result<()> {
    let name = rom.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let header = MovieHeader::new::<Emulator>(name, cart.sha1_hex(), Vec::new());
    Movie { header, state, frames }.write(path)?;
    Ok(())
}

/// Print the fields of the machine state in which `b` differs from `a`, and the pixels of
/// their pictures.
fn print_differences(a: &Snes, b: &Snes) -> anyhow::Result<()> {
    let (va, vb) = (serde_json::to_value(a.state_contents())?, serde_json::to_value(b.state_contents())?);
    let mut lines = Vec::new();
    let count = diff_values(String::new(), &va, &vb, &mut lines);
    for line in &lines {
        println!("  {line}");
    }
    if count > lines.len() {
        println!("  and {} more", count - lines.len());
    }
    Ok(())
}

/// Collect the leaves in which `b` differs from `a` as `path: a vs b` lines (up to [`SHOWN`]
/// of them); returns how many differ in all. Indexes into long arrays, such as RAM, are hex.
fn diff_values(path: String, a: &Value, b: &Value, lines: &mut Vec<String>) -> usize {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) if x.keys().eq(y.keys()) => x
            .iter()
            .zip(y.values())
            .map(|((key, x), y)| {
                let path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                diff_values(path, x, y, lines)
            })
            .sum(),
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            let hex = x.len() > 256;
            x.iter()
                .zip(y)
                .enumerate()
                .map(|(i, (x, y))| {
                    let path = if hex { format!("{path}[${i:04X}]") } else { format!("{path}[{i}]") };
                    diff_values(path, x, y, lines)
                })
                .sum()
        }
        _ if a == b => 0,
        _ => {
            if lines.len() < SHOWN {
                lines.push(format!("{path}: {} vs {}", show(a), show(b)));
            }
            1
        }
    }
}

/// A leaf value: numbers also in hex, anything else as (shortened) JSON.
fn show(v: &Value) -> String {
    match v.as_u64() {
        Some(n) if n >= 10 => format!("{n} (${n:X})"),
        _ => {
            let s = v.to_string();
            if s.chars().count() > 80 { format!("{}...", s.chars().take(80).collect::<String>()) } else { s }
        }
    }
}

/// Find the block of compiled code after which the JIT departs from the interpreter in
/// `frame`, which starts in `frame_start`.
fn locate_in_jit(
    cart: &Cartridge,
    run_start: &[u8],
    frame_start: &[u8],
    input: &Input,
    frame: u64,
) -> anyhow::Result<String> {
    let unlinked = |eager| Jit::new(JitConfig { linking: false, eager });
    let at_frame_start = || -> anyhow::Result<Snes> {
        let mut snes = Snes::new(cart, None)?;
        snes.load_state(frame_start)?;
        begin_frame(&mut snes, cart, input.get(frame).expect("frames run so far have input"), None)?;
        Ok(snes)
    };
    // From the start of the frame, with all code compiled anew, the first time it runs, as the
    // frame may run it but once: quick, and enough unless the code compiled before the frame
    // matters.
    let mut jit = unlinked(true)?;
    if let Err(detail) = lockstep::run_frame_compared(&mut at_frame_start()?, &mut at_frame_start()?, &mut jit) {
        return Ok(detail);
    }
    // With the code compiled since the start of the run.
    let mut console = Console::new(cart, run_start, Some(unlinked(false)?))?;
    for f in 0..frame {
        console.run_frame(cart, input.get(f).expect("frames run so far have input"))?;
    }
    if console.snes.save_state() != frame_start {
        return Ok("the JIT without links differs from the interpreter before this frame".to_owned());
    }
    let mut jit = console.jit.take().expect("the console has a JIT");
    begin_frame(&mut console.snes, cart, input.get(frame).expect("frames run so far have input"), Some(&mut jit))?;
    Ok(match lockstep::run_frame_compared(&mut at_frame_start()?, &mut console.snes, &mut jit) {
        Err(detail) => format!("with the code compiled since the start of the run, {detail}"),
        Ok(()) => lockstep::NOT_FOUND.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Differences are named by their path (fields in alphabetical order, as serde_json keeps
    /// them), with hex indexes into long arrays such as RAM, and counted beyond those shown.
    #[test]
    fn differences_are_named_by_path() {
        let ram = |changes: &[(usize, u8)]| {
            let mut ram = vec![0u8; 0x800];
            for &(i, v) in changes {
                ram[i] = v;
            }
            ram
        };
        let a = serde_json::json!({ "cpu": { "a": 1, "x": 2 }, "wram": ram(&[]), "oam": [0, 0] });
        let b = serde_json::json!({ "cpu": { "a": 1, "x": 3 }, "wram": ram(&[(0x42, 0x80)]), "oam": [0, 7] });
        let mut lines = Vec::new();
        assert_eq!(diff_values(String::new(), &a, &b, &mut lines), 3);
        assert_eq!(lines, ["cpu.x: 2 vs 3", "oam[1]: 0 vs 7", "wram[$0042]: 0 vs 128 ($80)"]);
        let many = serde_json::json!({ "wram": ram(&(0..40).map(|i| (i, 1)).collect::<Vec<_>>()) });
        let mut lines = Vec::new();
        assert_eq!(diff_values(String::new(), &serde_json::json!({ "wram": ram(&[]) }), &many, &mut lines), 40);
        assert_eq!(lines.len(), SHOWN);
    }

    /// Random input never presses opposite directions together.
    #[test]
    fn random_input_presses_what_a_pad_can() {
        for frame in (0..8000).step_by(8) {
            let pad = Input::Random { scope: false }.get(frame).unwrap().input.pads[0];
            assert_ne!(pad & (buttons::UP | buttons::DOWN), buttons::UP | buttons::DOWN);
            assert_ne!(pad & (buttons::LEFT | buttons::RIGHT), buttons::LEFT | buttons::RIGHT);
            assert_eq!(pad & 0x000F, 0, "the low bits are the controller's signature");
        }
    }
}
