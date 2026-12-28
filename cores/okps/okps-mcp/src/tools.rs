//! The MCP tools.

use std::fmt::Write as _;

use ok_api::{Machine, Work as _};
use ok_mcp::tools::{self, OrMsg, ToolResult, hexdump, scale_arg};
use ok_run::media::picture_to_png;
use okps_core::cpu::{self, REGISTER_NAMES, sr};
use okps_core::disc::{Kind, msf_text};
use okps_core::pad::{PadInput, button};
use okps_core::spu;
use okps_emu::machine::{DriveEvent, parse_pad};
use okps_emu::views::Dots;
use okps_emu::work::Work;
use okps_emu::{Dispatched, Emulator, Filter, RunOutcome, Session, SessionExt, Until, memory, views};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::{Map, Value, json};

use crate::EmuHandle;
use crate::params::*;

const INSTRUCTIONS: &str = "\
OK-PS, the PlayStation core of ok-emu. Addresses and register values in arguments are JSON \
integers (decimal) or hex strings (\"80010000\", \"$80010000\", \"0x80010000\"). Counts and frame \
numbers are integers. Addresses in results are hex strings. Memory spaces: cpu (32-bit addresses, \
reads without effects; the 2 MiB of RAM are at $80000000, the scratchpad at $1F800000, registers \
from $1F801000 on), ram, scratchpad, vram (a halfword per dot, 2048 bytes per line), spu_ram, bios, \
card1, card2. Stepping tools (step_instruction, step_frame, run_until) pause the emulator first; \
resume lets it run in real time. Typical cheat hunt: memsearch_start, change the value in game \
(set_input + step_frame), memsearch_filter, repeat, then watch_add or cheat_add \"80012345:09\".";

/// The tool set; one instance per client connection.
#[derive(Clone)]
pub struct OkpsServer {
    emu: EmuHandle,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for OkpsServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OkpsServer").finish_non_exhaustive()
    }
}

fn hex8(v: u8) -> String {
    format!("${v:02X}")
}

fn hex16(v: u16) -> String {
    format!("${v:04X}")
}

fn hex32(v: u32) -> String {
    format!("${v:08X}")
}

fn outcome_json(out: &RunOutcome) -> Value {
    match out {
        RunOutcome::Frame => json!({ "stop": "frame" }),
        RunOutcome::Stepped => json!({ "stop": "stepped" }),
        RunOutcome::Reached => json!({ "stop": "reached" }),
        RunOutcome::MovieEnd => json!({ "stop": "movie_end" }),
        RunOutcome::Break(b) => json!({
            "stop": "breakpoint",
            "breakpoint": b.breakpoint,
            "kind": b.kind,
            "pc": hex32(b.pc),
            "addr": b.addr.map(hex32),
            "value": b.value.map(hex32),
            "line": b.line,
        }),
    }
}

fn cpu_json(emu: &Emulator) -> Value {
    let (c, bus) = (&emu.ps.cpu, &emu.ps.bus);
    let registers: Map<String, Value> =
        REGISTER_NAMES.iter().enumerate().map(|(n, name)| (name.to_string(), hex32(c.register(n)).into())).collect();
    json!({
        "pc": hex32(c.pc),
        "registers": registers,
        "hi": hex32(c.hi),
        "lo": hex32(c.lo),
        "sr": hex32(c.cop0.sr),
        "cause": hex32(c.cop0.cause),
        "epc": hex32(c.cop0.epc),
        "bad_address": hex32(c.cop0.bad_vaddr),
        "interrupts_enabled": c.cop0.sr & sr::IEC != 0,
        "in_delay_slot": c.delay != cpu::NO_DELAY,
        "next": cpu::disassemble(c.pc, bus.peek_code(c.pc)),
        "cycles": bus.clock,
        "line": bus.gpu.video.line,
    })
}

fn gte_json(emu: &Emulator) -> Value {
    let g = &emu.ps.cpu.gte;
    let named = |names: &[&str; 32], values: &[u32; 32]| -> Value {
        names
            .iter()
            .zip(values)
            .map(|(name, &v)| (name.to_string(), Value::from(hex32(v))))
            .collect::<Map<_, _>>()
            .into()
    };
    json!({
        "data": named(&cpu::GTE_DATA, &g.data),
        "control": named(&cpu::GTE_CONTROL, &g.control),
    })
}

fn gpu_json(emu: &Emulator) -> Value {
    let bus = &emu.ps.bus;
    let (g, v) = (&bus.gpu, &bus.gpu.video);
    let (mode, on) = g.display_mode();
    let (x, y, width, height) = g.display_area();
    let (area, offset) = g.drawing_area();
    let settings = g.draw_settings();
    let page = settings[0] as usize;
    let texture_bits = [4, 8, 15, 15][page >> 7 & 3];
    let blending = ["B/2+F/2", "B+F", "B-F", "B+F/4"][page >> 5 & 3];
    json!({
        "frame": g.frames,
        "line": v.line,
        "status": hex32(g.status(bus.clock)),
        "display": {
            "on": on,
            "mode": hex8(mode as u8),
            "system": if v.pal { "pal" } else { "ntsc" },
            "interlaced": v.interlaced,
            "bits": if mode & 0x10 != 0 { 24 } else { 15 },
            // Where in VRAM the picture comes from, in halfwords and lines.
            "vram": [x, y],
            "size": [width, height],
            // The lines of the screen on which it starts, and after which it ends.
            "lines": [v.shown_lines.0, v.shown_lines.1],
        },
        "drawing": {
            "area": [area.0, area.1, area.2, area.3],
            "offset": [offset.0, offset.1],
            "texture_page": [(page & 0xF) * 64, (page >> 4 & 1) * 256],
            "texture_bits": texture_bits,
            "blending": blending,
            "dithered": page & 0x200 != 0,
            // As GP0's commands $E1-$E6 were written last.
            "settings": settings.map(|v| format!("${v:06X}")),
        },
        "busy_cycles": g.busy_until().saturating_sub(bus.clock),
    })
}

fn spu_json(emu: &mut Emulator) -> Value {
    emu.ps.bus.run_spu();
    let bus = &emu.ps.bus;
    let register = |n: usize| hex16(bus.spu.read(2 * n as u32, bus.clock));
    let voices: Vec<Value> = (0..spu::VOICES)
        .map(|n| {
            let v = bus.spu.voice(n);
            json!({
                "voice": n,
                "phase": v.phase,
                "level": v.level,
                "volumes": v.volumes.map(hex16),
                // $1000 is 44100 samples a second.
                "pitch": hex16(v.pitch),
                "start": hex32(v.start),
                "repeat": hex32(v.repeat),
                "address": hex32(v.address),
                "adsr": hex32(v.adsr),
                "ended": v.ended,
            })
        })
        .collect();
    let pair = |n: usize| [register(n), register(n + 1)];
    json!({
        "control": register(spu::reg::CONTROL),
        "status": register(spu::reg::STATUS),
        "main_volume": pair(spu::reg::MAIN_VOLUME),
        "reverb_volume": [register(spu::reg::REVERB_VOLUME), register(spu::reg::REVERB_VOLUME + 1)],
        "cd_volume": pair(spu::reg::CD_VOLUME),
        "voices": voices,
        "muted_voices": (0..spu::VOICES).filter(|n| bus.spu.muted >> n & 1 != 0).collect::<Vec<_>>(),
    })
}

fn drive_json(emu: &Emulator) -> Value {
    let (discs, inside) = emu.ps.discs();
    let d = emu.ps.bus.cdrom.view();
    json!({
        "discs": discs.len(),
        "disc": inside.map(|n| n + 1),
        "status": hex8(d.status),
        "mode": hex8(d.mode),
        "activity": d.activity,
        "place": msf_text(d.sector),
        "target": d.target.map(msf_text),
        "filter": { "file": d.filter.0, "channel": d.filter.1 },
        "interrupt": d.interrupt,
        "interrupts_enabled": hex8(d.interrupt_enable),
        "command_waiting": d.command_waits.map(hex8),
        "data_bytes_left": d.data_left,
    })
}

/// The interrupt controller, the timers and the DMA channels, by their registers.
fn io_json(emu: &Emulator) -> Value {
    const LINES: [&str; 11] =
        ["vblank", "gpu", "cdrom", "dma", "timer0", "timer1", "timer2", "controllers", "serial", "spu", "expansion"];
    const CHANNELS: [&str; 7] = ["mdec_in", "mdec_out", "gpu", "cdrom", "spu", "expansion", "otc"];
    let bus = &emu.ps.bus;
    let register = |at: u32| bus.peek_register(0x1F80_1000 + at).unwrap_or(0);
    let lines = |mask: u32| -> Vec<&str> {
        LINES.iter().enumerate().filter(|(i, _)| mask >> i & 1 != 0).map(|(_, name)| *name).collect()
    };
    let timers: Vec<Value> = (0..3)
        .map(|n| {
            let [count, mode, target] = [0, 4, 8].map(|r| register(0x100 + 0x10 * n + r));
            json!({ "count": count, "mode": hex16(mode as u16), "target": target })
        })
        .collect();
    let channels: Map<String, Value> = CHANNELS
        .iter()
        .zip(0..)
        .map(|(name, n)| {
            let [address, blocks, control] = [0, 4, 8].map(|r| register(0x80 + 0x10 * n + r));
            let state = json!({
                "address": hex32(address), "blocks": hex32(blocks), "control": hex32(control),
                "running": control & 1 << 24 != 0,
            });
            (name.to_string(), state)
        })
        .collect();
    json!({
        "interrupts": { "requested": lines(register(0x70)), "enabled": lines(register(0x74)) },
        "timers": timers,
        "dma": { "channels": channels, "control": hex32(register(0xF0)), "interrupts": hex32(register(0xF4)) },
        "mdec_status": hex32(register(0x824)),
    })
}

/// What is held on a controller, as set_input takes it.
fn held_names(pad: PadInput) -> Vec<String> {
    let buttons = button::NAMES.iter().filter(|(_, b)| pad.buttons & b != 0).map(|(n, _)| n.to_string());
    let sticks = ["rx", "ry", "lx", "ly"].iter().zip(pad.sticks).filter(|&(_, place)| place != 0x80);
    buttons.chain(sticks.map(|(axis, place)| format!("{axis}={place}"))).collect()
}

fn status_json(s: &Session) -> Value {
    let held: Vec<Value> = (0..2)
        .map(|port| (port, s.held(port)))
        .filter(|(port, h)| h.input.0[*port] != PadInput::default())
        .map(|(i, h)| json!({ "port": i + 1, "buttons": held_names(h.input.0[i]), "frames_left": h.frames }))
        .collect();
    let Some(emu) = &s.machine else {
        return json!({ "rom": null, "engine": s.config.engine, "paused": s.paused, "display": s.display });
    };
    let (discs, inside) = emu.ps.discs();
    json!({
        "rom": s.rom,
        "sha1": s.rom_id,
        "engine": emu.engine().name(),
        "region": format!("{:?}", emu.ps.region()).to_lowercase(),
        "bios": if emu.ps.bus.has_replacement() { "replacement" } else { "dump" },
        "discs": discs.len(),
        "disc": inside.map(|n| n + 1),
        "paused": s.paused,
        "frame": emu.ps.bus.gpu.frames,
        "cycles": emu.ps.bus.clock,
        "pc": hex32(emu.ps.cpu.pc),
        "last_stop": s.last_stop.clone().map(|out| outcome_json(&out.into())),
        "breakpoints": emu.debugger.list().len(),
        "tracing": emu.debugger.tracing(),
        "watches": emu.watch_count(),
        "cheats": emu.cheats().len(),
        // The memory cards are written here about a second after the game changes them.
        "save_file": s.battery_path(),
        "search_candidates": emu.search.as_ref().map(|m| m.count()),
        "held_input": held,
        // A movie being recorded or played sets the input frame by frame (held input and the
        // user's controllers are ignored during playback).
        "movie": s.movie_status().map(|m| json!({
            "mode": m.mode,
            "path": s.movie_path(),
            "frame": m.frame,
            "frames": m.frames,
        })),
        // Vulkan device and present mode of the window; null when headless.
        "display": s.display,
    })
}

fn cheat_json(c: &okps_emu::Cheat) -> Value {
    json!({
        "id": c.id,
        "code": c.code,
        "steps": c.steps.iter().map(|step| step.to_string()).collect::<Vec<_>>(),
        "enabled": c.enabled,
        "description": c.description,
    })
}

fn search_results(emu: &mut Emulator, limit: usize) -> Value {
    emu.search_results(limit)
        .into_iter()
        .map(|c| json!({ "addr": hex32(c.addr), "value": c.value, "previous": c.previous }))
        .collect()
}

fn watches_json(emu: &mut Emulator) -> Value {
    emu.watches()
        .into_iter()
        .map(|(w, v)| {
            json!({ "id": w.id, "label": w.label, "space": w.space, "addr": hex32(w.addr), "type": w.ty, "value": v, "freeze": w.freeze })
        })
        .collect()
}

fn breakpoints_json(emu: &Emulator) -> Value {
    emu.debugger
        .list()
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "kind": b.kind,
                "start": hex32(b.start),
                "end": hex32(b.end),
                "condition": b.condition.as_ref().map(|c| c.to_string()),
                "enabled": b.enabled,
                "hits": b.hits,
            })
        })
        .collect()
}

/// `count` instructions from `address` (the PC by default), a line each.
fn listing(emu: &Emulator, address: Option<u32>, count: u64) -> String {
    let pc = emu.ps.cpu.pc;
    let mut addr = address.unwrap_or(pc) & !3;
    let mut out = String::new();
    for _ in 0..count {
        let mark = if addr == pc { '>' } else { ' ' };
        let op = emu.ps.bus.peek_code(addr);
        let _ = writeln!(out, "{mark}{addr:08X}  {op:08X}  {}", cpu::disassemble(addr, op));
        addr = addr.wrapping_add(4);
    }
    out
}

impl OkpsServer {
    pub fn new(emu: EmuHandle) -> Self {
        Self { emu, tool_router: Self::tool_router() }
    }

    /// Run `f` on the emulation thread; `Err` becomes a tool error the client sees.
    async fn session<F>(&self, f: F) -> ToolResult
    where
        F: FnOnce(&mut Session) -> Result<Value, String> + Send + 'static,
    {
        tools::call(&self.emu, f).await
    }

    /// Like [`Self::session`] with the loaded emulator.
    async fn emu<F>(&self, f: F) -> ToolResult
    where
        F: FnOnce(&mut Emulator) -> Result<Value, String> + Send + 'static,
    {
        self.session(|s| f(s.machine().msg()?)).await
    }

    /// Run `f` producing a whole tool result (e.g. with an image).
    async fn raw<F>(&self, f: F) -> ToolResult
    where
        F: FnOnce(&mut Session) -> Result<CallToolResult, String> + Send + 'static,
    {
        tools::call_raw(&self.emu, f).await
    }
}

#[tool_router]
impl OkpsServer {
    // ------------------------------------------------------------------ control

    #[tool(
        description = "Load a PlayStation game and power on: a disc image (.cue with its .bin files, .chd, or one file of sectors: .iso, .img), a playlist of a game's discs (.m3u), a program (.exe), or a dump of the console's BIOS, which runs without a disc. Saved cheats and the memory cards (save_file in the result) are applied."
    )]
    async fn load_rom(&self, Parameters(p): Parameters<LoadRom>) -> ToolResult {
        self.session(move |s| {
            if let Some(kind) = p.engine {
                s.set_engine(kind);
            }
            let emu = s.load_rom(std::path::Path::new(&p.path)).msg()?;
            let tracks: Vec<Value> = emu.ps.discs().0.first().map_or_else(Vec::new, |disc| {
                let kind = |t: &okps_core::disc::Track| if t.kind == Kind::Audio { "audio" } else { "data" };
                disc.tracks
                    .iter()
                    .map(|t| json!({ "number": t.number, "kind": kind(t), "start": msf_text(t.start) }))
                    .collect()
            });
            let cheats = emu.cheats().len();
            let mut status = status_json(s);
            status["tracks"] = tracks.into();
            status["cheats_loaded"] = cheats.into();
            if s.battery_path().is_some() {
                // Said here rather than in every status: right after loading is when a caller
                // picks the file it experiments on.
                status["save_file_shared"] = json!(
                    "save_file is the memory cards: every ok-emu that runs this game's file, the user's \
                     window included, reads it at power-on and writes it about a second after the game \
                     changes a card (not while a movie plays) and on quit"
                );
            }
            Ok(status)
        })
        .await
    }

    #[tool(
        description = "Press the reset button, or power cycle with hard=true. A movie being recorded stores it; one being played stops."
    )]
    async fn reset(&self, Parameters(p): Parameters<Reset>) -> ToolResult {
        self.session(move |s| {
            s.reset(p.hard).msg()?;
            Ok(status_json(s))
        })
        .await
    }

    #[tool(description = "Pause emulation.")]
    async fn pause(&self) -> ToolResult {
        self.session(|s| {
            s.paused = true;
            Ok(status_json(s))
        })
        .await
    }

    #[tool(description = "Resume real-time emulation (it pauses again by itself on a breakpoint).")]
    async fn resume(&self) -> ToolResult {
        self.session(|s| {
            s.machine().msg()?;
            s.paused = false;
            s.last_stop = None;
            Ok(status_json(s))
        })
        .await
    }

    #[tool(
        description = "Pause and run instructions one at a time (default 1, at most 1000000), stopping early on breakpoints. An interrupt's handler counts as any."
    )]
    async fn step_instruction(&self, Parameters(p): Parameters<Count>) -> ToolResult {
        self.session(move |s| {
            let out = s.step(p.count.unwrap_or(1).clamp(1, 1_000_000)).msg()?;
            let emu = s.machine().msg()?;
            Ok(json!({ "outcome": outcome_json(&out), "cpu": cpu_json(emu) }))
        })
        .await
    }

    #[tool(
        description = "Pause and run whole frames (default 1, at most 36000), stopping early on breakpoints or at the end of a movie being played. A frame ends below the picture's last line. Held input (set_input) counts down per frame."
    )]
    async fn step_frame(&self, Parameters(p): Parameters<Count>) -> ToolResult {
        self.session(move |s| {
            let n = p.count.unwrap_or(1).clamp(1, 36_000);
            s.paused = true;
            let mut ran = 0;
            let mut out = RunOutcome::Frame;
            while ran < n {
                out = s.run_frame().msg()?.into();
                if out == RunOutcome::MovieEnd {
                    break; // Nothing ran.
                }
                ran += 1;
                if out != RunOutcome::Frame {
                    break;
                }
            }
            let emu = s.machine().msg()?;
            Ok(json!({
                "outcome": outcome_json(&out),
                "frames_run": ran,
                "frame": emu.ps.bus.gpu.frames,
                "pc": hex32(emu.ps.cpu.pc),
            }))
        })
        .await
    }

    #[tool(
        description = "Pause and run until the next instruction is at `pc` or the frame counter reaches `frame` (give one; none = until a breakpoint), or `max_frames` frames pass (default 600, at most 36000). outcome.stop is \"reached\", \"breakpoint\", \"movie_end\" (the movie being played ended) or \"frame\" (gave up after `max_frames` frames without reaching the target)."
    )]
    async fn run_until(&self, Parameters(p): Parameters<RunUntil>) -> ToolResult {
        self.session(move |s| {
            let until = match (p.pc, p.frame) {
                (Some(_), Some(_)) => return Err("give at most one of pc, frame".into()),
                (Some(pc), None) => Until::Pc(pc.u32()?),
                (None, Some(f)) => Until::Frame(f),
                (None, None) => Until::Break,
            };
            let out = s.run_until(until, p.max_frames.unwrap_or(600).min(36_000)).msg()?;
            let emu = s.machine().msg()?;
            Ok(json!({ "outcome": outcome_json(&out), "frame": emu.ps.bus.gpu.frames, "cpu": cpu_json(emu) }))
        })
        .await
    }

    #[tool(
        description = "Emulator status: game, engine, region, BIOS (a dump or okps's replacement), the disc in the drive, paused, frame and cycle counters, last stop, debugger and cheat counts, held input, the input movie being recorded or played, and the window's Vulkan device and present mode (display; null when headless)."
    )]
    async fn get_status(&self) -> ToolResult {
        self.session(|s| Ok(status_json(s))).await
    }

    // ------------------------------------------------------------------ state

    #[tool(
        description = "The processor's registers, those of its system coprocessor for exceptions, the next instruction, the cycle counter and the line of the picture."
    )]
    async fn get_cpu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(cpu_json(emu))).await
    }

    #[tool(description = "Set registers of the processor; the others are unchanged.")]
    async fn set_cpu_registers(&self, Parameters(p): Parameters<SetCpu>) -> ToolResult {
        self.emu(move |emu| {
            // All are checked before any is set.
            let mut general = [None; 32];
            let mut named = std::collections::BTreeMap::new();
            for (name, v) in p.registers {
                let (name, v) = (name.trim().to_ascii_lowercase(), v.u32()?);
                match REGISTER_NAMES.iter().position(|&n| n == name) {
                    Some(0) => return Err("the register zero is 0".into()),
                    Some(n) => general[n] = Some(v),
                    None if ["pc", "hi", "lo", "sr", "cause", "epc"].contains(&name.as_str()) => {
                        named.insert(name, v);
                    }
                    None => return Err(format!("no register is named '{name}'")),
                }
            }
            if named.get("pc").is_some_and(|pc| pc & 3 != 0) {
                return Err("instructions are at multiples of 4".into());
            }
            for (n, v) in general.into_iter().enumerate() {
                if let Some(v) = v {
                    emu.ps.cpu.set_register(n, v);
                }
            }
            for (name, v) in named {
                let c = &mut emu.ps.cpu;
                match name.as_str() {
                    "pc" => emu.set_pc(v),
                    "hi" => c.hi = v,
                    "lo" => c.lo = v,
                    "sr" => c.cop0.sr = v & sr::WRITABLE,
                    "cause" => c.cop0.cause = v & !cpu::CAUSE_IRQ,
                    _ => c.cop0.epc = v,
                }
            }
            Ok(cpu_json(emu))
        })
        .await
    }

    #[tool(
        description = "The geometry coprocessor's (GTE's) registers: vectors, matrices, the results of its last command."
    )]
    async fn get_gte_state(&self) -> ToolResult {
        self.emu(|emu| Ok(gte_json(emu))).await
    }

    #[tool(
        description = "GPU state: where the picture is, the display's mode and the part of VRAM that it shows, the drawing area, offset, texture page and blending, the status register and how long it still draws."
    )]
    async fn get_gpu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(gpu_json(emu))).await
    }

    #[tool(
        description = "The SPU: its volumes and control, and each voice's phase, level, volumes, pitch and addresses in SPU RAM."
    )]
    async fn get_spu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(spu_json(emu))).await
    }

    #[tool(description = "The interrupt controller, the timers, the DMA channels and the MDEC's status.")]
    async fn get_io_state(&self) -> ToolResult {
        self.emu(|emu| Ok(io_json(emu))).await
    }

    // ------------------------------------------------------------------ disc

    #[tool(description = "The CD-ROM drive: which disc is in it, what it does and where, its mode and interrupts.")]
    async fn get_drive_state(&self) -> ToolResult {
        self.emu(|emu| Ok(drive_json(emu))).await
    }

    #[tool(
        description = "Open the drive's lid, or close it over a disc of the game's playlist, as the next frame starts. A game that asks for another disc wants to see the lid open for a while: open, step_frame 60, close. A movie being recorded stores it."
    )]
    async fn drive(&self, Parameters(p): Parameters<Drive>) -> ToolResult {
        self.session(move |s| {
            let event = match (p.action, p.disc) {
                (DriveAction::Open, None) => DriveEvent::Open,
                (DriveAction::Open, Some(_)) => return Err("only close takes a disc".into()),
                (DriveAction::Close, None) => DriveEvent::Next,
                (DriveAction::Close, Some(0)) => return Err("discs are counted from 1 on".into()),
                (DriveAction::Close, Some(n)) => DriveEvent::Insert(n - 1),
            };
            s.post_event(event).msg()?;
            Ok(json!({ "at_next_frame": format!("{event:?}").to_lowercase() }))
        })
        .await
    }

    #[tool(
        description = "List a directory of the disc in the drive: names, sizes and places. The game's program is named in SYSTEM.CNF."
    )]
    async fn list_files(&self, Parameters(p): Parameters<ListFiles>) -> ToolResult {
        self.emu(move |emu| {
            let (discs, inside) = emu.ps.discs();
            let disc = &discs[inside.ok_or("no disc is in the drive")?];
            let mut at = disc.root().ok_or("the disc has no directory")?;
            let directory = p.directory.unwrap_or_default();
            for part in directory.split(['\\', '/']).filter(|part| !part.is_empty()) {
                let entries = disc.directory(at);
                let found = entries.iter().find(|f| f.is_directory && f.name.eq_ignore_ascii_case(part));
                let found = found.ok_or_else(|| format!("the disc has no directory '{part}'"))?;
                at = (found.sector, found.size);
            }
            let file = |f: okps_core::disc::DiscFile| {
                json!({ "name": f.name, "bytes": f.size, "place": msf_text(f.sector), "directory": f.is_directory })
            };
            Ok(disc.directory(at).into_iter().map(file).collect())
        })
        .await
    }

    #[tool(description = "What the program printed by way of the BIOS (its TTY), the last 64 KiB at most.")]
    async fn get_output(&self) -> ToolResult {
        self.emu(|emu| Ok(Value::String(emu.output().to_owned()))).await
    }

    // ------------------------------------------------------------------ memory

    #[tool(description = "Hex dump of memory. The cpu space reads without effects, 0 where nothing answers.")]
    async fn read_memory(&self, Parameters(p): Parameters<ReadMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            let len = p.length.unwrap_or(256).clamp(1, 4096) as usize;
            let data = emu.read_memory(p.space, addr, len).msg()?;
            let digits = if p.space == okps_emu::MemSpace::Cpu { 8 } else { 6 };
            Ok(Value::String(hexdump(addr, &data, digits)))
        })
        .await
    }

    #[tool(
        description = "Write bytes. cpu space: memory directly (the BIOS too); registers get the processor's writes, four bytes at a multiple of 4 as a word, the low byte first (GP1: address 1F801814, data 00000003 switches the display on)."
    )]
    async fn write_memory(&self, Parameters(p): Parameters<WriteMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            emu.write_memory(p.space, addr, &p.data.0).msg()?;
            Ok(Value::String(format!("wrote {} bytes at ${addr:08X} ({:?})", p.data.0.len(), p.space)))
        })
        .await
    }

    #[tool(description = "Disassemble code (default: from the PC, '>' marks it).")]
    async fn disassemble(&self, Parameters(p): Parameters<Disassemble>) -> ToolResult {
        self.emu(move |emu| {
            let address = p.address.map(Num::u32).transpose()?;
            Ok(Value::String(listing(emu, address, p.count.unwrap_or(16).clamp(1, 256))))
        })
        .await
    }

    // ------------------------------------------------------------------ search & watch

    #[tool(
        description = "Start a value search: snapshot every candidate address (default: RAM and the scratchpad in the cpu space, all of another space). Narrow it with memsearch_filter."
    )]
    async fn memsearch_start(&self, Parameters(p): Parameters<SearchStart>) -> ToolResult {
        self.emu(move |emu| {
            let usual = memory::search_ranges(&emu.ps, p.space).first().copied().unwrap_or_default();
            let range = match (p.start, p.end) {
                (None, None) => None,
                (start, end) => {
                    let range = (start.map_or(Ok(usual.0), Num::u32)?, end.map_or(Ok(usual.1), Num::u32)?);
                    if range.0 > range.1 || range.1 as usize >= p.space.size(&emu.ps) {
                        return Err(format!("${:08X}-${:08X} is no part of the space", range.0, range.1));
                    }
                    // A search keeps every candidate.
                    if range.1 - range.0 >= 0x80_0000 {
                        return Err("a search covers 8 MiB at most".into());
                    }
                    Some(range)
                }
            };
            let n = emu.search_start(p.space, p.ty, range);
            Ok(json!({ "candidates": n, "space": p.space, "type": p.ty }))
        })
        .await
    }

    #[tool(
        description = "Keep the search candidates matching a comparison against `value` or against the previous snapshot; the current values become the new snapshot."
    )]
    async fn memsearch_filter(&self, Parameters(p): Parameters<SearchFilter>) -> ToolResult {
        self.emu(move |emu| {
            let value = || p.value.ok_or_else(|| format!("{:?} needs a value", p.op));
            let filter = match p.op {
                FilterOp::Eq => Filter::Eq(value()?),
                FilterOp::Ne => Filter::Ne(value()?),
                FilterOp::Lt => Filter::Lt(value()?),
                FilterOp::Gt => Filter::Gt(value()?),
                FilterOp::Changed => Filter::Changed,
                FilterOp::Unchanged => Filter::Unchanged,
                FilterOp::Increased => Filter::Increased,
                FilterOp::Decreased => Filter::Decreased,
                FilterOp::IncreasedBy => Filter::IncreasedBy(value()?),
                FilterOp::DecreasedBy => Filter::DecreasedBy(value()?),
            };
            let n = emu.search_filter(filter).msg()?;
            Ok(json!({ "candidates": n, "results": search_results(emu, p.limit.unwrap_or(20)) }))
        })
        .await
    }

    #[tool(description = "List search candidates with their current and previous values.")]
    async fn memsearch_results(&self, Parameters(p): Parameters<Limit>) -> ToolResult {
        self.emu(move |emu| {
            let s = emu.search.as_ref().ok_or("no search in progress; call memsearch_start")?;
            Ok(json!({ "candidates": s.count(), "results": search_results(emu, p.limit.unwrap_or(100)) }))
        })
        .await
    }

    #[tool(description = "Add a watched value, optionally frozen (written before every frame).")]
    async fn watch_add(&self, Parameters(p): Parameters<WatchAdd>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            if addr as usize + p.ty.width() > p.space.size(&emu.ps) {
                return Err(format!("${addr:08X} is outside the {:?} space", p.space));
            }
            let id = emu.add_watch(&p.label, p.space, addr, p.ty, p.freeze);
            Ok(json!({ "id": id, "watches": watches_json(emu) }))
        })
        .await
    }

    #[tool(description = "List watched values with their current values.")]
    async fn watch_list(&self) -> ToolResult {
        self.emu(|emu| Ok(watches_json(emu))).await
    }

    #[tool(description = "Remove a watched value.")]
    async fn watch_remove(&self, Parameters(p): Parameters<Id>) -> ToolResult {
        self.emu(move |emu| {
            if !emu.remove_watch(p.id) {
                return Err(format!("no watch #{}", p.id));
            }
            Ok(watches_json(emu))
        })
        .await
    }

    // ------------------------------------------------------------------ debugger

    #[tool(
        description = "Add a breakpoint on a range of the processor's addresses (those of RAM and the scratchpad in any segment). While any breakpoint is enabled, frames run in the interpreter an instruction at a time. A read or write breakpoint stops after the instruction that made the access; addr and value in the stop are of the access."
    )]
    async fn breakpoint_add(&self, Parameters(p): Parameters<BreakpointAdd>) -> ToolResult {
        self.emu(move |emu| {
            let start = p.address.u32()?;
            let end = p.end.map_or(Ok(start), Num::u32)?;
            let id = emu.add_breakpoint(p.kind, start, end, p.condition.as_deref()).msg()?;
            Ok(json!({ "id": id, "breakpoints": breakpoints_json(emu) }))
        })
        .await
    }

    #[tool(description = "List breakpoints with hit counts.")]
    async fn breakpoint_list(&self) -> ToolResult {
        self.emu(|emu| Ok(breakpoints_json(emu))).await
    }

    #[tool(description = "Remove a breakpoint.")]
    async fn breakpoint_remove(&self, Parameters(p): Parameters<Id>) -> ToolResult {
        self.emu(move |emu| {
            if !emu.remove_breakpoint(p.id) {
                return Err(format!("no breakpoint #{}", p.id));
            }
            Ok(breakpoints_json(emu))
        })
        .await
    }

    #[tool(
        description = "Instruction trace: per instruction its address and text, the registers before it, the line of the picture (V) and the cycle counter (CYC). Pass enable=N to start recording the last N instructions, enable=0 to stop."
    )]
    async fn get_trace(&self, Parameters(p): Parameters<Trace>) -> ToolResult {
        self.emu(move |emu| {
            if let Some(n) = p.enable {
                emu.set_trace(n.min(1_000_000));
            }
            if !emu.debugger.tracing() {
                return Ok(Value::String("tracing is off; call get_trace with enable=N to start".into()));
            }
            let lines = emu.debugger.trace(p.count.unwrap_or(64));
            if lines.is_empty() {
                return Ok(Value::String("tracing is on; no instructions recorded yet".into()));
            }
            Ok(Value::String(lines.join("\n")))
        })
        .await
    }

    // ------------------------------------------------------------------ input & video

    #[tool(
        description = "Hold controller buttons (combined with the local keyboard and gamepads) for a number of frames, or until changed. Then use step_frame or resume to let the game see them. A movie being recorded records them; one being played ignores them."
    )]
    async fn set_input(&self, Parameters(p): Parameters<SetInput>) -> ToolResult {
        self.session(move |s| {
            let port = match p.port.unwrap_or(1) {
                n @ 1..=2 => usize::from(n - 1),
                n => return Err(format!("port must be 1 or 2, got {n}")),
            };
            let pad = if p.buttons.is_empty() { PadInput::default() } else { parse_pad(&p.buttons.join("+"))? };
            s.hold_pad(port, pad, p.frames);
            Ok(status_json(s)["held_input"].take())
        })
        .await
    }

    #[tool(
        description = "Screenshot of the last completed frame as a PNG image, of 256 to 640 columns and 240 lines (PAL 288; twice as many interlaced), as the game sets the GPU."
    )]
    async fn screenshot(&self, Parameters(p): Parameters<Scale>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 1)?;
            let emu = s.machine().msg()?;
            let picture = emu.picture();
            let png = if k == 1 {
                picture_to_png(&Emulator::video(), picture).msg()?
            } else {
                let rgba = Emulator::video().rgba(picture);
                let mut img = ok_debug::image::Image::new(picture.width, picture.height);
                for (i, px) in rgba.chunks_exact(4).enumerate() {
                    img.put(i as u32 % picture.width, i as u32 / picture.width, [px[0], px[1], px[2]]);
                }
                img.scaled(k).to_png().msg()?
            };
            Ok(tools::png_result(&png, format!("frame {}", emu.ps.bus.gpu.frames)))
        })
        .await
    }

    #[tool(
        description = "Render a part of VRAM (all of it by default) as an image: as colours, or as texels of 4 or 8 bits in the colours of a palette in VRAM."
    )]
    async fn render_vram(&self, Parameters(p): Parameters<RenderVram>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 1)?;
            let (x, y) = (p.x.unwrap_or(0).min(1023), p.y.unwrap_or(0).min(511));
            // The dots of three halfwords, for whole numbers.
            let dots = match p.bits {
                Dots::Direct => 3,
                Dots::Deep => 2,
                Dots::Byte => 6,
                Dots::Nibble => 12,
            };
            let across = ((1024 - x) * dots / 3).max(1);
            let lines = if matches!(p.bits, Dots::Byte | Dots::Nibble) { 256 } else { 512 };
            let size = (p.width.unwrap_or(across).clamp(1, across), p.height.unwrap_or(lines).clamp(1, 512 - y));
            if size.0 * size.1 * k * k > 1 << 23 {
                return Err("the image is too large: ask for a part, or a smaller scale".into());
            }
            let emu = s.machine().msg()?;
            let img = views::vram(&emu.ps.bus.gpu, (x, y), size, p.bits, p.palette.map(|[x, y]| (x, y))).scaled(k);
            let text = format!("{} x {} dots of VRAM from ({x}, {y}) on", size.0, size.1);
            Ok(tools::png_result(&img.to_png().msg()?, text))
        })
        .await
    }

    #[tool(
        description = "Leave voices of the SPU out of the sound from now on (an empty list: none), without the game noticing: for finding which plays something."
    )]
    async fn mute_voices(&self, Parameters(p): Parameters<MuteVoices>) -> ToolResult {
        self.emu(move |emu| {
            if let Some(n) = p.voices.iter().find(|&&n| usize::from(n) >= spu::VOICES) {
                return Err(format!("the voices are 0-23, not {n}"));
            }
            emu.ps.bus.run_spu();
            emu.ps.bus.spu.muted = p.voices.iter().fold(0, |mask, n| mask | 1 << n);
            Ok(json!({ "muted_voices": p.voices }))
        })
        .await
    }

    // ------------------------------------------------------------------ save states

    #[tool(description = "Save the machine state to a file (default: the game's slot used by F5/F8).")]
    async fn save_state(&self, Parameters(p): Parameters<StateFile>) -> ToolResult {
        self.session(move |s| {
            let path = p.path.map(std::path::PathBuf::from).or_else(|| s.state_path()).ok_or("no path given")?;
            let data = s.machine().msg()?.save_state();
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir).msg()?;
            }
            std::fs::write(&path, &data).msg()?;
            Ok(json!({ "path": path, "bytes": data.len() }))
        })
        .await
    }

    #[tool(
        description = "Load a machine state saved by save_state (or the F5 hotkey) for the same game. A movie being recorded or played stops."
    )]
    async fn load_state(&self, Parameters(p): Parameters<StateFile>) -> ToolResult {
        self.session(move |s| {
            let path = p.path.map(std::path::PathBuf::from).or_else(|| s.state_path()).ok_or("no path given")?;
            let data = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            s.load_state(&data).msg()?;
            Ok(status_json(s))
        })
        .await
    }

    // ------------------------------------------------------------------ cheats

    #[tool(
        description = "Add and enable a cheat: GameShark and Action Replay codes (80012345 0063, with conditions, repeats and the like) or raw ones (80012345:63 a byte, 80012344:0063 a halfword, 80012344:00000063 a word, 80012345:03:63 with the value it must hold), lines joined by + or line ends. It does its writes before every frame. The game's cheat list is saved."
    )]
    async fn cheat_add(&self, Parameters(p): Parameters<CheatAdd>) -> ToolResult {
        self.session(move |s| {
            let emu = s.machine().msg()?;
            let id = emu.add_cheat(&p.code, &p.description).msg()?;
            let cheat = emu.cheats().iter().find(|c| c.id == id).map(cheat_json);
            s.save_cheats().msg()?;
            Ok(json!(cheat))
        })
        .await
    }

    #[tool(description = "List cheats with what their lines do.")]
    async fn cheat_list(&self) -> ToolResult {
        self.emu(|emu| Ok(emu.cheats().iter().map(cheat_json).collect())).await
    }

    #[tool(description = "Remove a cheat (the game's cheat list is saved).")]
    async fn cheat_remove(&self, Parameters(p): Parameters<Id>) -> ToolResult {
        self.session(move |s| {
            let emu = s.machine().msg()?;
            if !emu.remove_cheat(p.id) {
                return Err(format!("no cheat #{}", p.id));
            }
            let list: Value = emu.cheats().iter().map(cheat_json).collect();
            s.save_cheats().msg()?;
            Ok(list)
        })
        .await
    }

    #[tool(description = "Enable or disable a cheat (the game's cheat list is saved).")]
    async fn cheat_toggle(&self, Parameters(p): Parameters<CheatToggle>) -> ToolResult {
        self.session(move |s| {
            let emu = s.machine().msg()?;
            if !emu.set_cheat_enabled(p.id, p.enabled) {
                return Err(format!("no cheat #{}", p.id));
            }
            let list: Value = emu.cheats().iter().map(cheat_json).collect();
            s.save_cheats().msg()?;
            Ok(list)
        })
        .await
    }

    // ------------------------------------------------------------------ counters

    #[tool(
        description = "The counts of the work emulation took that `ok-emu bench` reports, added up since the game was loaded and named as the columns of bench's --frame-log (documented in okps-core's counters.rs and okps-jit's JitStats): the processor's cycles, what the GPU drew, and the JIT's. Subtract two calls for the work in between, such as a step_frame: load_state and power cycles set none of them back."
    )]
    async fn get_counters(&self) -> ToolResult {
        self.emu(|emu| {
            let counts: serde_json::Map<String, Value> =
                Work::of(emu).fields().into_iter().map(|(name, count)| (name.to_owned(), count.into())).collect();
            Ok(json!({
                "frame": emu.ps.bus.gpu.frames,
                "engine": emu.engine().name(),
                "counts": counts,
            }))
        })
        .await
    }

    // ------------------------------------------------------------------ JIT

    #[tool(
        description = "Show the JIT's block at an address (default: the PC): its instructions, where it ends, whether it is compiled or left to the interpreter, and the x86-64 code compiled for it."
    )]
    async fn jit_block_info(&self, Parameters(p): Parameters<JitBlock>) -> ToolResult {
        self.emu(move |emu| {
            let pc = p.address.map_or(Ok(emu.ps.cpu.pc), Num::u32)?;
            if emu.engine().stats().is_none() {
                return Err("the interpreter is running; load the game with engine=jit".into());
            }
            let info = emu
                .jit_block_info(pc)
                .ok_or_else(|| format!("no block at {}: its first instruction is the interpreter's", hex32(pc)))?;
            let state = match info.dispatched {
                Dispatched::Nothing => "not compiled yet",
                Dispatched::Compiled => "compiled",
                Dispatched::Interpreter => "left to the interpreter",
            };
            let mut out = format!(
                "block {}: {} instruction{}, {state}\n",
                hex32(pc),
                info.guest.len() - 1,
                if info.guest.len() == 2 { "" } else { "s" },
            );
            out.push_str(&info.guest.join("\n"));
            if let Some(h) = &info.host {
                let _ = write!(
                    out,
                    "\n\nx86-64 code at {:#x} ({} bytes):\n{}",
                    h.addr,
                    h.bytes.len(),
                    h.listing.join("\n")
                );
            }
            Ok(Value::String(out))
        })
        .await
    }

    #[tool(description = "Discard all JIT-compiled code.")]
    async fn jit_flush(&self) -> ToolResult {
        self.emu(|emu| {
            emu.flush_code();
            Ok(Value::String("compiled code discarded".into()))
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OkpsServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ok-emu", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}
