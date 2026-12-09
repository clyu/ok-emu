//! The SingleStepTests 65816 vectors (<https://github.com/SingleStepTests/65816>, MIT): for
//! every opcode in emulation and native mode, a start state, the state after one instruction,
//! and the instruction's bus cycles.
//!
//! The S-CPU only reaches memory in the cycles that put a valid address out (VDA or VPA); the
//! others are idle cycles to it. So the processor's reads and writes must be those cycles,
//! with their addresses and data, and its idle cycles the rest.
//!
//! The vectors follow the datasheet where the hardware does otherwise: in emulation mode with
//! the low byte of D not zero, (dp,X) takes its pointer's high byte from the next byte of the
//! page of its low byte's (gilyon's cputest, test $27, which shows what consoles do), where
//! they take it from the next address. The vectors of such pointers are left out. They also
//! make WDM's second cycle an internal one, where the S-CPU reads the byte after the opcode:
//! WDM takes 2 master cycles more than NOP in slow memory. The test expects the read.
//!
//! `scripts/fetch-test-roms.sh` downloads the start of each file (`--large`: all of it); the
//! test cuts a file after its last whole instruction. `OKSFC_SST_LIMIT` caps the instructions
//! taken from each file, `OKSFC_SST_FILTER` names the files to run (`a9.n`, `a9`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use oksfc_core::cpu::{Bus, Cpu, Interrupt};
use serde::Deserialize;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external/singlestep/65816")
}

#[derive(Debug, Deserialize)]
struct Test {
    name: String,
    initial: State,
    #[serde(rename = "final")]
    end: State,
    /// Address (none while the processor is stopped), data, pins.
    cycles: Vec<(Option<u32>, Option<u8>, String)>,
}

#[derive(Debug, Deserialize)]
struct State {
    pc: u16,
    s: u16,
    p: u8,
    a: u16,
    x: u16,
    y: u16,
    dbr: u8,
    d: u16,
    pbr: u8,
    e: u8,
    ram: Vec<(u32, u8)>,
}

/// One cycle as the processor made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cycle {
    Read(u32, u8),
    Write(u32, u8),
    Idle,
}

#[derive(Default)]
struct TestBus {
    ram: HashMap<u32, u8>,
    cycles: Vec<Cycle>,
}

impl Bus for TestBus {
    fn read(&mut self, addr: u32) -> u8 {
        let v = self.ram.get(&addr).copied().unwrap_or(0);
        self.cycles.push(Cycle::Read(addr, v));
        v
    }

    fn write(&mut self, addr: u32, value: u8) {
        self.ram.insert(addr, value);
        self.cycles.push(Cycle::Write(addr, value));
    }

    fn idle(&mut self) {
        self.cycles.push(Cycle::Idle);
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        None
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        None
    }
}

/// The text of the tests in a file, cut after its last whole instruction or its `limit`th.
fn whole_tests(text: &str, limit: usize) -> String {
    let starts: Vec<usize> = text.match_indices("{ \"name\"").map(|(i, _)| i).collect();
    let complete = text.trim_end().ends_with("}]");
    let keep = if complete { starts.len() } else { starts.len().saturating_sub(1) };
    if keep <= limit && complete {
        return text.to_owned();
    }
    let end = starts.get(keep.min(limit)).copied().unwrap_or(text.len());
    let body = text[..end].trim_end().trim_end_matches(',');
    format!("{body}]")
}

/// What differs between the processor's run and the test's, if anything.
fn run(t: &Test) -> Option<String> {
    let i = &t.initial;
    let mut cpu = Cpu {
        a: i.a,
        x: i.x,
        y: i.y,
        s: i.s,
        d: i.d,
        db: i.dbr,
        pb: i.pbr,
        pc: i.pc,
        p: i.p,
        e: i.e != 0,
        ..Cpu::default()
    };
    cpu.fix_modes();
    let mut bus = TestBus { ram: i.ram.iter().copied().collect(), ..TestBus::default() };
    let op = bus.ram.get(&(u32::from(i.pbr) << 16 | u32::from(i.pc))).copied().unwrap_or(0);
    cpu.step(&mut bus);
    // A block move runs again for each byte until it has moved them all.
    let mut guard = 0;
    while matches!(op, 0x44 | 0x54) && cpu.pc == i.pc && cpu.pb == i.pbr && guard < 100_000 {
        cpu.step(&mut bus);
        guard += 1;
    }
    // WAI and STP: the test shows a cycle of the stopped processor.
    if matches!(op, 0xCB | 0xDB) {
        cpu.step(&mut bus);
    }
    let f = &t.end;
    let want = (f.pc, f.s, f.p, f.a, f.x, f.y, f.dbr, f.d, f.pbr, f.e != 0);
    let got = (cpu.pc, cpu.s, cpu.p, cpu.a, cpu.x, cpu.y, cpu.db, cpu.d, cpu.pb, cpu.e);
    let mut diff = Vec::new();
    if want != got {
        diff.push(format!("registers (pc s p a x y dbr d pbr e): want {want:X?}, got {got:X?}"));
    }
    for &(addr, v) in &f.ram {
        let have = bus.ram.get(&addr).copied().unwrap_or(0);
        if have != v {
            diff.push(format!("ram ${addr:06X}: want ${v:02X}, got ${have:02X}"));
        }
    }
    let mut expected: Vec<Cycle> = t
        .cycles
        .iter()
        .map(|(addr, v, pins)| {
            let valid = pins.starts_with('d') || pins.as_bytes().get(1) == Some(&b'p');
            match (valid, addr, pins.as_bytes().get(3), v) {
                (true, Some(addr), Some(b'w'), Some(v)) => Cycle::Write(*addr, *v),
                (true, Some(addr), _, Some(v)) => Cycle::Read(*addr, *v),
                // A valid read of memory the test does not give.
                (true, Some(addr), _, None) => Cycle::Read(*addr, 0),
                _ => Cycle::Idle,
            }
        })
        .collect();
    if op == 0x42 && expected.len() == 2 {
        let operand = u32::from(i.pbr) << 16 | u32::from(i.pc.wrapping_add(1));
        let v = i.ram.iter().find(|&&(a, _)| a == operand).map_or(0, |&(_, v)| v);
        expected[1] = Cycle::Read(operand, v);
    }
    if expected != bus.cycles {
        diff.push(format!("cycles: want {expected:X?}\n          got {:X?}", bus.cycles));
    }
    (!diff.is_empty()).then(|| diff.join("\n  "))
}

/// Whether `t` is a (dp,X) instruction in emulation mode whose pointer, with D's low byte not
/// zero, starts at the last byte of a page.
fn page_wrapping_pointer(t: &Test) -> bool {
    let i = &t.initial;
    let byte = |addr: u32| i.ram.iter().find(|&&(a, _)| a == addr).map(|&(_, v)| v);
    let pc = u32::from(i.pbr) << 16 | u32::from(i.pc);
    let (Some(op), Some(dp)) = (byte(pc), byte(pc & 0xFF_0000 | (pc + 1) & 0xFFFF)) else { return false };
    let pointer = i.d.wrapping_add(u16::from(dp)).wrapping_add(i.x & 0xFF);
    i.e == 1 && op & 0x1F == 0x01 && i.d & 0xFF != 0 && pointer & 0xFF == 0xFF
}

#[test]
fn single_step_vectors() {
    let dir = dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    };
    let limit: usize = std::env::var("OKSFC_SST_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let filter = std::env::var("OKSFC_SST_FILTER").unwrap_or_default();
    let mut files: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    files.sort();
    let (mut tests, mut failed_files) = (0usize, Vec::new());
    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if !name.starts_with(&filter) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let list: Vec<Test> =
            serde_json::from_str(&whole_tests(&text, limit)).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut failures = 0;
        let list: Vec<&Test> = list.iter().filter(|t| !page_wrapping_pointer(t)).collect();
        for &t in &list {
            if let Some(diff) = run(t) {
                if failures < 2 {
                    eprintln!("{}: {}\n  {diff}", name, t.name);
                }
                failures += 1;
            }
        }
        tests += list.len();
        if failures > 0 {
            failed_files.push(format!("{name} ({failures} of {})", list.len()));
        }
    }
    assert!(tests > 0 || !filter.is_empty(), "no vectors in {}", dir.display());
    assert!(failed_files.is_empty(), "{} files fail: {}", failed_files.len(), failed_files.join(", "));
    eprintln!("{tests} instructions alike");
}
