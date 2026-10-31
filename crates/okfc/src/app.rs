//! Windowed frontend: SDL3 window + Vulkan renderer on the main thread, emulation on its own
//! thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Context;
use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::palette::{self, PaletteParams};
use okfc_core::ppu::{HEIGHT, WIDTH};
use okfc_gfx::{Renderer, RendererConfig};
use sdl3_sys::events::*;
use sdl3_sys::gamepad::{SDL_GamepadAxis, SDL_GamepadButton};
use sdl3_sys::keycode::{SDL_KMOD_ALT, SDL_KMOD_CTRL, SDL_KMOD_SHIFT};
use sdl3_sys::scancode::*;

use crate::emu_thread::{Command, EmuThread, Shared};
use crate::input::InputState;
use crate::sdl::{AudioOut, Gamepad, Sdl, Window};
use crate::{Engine, EngineKind};

/// Options for the windowed frontend.
#[derive(Debug, Clone)]
pub struct GuiOptions {
    pub rom: PathBuf,
    pub engine: EngineKind,
    pub renderer: RendererConfig,
    pub fullscreen: bool,
    /// Quit after this many emulated frames (smoke tests).
    pub exit_after: Option<u64>,
}

/// Where save states for a ROM live: `$XDG_DATA_HOME/okfc/states/<sha1>.okst`.
fn state_path(sha1_hex: &str) -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("okfc/states").join(format!("{sha1_hex}.okst"))
}

const HELP: &str = "keys: arrows/Z/X/Enter/RShift = pad, P pause, Tab fast-forward, Ctrl+R reset, \
                    Ctrl+Shift+R power cycle, F5 save, F8 load, F11/Alt+Enter fullscreen, Esc quit";

pub fn run(opts: GuiOptions) -> anyhow::Result<()> {
    let cart = Cartridge::load(&opts.rom).with_context(|| format!("failed to load {}", opts.rom.display()))?;
    let nes = Nes::new(&cart)?;
    let engine = Engine::new(opts.engine)?;
    let engine_name = engine.name();
    let rom_name = opts.rom.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let state_file = state_path(&cart.sha1_hex());

    let sdl = Sdl::init()?;
    tracing::info!(driver = %sdl.video_driver(), "SDL video");
    // Default size: 3x with the NTSC pixel aspect ratio.
    let window = Window::new(&sdl, "OK-FC", 878, 720)?;
    if opts.fullscreen {
        window.set_fullscreen(true);
    }
    let extensions = window.vulkan_instance_extensions()?;
    let (w, h) = window.size_in_pixels();
    let mut renderer =
        Renderer::new_windowed(&extensions, |_, instance| window.create_vulkan_surface(instance), w, h, opts.renderer)?;
    tracing::info!(device = renderer.device_name(), "renderer ready");
    renderer.set_palette(&palette::generate(&PaletteParams::default()));

    let audio = match AudioOut::open(&sdl, nes.bus.apu.sample_rate()) {
        Ok(a) => Some(a),
        Err(e) => {
            tracing::warn!("no audio: {e}");
            None
        }
    };

    let shared = Shared::new();
    let (tx, rx) = mpsc::channel();
    let emu = EmuThread { nes, engine, audio, shared: shared.clone(), commands: rx, exit_after: opts.exit_after };
    let emu_handle = std::thread::Builder::new().name("emu".into()).spawn(move || emu.run())?;
    eprintln!("{HELP}");

    let mut input = InputState::default();
    let mut pads: Vec<Gamepad> = Vec::new();
    let mut frame = vec![0u16; WIDTH * HEIGHT];
    let mut seq = 0u64;
    let mut redraw = true;
    let mut title_at = Instant::now();
    let mut frames_at_title = 0u64;
    let send = |c: Command| {
        let _ = tx.send(c);
    };

    'main: while shared.running.load(Ordering::Relaxed) {
        while let Some(ev) = sdl.poll_event() {
            // SAFETY: every SDL_Event variant starts with the 32-bit event type.
            let ty = SDL_EventType(unsafe { ev.r#type });
            match ty {
                SDL_EVENT_QUIT | SDL_EVENT_WINDOW_CLOSE_REQUESTED => break 'main,
                SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED | SDL_EVENT_WINDOW_RESIZED | SDL_EVENT_WINDOW_EXPOSED => {
                    let (w, h) = window.size_in_pixels();
                    renderer.resize(w, h);
                    redraw = true;
                }
                SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP => {
                    // SAFETY: keyboard event types carry a keyboard event.
                    let k = unsafe { ev.key };
                    let ctrl = k.r#mod & SDL_KMOD_CTRL != 0;
                    let shift = k.r#mod & SDL_KMOD_SHIFT != 0;
                    let alt = k.r#mod & SDL_KMOD_ALT != 0;
                    if !ctrl && !alt && input.key(k.scancode, k.down) {
                        continue;
                    }
                    if k.scancode == SDL_SCANCODE_TAB {
                        send(Command::FastForward(k.down));
                        continue;
                    }
                    if !k.down || k.repeat {
                        continue;
                    }
                    match k.scancode {
                        SDL_SCANCODE_ESCAPE => break 'main,
                        SDL_SCANCODE_P | SDL_SCANCODE_PAUSE => send(Command::TogglePause),
                        SDL_SCANCODE_R if ctrl && shift => send(Command::PowerCycle),
                        SDL_SCANCODE_R if ctrl => send(Command::Reset),
                        SDL_SCANCODE_F5 => send(Command::SaveState(state_file.clone())),
                        SDL_SCANCODE_F8 => send(Command::LoadState(state_file.clone())),
                        SDL_SCANCODE_F11 => window.set_fullscreen(!window.is_fullscreen()),
                        SDL_SCANCODE_RETURN if alt => window.set_fullscreen(!window.is_fullscreen()),
                        _ => {}
                    }
                }
                SDL_EVENT_GAMEPAD_ADDED => {
                    // SAFETY: gamepad device events carry a device event.
                    let id = unsafe { ev.gdevice.which };
                    if let Some(pad) = Gamepad::open(id) {
                        let port = input.pad_added(id);
                        tracing::info!("gamepad \"{}\" → controller {}", pad.name(), port + 1);
                        pads.push(pad);
                    }
                }
                SDL_EVENT_GAMEPAD_REMOVED => {
                    // SAFETY: as above.
                    let id = unsafe { ev.gdevice.which };
                    input.pad_removed(id);
                    pads.retain(|p| p.id != id);
                }
                SDL_EVENT_GAMEPAD_BUTTON_DOWN | SDL_EVENT_GAMEPAD_BUTTON_UP => {
                    // SAFETY: gamepad button events carry a button event.
                    let b = unsafe { ev.gbutton };
                    input.pad_button(b.which, SDL_GamepadButton(i32::from(b.button)), b.down);
                }
                SDL_EVENT_GAMEPAD_AXIS_MOTION => {
                    // SAFETY: gamepad axis events carry an axis event.
                    let a = unsafe { ev.gaxis };
                    input.pad_axis(a.which, SDL_GamepadAxis(i32::from(a.axis)), a.value);
                }
                _ => {}
            }
        }
        shared.buttons[0].store(input.port(0), Ordering::Relaxed);
        shared.buttons[1].store(input.port(1), Ordering::Relaxed);

        // Pick up the newest frame.
        {
            let slot = shared.frame.lock().unwrap();
            if slot.seq != seq {
                frame.copy_from_slice(&slot.pixels);
                seq = slot.seq;
                redraw = true;
            }
        }
        if redraw {
            renderer.draw(&frame).context("rendering failed")?;
            redraw = false;
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }

        // Title: ROM, engine, emulation speed, status messages.
        if title_at.elapsed() >= Duration::from_millis(500) {
            let frames = shared.frames.load(Ordering::Relaxed);
            let fps = (frames - frames_at_title) as f64 / title_at.elapsed().as_secs_f64();
            frames_at_title = frames;
            title_at = Instant::now();
            let mut title = format!("OK-FC - {rom_name} - {fps:.1} fps [{engine_name}]");
            if shared.paused.load(Ordering::Relaxed) {
                title.push_str(" - paused");
            }
            if let Some((msg, at)) = shared.message.lock().unwrap().as_ref()
                && at.elapsed() < Duration::from_secs(3)
            {
                title.push_str(" - ");
                title.push_str(msg);
            }
            window.set_title(&title);
        }
    }

    shared.running.store(false, Ordering::Relaxed);
    send(Command::Quit);
    emu_handle.join().map_err(|_| anyhow::anyhow!("emulation thread panicked"))?;
    drop(renderer);
    drop(pads);
    drop(window);
    drop(sdl);
    Ok(())
}
