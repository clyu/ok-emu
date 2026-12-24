//! The SingleStepTests Z80 vectors (<https://github.com/SingleStepTests/z80>, MIT): for each
//! opcode, instructions with a start state, the state after them, and what the pins show at
//! each clock cycle.
//!
//! `scripts/fetch-test-roms.sh` downloads the start of each file (`--large`: all of it); the
//! test cuts a file after its last whole instruction. `OKMD_SST_LIMIT` caps the instructions
//! taken from each file, `OKMD_SST_FILTER` names the files to run (`dd_36`, `ed`).

mod common;

use std::collections::HashMap;

use okmd_core::z80::{Bus, Cpu};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Test {
    name: String,
    initial: State,
    #[serde(rename = "final")]
    end: State,
    /// For each clock cycle the address, the data and the signals RD, WR, MREQ and IORQ.
    cycles: Vec<(u16, Option<u8>, String)>,
    #[serde(default)]
    ports: Vec<(u16, u8, String)>,
}

#[derive(Debug, Deserialize)]
struct State {
    pc: u16,
    sp: u16,
    a: u8,
    b: u8,
    c: u8,
    d: u8,
    e: u8,
    f: u8,
    h: u8,
    l: u8,
    i: u8,
    r: u8,
    ei: u8,
    wz: u16,
    ix: u16,
    iy: u16,
    af_: u16,
    bc_: u16,
    de_: u16,
    hl_: u16,
    im: u8,
    p: u8,
    q: u8,
    iff1: u8,
    iff2: u8,
    ram: Vec<(u16, u8)>,
}

/// An access: the clock cycle that it starts in, RD or WR, a port rather than memory, address
/// and data.
type Access = (usize, bool, bool, u16, u8);

#[derive(Default)]
struct TestBus {
    ram: HashMap<u16, u8>,
    ports: Vec<u8>,
    clock: usize,
    accesses: Vec<Access>,
}

impl TestBus {
    fn get(&mut self, addr: u16, cycles: usize) -> u8 {
        let v = self.ram.get(&addr).copied().unwrap_or(0);
        self.accesses.push((self.clock, false, false, addr, v));
        self.clock += cycles;
        v
    }
}

impl Bus for TestBus {
    fn fetch(&mut self, addr: u16) -> u8 {
        self.get(addr, 4)
    }

    fn read(&mut self, addr: u16) -> u8 {
        self.get(addr, 3)
    }

    fn write(&mut self, addr: u16, v: u8) {
        self.ram.insert(addr, v);
        self.accesses.push((self.clock, true, false, addr, v));
        self.clock += 3;
    }

    fn input(&mut self, port: u16) -> u8 {
        let v = self.ports.remove(0);
        self.accesses.push((self.clock, false, true, port, v));
        self.clock += 4;
        v
    }

    fn output(&mut self, port: u16, v: u8) {
        self.accesses.push((self.clock, true, true, port, v));
        self.clock += 4;
    }

    fn idle(&mut self, cycles: u32) {
        self.clock += cycles as usize;
    }
}

fn cpu(s: &State) -> Cpu {
    let mut cpu = Cpu {
        r: [s.b, s.c, s.d, s.e, s.h, s.l, s.f, s.a],
        ix: s.ix,
        iy: s.iy,
        sp: s.sp,
        pc: s.pc,
        wz: s.wz,
        i: s.i,
        refresh: s.r,
        iff1: s.iff1 != 0,
        iff2: s.iff2 != 0,
        im: s.im,
        hold: s.ei != 0,
        iff_read: s.p != 0,
        q: s.q,
        ..Cpu::default()
    };
    let [a, f] = s.af_.to_be_bytes();
    let ([b, c], [d, e], [h, l]) = (s.bc_.to_be_bytes(), s.de_.to_be_bytes(), s.hl_.to_be_bytes());
    cpu.alt = [b, c, d, e, h, l, f, a];
    cpu
}

/// What differs between the processor's run and the test's, if anything.
fn run(t: &Test) -> Option<String> {
    let mut cpu = cpu(&t.initial);
    let ports = t.ports.iter().filter(|p| p.2 == "r").map(|p| p.1).collect();
    let mut bus = TestBus { ram: t.initial.ram.iter().copied().collect(), ports, ..TestBus::default() };
    cpu.step(&mut bus);
    let mut want = self::cpu(&t.end);
    want.halted = cpu.halted;
    let mut diff = Vec::new();
    if want != cpu {
        diff.push(format!("want {want:X?}\n   got {cpu:X?}"));
    }
    for &(addr, v) in &t.end.ram {
        let have = bus.ram.get(&addr).copied().unwrap_or(0);
        if have != v {
            diff.push(format!("ram ${addr:04X}: want ${v:02X}, got ${have:02X}"));
        }
    }
    let expected: Vec<Access> = (t.cycles.iter().enumerate())
        .filter(|(_, (_, _, pins))| pins.contains(['r', 'w']))
        .map(|(at, (addr, data, pins))| {
            let (write, port) = (pins.contains('w'), pins.contains('i'));
            // Data read shows a cycle later.
            let data = if write { *data } else { t.cycles.get(at + 1).and_then(|c| c.1) };
            (at - if port { 2 } else { 1 }, write, port, *addr, data.unwrap_or(0))
        })
        .collect();
    if expected != bus.accesses || t.cycles.len() != bus.clock {
        diff.push(format!(
            "accesses: want {expected:X?} in {}\n   got {:X?} in {}",
            t.cycles.len(),
            bus.accesses,
            bus.clock
        ));
    }
    (!diff.is_empty()).then(|| diff.join("\n  "))
}

#[test]
fn single_step_vectors() {
    common::single_step("singlestep/z80", |t: &Test| (t.name.clone(), run(t)));
}
