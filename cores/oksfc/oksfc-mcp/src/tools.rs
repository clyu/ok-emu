//! The MCP tools.

use std::fmt::Write as _;

use ok_api::{Machine, Work as _};
use ok_mcp::tools::{self, OrMsg, ToolResult, hexdump, scale_arg};
use ok_run::media::picture_to_png;
use oksfc_core::bus::SysBus;
use oksfc_core::counters;
use oksfc_core::cpu::Cpu;
use oksfc_core::cpu::disasm::Decoded;
use oksfc_core::io::buttons;
use oksfc_core::sa1::Sa1;
use oksfc_core::scope::{self, ScopeInput};
use oksfc_emu::machine::parse_buttons as parse_button_list;
use oksfc_emu::work::Work;
use oksfc_emu::{
    CheatEffect, Dispatched, Emulator, Filter, MemSpace, Processor, RunOutcome, SCOPE_SLOTS, Session, SessionExt,
    Until, views,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::{Value, json};

use crate::EmuHandle;
use crate::params::*;

const INSTRUCTIONS: &str = "\
OK-SFC, the SNES/Super Famicom core of ok-emu. Addresses and register values in arguments are \
JSON integers (decimal) or hex strings (\"7E0010\", \"$808000\", \"0x808000\"); addresses of \
the S-CPU are 24 bits, bank first. Counts and frame numbers are integers. Addresses in results \
are hex strings. Memory spaces: cpu (24 bits, reads without effects), wram, sram (or the \
SA-1's BW-RAM), rom (by offset in the image), vram (bytes), cgram, oam, aram (the S-SMP's RAM), \
dsp, and on a cartridge with an SA-1 iram (its 2 KiB) and sa1 (its 24-bit space, reads without \
effects). WRAM's first 8 KiB \
in the system banks ($00-$3F, $80-$BF at $0000-$1FFF) are the bytes of bank $7E: breakpoints on \
either see accesses through the other. Stepping tools (step_instruction, step_frame, run_until) \
pause the emulator first; resume lets it run in real time. Typical cheat hunt: memsearch_start, \
change the value in game (set_input + step_frame), memsearch_filter, repeat, then watch_add or \
cheat_add \"7E0010:09\".";

/// The tool set; one instance per client connection.
#[derive(Clone)]
pub struct OksfcServer {
    emu: EmuHandle,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for OksfcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OksfcServer").finish_non_exhaustive()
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

fn outcome_json(out: &RunOutcome) -> Value {
    match out {
        RunOutcome::Frame => json!({ "stop": "frame" }),
        RunOutcome::Stepped => json!({ "stop": "stepped" }),
        RunOutcome::Sa1Stepped { instructions, ran_on } => {
            json!({ "stop": "stepped", "processor": Processor::Sa1, "instructions": instructions, "ran_on": ran_on })
        }
        RunOutcome::Reached => json!({ "stop": "reached" }),
        RunOutcome::Sa1Reached { ran_on } => {
            json!({ "stop": "reached", "processor": Processor::Sa1, "ran_on": ran_on })
        }
        RunOutcome::MovieEnd => json!({ "stop": "movie_end" }),
        RunOutcome::Break(b) => {
            let mut stop = json!({
                "stop": "breakpoint",
                "breakpoint": b.breakpoint,
                "kind": b.kind,
                "processor": b.processor,
                "pc": hex24(b.pc),
                "addr": b.addr.map(hex24),
                "value": b.value.map(hex8),
                "v": b.v,
                "h": b.h,
            });
            if b.processor == Processor::Sa1 {
                stop["ran_on"] = b.ran_on.into();
            }
            stop
        }
    }
}

/// The status flags, upper case for those set.
fn flags_text(p: u8, e: bool) -> String {
    let names = if e { "NV-BDIZC" } else { "NVMXDIZC" };
    names.chars().enumerate().map(|(i, c)| if p & (0x80 >> i) != 0 { c } else { c.to_ascii_lowercase() }).collect()
}

fn cpu_json(emu: &Emulator) -> Value {
    let snes = &emu.snes;
    let c = &snes.cpu;
    let next = Decoded::decode(c.pc24(), c.m8(), c.x8(), |a| snes.bus.peek(a)).text(c.pc24());
    json!({
        "pc": hex24(c.pc24()),
        "a": hex16(c.a),
        "x": hex16(c.x),
        "y": hex16(c.y),
        "s": hex16(c.s),
        "d": hex16(c.d),
        "db": hex8(c.db),
        "p": hex8(c.p),
        "flags": flags_text(c.p, c.e),
        "emulation": c.e,
        "m": if c.m8() { 8 } else { 16 },
        "x_width": if c.x8() { 8 } else { 16 },
        "waiting": c.waiting,
        "stopped": c.stopped,
        "next": next,
        "master_cycles": snes.bus.clock,
        "v": snes.bus.v,
        "h": snes.bus.hcycle(),
    })
}

/// What `p` sets of a 65816's registers, all checked before any is set: the registers as
/// the processor can hold them.
fn set_registers(p: &SetCpu) -> Result<impl FnOnce(&mut Cpu) + use<>, String> {
    let word = |v: Option<Num>| v.map(Num::u16).transpose();
    let pc = p.pc.map(Num::u32).transpose()?;
    let words = [word(p.a)?, word(p.x)?, word(p.y)?, word(p.s)?, word(p.d)?];
    let (db, flags) = (p.db.map(Num::u8).transpose()?, p.p.map(Num::u8).transpose()?);
    Ok(move |c: &mut Cpu| {
        if let Some(pc) = pc {
            (c.pb, c.pc) = ((pc >> 16) as u8, pc as u16);
        }
        for (reg, v) in [&mut c.a, &mut c.x, &mut c.y, &mut c.s, &mut c.d].into_iter().zip(words) {
            if let Some(v) = v {
                *reg = v;
            }
        }
        if let Some(v) = db {
            c.db = v;
        }
        if let Some(v) = flags {
            c.p = v;
        }
        // What emulation mode and 8-bit index registers require.
        c.fix_modes();
    })
}

/// The SA-1's 65816: its registers and next instruction.
fn sa1_cpu_json(sa1: &Sa1, b: &SysBus) -> Value {
    let c = &sa1.cpu;
    let next = Decoded::decode(c.pc24(), c.m8(), c.x8(), |a| b.sa1_space_peek(a).unwrap_or(0)).text(c.pc24());
    json!({
        "pc": hex24(c.pc24()),
        "a": hex16(c.a),
        "x": hex16(c.x),
        "y": hex16(c.y),
        "s": hex16(c.s),
        "d": hex16(c.d),
        "db": hex8(c.db),
        "p": hex8(c.p),
        "flags": flags_text(c.p, c.e),
        "emulation": c.e,
        "m": if c.m8() { 8 } else { 16 },
        "x_width": if c.x8() { 8 } else { 16 },
        "waiting": c.waiting,
        "stopped": c.stopped,
        "next": next,
    })
}

/// How many master cycles the SA-1, at `clock`, is behind the S-CPU: fewer than 0 ahead of it.
fn behind_s_cpu(b: &SysBus, clock: u64) -> i64 {
    b.clock as i64 - clock as i64
}

/// Where a run of the SA-1's left it: its registers and next instruction, its master cycle,
/// where the picture is then and how far it is behind the S-CPU.
fn sa1_stop_json(emu: &Emulator) -> Result<Value, String> {
    let b = &emu.snes.bus;
    let sa1 = b.sa1.as_deref().ok_or("the cartridge has no SA-1")?;
    let (v, h) = b.position(sa1.r.clock);
    let mut state = sa1_cpu_json(sa1, b);
    state["master_cycles"] = sa1.r.clock.into();
    state["v"] = v.into();
    state["h"] = h.into();
    state["behind_s_cpu"] = behind_s_cpu(b, sa1.r.clock).into();
    Ok(state)
}

/// The SA-1, which runs behind the S-CPU: its processor, where it is in time, and its
/// registers.
fn sa1_json(emu: &Emulator) -> Value {
    let b = &emu.snes.bus;
    let Some(s) = b.sa1.as_deref() else { return Value::Null };
    let r = &s.r;
    let mode = ["multiply", "divide", "sum", "sum"][usize::from(r.mcnt & 3)];
    json!({
        "cpu": sa1_cpu_json(s, b),
        "master_cycles": r.clock,
        "behind_s_cpu": behind_s_cpu(b, r.clock),
        "held_in_reset": r.held,
        "halted": r.waiting,
        "message_to_sa1": r.smeg,
        "message_to_s_cpu": r.cmeg,
        "vectors": {
            "reset": hex16(r.crv),
            "nmi": hex16(r.cnv),
            "irq": hex16(r.civ),
            "s_cpu_nmi": r.nvsw.then(|| hex16(r.snv)),
            "s_cpu_irq": r.ivsw.then(|| hex16(r.siv)),
        },
        "sa1_interrupts": { "requested_cfr": hex8(r.cfr), "enabled_cie": hex8(r.cie), "nmi_due": r.nmi_due },
        "s_cpu_interrupts": {
            "from_sa1": r.cpu_irq,
            "character_conversion": r.cpu_cc_irq,
            "enabled_sie": hex8(r.sie),
            "irq_line": b.cart_irq,
        },
        "mmc_banks": r.banks.map(hex8),
        "bw_ram_block_s_cpu": hex8(r.bmaps),
        "bw_ram_block_sa1": hex8(r.bmap),
        "bitmap_bits_per_dot": if r.bbf & 0x80 != 0 { 2 } else { 4 },
        "dma": {
            "dcnt": hex8(r.dcnt),
            "cdma": hex8(r.cdma),
            "source": hex24(r.sda),
            "destination": hex24(r.dda),
            "count": r.dtc,
            "character_conversion_1": r.cc1,
        },
        "arithmetic": {
            "mode": mode,
            "ma": hex16(r.ma),
            "mb": hex16(r.mb),
            "result": format!("{:010X}", r.mr),
            "overflow": r.overflow,
        },
        "timer": { "tmc": hex8(r.tmc), "hcnt": r.hcnt, "vcnt": r.vcnt, "next_match": r.timer_next },
        "bit_fields": { "vbd": hex8(r.vbd), "address": hex24(r.va), "bit": r.vbit },
    })
}

fn ppu_json(emu: &Emulator) -> Value {
    let b = &emu.snes.bus;
    let p = &b.ppu;
    let r = &p.r;
    let bgs: Vec<Value> = (0..4)
        .map(|bg| {
            let sc = r.bgsc[bg];
            let map_size = ["32x32", "64x32", "32x64", "64x64"][usize::from(sc & 3)];
            json!({
                "map": hex16(u16::from(sc & 0xFC) << 8),
                "map_size": map_size,
                "tiles": hex16(u16::from(r.nba[bg / 2] >> (4 * (bg & 1)) & 0x0F) << 12),
                "tile_size": if r.bgmode & (0x10 << bg) != 0 { 16 } else { 8 },
                "hofs": r.hofs[bg],
                "vofs": r.vofs[bg],
                "main": r.tm & 1 << bg != 0,
                "sub": r.ts & 1 << bg != 0,
            })
        })
        .collect();
    json!({
        "frame": b.frame,
        "v": b.v,
        "h": b.hcycle(),
        "vblank": b.vblank,
        "forced_blank": p.forced_blank(),
        "brightness": r.inidisp & 0x0F,
        "mode": r.bgmode & 7,
        "bg3_priority": r.bgmode & 0x08 != 0,
        "bgs": bgs,
        "sprites": {
            "main": r.tm & 0x10 != 0,
            "sub": r.ts & 0x10 != 0,
            "obsel": hex8(r.obsel),
            "tiles": hex16(u16::from(r.obsel & 7) << 13),
            "range_over": p.range_over,
            "time_over": p.time_over,
        },
        "registers": {
            "inidisp": hex8(r.inidisp), "bgmode": hex8(r.bgmode), "mosaic": hex8(r.mosaic),
            "m7sel": hex8(r.m7sel), "m7": r.m7, "m7x": r.m7x, "m7y": r.m7y,
            "m7hofs": r.m7hofs, "m7vofs": r.m7vofs,
            "w12sel": hex8(r.w12sel), "w34sel": hex8(r.w34sel), "wobjsel": hex8(r.wobjsel),
            "wh": r.wh, "wbglog": hex8(r.wbglog), "wobjlog": hex8(r.wobjlog),
            "tm": hex8(r.tm), "ts": hex8(r.ts), "tmw": hex8(r.tmw), "tsw": hex8(r.tsw),
            "cgwsel": hex8(r.cgwsel), "cgadsub": hex8(r.cgadsub), "coldata": hex16(r.coldata),
            "setini": hex8(r.setini),
        },
        "vram_address": hex16(p.vram_addr),
        "vmain": hex8(p.vmain),
        "oam_address": hex16(p.oam_addr),
        "cgram_address": p.cg_addr,
        "latched_counters": { "h": p.latched_h, "v": p.latched_v, "latched": p.latched },
    })
}

fn dma_json(emu: &Emulator) -> Value {
    let b = &emu.snes.bus;
    let channels: Vec<Value> = b
        .dma
        .iter()
        .enumerate()
        .map(|(i, c)| {
            json!({
                "channel": i,
                "params": hex8(c.params),
                "direction": if c.b_to_a() { "B to A" } else { "A to B" },
                "pattern": c.params & 7,
                "b_address": hex16(0x2100 | u16::from(c.b_addr)),
                "a_address": hex24(u32::from(c.a_bank) << 16 | u32::from(c.a_addr)),
                "count": c.count,
                "hdma": b.hdma_enable & 1 << i != 0,
                "hdma_indirect": c.indirect(),
                "hdma_table": hex24(u32::from(c.a_bank) << 16 | u32::from(c.table)),
                "hdma_indirect_address": hex24(u32::from(c.indirect_bank) << 16 | u32::from(c.count)),
                "hdma_line_counter": c.line_counter,
                "hdma_done": c.hdma_done,
            })
        })
        .collect();
    json!({ "mdmaen": hex8(b.dma_pending), "hdmaen": hex8(b.hdma_enable), "channels": channels })
}

fn apu_json(emu: &Emulator) -> Value {
    let apu = &emu.snes.bus.apu;
    let (r, m) = (&apu.smp.r, &apu.mem);
    let timers: Vec<Value> = m
        .timers
        .iter()
        .map(|t| json!({ "enabled": t.enabled, "target": t.target, "stage": t.stage, "counter": t.counter }))
        .collect();
    json!({
        "smp": {
            "pc": hex16(r.pc), "a": hex8(r.a), "x": hex8(r.x), "y": hex8(r.y),
            "sp": hex8(r.sp), "psw": hex8(r.psw),
            "flags": "NVPBHIZC".chars().enumerate()
                .map(|(i, c)| if r.psw & (0x80 >> i) != 0 { c } else { c.to_ascii_lowercase() })
                .collect::<String>(),
            "stopped": r.stopped,
            "mid_instruction": apu.smp.partial.is_some(),
        },
        "cycles": m.cycles,
        "ipl_rom_shown": m.control & 0x80 != 0,
        "control": hex8(m.control),
        "ports_from_cpu": m.from_cpu.map(hex8),
        "ports_to_cpu": m.to_cpu.map(hex8),
        "timers": timers,
        "dsp_address": hex8(m.dsp_addr),
    })
}

/// The Super Scope's buttons and switch, by name.
const SCOPE_BUTTONS: [(u8, &str); 4] = [
    (scope::buttons::FIRE, "fire"),
    (scope::buttons::CURSOR, "cursor"),
    (scope::buttons::TURBO, "turbo"),
    (scope::buttons::PAUSE, "pause"),
];

/// The Super Scope's buttons that `names` names.
fn parse_scope_buttons(names: &[String]) -> Result<u8, String> {
    names.iter().try_fold(0, |mask, name| {
        let name = name.trim().to_ascii_lowercase();
        let (b, _) = SCOPE_BUTTONS
            .iter()
            .find(|(_, n)| *n == name)
            .ok_or_else(|| format!("unknown Super Scope button '{name}' (fire, cursor, turbo, pause)"))?;
        Ok(mask | b)
    })
}

/// The names of the buttons in `mask`.
fn button_names(mask: u16) -> Vec<&'static str> {
    [
        (buttons::A, "a"),
        (buttons::B, "b"),
        (buttons::X, "x"),
        (buttons::Y, "y"),
        (buttons::L, "l"),
        (buttons::R, "r"),
        (buttons::SELECT, "select"),
        (buttons::START, "start"),
        (buttons::UP, "up"),
        (buttons::DOWN, "down"),
        (buttons::LEFT, "left"),
        (buttons::RIGHT, "right"),
    ]
    .into_iter()
    .filter(|&(b, _)| mask & b != 0)
    .map(|(_, n)| n)
    .collect()
}

fn status_json(s: &Session) -> Value {
    let mut held: Vec<Value> = (0..2)
        .map(|port| (port, s.held(port)))
        .filter(|(port, h)| h.input.pads[*port] != 0)
        .map(|(i, h)| json!({ "port": i + 1, "buttons": button_names(h.input.pads[i]), "frames_left": h.frames }))
        .collect();
    if let Some(plugged) = s.held(SCOPE_SLOTS[0]).input.scope {
        let pressed = s.held(SCOPE_SLOTS[1]);
        let mask = plugged.buttons | pressed.input.scope.map_or(0, |p| p.buttons);
        let buttons: Vec<&str> = SCOPE_BUTTONS.iter().filter(|(b, _)| mask & b != 0).map(|(_, n)| *n).collect();
        held.push(json!({
            "port": 2,
            "super_scope": { "aim": plugged.aim.map(|(x, y)| [x, y]), "buttons": buttons },
            "frames_left": pressed.frames,
        }));
    }
    let Some(emu) = &s.machine else {
        return json!({ "rom": null, "engine": s.config.engine, "paused": s.paused, "display": s.display });
    };
    json!({
        "rom": s.rom,
        "sha1": s.rom_id,
        "engine": emu.engine().name(),
        "region": emu.snes.bus.timing.region.to_string(),
        "paused": s.paused,
        "frame": emu.snes.bus.frame,
        "master_cycles": emu.snes.bus.clock,
        "pc": hex24(emu.snes.cpu.pc24()),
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

fn cheat_json(c: &oksfc_emu::Cheat) -> Value {
    let (kind, addr, value, compare) = match c.effect {
        CheatEffect::RomPatch { addr, value, compare } => ("rom_patch", addr, value, compare),
        CheatEffect::Freeze { addr, value, compare } => ("freeze", addr, value, compare),
    };
    json!({
        "id": c.id,
        "code": c.code,
        "effect": kind,
        "addr": hex24(addr),
        "value": hex8(value),
        "compare": compare.map(hex8),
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
        .into_iter()
        .map(|(processor, b)| {
            json!({
                "id": b.id,
                "kind": b.kind,
                "processor": processor,
                "start": hex24(b.start),
                "end": hex24(b.end),
                "condition": b.condition.as_ref().map(|c| c.to_string()),
                "enabled": b.enabled,
                "hits": b.hits,
            })
        })
        .collect()
}

/// A width argument: 8 or 16 bits, as whether 8.
fn width8(w: Option<u8>, now: bool) -> Result<bool, String> {
    match w {
        None => Ok(now),
        Some(8) => Ok(true),
        Some(16) => Ok(false),
        Some(n) => Err(format!("a width is 8 or 16, not {n}")),
    }
}

impl OksfcServer {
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
impl OksfcServer {
    // ------------------------------------------------------------------ control

    #[tool(
        description = "Load a SNES ROM image (.sfc, or .smc with a 512-byte copier header; LoROM, HiROM or ExHiROM boards with SRAM, and boards with an SA-1, a Super FX, an SPC7110 (with or without its RTC-4513), an S-DD1, a Cx4, an S-RTC, an OBC1 or a DSP-1 to DSP-4, whose firmware is dsp1.bin or dsp1b.bin, dsp2.bin, dsp3.bin or dsp4.bin next to the ROM or in a directory `bios` there, in the current directory or in ~/.config/ok-emu; no other enhancement chips) and power on. Saved cheats and the battery save (save_file in the result) for the ROM are applied."
    )]
    async fn load_rom(&self, Parameters(p): Parameters<LoadRom>) -> ToolResult {
        self.session(move |s| {
            if let Some(kind) = p.engine {
                s.set_engine(kind).msg()?;
            }
            let emu = s.load_rom(std::path::Path::new(&p.path)).msg()?;
            let cart = emu.cartridge();
            let info = json!({
                "title": cart.header.title,
                "map": cart.header.map.to_string(),
                "rom_bytes": cart.rom.len(),
                "sram_bytes": cart.header.sram_size,
                "battery": cart.header.battery,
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
        description = "Pause and run instructions one at a time (default 1, at most 1000000), stopping early on breakpoints: the S-CPU's, or with processor sa1 the SA-1's, the S-CPU's running as far as they take. Returns the S-CPU's state, and with sa1 the SA-1's: its registers and next instruction, its master cycle, where the picture is then (v, h) and how far it is behind the S-CPU (below 0: ahead). The SA-1 runs ahead of the S-CPU up to where the S-CPU's next instruction may have it catch up, and stops there; it then stays where it stopped (memory tools leave it there until execution goes on). Where its last instruction ends within an instruction of the S-CPU instead (an access to its registers or memories, its periodic catching up, DMA; a few steps in a hundred), that instruction needs it to run on to the instruction's end: outcome.instructions then counts more (usually a few; within DMA, hundreds), with ran_on true; the trace has them. If it runs none for a whole frame (held in reset, or waiting), it gives up at that frame's end with fewer."
    )]
    async fn step_instruction(&self, Parameters(p): Parameters<Step>) -> ToolResult {
        self.session(move |s| {
            let n = p.count.unwrap_or(1).clamp(1, 1_000_000);
            if p.processor != Some(Processor::Sa1) {
                let out = s.step(n).msg()?;
                let emu = s.machine().msg()?;
                return Ok(json!({ "outcome": outcome_json(&out), "cpu": cpu_json(emu) }));
            }
            let out = s.step_sa1(n).msg()?;
            let emu = s.machine().msg()?;
            Ok(json!({ "outcome": outcome_json(&out), "sa1": sa1_stop_json(emu)?, "cpu": cpu_json(emu) }))
        })
        .await
    }

    #[tool(
        description = "Pause and run whole frames (default 1, at most 36000), stopping early on breakpoints or at the end of a movie being played. A frame ends as vblank starts. Held input (set_input) counts down per frame."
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
                "frame": emu.snes.bus.frame,
                "pc": hex24(emu.snes.cpu.pc24()),
            }))
        })
        .await
    }

    #[tool(
        description = "Pause and run until the next instruction is at `pc` (the S-CPU's, or with processor sa1 the SA-1's) or the frame counter reaches `frame` (give one; none = until a breakpoint), or `max_frames` frames pass (default 600, at most 36000). outcome.stop is \"reached\", \"breakpoint\", \"movie_end\" (the movie being played ended) or \"frame\" (gave up after `max_frames` frames without reaching the target). The SA-1 reaches `pc` as it meets an exec breakpoint (breakpoint_add): it runs ahead of the S-CPU and stays where it stopped; where it met `pc` as an instruction of the S-CPU had it catch up (a few times in a hundred), it ran on to that instruction's end, past `pc`, and outcome.ran_on is true. With sa1, the result has the SA-1's state as step_instruction gives it."
    )]
    async fn run_until(&self, Parameters(p): Parameters<RunUntil>) -> ToolResult {
        self.session(move |s| {
            let until = match (p.pc, p.frame) {
                (Some(_), Some(_)) => return Err("give at most one of pc, frame".into()),
                (Some(pc), None) => Until::Pc(p.processor.unwrap_or_default(), pc.u32()? & 0xFF_FFFF),
                _ if p.processor.is_some() => return Err("processor goes with pc".into()),
                (None, Some(f)) => Until::Frame(f),
                (None, None) => Until::Break,
            };
            let max = p.max_frames.unwrap_or(600).min(36_000);
            let out = s.run_until(until, max).msg()?;
            let emu = s.machine().msg()?;
            let mut result =
                json!({ "outcome": outcome_json(&out), "frame": emu.snes.bus.frame, "cpu": cpu_json(emu) });
            if let Until::Pc(Processor::Sa1, _) = until {
                result["sa1"] = sa1_stop_json(emu)?;
            }
            Ok(result)
        })
        .await
    }

    #[tool(
        description = "Emulator status: ROM, engine, region, paused, frame and master cycle counters, last stop, debugger and cheat counts, held input, the input movie being recorded or played, and the window's Vulkan device and present mode (display; null when headless)."
    )]
    async fn get_status(&self) -> ToolResult {
        self.session(|s| Ok(status_json(s))).await
    }

    // ------------------------------------------------------------------ state

    #[tool(
        description = "65816 registers, flags (upper case = set), the widths of A and X/Y, the next instruction, the master cycle counter and where the picture is (v: line, h: master cycle in it)."
    )]
    async fn get_cpu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(cpu_json(emu))).await
    }

    #[tool(
        description = "Set 65816 registers (pc as 24 bits, a, x, y, s, d, db, p) of the S-CPU, or with processor sa1 of the SA-1 (pc of its space); omitted ones are unchanged. The SA-1, which runs behind the S-CPU, first catches up with it, as for write_memory (not one with breakpoints, nor one stopped at a breakpoint or step of its own: it goes on from where it stopped); the result is then its state as step_instruction gives it. Held in reset, it starts from its reset vector when released anyway."
    )]
    async fn set_cpu_registers(&self, Parameters(p): Parameters<SetCpu>) -> ToolResult {
        self.emu(move |emu| {
            let set = set_registers(&p)?;
            if p.processor == Some(Processor::Sa1) {
                emu.set_sa1_registers(set).msg()?;
                return sa1_stop_json(emu);
            }
            set(&mut emu.snes.cpu);
            Ok(cpu_json(emu))
        })
        .await
    }

    #[tool(
        description = "PPU state: where the picture is (frame, v, h), the BG mode, each BG's tilemap, tiles, size, scroll and screens, the sprites' settings and overflow flags, every register as last written, and the VRAM, OAM and CGRAM addresses."
    )]
    async fn get_ppu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(ppu_json(emu))).await
    }

    #[tool(description = "DMA and HDMA: $420B/$420C and each channel's registers and HDMA state.")]
    async fn get_dma_state(&self) -> ToolResult {
        self.emu(|emu| Ok(dma_json(emu))).await
    }

    #[tool(
        description = "The S-SMP: the SPC700's registers, its cycle count, the ports between it and the S-CPU, its timers and control register. It runs behind the S-CPU and catches up at accesses to the ports, at the end of each frame, and before memory is read or written: this tool, read_memory, write_memory, memsearch, watches, frozen values."
    )]
    async fn get_apu_state(&self) -> ToolResult {
        self.emu(|emu| {
            emu.snes.bus.sync_apu();
            Ok(apu_json(emu))
        })
        .await
    }

    #[tool(
        description = "The SA-1, on a cartridge with one (else null): its 65816's registers and next instruction, its master cycle (it runs behind the S-CPU, catching up at the S-CPU's accesses to the chip, I-RAM and BW-RAM, every quarter line, and before memory is read or written: read_memory, write_memory, memsearch, watches, frozen values; this does not make it catch up; behind_s_cpu is below 0 while a breakpoint or step of its own leaves it ahead), messages, vectors, interrupts of both processors, the Super MMC's banks and BW-RAM blocks, DMA, the arithmetic unit, the timer and the bit field reader."
    )]
    async fn get_sa1_state(&self) -> ToolResult {
        self.emu(|emu| Ok(sa1_json(emu))).await
    }

    // ------------------------------------------------------------------ memory

    #[tool(
        description = "Hex dump of memory. The cpu space reads without effects: the registers read as the open bus there; read them with the vram, cgram, oam spaces and get_*_state. The S-SMP and the SA-1, which run behind the S-CPU, first catch up with it, so that their memories read as they are now (not an SA-1 with breakpoints, nor one stopped at a breakpoint or step of its own: either stays where it stopped); the game runs as it would have."
    )]
    async fn read_memory(&self, Parameters(p): Parameters<ReadMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            let len = p.length.unwrap_or(256).clamp(1, 4096) as usize;
            let data = emu.read_memory(p.space, addr, len).msg()?;
            let digits = if p.space == MemSpace::Cpu || p.space == MemSpace::Rom { 6 } else { 4 };
            Ok(Value::String(hexdump(addr, &data, digits)))
        })
        .await
    }

    #[tool(
        description = "Write bytes. cpu space: memory directly (ROM too, which drops compiled code), registers get the S-CPU's writes. The S-SMP and the SA-1, which run behind the S-CPU, first catch up with it, so that they see the bytes from now on (not an SA-1 with breakpoints, nor one stopped at a breakpoint or step of its own: either sees them from where it stopped)."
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
        description = "Disassemble 65816 code (default: from the PC, '>' marks it). Immediate operands take the widths of A and X/Y given (default: as the flags are now) and follow the REP and SEP on the way."
    )]
    async fn disassemble(&self, Parameters(p): Parameters<Disassemble>) -> ToolResult {
        self.emu(move |emu| {
            let snes = &emu.snes;
            let (cpu, peek): (_, &dyn Fn(u32) -> u8) = if p.sa1 {
                let sa1 = snes.bus.sa1.as_deref().ok_or("the cartridge has no SA-1")?;
                (&sa1.cpu, &|a| snes.bus.sa1_space_peek(a).unwrap_or(0))
            } else {
                (&snes.cpu, &|a| snes.bus.peek(a))
            };
            let pc = cpu.pc24();
            let mut addr = match p.address {
                Some(a) => a.u32()? & 0xFF_FFFF,
                None => pc,
            };
            let (mut m8, mut x8) = (width8(p.m, cpu.m8())?, width8(p.x, cpu.x8())?);
            let count = p.count.unwrap_or(16).clamp(1, 256);
            let mut out = String::new();
            for _ in 0..count {
                let d = Decoded::decode(addr, m8, x8, peek);
                let bytes: Vec<String> = d.bytes[..usize::from(d.len)].iter().map(|b| format!("{b:02X}")).collect();
                let mark = if addr == pc { '>' } else { ' ' };
                let _ = writeln!(
                    out,
                    "{mark}{:02X}:{:04X}  {:<12}{}",
                    addr >> 16,
                    addr & 0xFFFF,
                    bytes.join(" "),
                    d.text(addr)
                );
                (m8, x8) = d.widths_after();
                addr = addr & 0xFF_0000 | (addr + u32::from(d.len)) & 0xFFFF;
            }
            Ok(Value::String(out))
        })
        .await
    }

    // ------------------------------------------------------------------ search & watch

    #[tool(
        description = "Start a value search: snapshot every candidate address (default: WRAM in the cpu space, all of another space). Narrow it with memsearch_filter."
    )]
    async fn memsearch_start(&self, Parameters(p): Parameters<SearchStart>) -> ToolResult {
        self.emu(move |emu| {
            let last = (p.space.size(&emu.snes) as u32).saturating_sub(1);
            let range = match (p.start, p.end) {
                (None, None) => None,
                (Some(a), Some(b)) => Some((a.u32()?, b.u32()?)),
                (Some(a), None) => Some((a.u32()?, last)),
                (None, Some(b)) => Some((0, b.u32()?)),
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
            if addr as usize >= p.space.size(&emu.snes) {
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
        description = "Add a breakpoint on a range of the S-CPU's 24-bit addresses, or of the SA-1's (processor sa1). While any breakpoint is enabled, frames run in the interpreter an instruction at a time. A read or write breakpoint stops after the instruction that made the access (of the S-CPU, or of the DMA or HDMA that came in it, whose accesses to $21xx count as bank $00's); the stop's v and h are where the picture was at the access. The SA-1, which runs behind the S-CPU, runs before each instruction of the S-CPU up to where that instruction may have it catch up, and stops there; it then stays where it stopped (memory tools leave it there while it has breakpoints, and after it stops at one until execution goes on; get_sa1_state shows it). When it meets one as an instruction of the S-CPU has it catch up (an access to its registers or memories, DMA, its periodic catching up; a few in a hundred), that instruction needs it to run on: execution stops after the instruction, with ran_on true; pc, v, h and the registers that the condition read are where the SA-1 met the breakpoint, memory is as after the instruction."
    )]
    async fn breakpoint_add(&self, Parameters(p): Parameters<BreakpointAdd>) -> ToolResult {
        self.emu(move |emu| {
            let start = p.address.u32()?;
            let end = match p.end {
                Some(e) => e.u32()?,
                None => start,
            };
            if start > 0xFF_FFFF || end > 0xFF_FFFF {
                return Err("addresses have 24 bits".into());
            }
            let processor = p.processor.unwrap_or_default();
            let id = emu.add_breakpoint(processor, p.kind, start, end, p.condition.as_deref()).msg()?;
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
        description = "Instruction trace: per instruction its address, bytes and text, the registers, and the line (V) and master cycle in it (H). Pass enable=N to start recording the last N instructions, enable=0 to stop; with processors, of the SA-1 or of both processors interleaved."
    )]
    async fn get_trace(&self, Parameters(p): Parameters<Trace>) -> ToolResult {
        self.emu(move |emu| {
            match (p.enable, p.processors) {
                (Some(n), traced) => emu.set_trace(n.min(1_000_000), traced.unwrap_or_default()).msg()?,
                (None, Some(_)) => return Err("processors goes with enable".into()),
                (None, None) => {}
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
            let mask = if p.buttons.is_empty() { 0 } else { parse_button_list(&p.buttons.join("+"))? };
            s.hold_buttons(port, mask, p.frames);
            Ok(status_json(s)["held_input"].take())
        })
        .await
    }

    #[tool(
        description = "Plug the Super Scope (light gun) into controller port 2 in place of controller 2, aim it and hold its buttons for a number of frames, or until changed. After a controller read reports fire or cursor, its receiver latches the PPU's H and V counters as the beam passes where it aims ($213F bit 6 set, $213C/$213D), if $4201 bit 7 is set. The window puts it in by itself for games played with it alone (Metal Combat, Battle Clash, Super Scope 6, ...); nothing else does. A movie being recorded records it; one being played ignores it."
    )]
    async fn set_scope(&self, Parameters(p): Parameters<SetScope>) -> ToolResult {
        self.session(move |s| {
            if p.unplug {
                s.hold_scope(None, None);
                return Ok(status_json(s)["held_input"].take());
            }
            let aim = match p.aim {
                None => None,
                Some([x @ 0..=255, y @ 1..=239]) => Some((x as u8, y as u8)),
                Some([x, y]) => return Err(format!("aim [{x}, {y}] is off the picture: x 0-255, y 1-239")),
            };
            let buttons = parse_scope_buttons(&p.buttons)?;
            s.hold_scope(Some(ScopeInput { aim, buttons }), p.frames);
            Ok(status_json(s)["held_input"].take())
        })
        .await
    }

    #[tool(
        description = "Screenshot of the last completed frame as a PNG image: 256x240 (line 0 is never drawn; games without overscan draw lines 1-224)."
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
            Ok(tools::png_result(&png, format!("frame {}", emu.snes.bus.frame)))
        })
        .await
    }

    #[tool(
        description = "Render VRAM as tiles, 16 to a row, in the colours of a palette: tiles of 2, 4 or 8 bits from a word address."
    )]
    async fn render_tiles(&self, Parameters(p): Parameters<Tiles>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 2)?;
            let bpp = u16::from(p.bpp.unwrap_or(4));
            let palette = u16::from(p.palette.unwrap_or(0));
            let colours = match (bpp, palette) {
                (8, _) => 0,
                (2 | 4, 0..=7) => palette << bpp,
                (4, 8..=15) => palette * 16,
                (2 | 4, _) => return Err(format!("palette {palette} is not one of {bpp}-bit tiles")),
                _ => return Err(format!("tiles have 2, 4 or 8 bits per dot, not {bpp}")),
            };
            let address = p.address.map_or(Ok(0), |a| a.u16())? & 0x7FFF;
            let count = p.count.unwrap_or(512).clamp(1, 4096);
            let emu = s.machine().msg()?;
            let img = views::tiles(&emu.snes, bpp, address, count, colours).scaled(k);
            Ok(tools::png_result(
                &img.to_png().msg()?,
                format!("{count} tiles of {bpp} bits from VRAM ${address:04X}, colours from {colours}"),
            ))
        })
        .await
    }

    #[tool(
        description = "Render a BG's whole tilemap as the PPU's registers set it up (mode, tilemap and tile addresses, tile size; no offset-per-tile), transparent dots in CGRAM colour 0; in mode 7, the 1024x1024 field (BG1, or BG2 with EXTBG)."
    )]
    async fn render_bg_layer(&self, Parameters(p): Parameters<BgLayer>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 1)?;
            if !(1..=4).contains(&p.bg) {
                return Err(format!("the BGs are 1-4, not {}", p.bg));
            }
            let bg = usize::from(p.bg - 1);
            let emu = s.machine().msg()?;
            let r = &emu.snes.bus.ppu.r;
            let mode = r.bgmode & 7;
            let img = views::bg_layer(&emu.snes, bg).ok_or_else(|| format!("mode {mode} has no BG{}", p.bg))?;
            let text = if mode == 7 {
                format!(
                    "BG{} in mode 7: matrix {:?}, centre ({}, {}), scroll ({}, {}), M7SEL ${:02X}",
                    p.bg, r.m7, r.m7x, r.m7y, r.m7hofs, r.m7vofs, r.m7sel
                )
            } else {
                let sc = r.bgsc[bg];
                format!(
                    "BG{} in mode {mode}: {}x{} tiles at VRAM ${:04X}, tile data at ${:04X}, scroll ({}, {})",
                    p.bg,
                    if sc & 1 != 0 { 64 } else { 32 },
                    if sc & 2 != 0 { 64 } else { 32 },
                    (u16::from(sc & 0xFC) << 8) & 0x7FFF,
                    (u16::from(r.nba[bg / 2] >> (4 * (bg & 1)) & 0x0F) << 12) & 0x7FFF,
                    r.hofs[bg],
                    r.vofs[bg]
                )
            };
            Ok(tools::png_result(&img.scaled(k).to_png().msg()?, text))
        })
        .await
    }

    #[tool(description = "Render CGRAM's 256 colours, 16 to a row (row 8 on: the sprites').")]
    async fn render_palette(&self, Parameters(p): Parameters<Scale>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 2)?;
            let emu = s.machine().msg()?;
            let img = views::palette(&emu.snes).scaled(k);
            Ok(tools::png_result(&img.to_png().msg()?, "CGRAM".into()))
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
        description = "Add and enable a cheat: Pro Action Replay (7E0DBE05), Game Genie (DD62-6DAD) or raw (7E0DBE:05, or 7E0DBE:03:05 with the value it must hold). A code for ROM changes what reads at its address see; one for WRAM or SRAM writes its value before every frame. The ROM's cheat list is saved."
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
        description = "The counts of the work emulation took that `ok-emu bench` reports, added up since the ROM was loaded and named as the columns of bench's --frame-log (documented in oksfc-core's counters.rs and oksfc-jit's JitStats): master and S-SMP cycles; the PPU's lines and parts of lines drawn, and in how many of these draws forced blank, each BG mode, hi-res, colour math, brightness below 15 and windows took part, window masks that nothing looked at, BG lines and tile slivers, sprites, their slivers and layouts; the JIT's. Subtract two calls for the work in between, such as a step_frame: load_state and power cycles set none of them back. Builds without counters (counters_kept false: release builds without --features counters) keep only the cycles and the JIT's counts."
    )]
    async fn get_counters(&self) -> ToolResult {
        self.emu(|emu| {
            let counts: serde_json::Map<String, Value> =
                Work::of(emu).fields().into_iter().map(|(name, count)| (name.to_owned(), count.into())).collect();
            let mut out = json!({
                "frame": emu.snes.bus.frame,
                "engine": emu.engine().name(),
                "counters_kept": counters::ENABLED,
                "counts": counts,
            });
            if !counters::ENABLED {
                out["note"] = "this build keeps no counts of the PPU's work: a dev build (`cargo build`, \
                               target/debug/ok-emu) or one with `--features counters` keeps them"
                    .into();
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------ JIT

    #[tool(
        description = "JIT counters: blocks compiled, code bytes, dispatches, instructions interpreted and skipped in polling loops, links, fastmem faults, blocks in RAM whose code changed, flushes; the Super FX GSU's compiled code's: blocks compiled, code bytes, runs, runs left at once as the block's bytes were not in the cache as compiled, instructions left to the interpreter, links, flushes; the SA-1's: blocks compiled, code bytes, runs, links, blocks in I-RAM or BW-RAM whose code changed, flushes, layouts of its space worked out; and the Cx4's: cache pages compiled, code bytes, runs, runs left to the interpreter at once (a skip or an access to the bus pending), flushes."
    )]
    async fn jit_stats(&self) -> ToolResult {
        self.emu(|emu| {
            let Some(st) = emu.engine().stats() else {
                return Ok(json!({ "engine": emu.engine().name() }));
            };
            Ok(json!({
                "engine": emu.engine().name(),
                "blocks_compiled": st.blocks_compiled,
                "code_bytes": st.code_bytes,
                "dispatches": st.dispatches,
                "interpreted_instructions": st.interpreted,
                "skipped_instructions": st.skipped,
                "links": st.links,
                "fastmem_faults": st.fastmem_faults,
                "self_modified": st.self_modified,
                "flushes": st.flushes,
                "gsu": {
                    "blocks_compiled": st.gsu.blocks_compiled,
                    "code_bytes": st.gsu.code_bytes,
                    "runs": st.gsu.runs,
                    "entries_failed": st.gsu.entries_failed,
                    "declined": st.gsu.declined,
                    "links": st.gsu.links,
                    "flushes": st.gsu.flushes,
                },
                "sa1": {
                    "blocks_compiled": st.sa1.blocks_compiled,
                    "code_bytes": st.sa1.code_bytes,
                    "runs": st.sa1.runs,
                    "links": st.sa1.links,
                    "self_modified": st.sa1.self_modified,
                    "flushes": st.sa1.flushes,
                    "remaps": st.sa1.remaps,
                },
                "cx4": {
                    "pages_compiled": st.cx4.pages_compiled,
                    "code_bytes": st.cx4.code_bytes,
                    "runs": st.cx4.runs,
                    "declined": st.cx4.declined,
                    "flushes": st.cx4.flushes,
                },
            }))
        })
        .await
    }

    #[tool(
        description = "Show the JIT's block at a 24-bit address (default: the PC), for the widths of A, X and Y and MEMSEL now: its 65816 instructions, where it ends, whether it is compiled, a polling loop the dispatcher skips, or left to the interpreter, and the x86-64 code compiled for it."
    )]
    async fn jit_block_info(&self, Parameters(p): Parameters<JitBlock>) -> ToolResult {
        self.emu(move |emu| {
            let pc = match p.address {
                Some(a) => a.u32()? & 0xFF_FFFF,
                None => emu.snes.cpu.pc24(),
            };
            if emu.engine().stats().is_none() {
                return Err("the interpreter is running; load the ROM with engine=jit".into());
            }
            let info = emu
                .jit_block_info(pc)
                .ok_or_else(|| format!("no block at {}: its first instruction is the interpreter's", hex24(pc)))?;
            let c = &emu.snes.cpu;
            let state = match info.dispatched {
                Dispatched::Nothing => "not compiled yet",
                Dispatched::Compiled => "compiled",
                Dispatched::PollLoop => "a polling loop, whose iterations the dispatcher skips",
                Dispatched::Interpreter => "left to the interpreter",
                Dispatched::Stale => "stale (its memory is mapped otherwise since): compiled anew when it runs",
            };
            let mut out = format!(
                "block {} ({}-bit A, {}-bit X and Y{}): {} instruction{}, {state}{}\n",
                hex24(pc),
                if c.m8() { 8 } else { 16 },
                if c.x8() { 8 } else { 16 },
                if emu.snes.bus.memsel { ", MEMSEL" } else { "" },
                info.guest.len() - 1,
                if info.guest.len() == 2 { "" } else { "s" },
                if info.self_check { ", in WRAM: compares its code on entry" } else { "" }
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
impl ServerHandler for OksfcServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ok-emu", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}
