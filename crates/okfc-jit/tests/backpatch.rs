//! Host-mapped fastmem fault handling: accesses through dynamic addresses that land on
//! protected pages fault once, get backpatched to their thunk, and are re-executed by the
//! interpreter with exact results.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_jit::{Jit, JitConfig};

/// NROM-256 with `code` at $8000 and the reset vector pointing at it.
fn cart(code: &[u8]) -> Cartridge {
    let mut img = b"NES\x1A\x02\x01\x00\x00".to_vec();
    img.resize(16, 0);
    let mut prg = vec![0xEAu8; 0x8000];
    prg[..code.len()].copy_from_slice(code);
    prg[0x7FFC] = 0x00;
    prg[0x7FFD] = 0x80;
    img.extend_from_slice(&prg);
    img.extend(std::iter::repeat_n(0u8, 0x2000));
    Cartridge::from_bytes(&img).unwrap()
}

/// Run both engines for `frames` and require identical machines; return the JIT stats.
fn run(code: &[u8], frames: u64) -> (Nes, okfc_jit::JitStats) {
    let cart = cart(code);
    let mut reference = Nes::new(&cart).unwrap();
    let mut nes = Nes::new(&cart).unwrap();
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    for _ in 0..frames {
        reference.run_frame();
        jit.run_frame(&mut nes);
        assert_eq!(reference.save_state(), nes.save_state());
    }
    (nes, jit.stats())
}

#[test]
fn indexed_read_into_ppu_registers_faults_once() {
    if !Jit::supported() {
        return;
    }
    // loop: LDX #$12 ; LDA $1FF0,X (→ $2002, PPUSTATUS) ; STA $10 ; INC $11 ; JMP loop
    let code = [0xA2, 0x12, 0xBD, 0xF0, 0x1F, 0x85, 0x10, 0xE6, 0x11, 0x4C, 0x00, 0x80];
    let (nes, s) = run(&code, 3);
    // Each compiled copy of the instruction faults once and is then patched; the loop runs
    // thousands of times, so a small count proves the patching works.
    assert!((1..=4).contains(&s.fastmem_faults), "the site must be patched after the first fault: {s:?}");
    assert!(s.interpreted > 1000, "the I/O read is re-executed by the interpreter: {s:?}");
    assert!(nes.bus.peek(0x11) > 0);
}

#[test]
fn indirect_store_into_rom_reaches_the_mapper_path() {
    if !Jit::supported() {
        return;
    }
    // LDA #$00 ; STA $00 ; LDA #$80 ; STA $01 ; loop: LDY #3 ; LDA #$55 ; STA ($00),Y ; INC $02 ; JMP loop
    let code = [
        0xA9, 0x00, 0x85, 0x00, 0xA9, 0x80, 0x85, 0x01, 0xA0, 0x03, 0xA9, 0x55, 0x91, 0x00, 0xE6, 0x02, 0x4C, 0x08,
        0x80,
    ];
    let (nes, s) = run(&code, 2);
    assert!((1..=4).contains(&s.fastmem_faults), "{s:?}");
    assert!(s.interpreted > 1000, "{s:?}");
    assert_eq!(nes.bus.peek(0x8003), code[3], "PRG-ROM must be unchanged by the $55 store");
}

#[test]
fn indirect_reads_from_rom_and_ram_never_fault() {
    if !Jit::supported() {
        return;
    }
    // Pointer at $00 → $8000 (ROM), $02 → $0300 (RAM).
    // loop: LDY #0 ; LDA ($00),Y ; STA ($02),Y ; LDA ($02),Y ; INC $04 ; JMP loop
    let code = [
        0xA9, 0x00, 0x85, 0x00, 0xA9, 0x80, 0x85, 0x01, 0xA9, 0x00, 0x85, 0x02, 0xA9, 0x03, 0x85, 0x03, 0xA0, 0x00,
        0xB1, 0x00, 0x91, 0x02, 0xB1, 0x02, 0xE6, 0x04, 0x4C, 0x10, 0x80,
    ];
    let (nes, s) = run(&code, 2);
    assert_eq!(s.fastmem_faults, 0, "{s:?}");
    assert_eq!(nes.bus.peek(0x0300), 0xA9);
    // With chaining the loop never leaves compiled code except around scheduled events.
    assert!(s.interpreted < 200 && s.dispatches < 200, "{s:?}");
}
