//! `okfc lockstep`: three consoles run the same input side by side, and the run stops at the
//! first frame in which they differ, telling which of them and in what. `--hash` compares
//! builds; this compares the ways one build can emulate, which must not differ:
//!
//! - `jit`: the JIT with the batched PPU, as the window runs;
//! - `interpreter`: the interpreter with the batched PPU, the reference for the JIT;
//! - `plain`: the interpreter with the PPU stepped dot by dot, the reference for the batching.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::bail;
use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::ppu::WIDTH;
use okfc_emu::movie::{FrameCommand, FrameInput, Movie, MovieHeader};
use okfc_jit::{Jit, JitConfig, lockstep};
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

/// The input of a run: a movie's, or pseudo-random input on controller 1.
enum Input {
    Movie(Vec<FrameInput>),
    Random,
}

impl Input {
    fn get(&self, frame: u64) -> Option<FrameInput> {
        match self {
            Input::Movie(frames) => usize::try_from(frame).ok().and_then(|i| frames.get(i)).copied(),
            // Held 8 frames at a time, long enough for games to act on.
            Input::Random => {
                let pad = ((frame / 8).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8;
                Some(FrameInput { pads: [pad, 0], ..FrameInput::default() })
            }
        }
    }
}

/// Perform the frame's console command, swipe its card and set its input, as movie playback
/// does.
fn begin_frame(nes: &mut Nes, input: FrameInput) {
    match input.command {
        FrameCommand::None => {}
        FrameCommand::Reset => nes.reset(),
        FrameCommand::PowerCycle => nes.power_on(),
    }
    if let Some(card) = input.swipe
        && let Err(e) = nes.swipe_barcode(card.as_str())
    {
        tracing::warn!("cannot swipe {}: {e}", card.as_str());
    }
    for (port, buttons) in input.pads.into_iter().enumerate() {
        nes.set_buttons(port, buttons);
    }
}

/// One of the consoles.
struct Console {
    nes: Nes,
    jit: Option<Jit>,
    /// The PPU steps dot by dot instead of drawing in batches.
    plain: bool,
}

impl Console {
    fn new(cart: &Cartridge, start: &[u8], jit: Option<Jit>, plain: bool) -> anyhow::Result<Self> {
        let mut nes = Nes::new(cart)?;
        nes.load_state(start)?;
        Ok(Self { nes, jit, plain })
    }

    fn run_frame(&mut self, input: FrameInput) {
        begin_frame(&mut self.nes, input);
        // Loading a state and powering on make a new PPU, which batches.
        self.nes.bus.ppu.fast_path = !self.plain;
        match &mut self.jit {
            Some(jit) => jit.run_frame(&mut self.nes),
            None => self.nes.run_frame(),
        }
    }

    /// Load `state` and catch the PPU up to the CPU. A batched PPU may stay behind after a
    /// frame, by another amount than a plain one, so states of the two only compare once
    /// caught up. Doing it on a copy keeps the running consoles as the window runs.
    fn load_synced(&mut self, state: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.nes.load_state(state)?;
        self.nes.bus.ppu.fast_path = !self.plain;
        self.nes.bus.sync_ppu();
        Ok(self.nes.save_state())
    }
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
        None => (Nes::new(&cart)?.save_state(), Input::Random),
    };
    let frames = opts.frames.unwrap_or(if opts.play.is_some() { u64::MAX } else { 3600 });
    let mut jit = Console::new(&cart, &start, Some(Jit::new(JitConfig::default())?), false)?;
    let mut interp = Console::new(&cart, &start, None, false)?;
    let mut plain = Console::new(&cart, &start, None, true)?;
    let mut synced = [Console::new(&cart, &start, None, false)?, Console::new(&cart, &start, None, true)?];
    let mut frame_start = start.clone();
    let t0 = Instant::now();
    let mut frame = 0;
    while frame < frames {
        let Some(frame_input) = input.get(frame) else { break };
        for console in [&mut jit, &mut interp, &mut plain] {
            console.run_frame(frame_input);
        }
        let state = interp.nes.save_state();
        let jit_differs = jit.nes.save_state() != state;
        let batched = synced[0].load_synced(&state)?;
        let ppu_differs = synced[1].load_synced(&plain.nes.save_state())? != batched;
        if jit_differs || ppu_differs {
            println!("frame {frame} (counted from 0) differs; values are the interpreter's, then the other's");
            // Written first, as finding the instruction can take long.
            match &opts.save_movie {
                Some(path) => {
                    let rest = (frame..frames).map_while(|f| input.get(f)).collect();
                    save_movie(path, &opts.rom, &cart, frame_start.clone(), rest)?;
                    println!("movie of the run from this frame on written to {}", path.display());
                }
                None => println!("(--save-movie <file> writes a movie of the run from this frame on)"),
            }
            if ppu_differs {
                println!("plain differs from interpreter (both with the PPU caught up):");
                print_differences(&synced[0].nes, &synced[1].nes)?;
            }
            if jit_differs {
                println!("jit differs from interpreter:");
                print_differences(&interp.nes, &jit.nes)?;
                println!("{}", locate_in_jit(&cart, &start, &frame_start, &input, frame)?);
            }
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
        let stats: Vec<_> = jit.stats().kept().map(|(name, count)| format!("{name}: {count}")).collect();
        println!("jit stats : {}", stats.join(", "));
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
    let header = MovieHeader {
        rom: rom.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        rom_sha1: cart.sha1_hex(),
        cheats: Vec::new(),
        emulator: format!("okfc {}", env!("CARGO_PKG_VERSION")),
    };
    Movie { header, state, frames }.write(path)?;
    Ok(())
}

/// Print the fields of the machine state and the pixels in which `b` differs from `a`.
fn print_differences(a: &Nes, b: &Nes) -> anyhow::Result<()> {
    let (va, vb) = (serde_json::to_value(a.state_contents())?, serde_json::to_value(b.state_contents())?);
    let mut lines = Vec::new();
    let mut count = diff_values(String::new(), &va, &vb, &mut lines);
    let (pa, pb) = (a.frame_buffer(), b.frame_buffer());
    let pixels = pa.iter().zip(pb).filter(|(x, y)| x != y).count();
    if let Some(i) = pa.iter().zip(pb).position(|(x, y)| x != y) {
        let (x, y) = (i % WIDTH, i / WIDTH);
        lines.push(format!("pixels: {pixels} differ, the first at ({x}, {y}): ${:03X} vs ${:03X}", pa[i], pb[i]));
        count += 1;
    }
    if count == 0 {
        lines.push("the picture being drawn (only its pixels differ)".to_owned());
    }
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

/// Find the instruction where the JIT departs from the interpreter in `frame`, which starts
/// in `frame_start`.
fn locate_in_jit(
    cart: &Cartridge,
    run_start: &[u8],
    frame_start: &[u8],
    input: &Input,
    frame: u64,
) -> anyhow::Result<String> {
    let no_chaining = || Jit::new(JitConfig { chaining: false, ..JitConfig::default() });
    let begin = |nes: &mut Nes, f: u64| begin_frame(nes, input.get(f).expect("frames run so far have input"));
    let at_frame_start = || -> anyhow::Result<Nes> {
        let mut nes = Nes::new(cart)?;
        nes.load_state(frame_start)?;
        begin(&mut nes, frame);
        Ok(nes)
    };
    // From the start of the frame, with all code compiled anew: quick, and enough unless the
    // code compiled before the frame matters.
    if let Err(detail) =
        lockstep::run_frame_compared(&mut at_frame_start()?, &mut at_frame_start()?, &mut no_chaining()?)
    {
        return Ok(detail);
    }
    // With the code compiled since the start of the run.
    let mut nes = Nes::new(cart)?;
    nes.load_state(run_start)?;
    let mut jit = no_chaining()?;
    for f in 0..frame {
        begin(&mut nes, f);
        jit.run_frame(&mut nes);
    }
    if nes.save_state() != frame_start {
        return Ok("the JIT without chaining differs from the interpreter before this frame".to_owned());
    }
    begin(&mut nes, frame);
    Ok(match lockstep::run_frame_compared(&mut at_frame_start()?, &mut nes, &mut jit) {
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
        let a = serde_json::json!({ "cpu": { "a": 1, "x": 2 }, "ram": ram(&[]), "oam": [0, 0] });
        let b = serde_json::json!({ "cpu": { "a": 1, "x": 3 }, "ram": ram(&[(0x42, 0x80)]), "oam": [0, 7] });
        let mut lines = Vec::new();
        assert_eq!(diff_values(String::new(), &a, &b, &mut lines), 3);
        assert_eq!(lines, ["cpu.x: 2 vs 3", "oam[1]: 0 vs 7", "ram[$0042]: 0 vs 128 ($80)"]);
        let many = serde_json::json!({ "ram": ram(&(0..40).map(|i| (i, 1)).collect::<Vec<_>>()) });
        let mut lines = Vec::new();
        assert_eq!(diff_values(String::new(), &serde_json::json!({ "ram": ram(&[]) }), &many, &mut lines), 40);
        assert_eq!(lines.len(), SHOWN);
    }
}
