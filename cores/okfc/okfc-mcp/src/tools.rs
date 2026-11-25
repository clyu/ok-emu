//! The MCP tools.

use std::fmt::Write as _;

use ok_api::Work as _;
use ok_mcp::tools::{self, OrMsg, ToolResult, hexdump, scale_arg};
use okfc_core::apu::namco163::Mixing;
use okfc_core::apu::vrc7::Operator;
use okfc_core::arena::Access;
use okfc_core::cart::Mirroring;
use okfc_core::counters;
use okfc_core::input::buttons;
use okfc_core::mapper::eeprom::Eeprom;
use okfc_core::mapper::fme7::{self, LowWindow};
use okfc_core::mapper::g101;
use okfc_core::mapper::h3001;
use okfc_core::mapper::mmc5::PrgWindow;
use okfc_core::mapper::nes_event;
use okfc_core::mapper::ss88006;
use okfc_core::mapper::vrc3;
use okfc_core::mapper::vrc4::SerialInput;
use okfc_core::mapper::{Mapper, Mmc5, Nametable, PpuPage};
use okfc_emu::views::{self, Image};
use okfc_emu::work::Work;
use okfc_emu::{CheatEffect, Emulator, Filter, MemSpace, RunOutcome, Session, SessionExt, Until};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::{Value, json};

use crate::EmuHandle;
use crate::params::*;

const INSTRUCTIONS: &str = "\
OK-FC, the NES/Famicom core of ok-emu. Addresses and register values in arguments are JSON \
integers (decimal) or hex strings (\"C000\", \"$C000\", \"0xC000\"); counts and frame and cycle \
numbers are integers. Addresses in results are hex strings. Memory spaces: cpu ($0000-$FFFF, \
side-effect-free reads), ppu ($0000-$3FFF), oam, palette, prg_rom, chr. Stepping tools \
(step_instruction, step_frame, run_until) pause the emulator first; resume lets it run in \
real time. Typical cheat hunt: memsearch_start, change the value in game (set_input + \
step_frame), memsearch_filter, repeat, then watch_add or cheat_add \"AAAA:VV\".";

/// The tool set; one instance per client connection.
#[derive(Clone)]
pub struct OkfcServer {
    emu: EmuHandle,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for OkfcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OkfcServer").finish_non_exhaustive()
    }
}

fn hex8(v: u8) -> String {
    format!("${v:02X}")
}

fn hex16(v: u16) -> String {
    format!("${v:04X}")
}

fn outcome_json(out: &RunOutcome) -> Value {
    match out {
        RunOutcome::Frame => json!({ "stop": "frame" }),
        RunOutcome::Stepped => json!({ "stop": "stepped" }),
        RunOutcome::Reached => json!({ "stop": "reached" }),
        RunOutcome::Jammed => json!({ "stop": "jammed" }),
        RunOutcome::MovieEnd => json!({ "stop": "movie_end" }),
        RunOutcome::Break(b) => json!({
            "stop": "breakpoint",
            "breakpoint": b.breakpoint,
            "kind": b.kind,
            "pc": hex16(b.pc),
            "addr": b.addr.map(hex16),
            "value": b.value.map(hex8),
            "ppu": b.ppu,
        }),
    }
}

fn flags(p: u8) -> String {
    "NV-BDIZC".chars().enumerate().map(|(i, c)| if p & (0x80 >> i) != 0 { c } else { c.to_ascii_lowercase() }).collect()
}

fn cpu_json(emu: &Emulator) -> Value {
    let c = &emu.nes.cpu;
    let next = emu.disassemble(c.pc, 1).into_iter().next().map(|l| l.text).unwrap_or_default();
    json!({
        "pc": hex16(c.pc),
        "a": hex8(c.a),
        "x": hex8(c.x),
        "y": hex8(c.y),
        "s": hex8(c.s),
        "p": hex8(c.p),
        "flags": flags(c.p),
        "cycles": emu.nes.cycles(),
        "next": next,
        "jammed": c.jammed,
        "nmi_pending": c.nmi_detected, // an NMI edge was detected and not serviced
        "irq_ready": c.irq_asserted, // IRQ asserted and unmasked at the end of the last cycle
    })
}

fn ppu_json(emu: &Emulator) -> Value {
    let p = &emu.nes.bus.ppu;
    let t = p.t;
    let scroll_x = ((t >> 10) & 1) * 256 + (t & 0x1F) * 8 + u16::from(p.fine_x);
    let scroll_y = ((t >> 11) & 1) * 240 + ((t >> 5) & 0x1F) * 8 + ((t >> 12) & 7);
    json!({
        "frame": p.frame,
        "scanline": p.scanline,
        "dot": p.dot,
        "odd_frame": p.odd_frame,
        "ctrl": hex8(p.ctrl),
        "mask": hex8(p.mask),
        "status": hex8(p.status),
        "oam_addr": hex8(p.oam_addr),
        "v": hex16(p.v),
        "t": hex16(p.t),
        "fine_x": p.fine_x,
        "w": p.w,
        "nmi_enabled": p.ctrl & 0x80 != 0,
        "base_nametable": hex16(0x2000 + u16::from(p.ctrl & 3) * 0x400),
        "vram_increment": if p.ctrl & 4 != 0 { 32 } else { 1 },
        "sprite_pattern": hex16(if p.ctrl & 8 != 0 { 0x1000 } else { 0 }),
        "background_pattern": hex16(if p.ctrl & 0x10 != 0 { 0x1000 } else { 0 }),
        "sprite_size": if p.ctrl & 0x20 != 0 { "8x16" } else { "8x8" },
        "show_background": p.mask & 0x08 != 0,
        "show_sprites": p.mask & 0x10 != 0,
        "grayscale": p.mask & 0x01 != 0,
        "emphasis": p.mask >> 5,
        "scroll": { "x": scroll_x, "y": scroll_y },
        "mirroring": mirroring_text(&emu.nes.bus.mapper),
    })
}

fn parse_buttons(names: &[String]) -> Result<u8, String> {
    names.iter().try_fold(0u8, |mask, name| {
        Ok(mask
            | match name.trim().to_ascii_lowercase().as_str() {
                "a" => buttons::A,
                "b" => buttons::B,
                "select" => buttons::SELECT,
                "start" => buttons::START,
                "up" => buttons::UP,
                "down" => buttons::DOWN,
                "left" => buttons::LEFT,
                "right" => buttons::RIGHT,
                other => return Err(format!("unknown button '{other}'")),
            })
    })
}

fn button_names(mask: u8) -> Vec<&'static str> {
    const NAMES: [(u8, &str); 8] = [
        (buttons::A, "a"),
        (buttons::B, "b"),
        (buttons::SELECT, "select"),
        (buttons::START, "start"),
        (buttons::UP, "up"),
        (buttons::DOWN, "down"),
        (buttons::LEFT, "left"),
        (buttons::RIGHT, "right"),
    ];
    NAMES.iter().filter(|(b, _)| mask & b != 0).map(|&(_, n)| n).collect()
}

fn status_json(s: &Session) -> Value {
    let held: Vec<Value> = (0..2)
        .map(|port| (port, s.held(port)))
        .filter(|(port, h)| h.input[*port] != 0)
        .map(|(i, h)| json!({ "port": i + 1, "buttons": button_names(h.input[i]), "frames_left": h.frames }))
        .collect();
    let Some(emu) = &s.machine else {
        return json!({ "rom": null, "engine": s.config, "paused": s.paused, "display": s.display });
    };
    json!({
        "rom": s.rom,
        "sha1": s.rom_id,
        "engine": emu.engine().name(),
        "paused": s.paused,
        "frame": emu.nes.bus.ppu.frame,
        "cpu_cycles": emu.nes.cycles(),
        "pc": hex16(emu.nes.cpu.pc),
        "last_stop": s.last_stop.clone().map(|out| outcome_json(&out.into())),
        "breakpoints": emu.debugger.list().len(),
        "tracing": emu.debugger.tracing(),
        "watches": emu.watch_count(),
        "cheats": emu.cheats().len(),
        // Battery-backed PRG-RAM (or a board's EEPROM) is written here about a second after
        // the game changes it.
        "save_file": s.battery_path(),
        "search_candidates": emu.search.as_ref().map(|m| m.count()),
        "held_input": held,
        // A movie being recorded or played sets the input frame by frame (held input and
        // the user's controllers are ignored during playback).
        "movie": s.movie_status().map(|m| json!({
            "mode": m.mode,
            "path": s.movie_path(),
            "frame": m.frame,
            "frames": m.frames,
        })),
        // A copy whose sound channels, which run behind the CPU, have run up to now.
        "mapper": mapper_json(&emu.nes.bus.mapper_now(), emu.nes.cycles()),
        // A barcode card swiped with swipe_barcode that reaches the Datach's reader when the
        // next frame starts.
        "pending_card": s.pending_swipe(),
        // Vulkan device and present mode of the window; null when headless.
        "display": s.display,
    })
}

/// Where nametable `n` (0-3) of an MMC5 comes from.
fn mmc5_nametable(m: &Mmc5, n: u16) -> String {
    match m.nametable(n) {
        Nametable::Ciram(page) => format!("ciram {page}"),
        Nametable::Board if m.state().nametables >> (2 * n) & 3 == 2 => "exram".to_string(),
        Nametable::Board => "fill".to_string(),
    }
}

/// Where a 1 KiB page of PPU memory on a Namco 163, a VRC6 or a Sunsoft-4 comes from.
fn ppu_page_text(page: PpuPage) -> String {
    match page {
        PpuPage::Chr(base) => format!("chr {}", base / 0x400),
        PpuPage::Ciram(page) => format!("ciram {page}"),
    }
}

/// A CIRAM page of a TxSROM board's nametable.
fn ppu_nametable_text(nametable: Nametable) -> String {
    match nametable {
        Nametable::Ciram(page) => format!("ciram {page}"),
        Nametable::Board => "board".to_string(),
    }
}

/// The nametable arrangement. The MMC5 maps each nametable to a CIRAM page, ExRAM or fill
/// mode, the Namco 163 and the VRC6 to a CIRAM or CHR page, the TxSROM boards to a CIRAM page;
/// arrangements that no standard mirroring describes, and the Sunsoft-4's CHR-ROM nametables,
/// list the four sources.
fn mirroring_text(m: &Mapper) -> String {
    match m {
        Mapper::Mmc5(x) if !matches!(x.state().nametables, 0x00 | 0x44 | 0x50 | 0x55) => {
            (0..4).map(|n| mmc5_nametable(x, n)).collect::<Vec<_>>().join(", ")
        }
        Mapper::Namco163(x) if m.mirroring() == Mirroring::FourScreen => {
            (8..12).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>().join(", ")
        }
        Mapper::Vrc6(x) if m.mirroring() == Mirroring::FourScreen => {
            (8..12).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>().join(", ")
        }
        Mapper::Sunsoft4(x) if x.chr_nametables() => {
            (8..12).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>().join(", ")
        }
        Mapper::Mmc3(x) if x.is_txsrom() && m.mirroring() == Mirroring::FourScreen => {
            (0..4).map(|n| ppu_nametable_text(x.nametable(n))).collect::<Vec<_>>().join(", ")
        }
        Mapper::X1005(x) if x.ciram_from_chr() && m.mirroring() == Mirroring::FourScreen => {
            (0..4).map(|n| ppu_nametable_text(x.nametable(n))).collect::<Vec<_>>().join(", ")
        }
        Mapper::Namco108(x) if x.ciram_from_chr() && m.mirroring() == Mirroring::FourScreen => {
            (0..4).map(|n| ppu_nametable_text(x.nametable(n))).collect::<Vec<_>>().join(", ")
        }
        _ => format!("{:?}", m.mirroring()),
    }
}

/// Board and its bank / IRQ registers, and its sound channels as `m` has run them (`cycles`:
/// the CPU cycle count, for counters that the board clocks lazily).
fn mapper_json(m: &Mapper, cycles: u64) -> Value {
    let mut v = json!({
        "number": m.number(),
        "name": m.name(),
        "mirroring": mirroring_text(m),
        "irq_line": m.irq_line(),
    });
    match m {
        Mapper::Nrom(_) => {}
        Mapper::Mmc1(x) => {
            let s = x.state();
            // 16 KiB banks shown at $8000 and $C000.
            v["prg_banks"] = json!([x.prg_bank(0), x.prg_bank(1)]);
            v["control"] = json!(hex8(s.control));
            v["chr_registers"] = json!(s.chr);
            v["prg_register"] = json!(hex8(s.prg));
            v["shift_register"] = json!({ "bits": s.shift_count, "value": s.shift });
            v["prg_ram"] = json!(if x.prg_ram_enabled() { "enabled" } else { "disabled" });
            v["prg_ram_bank"] = json!(x.prg_ram_bank());
        }
        Mapper::NesEvent(x) => {
            let s = x.state();
            let a000 = s.mmc1.chr[0];
            // 16 KiB banks shown at $8000 and $C000 (0-7 in the first chip, 8-15 in the
            // second); "locked": the first 32 KiB show until $A000 bit 4 goes from 0 to 1.
            // $A000 bit 4 holds the timer at 0, bit 3 selects the second chip, bits 1-2 the
            // 32 KiB bank of the first. The IRQ asserts when the counter reaches "irq_at".
            v["prg_banks"] = json!([x.prg_bank(0), x.prg_bank(1)]);
            v["locked"] = json!(!s.unlocked);
            v["control"] = json!(hex8(s.mmc1.control));
            v["a000"] = json!(hex8(a000));
            v["c000"] = json!(hex8(s.mmc1.chr[1]));
            v["prg_register"] = json!(hex8(s.mmc1.prg));
            v["shift_register"] = json!({ "bits": s.mmc1.shift_count, "value": s.mmc1.shift });
            v["prg_ram"] = json!(if x.prg_ram_enabled() { "enabled" } else { "disabled" });
            v["timer"] = json!({
                "running": a000 & nes_event::TIMER_RESET == 0 && !s.irq_pending,
                "counter": format!("${:08X}", x.counter_at(cycles)),
                "irq_at": format!("${:08X}", nes_event::IRQ_COUNT),
                "asserted": s.irq_pending,
            });
        }
        Mapper::Mmc2(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            // The 4 KiB CHR banks of each pattern table for latch $FD and $FE ($B000-$E000),
            // the latches, and the banks they now select.
            v["chr_registers"] = json!({ "0000": s.chr_banks[0], "1000": s.chr_banks[1] });
            v["latches"] = json!(s.latches.map(hex8));
            v["chr_banks"] = json!([x.chr_bank(0), x.chr_bank(1)]);
        }
        // 16 KiB bank shown at $8000-$BFFF, or at $C000-$FFFF on mapper 180.
        Mapper::Uxrom(u) => v[if u.window() == 0x8000 { "prg_bank_8000" } else { "prg_bank_c000" }] = json!(u.bank()),
        // 16 KiB bank shown at $8000-$BFFF and the latched bits; on mapper 89 the 8 KiB bank
        // shown at PPU $0000-$1FFF (latch bit 3, the CIRAM page, is in "mirroring"), on mapper
        // 93 whether the CHR-RAM answers.
        Mapper::Sunsoft2(x) => {
            v["prg_bank_8000"] = json!(x.bank());
            if x.number() == 89 {
                v["chr_bank"] = json!(x.chr_bank());
            } else {
                v["chr"] = json!(if x.chr_enabled() { "enabled" } else { "disabled" });
            }
            v["latch"] = json!(hex8(x.latch()));
        }
        // 8 KiB bank shown at PPU $0000-$1FFF; on mapper 185 the latch's chip-select bits
        // and whether the CHR-ROM answers them.
        Mapper::Cnrom(c) => {
            v["chr_bank"] = json!(c.bank());
            if let Some((chip_select, on)) = c.chr_enable() {
                v["chip_select"] = json!(chip_select);
                v["chr"] = json!(if on { "enabled" } else { "disabled" });
            }
        }
        // 8 KiB bank shown at PPU $0000-$1FFF.
        Mapper::J87(j) => v["chr_bank"] = json!(j.bank()),
        // 4 KiB CHR-RAM pages shown at PPU $0000 (always the first) and $1000.
        Mapper::Cprom(c) => v["chr_banks"] = json!([0, c.page()]),
        // 4 KiB banks shown at PPU $0000 and $1000, and the latched bits.
        Mapper::Sunsoft1(x) => {
            v["chr_banks"] = json!(x.chr_banks());
            v["latch"] = json!(hex8(x.latch()));
        }
        // 32 KiB bank shown at $8000-$FFFF; the nametable page is in "mirroring".
        Mapper::Axrom(a) => v["prg_bank"] = json!(a.bank()),
        // 32 KiB bank shown at $8000-$FFFF, and on the NINA-001 the 4 KiB banks shown at PPU
        // $0000 and $1000.
        Mapper::Bnrom(b) => {
            v["prg_bank"] = json!(b.prg_bank());
            if b.is_nina() {
                v["chr_banks"] = json!(b.chr_banks());
            }
        }
        // 32 KiB bank shown at $8000-$FFFF and 8 KiB bank at PPU $0000-$1FFF (mappers 86 and 140 too).
        Mapper::Gxrom(g) => {
            v["prg_bank"] = json!(g.prg_bank());
            v["chr_bank"] = json!(g.chr_bank());
        }
        // 16 KiB bank shown at $8000-$BFFF ($C000 holds the last one) and 8 KiB bank at PPU
        // $0000-$1FFF; the latch's bit 3 is in "mirroring".
        Mapper::Irem74161(x) => {
            v["prg_bank_8000"] = json!(x.prg_bank());
            v["chr_bank"] = json!(x.chr_bank());
            v["latch"] = json!(hex8(x.state().latch));
        }
        // 32 KiB bank shown at $8000-$FFFF and 2 KiB CHR-ROM bank at PPU $0000-$07FF; the
        // CHR-RAM at $0800-$1FFF is fixed.
        Mapper::Lrog017(x) => {
            v["prg_bank"] = json!(x.prg_bank());
            v["chr_bank"] = json!(x.chr_bank());
            v["latch"] = json!(hex8(x.state().latch));
        }
        // 16 KiB bank shown at $C000-$FFFF ($8000 holds the last one); the register's bit 7 is
        // in "mirroring".
        Mapper::TamS1(x) => {
            v["prg_bank_c000"] = json!(x.prg_bank());
            v["reg"] = json!(hex8(x.state().reg));
        }
        // The same on mappers 70 and 152; mapper 152's latch bit 7 is in "mirroring".
        Mapper::Bandai74161(x) => {
            v["prg_bank_8000"] = json!(x.prg_bank());
            v["chr_bank"] = json!(x.chr_bank());
            v["latch"] = json!(hex8(x.state().latch));
        }
        // The same on mappers 72 and 92 (whose PRG bank shows at $C000-$FFFF), whose latch keeps
        // the high nibble of the last write: the PRG and CHR strobes (bits 7 and 6) and the
        // speech chip's /RESET and /START (bits 5 and 4).
        Mapper::Jf17(x) => {
            v[if x.window() == 0x8000 { "prg_bank_8000" } else { "prg_bank_c000" }] = json!(x.prg_bank());
            v["chr_bank"] = json!(x.chr_bank());
            v["latch"] = json!(hex8(x.state().latch));
        }
        Mapper::Tc0190(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and 1 KiB banks at PPU
            // $0000-$1C00 (the 2 KiB registers $8002 and $8003 select two each).
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["chr_registers"] = json!(s.chr_banks);
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            if x.is_tc0690() {
                let irq = x.irq();
                // The latch as an MMC3 would hold it: the value written to $C000, inverted.
                // A raised IRQ asserts at PPU dot "due" (counted from power-on).
                v["irq"] = json!({
                    "latch": irq.latch,
                    "counter": irq.counter,
                    "reload_pending": irq.reload,
                    "enabled": irq.enabled,
                    "due": irq.due,
                    "asserted": irq.pending,
                });
            }
        }
        Mapper::Sunsoft4(x) => {
            let s = x.state();
            // 16 KiB banks shown at $8000 and $C000, counted from the start of PRG-ROM (on
            // submapper 1 the option ROM follows the internal ROM's 128 KiB); null for the open
            // bus of an option ROM that the image does not have.
            v["prg_banks"] = json!([x.prg_bank(0), x.prg_bank(1)]);
            v["prg_register"] = json!(hex8(s.prg));
            v["prg_ram"] = json!(if x.prg_ram_enabled() { "enabled" } else { "disabled" });
            // $8000-$B000, $C000-$D000 and $E000.
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["nametable_registers"] = json!(s.nt_banks.map(hex8));
            v["control"] = json!(hex8(s.control));
            // Where each 1 KiB window of $0000-$1FFF and each nametable comes from.
            v["pattern_tables"] = json!((0..8).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>());
            v["nametables"] = json!((8..12).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>());
            if x.has_option_rom() {
                // CPU cycles until the option ROM stops answering reads (0: open bus).
                v["license_timer"] = json!(s.license_until.saturating_sub(cycles));
            }
        }
        Mapper::Sunsoft3(x) => {
            let s = x.state();
            // 16 KiB banks shown at $8000 and $C000, and 2 KiB banks at PPU $0000, $0800, $1000
            // and $1800 ($8800-$B800 as written in "chr_registers"). The counter stops itself
            // when it wraps, which clears "enabled"; "low_byte_next": the next $C800 write is
            // the second.
            v["prg_banks"] = json!([x.prg_bank(0), x.prg_bank(1)]);
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["chr_banks"] = json!((0..4).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            v["irq"] = json!({
                "counter": hex16(x.irq_counter_at(cycles)),
                "enabled": s.irq_enabled,
                "low_byte_next": s.irq_low_next,
                "asserted": s.irq_pending,
            });
        }
        Mapper::Namco108(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and 1 KiB banks at PPU
            // $0000-$1C00 (R0 and R1 select two each; on mappers 88 and 154 the last four come
            // from the second 64 KiB of CHR; on mapper 76 R2-R5 select two each and R0 and R1
            // none). Mapper 154's one-screen page is in "mirroring", and so are the pages that
            // bit 5 of R0 and R1 select on mapper 95.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["bank_select"] = json!(s.select);
            v["bank_registers"] = json!(s.regs);
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
        }
        Mapper::Namco175(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and 1 KiB banks at PPU
            // $0000-$1C00.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            // $E000, $E800, $F000 as written; on the 340, bits 6-7 of $E000 are the mirroring.
            v["prg_registers"] = json!(s.prg_registers.map(hex8));
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            if !x.is_340() {
                // $C000 bit 0 enables writes; "none" if the board has no PRG-RAM.
                v["prg_ram"] = json!(match (x.prg_ram_size(), s.prg_ram_enabled) {
                    (0, _) => "none",
                    (_, true) => "read/write",
                    (_, false) => "read-only",
                });
            }
        }
        Mapper::Mmc3(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000 (on the multicarts, in all of
            // PRG-ROM: 16-31 in block 1 of NES-QJ).
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["bank_select"] = json!(hex8(s.bank_select));
            v["bank_registers"] = json!(s.banks);
            // TQROM: the memory each 1 KiB window of $0000-$1FFF shows, as bank bit 6 selects it.
            if x.is_tqrom() {
                v["chr_windows"] = json!(
                    (0..8)
                        .map(|w| match x.chr_window(w) {
                            (true, bank) => format!("ram {bank}"),
                            (false, bank) => format!("rom {bank}"),
                        })
                        .collect::<Vec<_>>()
                );
            }
            v["prg_ram"] = match x.mmc6_ram_access() {
                // MMC6: its RAM's halves at $7000-$71FF and $7200-$73FF (repeated through
                // $7FFF), which $A001 enables while $8000 bit 5 is set. A half that cannot be
                // read reads as 0, unless neither can.
                Some(halves) => {
                    let text = |a| match a {
                        Access::ReadWrite => "read/write",
                        Access::Read => "read-only",
                        Access::None if halves == [Access::None; 2] => "open bus",
                        Access::None => "reads 0",
                    };
                    json!({ "$7000-$71FF": text(halves[0]), "$7200-$73FF": text(halves[1]) })
                }
                // The multicarts have none: their block register takes the writes.
                None if x.is_multicart() => json!("none"),
                None => json!(match s.prg_ram_ctl & 0xC0 {
                    0x80 => "read/write",
                    0xC0 => "read-only",
                    _ => "disabled",
                }),
            };
            v["irq"] = json!({
                "latch": s.irq_latch,
                "counter": s.irq_counter,
                "reload_pending": s.irq_reload,
                "enabled": s.irq_enabled,
                "asserted": s.irq_pending,
            });
            // MC-ACC: A12 falls since the counter was last clocked (it is clocked again when a
            // fall finds 0).
            if let Some(prescaler) = x.prescaler() {
                v["irq"]["prescaler"] = json!(prescaler);
            }
            // The multicarts: the block register at $6000-$7FFF, which selects the part of PRG-ROM
            // and of CHR-ROM that the MMC3 addresses (0-1 on NES-QJ, 0-7 on PAL-ZZ). It takes
            // writes while $A001 enables the PRG-RAM and leaves it writable, and cannot be read.
            if let Some(block) = x.block() {
                v["block"] = json!({ "value": block, "writable": s.prg_ram_ctl & 0xC0 == 0x80 });
            }
        }
        Mapper::Mmc5(x) => {
            let s = x.state();
            // 8 KiB windows at $6000, $8000, $A000, $C000 and $E000.
            v["prg_windows"] = json!(
                (0..5)
                    .map(|slot| match x.prg_window(slot) {
                        PrgWindow::Rom(bank) => format!("rom bank {bank}"),
                        PrgWindow::Ram(Some(off)) => format!("ram {}", hex16(off as u16)),
                        PrgWindow::Ram(None) => "open bus".to_string(),
                    })
                    .collect::<Vec<_>>()
            );
            v["prg_mode"] = json!(s.prg_mode);
            v["prg_registers"] = json!(s.prg_banks.map(hex8));
            v["prg_ram"] = json!(if s.prg_ram_protect == [2, 1] { "read/write" } else { "read-only" });
            v["chr_mode"] = json!(s.chr_mode);
            // $5120-$512B, with the $5130 bits latched at the write in bits 8-9.
            v["chr_registers"] = json!(s.chr_banks);
            v["chr_upper"] = json!(s.chr_upper);
            v["exram_mode"] = json!(s.exram_mode);
            v["nametables"] = json!((0..4).map(|n| mmc5_nametable(x, n)).collect::<Vec<_>>());
            v["fill"] = json!({ "tile": hex8(s.fill_tile), "palette": s.fill_color });
            v["split"] = json!({
                "enabled": s.split_control & 0x80 != 0,
                "side": if s.split_control & 0x40 != 0 { "right" } else { "left" },
                "threshold": s.split_control & 0x1F,
                "scroll": s.split_scroll,
                "chr_bank": s.split_bank,
            });
            v["irq"] = json!({
                "target": s.irq_target,
                "enabled": s.irq_enabled,
                "pending": s.irq_pending,
                "in_frame": s.in_frame,
                "scanline": s.scanline,
            });
        }
        Mapper::Bandai(x) => {
            let s = x.state();
            // 16 KiB banks shown at $8000 and $C000 (on mapper 153, in all of PRG-ROM: bit 0 of
            // chr_registers[0] selects the half).
            v["prg_banks"] = json!([x.prg_bank(0), x.prg_bank(1)]);
            v["chr_registers"] = json!(s.chr_banks);
            if let Some(on) = x.wram_enabled() {
                // $xD bit 5.
                v["prg_ram"] = json!(if on { "enabled" } else { "disabled" });
            }
            v["irq"] = json!({
                "counter": x.irq_counter_at(cycles),
                "latch": s.irq_latch,
                "enabled": s.irq_enabled,
                "asserted": s.irq_pending,
            });
            let eeprom = |e: &Eeprom| {
                json!({
                    "chip": e.chip(),
                    "size": e.memory().len(),
                    "bus": format!("{:?}", e.phase).to_lowercase(),
                    "address": hex8(e.address),
                })
            };
            v["eeprom"] = json!(x.eeprom().map(eeprom));
            if let Some(reader) = x.barcode_reader() {
                // The Datach: the X24C01 of Battle Rush's cartridge, and the card swiped last.
                v["cart_eeprom"] = json!(x.cart_eeprom().map(eeprom));
                v["barcode"] = json!(reader.swipe_state().map(|s| json!({
                    "code": s.code,
                    "start_cycle": s.start,
                    "reading": reader.is_reading(cycles),
                })));
            }
        }
        Mapper::Fme7(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and what $6000-$7FFF shows.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["prg_6000"] = json!(match x.low_window() {
                LowWindow::Rom(bank) => format!("rom {bank}"),
                LowWindow::Ram => "ram".to_string(),
                LowWindow::Disabled => "ram (disabled)".to_string(),
            });
            v["command"] = json!(hex8(s.command));
            v["chr_registers"] = json!(s.chr_banks);
            v["irq"] = json!({
                "counter": x.irq_counter_at(cycles),
                "counting": s.irq_control & fme7::IRQ_COUNT != 0,
                "enabled": s.irq_control & fme7::IRQ_ENABLE != 0,
                "asserted": s.irq_pending,
            });
            // The 5B's channels.
            let a = &s.audio;
            let e = &a.envelope;
            v["audio"] = json!({
                // $C000: the selected register; writes reach it only while bits 4-7 are 0.
                "select": hex8(a.select),
                "registers": a.regs.map(hex8),
                "channels": (0..3).map(|ch| json!({
                    "period": a.tone_period(ch),
                    "tone": a.tone_on(ch),
                    "noise": a.noise_on(ch),
                    "volume": if a.uses_envelope(ch) { json!("envelope") } else { json!(a.regs[8 + ch] & 0x0F) },
                    "output_level": a.output_level(ch),
                })).collect::<Vec<_>>(),
                "noise": json!({ "period": a.noise_period(), "lfsr": format!("{:05X}", a.noise.lfsr) }),
                "envelope": json!({
                    "period": a.envelope_period(),
                    "shape": hex8(a.envelope_shape()),
                    "level": e.level(),
                    "holding": e.holding,
                }),
            });
        }
        Mapper::Namco163(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            // $E000, $E800, $F000.
            v["prg_registers"] = json!(s.prg_registers.map(hex8));
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["nametable_registers"] = json!(s.nametables.map(hex8));
            // Where each 1 KiB window of $0000-$1FFF and each nametable comes from.
            v["pattern_tables"] = json!((0..8).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>());
            v["nametables"] = json!((8..12).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>());
            // $F800, and whether each 2 KiB window of $6000-$7FFF takes writes.
            v["prg_ram_protect"] = json!(hex8(s.protect));
            v["prg_ram_writable"] = json!((0..4).map(|w| x.prg_ram_writable(w)).collect::<Vec<_>>());
            v["irq"] = json!({
                "counter": x.irq_counter_at(cycles),
                "enabled": s.irq_enabled,
                "asserted": s.irq_pending,
            });
            let a = &s.audio;
            // The enabled channels' registers in the chip RAM (channel 8 first).
            let channels: Vec<Value> = (8 - usize::from(a.channels())..8)
                .rev()
                .map(|ch| {
                    let r = &a.ram[0x40 + 8 * ch..0x48 + 8 * ch];
                    let freq = u32::from(r[0]) | u32::from(r[2]) << 8 | u32::from(r[4] & 3) << 16;
                    let phase = u32::from(r[1]) | u32::from(r[3]) << 8 | u32::from(r[5]) << 16;
                    json!({
                        "channel": ch + 1,
                        "frequency": freq,
                        "phase": phase,
                        "length": 256 - u32::from(r[4] & 0xFC),
                        "wave_address": r[6],
                        "volume": r[7] & 0x0F,
                    })
                })
                .collect();
            v["audio"] = json!({
                "enabled": !a.disabled,
                "channels": a.channels(),
                "channel_registers": channels,
                "ram_address": hex8(a.address),
                "auto_increment": a.auto_increment,
                // How loud the board mixes the channels against the APU (from the submapper).
                "mixing": match x.mixing() {
                    Mixing::Silent => "silent".to_string(),
                    Mixing::Louder(tenths) => format!("+{}.{} dB", tenths / 10, tenths % 10),
                },
            });
        }
        Mapper::Vrc3(x) => {
            let s = x.state();
            // 16 KiB banks shown at $8000 and $C000.
            v["prg_banks"] = json!([x.prg_bank(0), x.prg_bank(1)]);
            v["irq"] = json!({
                "latch": hex16(s.irq_latch),
                "counter": hex16(x.irq_counter_at(cycles)),
                "mode": if s.irq_control & vrc3::IRQ_8BIT != 0 { "8-bit" } else { "16-bit" },
                "enabled": s.irq_control & vrc3::IRQ_ENABLE != 0,
                "enabled_after_ack": s.irq_control & vrc3::IRQ_ENABLE_AFTER_ACK != 0,
                "asserted": s.irq_pending,
            });
        }
        Mapper::Vrc1(x) => {
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and 4 KiB banks at PPU
            // $0000 and $1000 (with their high bits from $9000).
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["chr_banks"] = json!([x.chr_bank(0), x.chr_bank(1)]);
        }
        Mapper::H3001(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000; $9000 bit 7 says whether
            // register $8000 switches $C000 rather than $8000.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["prg_swapped"] = json!(s.prg_layout & h3001::PRG_SWAP != 0);
            v["chr_registers"] = json!(s.chr_banks);
            v["irq"] = json!({
                "reload": hex16(s.irq_reload),
                "counter": hex16(x.irq_counter_at(cycles)),
                "enabled": s.irq_enabled,
                "asserted": s.irq_pending,
            });
        }
        Mapper::G101(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000; $9000 bit 1 says whether
            // register $8000 switches $C000 rather than $8000 (never on Major League's board,
            // which ignores $9000).
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["prg_swapped"] = json!(s.control & g101::PRG_SWAP != 0);
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
        }
        Mapper::X1005(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and 1 KiB banks at PPU
            // $0000-$1C00 (the 2 KiB registers $7EF0 and $7EF1 select two each, bit 0 ignored;
            // on mapper 207 their bit 7 selects the CIRAM page of the nametables instead).
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            // The chip's 128 bytes at $7F00-$7FFF, enabled by writing $A3 to $7EF8.
            v["ram"] = json!(if s.ram_enabled { "enabled" } else { "disabled" });
        }
        Mapper::X1017(x) => {
            let s = x.state();
            // 8 KiB banks of the image shown at $8000, $A000, $C000 and $E000 (mapper 552 reads
            // the registers' bits 5-0 as PRG A13-A18, mapper 82 bits 2-5 as A13-A16), and 1 KiB
            // banks at PPU $0000-$1C00 (the 2 KiB registers $7EF0 and $7EF1 select two each, bit
            // 0 ignored, at $1000-$1FFF while "chr_inverted").
            v["prg_registers"] = json!(s.prg_banks.map(hex8));
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["chr_inverted"] = json!(s.chr_inverted);
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            // The chip's RAM at $6000-$67FF, $6800-$6FFF and $7000-$73FF, enabled by writing $CA,
            // $69 and $84 to $7EF7, $7EF8 and $7EF9.
            v["ram"] = json!(s.ram_enabled.map(|on| if on { "enabled" } else { "disabled" }));
        }
        Mapper::Ss88006(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000, and 1 KiB banks at PPU
            // $0000-$1C00.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            // $9002: bit 0 enables the RAM, bit 1 its writes; "none" if the board has none.
            v["prg_ram"] = json!(match (x.prg_ram_size(), s.prg_ram & (ss88006::RAM_ENABLE | ss88006::RAM_WRITE)) {
                (0, _) => "none",
                (_, 3) => "read/write",
                (_, ss88006::RAM_ENABLE) => "read-only",
                _ => "disabled",
            });
            // The counter counts down in its low `width` bits; the IRQ asserts when they borrow.
            v["irq"] = json!({
                "reload": hex16(s.irq_reload),
                "counter": hex16(x.irq_counter_at(cycles)),
                "width": s.irq_mask().count_ones(),
                "enabled": s.irq_control & ss88006::IRQ_ENABLE != 0,
                "asserted": s.irq_pending,
            });
        }
        Mapper::Vrc4(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["prg_ram"] = json!(if x.prg_ram_enabled() { "enabled" } else { "disabled" });
            // The CHR registers ($B000-$E003), and the 1 KiB bank each window shows (VRC2a
            // halves the register).
            v["chr_registers"] = json!(s.chr_registers.map(hex16));
            v["chr_banks"] = json!((0..8).map(|w| x.chr_bank(w)).collect::<Vec<_>>());
            // Bit 0 of reads at $6000-$6FFF: the latch, or 0 where the board grounds it (VRC2a).
            match x.serial_input() {
                SerialInput::None => {}
                SerialInput::Latch => v["bit0_at_6000"] = json!(s.latch),
                SerialInput::Ground => v["bit0_at_6000"] = json!(0),
            }
            if !x.is_vrc2() {
                // $9002: bit 0 PRG-RAM enabled, bit 1 swap mode.
                v["prg_mode"] = json!(hex8(s.prg_mode));
                let irq = s.irq.at(cycles);
                v["irq"] = json!({
                    "latch": irq.latch,
                    "counter": irq.counter,
                    "prescaler": irq.prescaler,
                    "mode": if irq.cycle_mode { "cycle" } else { "scanline" },
                    "enabled": irq.enabled,
                    "enabled_after_ack": irq.enable_after_ack,
                    "asserted": irq.pending,
                });
            }
        }
        Mapper::Vrc6(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["prg_ram"] = json!(if x.prg_ram_enabled() { "enabled" } else { "disabled" });
            // $B003, and R0-R7 ($D000-$E003).
            v["ppu_mode"] = json!(hex8(s.ppu_mode));
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            // Where each 1 KiB window of $0000-$1FFF and each nametable comes from.
            v["pattern_tables"] = json!((0..8).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>());
            v["nametables"] = json!((8..12).map(|p| ppu_page_text(x.ppu_page(p))).collect::<Vec<_>>());
            let irq = s.irq.at(cycles);
            v["irq"] = json!({
                "latch": irq.latch,
                "counter": irq.counter,
                "prescaler": irq.prescaler,
                "mode": if irq.cycle_mode { "cycle" } else { "scanline" },
                "enabled": irq.enabled,
                "enabled_after_ack": irq.enable_after_ack,
                "asserted": irq.pending,
            });
            let a = &s.audio;
            v["audio"] = json!({
                "pulses": a.pulse.map(|p| json!({
                    "enabled": p.enabled,
                    "volume": p.volume,
                    "duty": p.duty,
                    "ignore_duty": p.constant,
                    "period": p.period,
                    "step": p.step,
                    "output": p.output(),
                })),
                "saw": json!({
                    "enabled": a.saw.enabled,
                    "rate": a.saw.rate,
                    "period": a.saw.period,
                    "step": a.saw.step,
                    "accumulator": a.saw.accumulator,
                    "output": a.saw.output(),
                }),
                // $9003.
                "halted": a.halted(),
                "period_shift": a.period_shift(),
            });
        }
        Mapper::Vrc7(x) => {
            let s = x.state();
            // 8 KiB banks shown at $8000, $A000, $C000 and $E000.
            v["prg_banks"] = json!((0..4).map(|slot| x.prg_bank(slot)).collect::<Vec<_>>());
            v["prg_ram"] = json!(if x.prg_ram_enabled() { "enabled" } else { "disabled" });
            // $E000, and the 1 KiB CHR banks ($A000-$D010).
            v["control"] = json!(hex8(s.control));
            v["chr_registers"] = json!(s.chr_banks.map(hex8));
            let irq = s.irq.at(cycles);
            v["irq"] = json!({
                "latch": irq.latch,
                "counter": irq.counter,
                "prescaler": irq.prescaler,
                "mode": if irq.cycle_mode { "cycle" } else { "scanline" },
                "enabled": irq.enabled,
                "enabled_after_ack": irq.enable_after_ack,
                "asserted": irq.pending,
            });
            let a = &s.audio;
            let operator =
                |o: &Operator| json!({ "envelope": format!("{:?}", o.stage).to_lowercase(), "level": o.level });
            v["audio"] = json!({
                "reset": a.reset,
                "address": hex8(a.address),
                "custom_instrument": a.custom.map(hex8),
                "test": hex8(a.test),
                // The sum of the channels on the DAC (each -255 to 255).
                "output": a.output(),
                "channels": a.channels.iter().map(|c| json!({
                    "instrument": c.instrument,
                    "volume": c.volume,
                    "fnum": c.fnum,
                    "block": c.block,
                    "frequency_hz": (c.frequency() * 10.0).round() / 10.0,
                    "key": c.key,
                    "sustain": c.sustain,
                    "modulator": operator(&c.modulator),
                    "carrier": operator(&c.carrier),
                })).collect::<Vec<_>>(),
            });
        }
    }
    v
}

fn cheat_json(c: &okfc_emu::Cheat) -> Value {
    let (kind, addr, value, compare) = match c.effect {
        CheatEffect::RomPatch { addr, value, compare } => ("rom_patch", addr, value, compare),
        CheatEffect::Freeze { addr, value, compare } => ("freeze", addr, value, compare),
    };
    json!({
        "id": c.id,
        "code": c.code,
        "enabled": c.enabled,
        "description": c.description,
        "effect": kind,
        "addr": hex16(addr),
        "value": hex8(value),
        "compare": compare.map(hex8),
    })
}

fn png_result(img: &Image, caption: String) -> Result<CallToolResult, String> {
    Ok(tools::png_result(&img.to_png().msg()?, caption))
}

impl OkfcServer {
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
impl OkfcServer {
    // ------------------------------------------------------------------ control

    #[tool(
        description = "Load an iNES/NES 2.0 ROM file (mapper 0 NROM, 1 MMC1, 2 UxROM, 3 CNROM, 4 MMC3, MC-ACC or MMC6, 5 MMC5, 7 AxROM, 9 MMC2, 10 MMC4, 13 CPROM, 16 Bandai FCG, 18 Jaleco SS88006, 19 Namco 163, 21/22/23/25 VRC2/VRC4, 24/26 VRC6, 32 Irem G-101, 33 Taito TC0190, 34 BNROM or NINA-001, 37 PAL-ZZ (Super Mario Bros. + Tetris + Nintendo World Cup), 47 NES-QJ (Super Spike V'Ball + Nintendo World Cup), 48 Taito TC0690, 65 Irem H3001, 66 GxROM, 67 Sunsoft-3, 68 Sunsoft-4, 69 Sunsoft FME-7/5A/5B, 70 Bandai 74161/32, 72 Jaleco JF-17, 73 VRC3, 75 VRC1, 76 Namco 108 with 2 KiB CHR banks, 77 Irem LROG017, 78 Irem 74HC161/32, 80 Taito X1-005, 82 Taito X1-017 (in the bank order of mapper 82 images), 85 VRC7, 86 Jaleco JF-13 (without its speech), 87 J87, 88 or 206 Namco 108, 89 Sunsoft-2 on the Sunsoft-3 board, 92 Jaleco JF-19, 93 Sunsoft-2, 94 UN1ROM, 95 Namco 108 with CHR-selected nametables, 97 Irem TAM-S1, 105 NES-EVENT (Nintendo World Championships 1990), 118 TxSROM, 119 TQROM, 140 Jaleco JF-11/JF-14, 152 Bandai 74161/32 with one-screen mirroring, 153 Bandai LZ93D50 with WRAM (Famicom Jump II), 154 Namco 108 with one-screen mirroring, 155 MMC1A, 157 Bandai Datach (barcode cards: swipe_barcode), 159 Bandai LZ93D50 with an X24C01, 180 UxROM with the first bank fixed, 184 Sunsoft-1, 185 CNROM with CHR enable, 207 Taito X1-005 with CHR-selected nametables, 210 Namco 175/340, 552 Taito X1-017) and power on. Saved cheats and the battery save (save_file in the result) for the ROM are applied."
    )]
    async fn load_rom(&self, Parameters(p): Parameters<LoadRom>) -> ToolResult {
        self.session(move |s| {
            if let Some(kind) = p.engine {
                s.set_engine(kind).msg()?;
            }
            let emu = s.load_rom(std::path::Path::new(&p.path)).msg()?;
            let info = json!({
                "mapper": format!("{} ({})", emu.nes.bus.mapper.number(), emu.nes.bus.mapper.name()),
                "prg_rom_bytes": MemSpace::PrgRom.size(&emu.nes),
                "chr_bytes": MemSpace::Chr.size(&emu.nes),
                "mirroring": mirroring_text(&emu.nes.bus.mapper),
                "cheats_loaded": emu.cheats().len(),
            });
            let mut status = status_json(s);
            status["cartridge"] = info;
            if s.battery_path().is_some() {
                // Said here rather than in every status: right after loading is when a
                // caller picks the ROM file it experiments on.
                status["save_file_shared"] = json!(
                    "save_file is the cartridge's battery save: every ok-emu that runs this ROM file, \
                     the user's window included, reads it at power-on and writes it about a second \
                     after the game changes the battery RAM (not while a movie plays) and on quit"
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

    #[tool(
        description = "Swipe a barcode card past the reader of the Bandai Datach (mapper 157). The card reaches the reader when the next frame starts and takes some 656,000 CPU cycles (22 frames; 19 for EAN-8) to pass, so the game must be asking for a card then: run frames afterwards. A movie being recorded stores the swipe; one being played stops. get_status shows the card under mapper.barcode once swiped (reading: still passing), and under pending_card until then. Returns the number with its check digit, and the status."
    )]
    async fn swipe_barcode(&self, Parameters(p): Parameters<SwipeBarcode>) -> ToolResult {
        self.session(move |s| {
            let code = s.swipe_barcode(&p.code).msg()?;
            Ok(json!({ "card": code, "status": status_json(s) }))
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

    #[tool(description = "Resume real-time emulation (it pauses again by itself on a breakpoint or CPU jam).")]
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
        description = "Pause and execute instructions one at a time (default 1, at most 1000000), stopping early on breakpoints. Returns the CPU state."
    )]
    async fn step_instruction(&self, Parameters(p): Parameters<Count>) -> ToolResult {
        self.session(move |s| {
            let n = p.count.unwrap_or(1).clamp(1, 1_000_000);
            let out = s.step(n).msg()?;
            let emu = s.machine().msg()?;
            Ok(json!({ "outcome": outcome_json(&out), "cpu": cpu_json(emu) }))
        })
        .await
    }

    #[tool(
        description = "Pause and run whole frames (default 1, at most 36000), stopping early on breakpoints or at the end of a movie being played. Held input (set_input) counts down per frame."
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
                "frame": emu.nes.bus.ppu.frame,
                "pc": hex16(emu.nes.cpu.pc),
            }))
        })
        .await
    }

    #[tool(
        description = "Pause and run until the PC reaches `pc`, the cycle counter reaches `cycle` or the frame counter reaches `frame` (give one; none = until a breakpoint), or `max_frames` frames pass (default 600, at most 36000; larger values are capped). outcome.stop is \"reached\", \"breakpoint\", \"jammed\", \"movie_end\" (the movie being played ended) or \"frame\" (gave up after `max_frames` frames without reaching the target)."
    )]
    async fn run_until(&self, Parameters(p): Parameters<RunUntil>) -> ToolResult {
        self.session(move |s| {
            let until = match (p.pc, p.cycle, p.frame) {
                (Some(pc), None, None) => Until::Pc(pc.u16()?),
                (None, Some(c), None) => Until::Cycle(c),
                (None, None, Some(f)) => Until::Frame(f),
                (None, None, None) => Until::Break,
                _ => return Err("give at most one of pc, cycle, frame".into()),
            };
            let max = p.max_frames.unwrap_or(600).min(36_000);
            let out = s.run_until(until, max).msg()?;
            let emu = s.machine().msg()?;
            Ok(json!({ "outcome": outcome_json(&out), "frame": emu.nes.bus.ppu.frame, "cpu": cpu_json(emu) }))
        })
        .await
    }

    #[tool(
        description = "Emulator status: ROM, engine, paused, frame and cycle counters, last stop reason, debugger/cheat counts, held input, input movie being recorded or played, mapper banks and IRQ counter, and the window's Vulkan device and present mode (display; null when headless)."
    )]
    async fn get_status(&self) -> ToolResult {
        self.session(|s| Ok(status_json(s))).await
    }

    // ------------------------------------------------------------------ state

    #[tool(
        description = "CPU registers, flags (upper case = set), cycle counter, interrupt state and the next instruction."
    )]
    async fn get_cpu_state(&self) -> ToolResult {
        self.emu(|emu| Ok(cpu_json(emu))).await
    }

    #[tool(description = "Set CPU registers (pc, a, x, y, s, p); omitted ones are unchanged.")]
    async fn set_cpu_registers(&self, Parameters(p): Parameters<SetCpu>) -> ToolResult {
        self.emu(move |emu| {
            let c = &mut emu.nes.cpu;
            if let Some(v) = p.pc {
                c.pc = v.u16()?;
            }
            for (reg, v) in [(&mut c.a, p.a), (&mut c.x, p.x), (&mut c.y, p.y), (&mut c.s, p.s)] {
                if let Some(v) = v {
                    *reg = v.u8()?;
                }
            }
            if let Some(v) = p.p {
                c.p = (v.u8()? | 0x20) & !0x10;
            }
            Ok(cpu_json(emu))
        })
        .await
    }

    #[tool(
        description = "PPU state as of the CPU's current cycle, where the next instruction starts: position (scanline, dot, frame), registers, decoded PPUCTRL/PPUMASK, scroll and mirroring. At a read or write breakpoint that is after the instruction that made the access; the stop's `ppu` is where the PPU was at the access."
    )]
    async fn get_ppu_state(&self) -> ToolResult {
        self.emu(|emu| {
            // The PPU runs lazily: left alone, it is as of the last time something needed it.
            emu.nes.bus.sync_ppu();
            Ok(ppu_json(emu))
        })
        .await
    }

    #[tool(
        description = "APU state as of the CPU's current cycle: $4015 status and every channel's internal registers. The APU runs behind the CPU, catching up at accesses to its registers, at its IRQs and DMC fetches and at the end of each frame; this tool, and reads of $4015, show a copy of it run up to now, which leaves the sound alone."
    )]
    async fn get_apu_state(&self) -> ToolResult {
        self.emu(|emu| {
            let apu = emu.nes.bus.apu_now();
            Ok(json!({ "status_4015": hex8(apu.peek_status()), "irq": apu.irq(), "state": serde_json::to_value(&apu).msg()? }))
        })
        .await
    }

    // ------------------------------------------------------------------ memory

    #[tool(
        description = "Hex dump of memory (cpu reads have no side effects). ppu space reads the PPU bus through the mapper (CHR banking, nametable mirroring), with the palette at $3F00-$3FFF; palette space is the 32 bytes of palette RAM addressed 0-31, not from $3F00; as at $3F10 and the like, $10, $14, $18 and $1C are $00, $04, $08 and $0C. The PPU and the board's counters, which run behind the CPU, first catch up with it, so that memory and registers read as they are now; the game runs as it would have."
    )]
    async fn read_memory(&self, Parameters(p): Parameters<ReadMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            let len = p.length.unwrap_or(256).clamp(1, 4096) as usize;
            let data = emu.read_memory(p.space, addr, len).msg()?;
            Ok(Value::String(hexdump(addr, &data, 4)))
        })
        .await
    }

    #[tool(
        description = "Write bytes. cpu space: RAM/PRG-RAM directly, ROM is patched (compiled code is invalidated), I/O registers get real bus writes. The PPU and the board's counters, which run behind the CPU, first catch up with it, so that they see the bytes from now on."
    )]
    async fn write_memory(&self, Parameters(p): Parameters<WriteMemory>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            emu.write_memory(p.space, addr, &p.data.0).msg()?;
            Ok(Value::String(format!("wrote {} bytes at ${addr:04X} ({:?})", p.data.0.len(), p.space)))
        })
        .await
    }

    #[tool(
        description = "Disassemble 6502 code (default: from the PC). '>' marks the PC; '*' marks unofficial opcodes."
    )]
    async fn disassemble(&self, Parameters(p): Parameters<Disassemble>) -> ToolResult {
        self.emu(move |emu| {
            let pc = emu.nes.cpu.pc;
            let addr = match p.address {
                Some(a) => a.u16()?,
                None => pc,
            };
            let count = p.count.unwrap_or(16).clamp(1, 256) as usize;
            let mut out = String::new();
            for l in emu.disassemble(addr, count) {
                let bytes: Vec<String> = l.bytes.iter().map(|b| format!("{b:02X}")).collect();
                let mark = if l.addr == pc { '>' } else { ' ' };
                let star = if l.official { ' ' } else { '*' };
                let _ = writeln!(out, "{mark}{:04X}  {:<8} {star}{}", l.addr, bytes.join(" "), l.text);
            }
            Ok(Value::String(out))
        })
        .await
    }

    // ------------------------------------------------------------------ search & watch

    #[tool(
        description = "Start a value search: snapshot every candidate address (default: CPU RAM plus PRG-RAM). Narrow it with memsearch_filter."
    )]
    async fn memsearch_start(&self, Parameters(p): Parameters<SearchStart>) -> ToolResult {
        self.emu(move |emu| {
            let range = match (p.start, p.end) {
                (None, None) => None,
                (Some(a), Some(b)) => Some((a.u32()?, b.u32()?)),
                (Some(a), None) => Some((a.u32()?, p.space.size(&emu.nes) as u32 - 1)),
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
            let n = emu.search.as_ref().ok_or("no search in progress; call memsearch_start")?.count();
            Ok(json!({ "candidates": n, "results": search_results(emu, p.limit.unwrap_or(100)) }))
        })
        .await
    }

    #[tool(description = "Add a watched value, optionally frozen (rewritten before every frame).")]
    async fn watch_add(&self, Parameters(p): Parameters<WatchAdd>) -> ToolResult {
        self.emu(move |emu| {
            let addr = p.address.u32()?;
            if addr as usize >= p.space.size(&emu.nes) {
                return Err(format!("${addr:04X} is outside the {:?} space", p.space));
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
        description = "Add a breakpoint on a CPU address range. While any breakpoint is enabled, execution uses the instruction-by-instruction interpreter. A read or write breakpoint stops after the instruction that made the access, and the stop's `ppu` is where the PPU was at the access (frame, scanline, dot)."
    )]
    async fn breakpoint_add(&self, Parameters(p): Parameters<BreakpointAdd>) -> ToolResult {
        self.emu(move |emu| {
            let start = p.address.u16()?;
            let end = match p.end {
                Some(e) => e.u16()?,
                None => start,
            };
            if end < start {
                return Err("end is below address".into());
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
            if !emu.remove_breakpoint(p.id) {
                return Err(format!("no breakpoint #{}", p.id));
            }
            Ok(breakpoints_json(emu))
        })
        .await
    }

    #[tool(
        description = "Instruction trace (nestest format). Pass enable=N to start recording the last N instructions, enable=0 to stop."
    )]
    async fn get_trace(&self, Parameters(p): Parameters<Trace>) -> ToolResult {
        self.emu(move |emu| {
            if let Some(n) = p.enable {
                emu.debugger.set_trace(n.min(1_000_000));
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
        description = "Hold controller buttons (combined with the local keyboard/gamepad) for a number of frames, or until changed. Then use step_frame or resume to let the game see them. A movie being recorded records them; one being played ignores them."
    )]
    async fn set_input(&self, Parameters(p): Parameters<SetInput>) -> ToolResult {
        self.session(move |s| {
            let port = match p.port.unwrap_or(1) {
                n @ 1..=2 => usize::from(n - 1),
                n => return Err(format!("port must be 1 or 2, got {n}")),
            };
            let mask = parse_buttons(&p.buttons)?;
            s.hold_buttons(port, mask, p.frames);
            Ok(status_json(s)["held_input"].take())
        })
        .await
    }

    #[tool(
        description = "Screenshot of the last completed frame as a PNG image: 256x240. Garbage in the top and bottom 8 lines while scrolling vertically, and in the right 8 columns while scrolling horizontally with horizontal mirroring, is the game's own: TVs hid it, and the window crops it."
    )]
    async fn screenshot(&self, Parameters(p): Parameters<Scale>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 1)?;
            let emu = s.machine().msg()?;
            let rgba = okfc_core::palette::frame_to_rgba(emu.nes.frame_buffer(), emu.palette());
            let img = Image { width: 256, height: 240, rgba }.scaled(k);
            png_result(&img, format!("frame {}", emu.nes.bus.ppu.frame))
        })
        .await
    }

    #[tool(
        description = "Render all four nametables (512x480, mirroring applied) with the current background pattern table and palettes."
    )]
    async fn render_nametables(&self) -> ToolResult {
        self.raw(|s| {
            let emu = s.machine().msg()?;
            // What the board shows in the pattern tables may depend on the PPU's progress.
            emu.nes.bus.catch_up();
            let img = views::nametables(&emu.nes, emu.palette());
            let ppu = ppu_json(emu);
            png_result(&img, format!("scroll {} mirroring {}", ppu["scroll"], ppu["mirroring"]))
        })
        .await
    }

    #[tool(description = "Render both pattern tables ($0000 left, $1000 right) with a palette.")]
    async fn render_pattern_tables(&self, Parameters(p): Parameters<PatternTables>) -> ToolResult {
        self.raw(move |s| {
            let k = scale_arg(p.scale, 2)?;
            let palette = p.palette.unwrap_or(0);
            if palette > 7 {
                return Err(format!("palette must be 0-7, got {palette}"));
            }
            let emu = s.machine().msg()?;
            emu.nes.bus.catch_up();
            let img = views::pattern_tables(&emu.nes, emu.palette(), palette).scaled(k);
            png_result(&img, format!("pattern tables, palette {palette}"))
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
        description = "Add and enable a cheat: Game Genie (6 or 8 letters), RAM freeze AAAA:VV or conditional freeze AAAA:CC:VV. The ROM's cheat list is saved."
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
        description = "The counts of the work emulation took that `ok-emu bench` reports, added up since the ROM was loaded and named as the columns of bench's --frame-log (documented in okfc-core's counters.rs and okfc-jit's JitStats): CPU cycles, the PPU's catch-ups and the paths of its dots, $2002 and A12 IRQ forecasts, PPU register and board accesses, fastmem remaps, the JIT's. Subtract two calls for the work in between, such as a step_frame: load_state and hard resets set none of them back. Builds without counters (counters_kept false: release builds without --features counters) keep only the cycles, the remaps and the JIT's counts but its cycles."
    )]
    async fn get_counters(&self) -> ToolResult {
        self.emu(|emu| {
            let counts: serde_json::Map<String, Value> =
                Work::of(emu).fields().into_iter().map(|(name, count)| (name.to_owned(), count.into())).collect();
            let mut out = json!({
                "frame": emu.nes.bus.ppu.frame,
                "engine": emu.engine().name(),
                "counters_kept": counters::ENABLED,
                "counts": counts,
            });
            if !counters::ENABLED {
                out["note"] = "this build keeps no counts of the PPU and the bus but remaps, nor the JIT's cycles: \
                               a dev build (`cargo build`, target/debug/ok-emu) or one with `--features counters` \
                               keeps them"
                    .into();
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------ JIT

    #[tool(description = "JIT counters (blocks compiled, code bytes, dispatches, links, fastmem faults, ...).")]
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
                "links": st.links,
                "fastmem_faults": st.fastmem_faults,
                "self_modified": st.self_modified,
                "flushes": st.flushes,
            }))
        })
        .await
    }

    #[tool(
        description = "Show the JIT block at an address (default: the PC): guest instructions, worst-case cycles and, if compiled, the generated x86-64 code."
    )]
    async fn jit_block_info(&self, Parameters(p): Parameters<JitBlock>) -> ToolResult {
        self.emu(move |emu| {
            let pc = match p.address {
                Some(a) => a.u16()?,
                None => emu.nes.cpu.pc,
            };
            if emu.engine().stats().is_none() {
                return Err("the interpreter is running; load the ROM with engine=jit".into());
            }
            let info = emu.jit_block_info(pc).ok_or_else(|| format!("no compilable block at ${pc:04X}"))?;
            let mut out = format!(
                "block ${pc:04X}: {} instructions, max {} cycles{}\n",
                info.guest.len(),
                info.max_cycles,
                if info.self_check { ", self-checking (writable memory)" } else { "" }
            );
            out.push_str(&info.guest.join("\n"));
            match &info.host {
                Some(h) => {
                    let _ = write!(
                        out,
                        "\n\nhost code at {:#x} ({} bytes):\n{}",
                        h.addr,
                        h.bytes.len(),
                        h.listing.join("\n")
                    );
                }
                None => out.push_str("\n\nnot compiled yet (run the code first)"),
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

fn search_results(emu: &mut Emulator, limit: usize) -> Value {
    if emu.search.is_none() {
        return json!([]);
    }
    emu.search_results(limit)
        .into_iter()
        .map(|c| json!({ "addr": hex16(c.addr as u16), "value": c.value, "previous": c.previous }))
        .collect()
}

fn watches_json(emu: &mut Emulator) -> Value {
    emu.watches()
        .into_iter()
        .map(|(w, v)| {
            json!({ "id": w.id, "label": w.label, "space": w.space, "addr": hex16(w.addr as u16), "type": w.ty, "value": v, "freeze": w.freeze })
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
                "start": hex16(b.start as u16),
                "end": hex16(b.end as u16),
                "condition": b.condition.as_ref().map(|c| c.to_string()),
                "enabled": b.enabled,
                "hits": b.hits,
            })
        })
        .collect()
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OkfcServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ok-emu", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}
