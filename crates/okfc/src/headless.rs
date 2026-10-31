//! Headless runner: run a ROM for a number of frames without a window, optionally scripting
//! controller input and dumping a screenshot and the audio.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

use anyhow::{Context, bail};
use okfc_core::Nes;
use okfc_core::input::buttons;
use okfc_core::palette::{self, PaletteParams};
use okfc_emu::media::{WavWriter, frame_to_png};

use crate::Engine;

/// A button held on controller 1 for a range of frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    pub buttons: u8,
    pub first: u64,
    pub last: u64,
}

/// Parse `BUTTONS@FRAME[-FRAME]`, e.g. `start@60`, `a+right@100-160`.
pub fn parse_press(s: &str) -> Result<Press, String> {
    let (names, frames) = s.split_once('@').ok_or_else(|| format!("expected BUTTONS@FRAME[-FRAME], got '{s}'"))?;
    let mut mask = 0u8;
    for name in names.split('+') {
        mask |= match name.trim().to_ascii_lowercase().as_str() {
            "a" => buttons::A,
            "b" => buttons::B,
            "select" => buttons::SELECT,
            "start" => buttons::START,
            "up" => buttons::UP,
            "down" => buttons::DOWN,
            "left" => buttons::LEFT,
            "right" => buttons::RIGHT,
            other => return Err(format!("unknown button '{other}'")),
        };
    }
    let parse = |v: &str| v.trim().parse::<u64>().map_err(|e| format!("bad frame number '{v}': {e}"));
    let (first, last) = match frames.split_once('-') {
        Some((a, b)) => (parse(a)?, parse(b)?),
        None => {
            let f = parse(frames)?;
            // A single frame number means a short tap.
            (f, f + 4)
        }
    };
    if last < first {
        return Err(format!("frame range {first}-{last} is reversed"));
    }
    Ok(Press { buttons: mask, first, last })
}

/// Options for a headless run.
#[derive(Debug, Clone)]
pub struct HeadlessOptions {
    pub frames: u64,
    pub screenshot: Option<PathBuf>,
    pub wav: Option<PathBuf>,
    pub presses: Vec<Press>,
}

/// Run `nes` for the requested number of frames.
pub fn run(nes: &mut Nes, engine: &mut Engine, opts: &HeadlessOptions) -> anyhow::Result<()> {
    if opts.frames == 0 {
        bail!("--frames must be at least 1");
    }
    let mut wav = match &opts.wav {
        Some(path) => {
            let f = File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
            Some(WavWriter::new(BufWriter::new(f), nes.bus.apu.sample_rate())?)
        }
        None => None,
    };
    nes.take_audio();
    let t0 = std::time::Instant::now();
    for frame in 0..opts.frames {
        let held = opts.presses.iter().filter(|p| (p.first..=p.last).contains(&frame)).fold(0, |m, p| m | p.buttons);
        nes.set_buttons(0, held);
        engine.run_frame(nes);
        let audio = nes.take_audio();
        if let Some(w) = wav.as_mut() {
            w.write(&audio)?;
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    tracing::info!(frames = opts.frames, secs = format_args!("{secs:.3}"), "headless run finished");

    if let Some(w) = wav {
        w.finish()?;
    }
    if let Some(path) = &opts.screenshot {
        let pal = palette::generate(&PaletteParams::default());
        let png = frame_to_png(nes.frame_buffer(), &pal)?;
        std::fs::write(path, png).with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_syntax() {
        assert_eq!(parse_press("start@60"), Ok(Press { buttons: buttons::START, first: 60, last: 64 }));
        assert_eq!(
            parse_press("A+Right@10-20"),
            Ok(Press { buttons: buttons::A | buttons::RIGHT, first: 10, last: 20 })
        );
        assert!(parse_press("start").is_err());
        assert!(parse_press("x@1").is_err());
        assert!(parse_press("a@5-1").is_err());
    }
}
