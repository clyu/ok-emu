//! Headless runner: run a ROM for a number of frames without a window, optionally scripting
//! controller input, resets, power cycles and barcode cards (or playing an input movie) and
//! dumping a screenshot, the audio and hashes of every frame.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

use anyhow::{Context, bail};
use okfc_core::input::buttons;
use okfc_core::mapper::barcode;
use okfc_emu::media::WavWriter;
use okfc_emu::{MovieMode, RunOutcome, Session};

use crate::frame_hash::FrameHashes;

/// Input given with `--press`; frame numbers count the frames of the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// Buttons held on controller 1 from frame `first` to frame `last`.
    Hold { buttons: u8, first: u64, last: u64 },
    /// The reset button pressed before frame `frame` runs, or with `hard` the power switched
    /// off and on, which keeps the cartridge's battery-backed saves as a cartridge does.
    Reset { frame: u64, hard: bool },
    /// A barcode card swiped past the Datach's reader as frame `frame` starts: its number,
    /// check digit included.
    Swipe { frame: u64, code: String },
}

/// Parse `BUTTONS@FRAME[-FRAME]`, e.g. `start@60`, `a+right@100-160`, `reset@FRAME`,
/// `power@FRAME`, or `barcode:CODE@FRAME`.
pub fn parse_press(s: &str) -> Result<Press, String> {
    let (names, frames) = s.split_once('@').ok_or_else(|| format!("expected BUTTONS@FRAME[-FRAME], got '{s}'"))?;
    let parse = |v: &str| v.trim().parse::<u64>().map_err(|e| format!("bad frame number '{v}': {e}"));
    if let Some(code) = names.trim().strip_prefix("barcode:") {
        let code = barcode::complete(code).map_err(|e| e.to_string())?;
        return Ok(Press::Swipe { frame: parse(frames)?, code });
    }
    let console = names.trim().to_ascii_lowercase();
    if let hard @ ("reset" | "power") = console.as_str() {
        if frames.contains('-') {
            return Err(format!("{console} happens at one frame: {console}@FRAME, got '{s}'"));
        }
        return Ok(Press::Reset { frame: parse(frames)?, hard: hard == "power" });
    }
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
            "reset" | "power" => return Err(format!("{name} cannot be combined with buttons")),
            other => return Err(format!("unknown button '{other}'")),
        };
    }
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
    Ok(Press::Hold { buttons: mask, first, last })
}

/// Options for a headless run.
#[derive(Debug, Clone)]
pub struct HeadlessOptions {
    pub frames: u64,
    pub screenshot: Option<PathBuf>,
    pub wav: Option<PathBuf>,
    pub presses: Vec<Press>,
    /// Print hashes of the picture and audio of every frame.
    pub hash: bool,
}

/// Run the session's ROM for the requested number of frames, or until the movie being
/// played ends. A movie being recorded is completed.
pub fn run(session: &mut Session, opts: &HeadlessOptions) -> anyhow::Result<()> {
    if opts.frames == 0 {
        bail!("--frames must be at least 1");
    }
    let mut wav = match &opts.wav {
        Some(path) => {
            let f = File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
            Some(WavWriter::new(BufWriter::new(f), session.emu()?.nes.bus.apu.sample_rate())?)
        }
        None => None,
    };
    let mut hashes = opts.hash.then(FrameHashes::new);
    session.emu()?.nes.take_audio();
    let t0 = std::time::Instant::now();
    let mut frames = 0;
    while frames < opts.frames {
        let mut held = 0;
        for press in &opts.presses {
            match *press {
                Press::Hold { buttons, first, last } if (first..=last).contains(&frames) => held |= buttons,
                Press::Reset { frame, hard } if frame == frames => session.reset(hard)?,
                Press::Swipe { frame, ref code } if frame == frames => {
                    session.swipe_barcode(code)?;
                }
                _ => {}
            }
        }
        session.pads[0] = held;
        if session.run_frame()? == RunOutcome::MovieEnd {
            break;
        }
        frames += 1;
        let audio = session.emu()?.nes.take_audio();
        if let Some(w) = wav.as_mut() {
            w.write(&audio)?;
        }
        if let Some(h) = hashes.as_mut() {
            h.add_frame(session.emu()?.nes.frame_buffer(), &audio);
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    tracing::info!(frames, secs = format_args!("{secs:.3}"), "headless run finished");
    if let Some(m) = session.stop_movie()?
        && m.mode == MovieMode::Recording
    {
        tracing::info!(frames = m.frames, "input movie recorded");
    }

    if let Some(w) = wav {
        w.finish()?;
    }
    if let Some(path) = &opts.screenshot {
        let png = session.emu()?.screenshot_png()?;
        std::fs::write(path, png).with_context(|| format!("cannot write {}", path.display()))?;
    }
    if let Some(h) = hashes {
        let (video, audio) = h.finish();
        println!("frames    : {frames}");
        println!("video hash: {video:016x}");
        println!("audio hash: {audio:016x}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_syntax() {
        assert_eq!(parse_press("start@60"), Ok(Press::Hold { buttons: buttons::START, first: 60, last: 64 }));
        assert_eq!(
            parse_press("A+Right@10-20"),
            Ok(Press::Hold { buttons: buttons::A | buttons::RIGHT, first: 10, last: 20 })
        );
        assert_eq!(parse_press("power@7400"), Ok(Press::Reset { frame: 7400, hard: true }));
        assert_eq!(parse_press("Reset@9"), Ok(Press::Reset { frame: 9, hard: false }));
        assert_eq!(parse_press("barcode:7351353@120"), Ok(Press::Swipe { frame: 120, code: "73513537".into() }));
        assert!(parse_press("barcode:123@1").is_err(), "not an EAN-13 or EAN-8 number");
        assert!(parse_press("power@10-20").is_err());
        assert!(parse_press("a+power@10").is_err());
        assert!(parse_press("start").is_err());
        assert!(parse_press("x@1").is_err());
        assert!(parse_press("a@5-1").is_err());
    }

    #[test]
    fn a_power_cycle_keeps_the_battery_saves() {
        let dir = std::env::temp_dir().join(format!("okfc-test-power-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // MMC1 with 8 KiB of battery-backed PRG-RAM; $C000: INC $6000; JMP $C003 counts the
        // times the console started.
        let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 0, 0x12, 0x08, 0, 0, 0x70, 0x07, 0, 0, 0, 0];
        let mut prg = vec![0xEA; 0x8000];
        prg[0x4000..0x4006].copy_from_slice(&[0xEE, 0x00, 0x60, 0x4C, 0x03, 0xC0]);
        prg[0x7FFA..].copy_from_slice(&[0x03, 0xC0, 0x00, 0xC0, 0x03, 0xC0]);
        img.extend(prg);
        let rom = dir.join("battery.nes");
        std::fs::write(&rom, img).unwrap();

        let started = |presses: Vec<Press>| {
            let mut session = Session::new(okfc_emu::EngineKind::Jit, None);
            session.load_rom(&rom).unwrap();
            let opts = HeadlessOptions { frames: 4, screenshot: None, wav: None, presses, hash: false };
            run(&mut session, &opts).unwrap();
            session.emu().unwrap().nes.battery_ram()[0]
        };
        assert_eq!(started(vec![]), 1);
        assert_eq!(started(vec![Press::Reset { frame: 2, hard: true }]), 2);
        assert_eq!(started(vec![Press::Reset { frame: 1, hard: false }, Press::Reset { frame: 3, hard: true }]), 3);
        std::fs::remove_dir_all(&dir).ok();
    }
}
