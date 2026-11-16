//! Windowed frontend: SDL3 window + Vulkan renderer on the main thread, emulation on its own
//! thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context;
use okfc_core::palette::{self, PaletteParams};
use okfc_core::ppu::{HEIGHT, WIDTH};
use okfc_core::system::DEFAULT_SAMPLE_RATE;
use okfc_gfx::{Renderer, RendererConfig};
use sdl3_sys::events::*;
use sdl3_sys::gamepad::{SDL_GamepadAxis, SDL_GamepadButton};
use sdl3_sys::keycode::{SDL_KMOD_ALT, SDL_KMOD_CTRL, SDL_KMOD_SHIFT};
use sdl3_sys::scancode::*;

use crate::barcode_box::{BarcodeBox, BoxKey};
use crate::emu_thread::{Command, EmuThread, Shared};
use crate::gamepad_db::GamepadDb;
use crate::input::InputState;
use crate::sdl::{self, AudioOut, Gamepad, Sdl, Window};
use okfc_emu::{DisplayInfo, EngineKind, MovieMode, Session};
use okfc_mcp::{EmuHandle, Transport};

/// Options for the windowed frontend.
#[derive(Debug, Clone)]
pub struct GuiOptions {
    /// ROM to start with (required unless an MCP server can load one).
    pub rom: Option<PathBuf>,
    pub engine: EngineKind,
    pub renderer: RendererConfig,
    pub fullscreen: bool,
    /// Quit after this many emulated frames (smoke tests).
    pub exit_after: Option<u64>,
    /// Cheat codes enabled for this session (in addition to the saved ones).
    pub cheats: Vec<String>,
    /// Record or play an input movie from the start.
    pub movie: Option<MovieStart>,
    /// Also serve MCP (on a background thread).
    pub mcp: Option<Transport>,
}

/// An input movie to record or play from the start (`--record` / `--play`).
#[derive(Debug, Clone)]
pub enum MovieStart {
    Record(PathBuf),
    Play(PathBuf),
}

/// A session with the ROM (and command-line cheats) loaded, if one was given, recording or
/// playing `movie`.
pub fn open_session(
    rom: Option<&Path>,
    engine: EngineKind,
    cheats: &[String],
    movie: Option<&MovieStart>,
) -> anyhow::Result<Session> {
    let mut session = Session::new(engine, Some(okfc_emu::paths::data_dir()));
    if let Some(rom) = rom {
        session.load_rom(rom)?;
        for code in cheats {
            session.emu()?.add_cheat(code, "").with_context(|| format!("bad cheat '{code}'"))?;
        }
    } else if !cheats.is_empty() {
        anyhow::bail!("--cheat needs a ROM");
    }
    start_movie(&mut session, movie)?;
    Ok(session)
}

/// Start recording or playing a movie given on the command line.
pub fn start_movie(session: &mut Session, movie: Option<&MovieStart>) -> anyhow::Result<()> {
    match movie {
        None => {}
        Some(_) if session.emu.is_none() => anyhow::bail!("--record and --play need a ROM"),
        Some(MovieStart::Record(path)) => session.start_recording(path)?,
        Some(MovieStart::Play(path)) => {
            let p = session.start_playback(path)?;
            if !p.cheats_match {
                tracing::warn!(
                    "{} was recorded with the cheats {:?}; other cheats can make it play differently",
                    path.display(),
                    p.header.cheats
                );
            }
        }
    }
    Ok(())
}

/// What `get_status` reports about the renderer.
fn display_info(renderer: &Renderer) -> DisplayInfo {
    DisplayInfo {
        device: renderer.device_name().to_owned(),
        present_mode: renderer.present_mode().map(|m| m.name().to_owned()),
        requested_present_mode: renderer.config().present_mode.name().to_owned(),
    }
}

/// Start the emulation thread for `session`; returns the command sender and its handle.
pub fn spawn_emu(
    session: Session,
    audio: Option<AudioOut>,
    shared: &Arc<Shared>,
    exit_after: Option<u64>,
) -> anyhow::Result<(mpsc::Sender<Command>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel();
    let emu = EmuThread { session, audio, shared: shared.clone(), commands: rx, exit_after };
    let handle = std::thread::Builder::new().name("emu".into()).spawn(move || emu.run())?;
    Ok((tx, handle))
}

/// An MCP handle that delivers jobs to the emulation thread.
pub fn mcp_handle(tx: &mpsc::Sender<Command>) -> EmuHandle {
    let tx = tx.clone();
    EmuHandle::new(move |job| tx.send(Command::Job(job)).is_ok())
}

const HELP: &str = "keys: arrows/Z/X/Enter/RShift = pad, P pause, Tab fast-forward, Ctrl+R reset, \
                    Ctrl+Shift+R power cycle, F5 save, F8 load, F6 record input/stop, F7 replay/stop, \
                    F9 type a barcode card (Datach), F11/Alt+Enter fullscreen; close the window to quit";

pub fn run(opts: GuiOptions) -> anyhow::Result<()> {
    if opts.rom.is_none() && opts.mcp.is_none() {
        anyhow::bail!("a ROM is required (or start an MCP server with --mcp to load one later)");
    }
    let mut session = open_session(opts.rom.as_deref(), opts.engine, &opts.cheats, opts.movie.as_ref())?;

    let sdl = Sdl::init()?;
    tracing::info!(driver = %sdl.video_driver(), "SDL video");
    // Default size: 3x the visible picture.
    let r = &opts.renderer;
    let (w, h) = okfc_gfx::window_size(3, r.ntsc_aspect, r.overscan, r.crop_sides);
    let window = Window::new(&sdl, "OK-FC", w, h)?;
    if opts.fullscreen {
        window.set_fullscreen(true);
    }
    let extensions = window.vulkan_instance_extensions()?;
    let (w, h) = window.size_in_pixels();
    let mut renderer =
        Renderer::new_windowed(&extensions, |_, instance| window.create_vulkan_surface(instance), w, h, opts.renderer)?;
    tracing::info!(device = renderer.device_name(), "renderer ready");
    renderer.set_palette(&palette::generate(&PaletteParams::default()));
    session.display = Some(display_info(&renderer));
    // The swapchain is recreated on resize and can only then appear or change mode.
    let mut present_mode = renderer.present_mode();

    let audio = match AudioOut::open(&sdl, DEFAULT_SAMPLE_RATE) {
        Ok(a) => Some(a),
        Err(e) => {
            tracing::warn!("no audio: {e}");
            None
        }
    };

    let shared = Shared::new();
    let (tx, emu_handle) = spawn_emu(session, audio, &shared, opts.exit_after)?;
    if let Some(transport) = opts.mcp {
        let handle = mcp_handle(&tx);
        // The server lives as long as the process; it stops when the window closes.
        std::thread::Builder::new().name("mcp".into()).spawn(move || {
            if let Err(e) = okfc_mcp::serve(handle, transport, std::future::pending()) {
                tracing::error!("MCP server failed: {e:#}");
            }
        })?;
    }
    eprintln!("{HELP}");

    let mut input = InputState::default();
    let mut pads: Vec<Gamepad> = Vec::new();
    let mut gamepad_db = GamepadDb::new();
    let mut frame = vec![0u16; WIDTH * HEIGHT];
    let mut barcode = BarcodeBox::default();
    // The picture with the open barcode box over it.
    let mut boxed = vec![0u16; WIDTH * HEIGHT];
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
                    let fullscreen = k.scancode == SDL_SCANCODE_F11 || (k.scancode == SDL_SCANCODE_RETURN && alt);
                    // The open barcode box takes the presses of all other keys; releases still
                    // reach the pad, for keys held since before it opened.
                    if barcode.is_open() && k.down && !fullscreen {
                        match barcode.key(k.scancode, ctrl, k.repeat, sdl::clipboard_text) {
                            BoxKey::Open => {}
                            BoxKey::Swipe(code) => {
                                send(Command::SwipeBarcode(code));
                                send(Command::Hold(false));
                            }
                            BoxKey::Cancel => send(Command::Hold(false)),
                        }
                        redraw = true;
                        continue;
                    }
                    // A repeat only restates a press, and that of a key whose press the box
                    // took (Enter, which swipes) must not reach the pad.
                    if !ctrl && !alt && !k.repeat && input.key(k.scancode, k.down) {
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
                        SDL_SCANCODE_P | SDL_SCANCODE_PAUSE => send(Command::TogglePause),
                        SDL_SCANCODE_R if ctrl && shift => send(Command::PowerCycle),
                        SDL_SCANCODE_R if ctrl => send(Command::Reset),
                        SDL_SCANCODE_F5 => send(Command::SaveState),
                        SDL_SCANCODE_F6 => send(Command::ToggleRecord),
                        SDL_SCANCODE_F7 => send(Command::TogglePlay),
                        SDL_SCANCODE_F8 => send(Command::LoadState),
                        SDL_SCANCODE_F9 if shared.barcode_reader.load(Ordering::Relaxed) => {
                            barcode.open();
                            send(Command::Hold(true));
                            redraw = true;
                        }
                        SDL_SCANCODE_F9 => shared.notify("no barcode reader: F9 is for Datach games (mapper 157)"),
                        _ if fullscreen => window.set_fullscreen(!window.is_fullscreen()),
                        _ => {}
                    }
                }
                SDL_EVENT_JOYSTICK_ADDED => {
                    // SAFETY: joystick device events carry a device event.
                    let id = unsafe { ev.jdevice.which };
                    gamepad_db.check(id);
                }
                SDL_EVENT_GAMEPAD_ADDED => {
                    // SAFETY: gamepad device events carry a device event.
                    let id = unsafe { ev.gdevice.which };
                    gamepad_db.check(id);
                    // SDL sends this twice for a hotplugged device whose mapping it guesses.
                    if pads.iter().any(|p| p.id == id) {
                        continue;
                    }
                    if let Some(pad) = Gamepad::open(id) {
                        let port = input.pad_added(id);
                        tracing::info!(
                            "gamepad \"{}\" → controller {} (mapping: {})",
                            pad.name(),
                            port + 1,
                            gamepad_db.source(id)
                        );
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
            let picture = if barcode.is_open() {
                boxed.copy_from_slice(&frame);
                barcode.draw(&mut boxed);
                &boxed
            } else {
                &frame
            };
            renderer.draw(picture).context("rendering failed")?;
            redraw = false;
            if renderer.present_mode() != present_mode {
                present_mode = renderer.present_mode();
                send(Command::Display(display_info(&renderer)));
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }

        // Title: ROM, engine, emulation speed, status messages.
        if title_at.elapsed() >= Duration::from_millis(500) {
            let frames = shared.frames.load(Ordering::Relaxed);
            let fps = (frames - frames_at_title) as f64 / title_at.elapsed().as_secs_f64();
            frames_at_title = frames;
            title_at = Instant::now();
            let mut title = format!("OK-FC - {} - {fps:.1} fps", shared.title.lock().unwrap());
            match *shared.movie.lock().unwrap() {
                Some(m) if m.mode == MovieMode::Recording => title.push_str(&format!(" - REC {}", m.frames)),
                Some(m) => title.push_str(&format!(" - REPLAY {}/{}", m.frame, m.frames)),
                None => {}
            }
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
