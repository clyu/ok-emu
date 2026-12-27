//! Windowed frontend: the window of a UI backend and the Vulkan renderer on the main thread,
//! emulation on its own thread.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context;
use ok_api::{Host, Machine};
use ok_gfx::{Frame, Renderer, RendererConfig, Source};
use ok_mcp::Transport;
use ok_ui::{App, Event, Flow, Key, KeyEvent, MouseEvent, Window, WindowOptions};

use crate::console::{Console, CoreUi, UiCtx};
use crate::emu_thread::{self, Command, Shared};
use crate::setup::{self, MovieStart};
use crate::{DisplayInfo, MovieMode};

/// Options for the windowed frontend.
#[derive(Debug, Clone)]
pub struct GuiOptions<C> {
    /// ROM to start with (required unless an MCP server can load one).
    pub rom: Option<PathBuf>,
    /// What the machine is built with.
    pub config: C,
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

/// What `get_status` reports about the renderer.
fn display_info(renderer: &Renderer) -> DisplayInfo {
    DisplayInfo {
        device: renderer.device_name().to_owned(),
        present_mode: renderer.present_mode().map(|m| m.name().to_owned()),
        requested_present_mode: renderer.config().present_mode.name().to_owned(),
    }
}

/// The line about the keys that is printed when the window opens.
fn help<M: Machine, U: CoreUi<M>>() -> String {
    format!(
        "keys: {} = pad, P pause, Tab fast-forward, Ctrl+R reset, Ctrl+Shift+R power cycle, F5 save, F8 load, F6 \
         record input/stop, F7 replay/stop, Ctrl+S screenshot, {}F11/Alt+Enter fullscreen; close the window to quit",
        U::PAD_KEYS,
        U::OTHER_KEYS
    )
}

pub fn run<C: Console>(opts: GuiOptions<<C::Machine as Machine>::Config>, host: &Host<'_>) -> anyhow::Result<()> {
    if opts.rom.is_none() && opts.mcp.is_none() {
        anyhow::bail!("a ROM is required (or start an MCP server with --mcp to load one later)");
    }
    let mut session = setup::open_session::<C::Machine>(
        opts.rom.as_deref(),
        opts.config.clone(),
        &host.data_dir,
        &opts.cheats,
        opts.movie.as_ref(),
    )?;

    // Default size: 3x the visible picture.
    let (width, height) = ok_gfx::window_size(3, &opts.renderer.view);
    let window = WindowOptions { title: "ok-emu".into(), width, height, fullscreen: opts.fullscreen };
    host.ui.run(
        &window,
        Box::new(move |window| {
            let video = C::Machine::video();
            let extensions = window.vulkan_instance_extensions()?;
            let (w, h) = window.size_in_pixels();
            let mut renderer = Renderer::new_windowed(
                &extensions,
                |_, instance| window.create_vulkan_surface(instance.handle()),
                w,
                h,
                Source {
                    width: video.width,
                    height: video.height,
                    max_scale: video.max_scale,
                    other_widths: video.other_widths,
                    other_heights: video.other_heights,
                    deep: video.deep,
                },
                opts.renderer,
            )?;
            tracing::info!(device = renderer.device_name(), "renderer ready");
            renderer.set_palette(&video.palette);
            session.display = Some(display_info(&renderer));
            // The swapchain is recreated on resize and can only then appear or change mode.
            let present_mode = renderer.present_mode();

            let audio = match window.open_audio(C::Machine::SAMPLE_RATE, C::Machine::CHANNELS) {
                Ok(a) => Some(a),
                Err(e) => {
                    tracing::warn!("no audio: {e}");
                    None
                }
            };

            let shared = Shared::with_waker(window.waker());
            let (tx, emu) = emu_thread::spawn(session, audio, &shared, opts.exit_after)?;
            if let Some(transport) = opts.mcp {
                let handle = emu_thread::mcp_handle(&tx);
                // The server lives as long as the process; it stops when the window closes.
                std::thread::Builder::new().name("mcp".into()).spawn(move || {
                    if let Err(e) = C::serve_mcp(handle, transport, Box::pin(std::future::pending())) {
                        tracing::error!("MCP server failed: {e:#}");
                    }
                })?;
            }
            eprintln!("{}", help::<C::Machine, C::Ui>());

            let pixels = (video.width * video.height) as usize;
            Ok(Box::new(WindowApp::<C> {
                size: (video.width, video.height),
                deep: false,
                renderer,
                present_mode,
                shared,
                commands: tx,
                emu: Some(emu),
                ui: C::Ui::default(),
                frame: vec![0u16; pixels],
                overlaid: vec![0u16; pixels],
                seq: 0,
                redraw: Cell::new(true),
                quit: false,
                title: String::new(),
                title_at: Instant::now(),
                frames_at_title: 0,
                fps: None,
                shown: TitleState::default(),
                crosshair: false,
            }))
        }),
    )
}

/// What runs in the window.
struct WindowApp<C: Console> {
    renderer: Renderer,
    present_mode: Option<ok_gfx::PresentMode>,
    shared: Arc<Shared<C::Machine>>,
    commands: mpsc::Sender<Command<C::Machine>>,
    /// The emulation thread, until it was stopped.
    emu: Option<std::thread::JoinHandle<()>>,
    ui: C::Ui,
    /// The newest picture, its size, and whether it is deep ([`ok_api::Picture::deep`]).
    frame: Vec<u16>,
    size: (u32, u32),
    deep: bool,
    /// The picture with what the core draws over it.
    overlaid: Vec<u16>,
    seq: u64,
    redraw: Cell<bool>,
    /// The user asked to close the window.
    quit: bool,
    /// The window's title, and when the speed in it was measured.
    title: String,
    title_at: Instant,
    frames_at_title: u64,
    /// None until measured.
    fps: Option<f64>,
    shown: TitleState,
    /// The mouse pointer is a crosshair.
    crosshair: bool,
}

/// What the title shows besides the speed and the frame of a movie.
#[derive(Debug, Default, PartialEq)]
struct TitleState {
    /// ROM and engine.
    rom: String,
    paused: bool,
    movie: Option<MovieMode>,
    /// A message and when it came, until it goes.
    message: Option<(String, Instant)>,
}

/// How often the title shows the speed and the frame of a movie anew while the game runs.
const TITLE_INTERVAL: Duration = Duration::from_millis(500);
/// How long a message stays in the title.
const MESSAGE_TIME: Duration = Duration::from_secs(3);

impl<C: Console> WindowApp<C> {
    fn send(&self, command: Command<C::Machine>) {
        let _ = self.commands.send(command);
    }

    fn key(&mut self, window: &dyn Window, k: KeyEvent) {
        let fullscreen = k.key == Key::F11 || (k.key == Key::Return && k.alt);
        // The core's keys: a box it has open takes the presses of all other keys, and its
        // controllers theirs.
        let ctx = UiCtx { window, shared: &self.shared, commands: &self.commands, redraw: &self.redraw };
        if self.ui.key(&k, fullscreen, &ctx) {
            return;
        }
        if k.key == Key::Tab {
            self.send(Command::FastForward(k.down));
            return;
        }
        if !k.down || k.repeat {
            return;
        }
        match k.key {
            Key::P | Key::Pause => self.send(Command::TogglePause),
            Key::R if k.ctrl && k.shift => self.send(Command::PowerCycle),
            Key::R if k.ctrl => self.send(Command::Reset),
            Key::S if k.ctrl => self.send(Command::Screenshot),
            Key::F5 => self.send(Command::SaveState),
            Key::F6 => self.send(Command::ToggleRecord),
            Key::F7 => self.send(Command::TogglePlay),
            Key::F8 => self.send(Command::LoadState),
            _ if fullscreen => window.set_fullscreen(!window.is_fullscreen()),
            _ => {}
        }
    }

    /// Give the core what the mouse did, at the point of the picture under the pointer.
    fn mouse(&mut self, window: &dyn Window, event: MouseEvent) {
        let event = match event {
            MouseEvent::Moved(at) => MouseEvent::Moved(at.and_then(|(x, y)| {
                let (w, h) = window.size_in_pixels();
                let config = self.renderer.config();
                let rect = ok_gfx::picture_rect(w, h, config.scale, &config.view);
                ok_gfx::picture_point(&rect, &config.view, x, y)
            })),
            button => button,
        };
        let ctx = UiCtx { window, shared: &self.shared, commands: &self.commands, redraw: &self.redraw };
        self.ui.mouse(&event, &ctx);
    }

    /// Stop the emulation thread, which then writes the battery save and completes a
    /// recording. It holds the audio output, so it ends before the window system does.
    fn stop(&mut self) -> anyhow::Result<()> {
        self.shared.running.store(false, Ordering::Relaxed);
        self.send(Command::Quit);
        match self.emu.take() {
            Some(emu) => emu.join().map_err(|_| anyhow::anyhow!("emulation thread panicked")),
            None => Ok(()),
        }
    }

    /// Show the ROM, the engine, the emulation speed or that the game is paused, the movie and
    /// a message in the title. Returns when the message goes.
    fn show_title(&mut self, window: &dyn Window) -> Option<Instant> {
        let shared = &self.shared;
        let now = Instant::now();
        let movie = *shared.movie.lock().unwrap();
        let state = TitleState {
            rom: shared.title.lock().unwrap().clone(),
            paused: shared.paused.load(Ordering::Relaxed),
            movie: movie.map(|m| m.mode),
            message: shared.message.lock().unwrap().clone().filter(|(_, at)| now < *at + MESSAGE_TIME),
        };
        let message_ends = state.message.as_ref().map(|(_, at)| *at + MESSAGE_TIME);
        // The speed and the movie's frame change with every frame, which wakes the window:
        // every half second is enough. What else changes shows at once, as the window may not
        // wake again until there is something else to show.
        let due = now >= self.title_at + TITLE_INTERVAL;
        if !due && state == self.shown {
            return message_ends;
        }
        let frames = self.shared.frames.load(Ordering::Relaxed);
        if state.paused || self.shown.paused {
            // The count starts again when the game goes on.
            (self.title_at, self.frames_at_title) = (now, frames);
        } else if due {
            self.fps = Some((frames - self.frames_at_title) as f64 / (now - self.title_at).as_secs_f64());
            (self.title_at, self.frames_at_title) = (now, frames);
        }
        let mut title = format!("ok-emu - {}", state.rom);
        if let Some(fps) = self.fps
            && !state.paused
        {
            title.push_str(&format!(" - {fps:.1} fps"));
        }
        match movie {
            Some(m) if m.mode == MovieMode::Recording => title.push_str(&format!(" - REC {}", m.frames)),
            Some(m) => title.push_str(&format!(" - REPLAY {}/{}", m.frame, m.frames)),
            None => {}
        }
        if state.paused {
            title.push_str(" - paused");
        }
        if let Some((msg, _)) = &state.message {
            title.push_str(" - ");
            title.push_str(msg);
        }
        self.shown = state;
        if title != self.title {
            window.set_title(&title);
            self.title = title;
        }
        message_ends
    }
}

impl<C: Console> App for WindowApp<C> {
    fn event(&mut self, window: &dyn Window, event: Event) {
        match event {
            Event::CloseRequested => self.quit = true,
            Event::Redraw => {
                let (w, h) = window.size_in_pixels();
                self.renderer.resize(w, h);
                self.redraw.set(true);
            }
            Event::Key(k) => self.key(window, k),
            Event::Pad(p) => self.ui.pad(&p),
            Event::Mouse(m) => self.mouse(window, m),
        }
    }

    fn update(&mut self, window: &dyn Window) -> anyhow::Result<Flow> {
        if self.quit || !self.shared.running.load(Ordering::Relaxed) {
            self.stop()?;
            return Ok(Flow::Exit);
        }
        *self.shared.input.lock().unwrap() = self.ui.input(&self.shared.core);
        let crosshair = self.ui.crosshair(&self.shared.core);
        if crosshair != self.crosshair {
            window.set_crosshair(crosshair);
            self.crosshair = crosshair;
        }

        // Pick up the newest frame.
        {
            let slot = self.shared.frame.lock().unwrap();
            if slot.seq != self.seq {
                self.frame.clear();
                self.frame.extend_from_slice(&slot.pixels);
                self.size = (slot.width, slot.height);
                self.deep = slot.deep;
                self.seq = slot.seq;
                self.redraw.set(true);
            }
        }
        let drew = self.redraw.get();
        if drew {
            let (w, h) = self.size;
            // What a core draws has the palette's colours.
            let picture = if self.ui.overlay() && !self.deep {
                self.overlaid.clear();
                self.overlaid.extend_from_slice(&self.frame);
                self.ui.draw(&mut self.overlaid, w, h);
                &self.overlaid
            } else {
                &self.frame
            };
            self.renderer
                .draw(Frame { pixels: picture, width: w, height: h, deep: self.deep })
                .context("rendering failed")?;
            self.redraw.set(false);
            if self.renderer.present_mode() != self.present_mode {
                self.present_mode = self.renderer.present_mode();
                self.send(Command::Display(display_info(&self.renderer)));
            }
        }
        let message_ends = self.show_title(window);
        // Nothing new to show until an event, the emulation thread wakes the window (with a
        // frame, for the gamepads before a frame, or with what else it shows), or the message
        // in the title goes.
        Ok(if drew { Flow::Continue } else { Flow::Wait(message_ends) })
    }
}

impl<C: Console> Drop for WindowApp<C> {
    fn drop(&mut self) {
        // When the window closes on an error, the thread still runs.
        if let Err(e) = self.stop() {
            tracing::error!("{e}");
        }
    }
}
