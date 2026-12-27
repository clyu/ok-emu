//! The MCP tools.

use std::fmt::Write as _;

use ok_api::{Machine, Work as _};
use ok_mcp::tools::{self, OrMsg, ToolResult, hexdump, scale_arg};
use ok_run::media::picture_to_png;
use okmd_core::io::buttons;
use okmd_core::vdp::render::LAYERS;
use okmd_core::{counters, m68k, z80};
use okmd_emu::machine::parse_buttons;
use okmd_emu::work::Work;
use okmd_emu::{
    CheatEffect, Dispatched, Emulator, Filter, MemSpace, RunOutcome, Session, SessionExt, Until, memory, views,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::{Value, json};

use crate::EmuHandle;
use crate::params::*;

const INSTRUCTIONS: &str = "\
OK-MD, the Mega Drive/Genesis core of ok-emu. Addresses and register values in arguments are \
JSON integers (decimal) or hex strings (\"FF0010\", \"$FF0010\", \"0xFF0010\"); addresses of \
the 68000 are 24 bits. Counts and frame numbers are integers. Addresses in results are hex \
strings. Memory spaces: cpu (the 68000's, reads without effects), ram (64 KiB, $FF0000-$FFFFFF \
of the cpu space, which has it again every 64 KiB from $E00000 on), sram, rom (by offset in the \
image), vram, cram, vsram, z80_ram. Stepping tools (step_instruction, step_frame, run_until) \
pause the emulator first; resume lets it run in real time. Typical cheat hunt: memsearch_start, \
change the value in game (set_input + step_frame), memsearch_filter, repeat, then watch_add or \
cheat_add \"FF0010:09\".";

/// The tool set; one instance per client connection.
#[derive(Clone)]
pub struct OkmdServer {
    emu: EmuHandle,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for OkmdServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OkmdServer").finish_non_exhaustive()
    }
}

fn hex8(v: u8) -> String {
    format!("${v:02X}")
}

fn hex16(v: u16) -> String {
    format!("${v:04X}")
}

fn hex24(v: u32) -> String {
    format!("${v:06X}")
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
            "pc": hex24(b.pc),
            "addr": b.addr.map(hex24),
            "value": b.value.map(hex16),
            "line": b.line,
        }),
    }
}

/// The flags in `v`, named from bit 7 on, upper case for those set.
fn flags_text(v: u8, names: &str) -> String {
    let shift = 8 - names.len();
    names
        .chars()
        .enumerate()
        .map(|(i, c)| if v & (0x80 >> (i + shift)) != 0 { c } else { c.to_ascii_lowercase() })
        .collect()
}

fn cpu_json(emu: &Emulator) -> Value {
    let bus = &emu.md.bus;
    let r = &emu.md.cpu.regs;
    json!({
        "pc": hex24(r.pc & 0xFF_FFFF),
        "d": r.d.map(hex32),
        "a": r.a.map(hex32),
        "usp": hex32(r.usp()),
        "ssp": hex32(r.ssp()),
        "sr": hex16(r.sr()),
        "flags": flags_text(r.ccr, "XNZVC"),
        "supervisor": r.supervisor(),
        "interrupt_mask": r.mask(),
        "state": format!("{:?}", r.state).to_lowercase(),
        "next": m68k::disassemble(r.pc, &mut |a| bus.peek16(a)).0,
        "cycles": bus.clock,
        "line": bus.vdp.line,
    })
}

fn vdp_json(emu: &Emulator) -> Value {
    let v = &emu.md.bus.vdp;
    let r = &v.regs;
    let d = v.describe();
    let cells = |size: u8| if size & 3 == 3 { 128 } else { 32 << (size & 1) };
    let target = match d.code & 0xF {
        0 => "vram read",
        1 => "vram write",
        3 => "cram write",
        4 => "vsram read",
        5 => "vsram write",
        8 => "cram read",
        12 => "vram read, bytes",
        _ => "none",
    };
    let interlace = ["none", "same lines twice", "none", "doubled lines"][usize::from(r[12] >> 1 & 3)];
    let scrolled_by =
        ["picture", "line, with the first 8 entries over and over", "row of cells", "line"][usize::from(r[11] & 3)];
    let window = |r: u8, side: [&str; 2], unit: u8| {
        format!("{} {}", if r & 0x80 != 0 { side[1] } else { side[0] }, (r & 31) * unit)
    };
    json!({
        "frame": v.frames,
        "line": v.line,
        "dot": d.dot,
        "registers": r.map(hex8),
        "status": hex16(v.status()),
        "test_register": hex16(v.test),
        "display": r[1] & 0x40 != 0,
        "width": if v.h40() { 320 } else { 256 },
        "height": v.height(),
        "interlace": interlace,
        "shadow_highlight": r[12] & 8 != 0,
        "background_colour": r[7] & 0x3F,
        "planes": {
            "a": hex16(u16::from(r[2] & 0x38) << 10),
            "b": hex16(u16::from(r[4] & 7) << 13),
            "window": hex16(u16::from(r[3] & if v.h40() { 0x3C } else { 0x3E }) << 10),
            "cells": [cells(r[16]), cells(r[16] >> 4)],
            "window_columns": window(r[17], ["left of", "from"], 2),
            "window_rows": window(r[18], ["above", "from"], 1),
        },
        "horizontal_scroll": {
            "table": hex16(u16::from(r[13] & 0x3F) << 10),
            "by": scrolled_by,
        },
        "vertical_scroll": {
            "by": if r[11] & 4 != 0 { "2 columns" } else { "picture" },
            "a": v.vsram.iter().step_by(2).take(if r[11] & 4 != 0 { 20 } else { 1 }).collect::<Vec<_>>(),
            "b": v.vsram.iter().skip(1).step_by(2).take(if r[11] & 4 != 0 { 20 } else { 1 }).collect::<Vec<_>>(),
        },
        "sprite_table": hex16(v.sprite_table() as u16),
        "interrupts": {
            "vertical": { "enabled": r[1] & 0x20 != 0, "requested": d.vint },
            "horizontal": { "enabled": r[0] & 0x10 != 0, "requested": d.hint, "every_lines": u16::from(r[10]) + 1 },
        },
        "port": {
            "address": hex24(d.address),
            "code": hex8(d.code),
            "target": target,
            "increment": r[15],
            "words_waiting": d.waiting,
        },
        "dma": {
            "running": d.dma,
            "enabled": r[1] & 0x10 != 0,
            "words_left": u16::from_le_bytes([r[19], r[20]]),
            "source": hex24(u32::from(r[23] & 0x7F) << 17 | u32::from(r[22]) << 9 | u32::from(r[21]) << 1),
        },
        "hidden_layers": names_of(&LAYERS, v.renderer.hidden),
    })
}

/// The sprites in the order of their links, which is that of their priority.
fn sprites_json(emu: &Emulator) -> Value {
    let v = &emu.md.bus.vdp;
    let total = if v.h40() { 80 } else { 64 };
    let word = |at: usize| u16::from_be_bytes([v.vram[at & 0xFFFF], v.vram[(at + 1) & 0xFFFF]]);
    let mut sprites = Vec::new();
    let mut index = 0;
    while sprites.len() < total {
        let at = v.sprite_table() as usize + 8 * index;
        let [y, size, tile, x] = [0, 2, 4, 6].map(|i| word(at + i));
        sprites.push(json!({
            "index": index,
            "x": i32::from(x & 0x1FF) - 128,
            "y": i32::from(y & 0x3FF) - 128,
            "cells": [(size >> 10 & 3) + 1, (size >> 8 & 3) + 1],
            "tile": hex16(tile & 0x7FF),
            "palette": tile >> 13 & 3,
            "priority": tile & 0x8000 != 0,
            "flip": [tile & 0x800 != 0, tile & 0x1000 != 0],
        }));
        index = usize::from(size & 0x7F);
        if index == 0 || index >= total {
            break;
        }
    }
    sprites.into()
}

fn z80_json(emu: &Emulator) -> Value {
    let s = &emu.md.bus.sub;
    let c = &s.cpu;
    let pair = |high: usize, low: usize| hex16(u16::from_be_bytes([c.alt[high], c.alt[low]]));
    let alternate = json!({ "af": pair(z80::A, z80::F), "bc": pair(z80::B, z80::C), "de": pair(z80::D, z80::E), "hl": pair(z80::H, z80::L) });
    json!({
        "pc": hex16(c.pc),
        "af": hex16(c.af()),
        "bc": hex16(c.pair(z80::B)),
        "de": hex16(c.pair(z80::D)),
        "hl": hex16(c.pair(z80::H)),
        "alternate": alternate,
        "ix": hex16(c.ix),
        "iy": hex16(c.iy),
        "sp": hex16(c.sp),
        "i": hex8(c.i),
        "r": hex8(c.refresh),
        "flags": flags_text(c.r[z80::F], "SZYHXPNC"),
        "interrupts_enabled": c.iff1,
        "interrupt_mode": c.im,
        "halted": c.halted,
        "next": z80::disassemble(c.pc, &mut |a| s.ram()[usize::from(a) & 0x1FFF]).0,
        "in_reset": s.reset,
        "bus_requested": s.requested,
        "window": hex24(u32::from(s.bank) << 15),
    })
}

fn sound_json(emu: &Emulator) -> Value {
    let sound = emu.md.bus.sound.settled();
    let fm: Vec<Value> = (0..6)
        .map(|i| {
            let (frequency, block, attenuations, keys) = sound.fm.channel(i);
            let bank = if i >= 3 { 0x100 } else { 0 };
            let [feedback, output] = [0xB0, 0xB4].map(|r| sound.fm.registers[bank + r + i % 3]);
            json!({
                "channel": i + 1,
                "frequency": frequency,
                "block": block,
                "algorithm": feedback & 7,
                "feedback": feedback >> 3 & 7,
                "left": output & 0x80 != 0,
                "right": output & 0x40 != 0,
                "operators": { "keyed_on": keys, "attenuation": attenuations },
            })
        })
        .collect();
    let registers = &sound.fm.registers;
    json!({
        "ym2612": {
            "channels": fm,
            "dac": { "on": registers[0x2B] & 0x80 != 0, "value": hex8(registers[0x2A]) },
            "lfo": hex8(registers[0x22]),
            "timers": {
                "a": u16::from(registers[0x24]) << 2 | u16::from(registers[0x25] & 3),
                "b": registers[0x26],
                "mode": hex8(registers[0x27]),
                "overflowed": [sound.fm.status & 1 != 0, sound.fm.status & 2 != 0],
            },
            "registers_0": hexdump(0, &registers[..0x100], 3),
            "registers_1": hexdump(0x100, &registers[0x100..], 3),
        },
        "psg": {
            "periods": &sound.psg.tones[..3],
            "noise": hex8(sound.psg.tones[3] as u8),
            "attenuations": sound.psg.attenuations,
        },
        "muted_channels": names_of(&CHANNELS, muted(emu)),
    })
}

/// The channels of the sound by the bits of the YM2612's mask, and then of the PSG's.
const CHANNELS: [&str; 11] = ["fm1", "fm2", "fm3", "fm4", "fm5", "fm6", "dac", "psg1", "psg2", "psg3", "noise"];

fn muted(emu: &Emulator) -> u16 {
    let sound = &emu.md.bus.sound;
    u16::from(sound.fm.muted & 0x7F) | u16::from(sound.psg.muted) << 7
}

/// The names whose bits are in `mask`,
fn names_of(names: &[&'static str], mask: impl Into<u16>) -> Vec<&'static str> {
    let mask = mask.into();
    names.iter().enumerate().filter(|(i, _)| mask >> i & 1 != 0).map(|(_, n)| *n).collect()
}

/// and the bits of names.
fn mask_of(names: &[&str], chosen: &[String]) -> Result<u16, String> {
    chosen.iter().try_fold(0, |mask, name| match names.iter().position(|n| *n == name.trim().to_ascii_lowercase()) {
        Some(i) => Ok(mask | 1 << i),
        None => Err(format!("'{name}' is none of {}", names.join(", "))),
    })
}

/// The names of the buttons in `mask`.
fn button_names(mask: u16) -> Vec<&'static str> {
    buttons::NAMES.iter().filter(|(_, b)| mask & b != 0).map(|(n, _)| *n).collect()
}

fn status_json(s: &Session) -> Value {
    let held: Vec<Value> = (0..2)
        .map(|port| (port, s.held(port)))
        .filter(|(port, h)| h.input[*port] != 0)
        .map(|(i, h)| json!({ "port": i + 1, "buttons": button_names(h.input[i]), "frames_left": h.frames }))
        .collect();
    let Some(emu) = &s.machine else {
        return json!({ "rom": null, "engine": s.config.engine, "paused": s.paused, "display": s.display });
    };
    json!({
        "rom": s.rom,
        "sha1": s.rom_id,
        "engine": emu.engine().name(),
        "region": emu.md.bus.region.name(),
        "paused": s.paused,
        "frame": emu.md.bus.vdp.frames,
        "cycles": emu.md.bus.clock,
        "pc": hex24(emu.md.cpu.regs.pc & 0xFF_FFFF),
        "last_stop": s.last_stop.clone().map(|out| outcome_json(&out.into())),
        "breakpoints": emu.debugger.list().len(),
        "tracing": emu.debugger.tracing(),
        "watches": emu.watch_count(),
        "cheats": emu.cheats().len(),
        // The battery's SRAM is written here about a second after the game changes it.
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

fn cheat_json(c: &okmd_emu::Cheat) -> Value {
    let (kind, code) = match c.effect {
        CheatEffect::RomPatch(code) => ("rom_patch", code),
        CheatEffect::Freeze(code) => ("freeze", code),
    };
    let value = |v: u16| if code.word { hex16(v) } else { hex8(v as u8) };
    json!({
        "id": c.id,
        "code": c.code,
        "effect": kind,
        "addr": hex24(code.addr),
        "value": value(code.value),
        "compare": code.compare.map(value),
        "enabled": c.enabled,
        "description": c.description,
    })
}

fn search_results(emu: &mut Emulator, limit: usize) -> Value {
    emu.search_results(limit)
        .into_iter()
        .map(|c| json!({ "addr": hex24(c.addr), "value": c.value, "previous": c.previous }))
        .collect()
}

fn watches_json(emu: &mut Emulator) -> Value {
    emu.watches()
        .into_iter()
        .map(|(w, v)| {
            json!({ "id": w.id, "label": w.label, "space": w.space, "addr": hex24(w.addr), "type": w.ty, "value": v, "freeze": w.freeze })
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
                "start": hex24(b.start),
                "end": hex24(b.end),
                "condition": b.condition.as_ref().map(|c| c.to_string()),
                "enabled": b.enabled,
                "hits": b.hits,
            })
        })
        .collect()
}

/// `count` instructions from `address` (the PC by default) of either processor, a line each.
fn listing(emu: &Emulator, processor: Processor, address: Option<u32>, count: u64) -> String {
    let bus = &emu.md.bus;
    let z80 = processor == Processor::Z80;
    let (pc, mask) = if z80 { (u32::from(bus.sub.cpu.pc), 0xFFFF) } else { (emu.md.cpu.regs.pc, 0xFF_FFFF) };
    // Of its 16-bit space the Z80 runs code in RAM, or in what its window shows.
    let window = u32::from(bus.sub.bank) << 15;
    let z80_byte = |a: u16| match a {
        0..0x4000 => bus.sub.ram()[usize::from(a) & 0x1FFF],
        0x8000.. => bus.peek(window | u32::from(a & 0x7FFF)).unwrap_or(0xFF),
        _ => 0xFF,
    };
    let mut addr = address.unwrap_or(pc) & mask;
    let mut out = String::new();
    for _ in 0..count {
        let mark = if addr == pc & mask { '>' } else { ' ' };
        if z80 {
            let (text, length) = z80::disassemble(addr as u16, &mut |a| z80_byte(a));
            let bytes: Vec<String> =
                (0..length).map(|i| format!("{:02X}", z80_byte((addr as u16).wrapping_add(i)))).collect();
            let _ = writeln!(out, "{mark}{addr:04X}  {:<13}{text}", bytes.join(" "));
            addr = (addr + u32::from(length)) & mask;
        } else {
            let (text, length) = m68k::disassemble(addr, &mut |a| bus.peek16(a));
            let words: Vec<String> =
                (0..length / 2).map(|i| format!("{:04X}", bus.peek16((addr + 2 * i) & mask))).collect();
            let _ = writeln!(out, "{mark}{addr:06X}  {:<26}{text}", words.join(" "));
            addr = (addr + length) & mask;
        }
    }
    out
}

impl OkmdServer {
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
impl OkmdServer {
    // ------------------------------------------------------------------ control

    #[tool(
        description = "Load a Mega Drive/Genesis ROM image (plain, or interleaved as a Super Magic Drive copier writes it; up to 4 MiB, or 8 MiB behind bank registers; SRAM as the header says, no serial EEPROM) and power on. Saved cheats and the battery save (save_file in the result) for the ROM are applied."
    )]
    async fn load_rom(&self, Parameters(p): Parameters<LoadRom>) -> ToolResult {
        self.session(move |s| {
            if let Some(kind) = p.engine {
                s.set_engine(kind);
            }
            let emu = s.load_rom(std::path::Path::new(&p.path)).msg()?;
            let cart = emu.cartridge();
            let h = &cart.header;
            let info = json!({
                "title": if h.overseas_title.is_empty() { &h.domestic_title } else { &h.overseas_title },
                "serial": h.serial,
                "regions": h.regions,
                "rom_bytes": cart.rom.len(),
                "sram": h.sram.map(|r| json!({
                    "first": hex24(r.first), "last": hex24(r.last), "battery": r.battery,
                })),
                "cheats_loaded": emu.cheats().len(),
            });
            let mut status = status_json(s);
            status["cartridge"] = info;
            if s.battery_path().is_some() {
                // Said here rather than in every status: right after loading is when a caller
                // picks the ROM file it experiments on.
                status["save_file_shared"] = json!(
                    "save_file is the cartridge's battery save: every ok-emu that runs this ROM file, \
                     the user's window included, reads it at power-on and writes it about a second \
                     after the game changes the SRAM (not while a movie plays) and on quit"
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
        description = "Pause and run instructions of the 68000 one at a time (default 1, at most 1000000), stopping early on breakpoints, or where a frame ends while the 68000 waits for an interrupt (STOP) or is halted."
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
                "frame": emu.md.bus.vdp.frames,
                "pc": hex24(emu.md.cpu.regs.pc & 0xFF_FFFF),
            }))
        })
        .await
    }

    #[tool(
        description = "Pause and run until the 68000's next instruction is at `pc` or the frame counter reaches `frame` (give one; none = until a breakpoint), or `max_frames` frames pass (default 600, at most 36000). outcome.stop is \"reached\", \"breakpoint\", \"movie_end\" (the movie being played ended) or \"frame\" (gave up after `max_frames` frames without reaching the target)."
    )]
    async fn run_until(&self, Parameters(p): Parameters<RunUntil>) -> ToolResult {
        self.session(move |s| {
            let until = match (p.pc, p.frame) {
                (Some(_), Some(_)) => return Err("give at most one of pc, frame".into()),
                (Some(pc), None) => Until::Pc(pc.u32()? & 0xFF_FFFF),
                (None, Some(f)) => Until::Frame(f),
                (None, None) => Until::Break,
            };
            let out = s.run_until(until, p.max_frames.unwrap_or(600).min(36_000)).msg()?;
            let emu = s.machine().msg()?;
            Ok(json!({ "outcome": outcome_json(&out), "frame": emu.md.bus.vdp.frames, "cpu": cpu_json(emu) }))
        })
        .await
    }

    #[tool(
        description = "Emulator status: ROM, engine, region, paused, frame and 68000 cycle counters, last stop, debugger and cheat counts, held input, the input movie being recorded or played, and the window's Vulkan device and present mode (display; null when headless)."
    )]
    async fn get_status(&self) -> ToolResult {
        self.session(|s| Ok(status_json(s))).await
    }

    // ------------------------------------------------------------------ state

    #[tool(
        description = "68000 registers, flags (upper case = set), whether it runs, is stopped (STOP) or halted, the next instruction, the cycle counter and the line of the picture."
    )]
    async fn get_cpu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(cpu_json(emu))).await
    }

    #[tool(description = "Set 68000 registers (pc, sr, d0-d7, a0-a7); omitted ones are unchanged.")]
    async fn set_cpu_registers(&self, Parameters(p): Parameters<SetCpu>) -> ToolResult {
        self.emu(move |emu| {
            // All are checked before any is set.
            let long = |v: Option<Num>| v.map(Num::u32).transpose();
            let sr = p.sr.map(Num::u16).transpose()?;
            let pc = long(p.pc)?;
            let mut d = [None; 8];
            for (to, v) in d.iter_mut().zip([p.d0, p.d1, p.d2, p.d3, p.d4, p.d5, p.d6, p.d7]) {
                *to = long(v)?;
            }
            let mut a = [None; 8];
            for (to, v) in a.iter_mut().zip([p.a0, p.a1, p.a2, p.a3, p.a4, p.a5, p.a6, p.a7]) {
                *to = long(v)?;
            }
            if pc.is_some_and(|pc| pc & 1 != 0) {
                return Err("instructions are at even addresses".into());
            }
            let r = &mut emu.md.cpu.regs;
            if let Some(sr) = sr {
                r.set_sr(sr);
            }
            for (reg, v) in r.d.iter_mut().zip(d).chain(r.a.iter_mut().zip(a)) {
                *reg = v.unwrap_or(*reg);
            }
            if let Some(pc) = pc {
                emu.set_pc(pc);
            }
            Ok(cpu_json(emu))
        })
        .await
    }

    #[tool(
        description = "VDP state: where the picture is (frame, line, dot), the registers and what they mean (planes, window, scroll, interrupts, display mode), the status word, the data port's address and target, the FIFO and DMA."
    )]
    async fn get_vdp_state(&self) -> ToolResult {
        self.emu(|emu| {
            emu.md.bus.catch_up_vdp();
            Ok(vdp_json(emu))
        })
        .await
    }

    #[tool(
        description = "The sprites of the VDP's table in the order of their links, the first in front: position on the picture, size in cells, tile, palette, priority, flips (horizontal, vertical)."
    )]
    async fn get_sprites(&self) -> ToolResult {
        self.emu(|emu| {
            emu.md.bus.catch_up_vdp();
            Ok(sprites_json(emu))
        })
        .await
    }

    #[tool(
        description = "The Z80: registers, flags, the next instruction, whether the 68000 has its bus or keeps it in reset, and which 32 KiB of the 68000's space its window at $8000 shows. It runs up to a line behind the 68000, and is caught up with it as a frame ends."
    )]
    async fn get_z80_state(&self) -> ToolResult {
        self.emu(|emu| Ok(z80_json(emu))).await
    }

    #[tool(
        description = "The sound chips: the YM2612's channels (frequency, algorithm, operators), DAC, timers and registers as last written, and the PSG's periods and attenuations."
    )]
    async fn get_sound_state(&self) -> ToolResult {
        self.emu(|emu| Ok(sound_json(emu))).await
    }

    // ------------------------------------------------------------------ memory

    #[tool(
        description = "Hex dump of memory. The cpu space reads without effects: 0 where nothing answers and at the VDP's ports; read its memories with the vram, cram and vsram spaces and its registers with get_vdp_state."
    )]
    async fn read_memory(&self, Parameters(p): Parameters<ReadMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            let len = p.length.unwrap_or(256).clamp(1, 4096) as usize;
            let data = emu.read_memory(p.space, addr, len).msg()?;
            let digits = if matches!(p.space, MemSpace::Cpu | MemSpace::Rom) { 6 } else { 4 };
            Ok(Value::String(hexdump(addr, &data, digits)))
        })
        .await
    }

    #[tool(
        description = "Write bytes. cpu space: memory directly (ROM too, which drops compiled code); registers get the 68000's writes, two bytes at an even address as a word (a VDP register: address C00004, data 8174)."
    )]
    async fn write_memory(&self, Parameters(p): Parameters<WriteMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            emu.write_memory(p.space, addr, &p.data.0).msg()?;
            Ok(Value::String(format!("wrote {} bytes at ${addr:06X} ({:?})", p.data.0.len(), p.space)))
        })
        .await
    }

    #[tool(
        description = "Disassemble 68000 code, or with processor z80 the Z80's (default: from its PC, '>' marks it)."
    )]
    async fn disassemble(&self, Parameters(p): Parameters<Disassemble>) -> ToolResult {
        self.emu(move |emu| {
            let address = p.address.map(Num::u32).transpose()?;
            Ok(Value::String(listing(emu, p.processor, address, p.count.unwrap_or(16).clamp(1, 256))))
        })
        .await
    }

    // ------------------------------------------------------------------ search & watch

    #[tool(
        description = "Start a value search: snapshot every candidate address (default: work RAM in the cpu space, all of another space). Narrow it with memsearch_filter."
    )]
    async fn memsearch_start(&self, Parameters(p): Parameters<SearchStart>) -> ToolResult {
        self.emu(move |emu| {
            let last = (p.space.size(&emu.md) as u32).saturating_sub(1);
            let usual = memory::search_ranges(&emu.md, p.space).first().map_or(0, |r| r.0);
            let range = match (p.start, p.end) {
                (None, None) => None,
                (start, end) => Some((start.map_or(Ok(usual), Num::u32)?, end.map_or(Ok(last), Num::u32)?)),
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
            if addr as usize + p.ty.width() > p.space.size(&emu.md) {
                return Err(format!("${addr:06X} is outside the {:?} space", p.space));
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
        description = "Add a breakpoint on a range of the 68000's addresses. While any breakpoint is enabled, frames run in the interpreter an instruction at a time. A read or write breakpoint stops after the instruction that made the access; addr and value in the stop are of the access, a byte or the word around the address."
    )]
    async fn breakpoint_add(&self, Parameters(p): Parameters<BreakpointAdd>) -> ToolResult {
        self.emu(move |emu| {
            let start = p.address.u32()?;
            let end = p.end.map_or(Ok(start), Num::u32)?;
            if start > 0xFF_FFFF || end > 0xFF_FFFF {
                return Err("addresses have 24 bits".into());
            }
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
            if !emu.remove_breakpoint(p.id).msg()? {
                return Err(format!("no breakpoint #{}", p.id));
            }
            Ok(breakpoints_json(emu))
        })
        .await
    }

    #[tool(
        description = "Instruction trace of the 68000: per instruction its address and text, the registers before it, the line of the picture (V) and the cycle counter (CYC). Pass enable=N to start recording the last N instructions, enable=0 to stop."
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
            let mask = if p.buttons.is_empty() { 0 } else { parse_buttons(&p.buttons.join("+"))? };
            s.hold_buttons(port, mask, p.frames);
            Ok(status_json(s)["held_input"].take())
        })
        .await
    }

    #[tool(
        description = "Screenshot of the last completed frame as a PNG image: 320 or 256 columns, 240 lines (480 interlaced); a picture of 224 lines has 8 of border above and below."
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
            Ok(tools::png_result(&png, format!("frame {}", emu.md.bus.vdp.frames)))
        })
        .await
    }

    #[tool(description = "Render VRAM as tiles of 8x8 dots, 16 to a row, in the colours of a palette.")]
    async fn render_tiles(&self, Parameters(p): Parameters<Tiles>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 2)?;
            let palette = usize::from(p.palette.unwrap_or(0));
            if palette > 3 {
                return Err(format!("the palettes are 0-3, not {palette}"));
            }
            let address = p.address.map_or(Ok(0), Num::u16)?;
            let count = p.count.unwrap_or(512).clamp(1, 2048);
            let emu = s.machine().msg()?;
            emu.md.bus.catch_up_vdp();
            let img = views::tiles(&emu.md.bus.vdp, usize::from(address), count as usize, palette).scaled(k);
            let text = format!("{count} tiles from VRAM ${address:04X}, palette {palette}");
            Ok(tools::png_result(&img.to_png().msg()?, text))
        })
        .await
    }

    #[tool(
        description = "Render the whole map of plane a or b or of the window, unscrolled, as the VDP's registers set it up now; transparent dots in the background colour."
    )]
    async fn render_plane(&self, Parameters(p): Parameters<RenderPlane>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 1)?;
            let emu = s.machine().msg()?;
            emu.md.bus.catch_up_vdp();
            let img = views::plane(&emu.md.bus.vdp, p.plane);
            Ok(tools::png_result(&img.scaled(k).to_png().msg()?, format!("{:?}", p.plane)))
        })
        .await
    }

    #[tool(description = "Render CRAM's 64 colours, a palette of 16 to a row.")]
    async fn render_palette(&self, Parameters(p): Parameters<Scale>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 2)?;
            let emu = s.machine().msg()?;
            emu.md.bus.catch_up_vdp();
            let img = views::palette(&emu.md.bus.vdp).scaled(k);
            Ok(tools::png_result(&img.to_png().msg()?, "CRAM".into()))
        })
        .await
    }

    #[tool(
        description = "Leave layers out of the picture, or channels out of the sound, from now on (an empty list: none), without the game noticing. For finding what draws something, or which channel plays it."
    )]
    async fn silence(&self, Parameters(p): Parameters<Silence>) -> ToolResult {
        self.emu(move |emu| {
            let layers = p.layers.as_deref().map(|l| mask_of(&LAYERS, l)).transpose()?;
            let channels = p.channels.as_deref().map(|c| mask_of(&CHANNELS, c)).transpose()?;
            if let Some(mask) = layers {
                emu.md.bus.vdp.renderer.hidden = mask as u8;
            }
            if let Some(mask) = channels {
                let sound = &mut emu.md.bus.sound;
                sound.settle();
                (sound.fm.muted, sound.psg.muted) = (mask as u8 & 0x7F, (mask >> 7) as u8);
            }
            Ok(json!({
                "hidden_layers": names_of(&LAYERS, emu.md.bus.vdp.renderer.hidden),
                "muted_channels": names_of(&CHANNELS, muted(emu)),
            }))
        })
        .await
    }

    // ------------------------------------------------------------------ save states

    #[tool(description = "Save the machine state to a file (default: the per-ROM slot used by F5/F8).")]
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
        description = "Load a machine state saved by save_state (or the F5 hotkey) for the same ROM. A movie being recorded or played stops."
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
        description = "Add and enable a cheat: Pro Action Replay (FFFE120009), Game Genie (SCRA-BJX0) or raw (FFFE12:09 a byte, FFFE12:0009 a word, FFFE12:03:09 with the value it must hold). A code for ROM changes what reads at its address see; one for work RAM or SRAM writes its value before every frame. The ROM's cheat list is saved."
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

    #[tool(description = "List cheats with their decoded effects.")]
    async fn cheat_list(&self) -> ToolResult {
        self.emu(|emu| Ok(emu.cheats().iter().map(cheat_json).collect())).await
    }

    #[tool(description = "Remove a cheat (the ROM's cheat list is saved).")]
    async fn cheat_remove(&self, Parameters(p): Parameters<Id>) -> ToolResult {
        self.session(move |s| {
            let emu = s.machine().msg()?;
            if !emu.remove_cheat(p.id).msg()? {
                return Err(format!("no cheat #{}", p.id));
            }
            let list: Value = emu.cheats().iter().map(cheat_json).collect();
            s.save_cheats().msg()?;
            Ok(list)
        })
        .await
    }

    #[tool(description = "Enable or disable a cheat (the ROM's cheat list is saved).")]
    async fn cheat_toggle(&self, Parameters(p): Parameters<CheatToggle>) -> ToolResult {
        self.session(move |s| {
            let emu = s.machine().msg()?;
            if !emu.set_cheat_enabled(p.id, p.enabled).msg()? {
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
        description = "The counts of the work emulation took that `ok-emu bench` reports, added up since the ROM was loaded and named as the columns of bench's --frame-log (documented in okmd-core's counters.rs and okmd-jit's JitStats): the 68000's cycles, the VDP's lines, parts of lines, cells, sprites and DMA, and the JIT's, those of the Z80's compiled code as z80_*. Subtract two calls for the work in between, such as a step_frame: load_state and power cycles set none of them back. Builds without counters (counters_kept false: release builds without --features counters) keep only the cycles and the JIT's counts."
    )]
    async fn get_counters(&self) -> ToolResult {
        self.emu(|emu| {
            let counts: serde_json::Map<String, Value> =
                Work::of(emu).fields().into_iter().map(|(name, count)| (name.to_owned(), count.into())).collect();
            Ok(json!({
                "frame": emu.md.bus.vdp.frames,
                "engine": emu.engine().name(),
                "counters_kept": counters::ENABLED,
                "counts": counts,
            }))
        })
        .await
    }

    // ------------------------------------------------------------------ JIT

    #[tool(
        description = "Show the JIT's block at an address (default: the PC): its 68000 instructions, where it ends, whether it is compiled, a loop that the dispatcher runs (one that polls, or that fills VRAM), or left to the interpreter, and the x86-64 code compiled for it."
    )]
    async fn jit_block_info(&self, Parameters(p): Parameters<JitBlock>) -> ToolResult {
        self.emu(move |emu| {
            let pc = p.address.map_or(Ok(emu.md.cpu.regs.pc), Num::u32)? & 0xFF_FFFF;
            if emu.engine().stats().is_none() {
                return Err("the interpreter is running; load the ROM with engine=jit".into());
            }
            let info = emu
                .jit_block_info(pc)
                .ok_or_else(|| format!("no block at {}: its first instruction is the interpreter's", hex24(pc)))?;
            let state = match info.dispatched {
                Dispatched::Nothing => "not compiled yet",
                Dispatched::Compiled => "compiled",
                Dispatched::PollLoop => "a polling loop, whose iterations the dispatcher skips",
                Dispatched::FillLoop => "a loop that writes one value to the VDP, which the dispatcher runs at once",
                Dispatched::Interpreter => "left to the interpreter",
                Dispatched::Stale => "stale (its memory is mapped otherwise since): compiled anew when it runs",
            };
            let inside = info.inside.map(|b| format!(" as an entry inside the block {}", hex24(b & 0xFF_FFFF)));
            let mut out = format!(
                "block {}: {} instruction{}, {state}{}{}\n",
                hex24(pc),
                info.guest.len() - 1,
                if info.guest.len() == 2 { "" } else { "s" },
                inside.unwrap_or_default(),
                if info.self_check { ", in RAM: compares its code on entry" } else { "" }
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
impl ServerHandler for OkmdServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ok-emu", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}
