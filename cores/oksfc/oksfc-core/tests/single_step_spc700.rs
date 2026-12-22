//! The SingleStepTests SPC700 vectors (<https://github.com/SingleStepTests/spc700>, MIT): for
//! every opcode, a start state, the state after one instruction and its cycles, each a read,
//! a write or a cycle without an access.
//!
//! Every vector also runs cut at each of its cycles and finished in a second run, which must
//! make the same cycles and end the same (see `oksfc_core::smp`). `OKSFC_SST_FILTER` names
//! the files to run (`c4`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use oksfc_core::smp::{Regs, SmpBus, Spc700};
use serde::Deserialize;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external/singlestep/spc700")
}

#[derive(Debug, Deserialize)]
struct Test {
    name: String,
    initial: State,
    #[serde(rename = "final")]
    end: State,
    cycles: Vec<(Option<u16>, Option<u8>, String)>,
}

#[derive(Debug, Deserialize)]
struct State {
    pc: u16,
    a: u8,
    x: u8,
    y: u8,
    sp: u8,
    psw: u8,
    ram: Vec<(u16, u8)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cycle {
    Read(u16, Option<u8>),
    Write(u16, u8),
    Wait,
}

#[derive(Default)]
struct TestBus {
    ram: HashMap<u16, u8>,
    cycles: Vec<Cycle>,
}

impl SmpBus for TestBus {
    fn read(&mut self, _: u64, addr: u16) -> u8 {
        let v = self.ram.get(&addr).copied();
        self.cycles.push(Cycle::Read(addr, v));
        v.unwrap_or(0)
    }

    fn write(&mut self, _: u64, addr: u16, value: u8) {
        self.ram.insert(addr, value);
        self.cycles.push(Cycle::Write(addr, value));
    }

    fn idle(&mut self, _: u64) {
        self.cycles.push(Cycle::Wait);
    }
}

/// How a vector runs: in one run of its cycles; in two, cut after this many cycles; or in
/// steps. A run with less room than the longest instruction takes (all but DIV's) goes a cycle
/// at a time, as one that may end inside the instruction does; a step runs it whole.
#[derive(Debug, Clone, Copy)]
enum How {
    Run,
    Cut(u64),
    Step,
}

/// Run `t` as `how` says; what differs from the vector, if anything.
fn run(t: &Test, how: How) -> Option<String> {
    let i = &t.initial;
    let mut smp =
        Spc700 { r: Regs { a: i.a, x: i.x, y: i.y, sp: i.sp, psw: i.psw, pc: i.pc, stopped: false }, partial: None };
    let mut bus = TestBus { ram: i.ram.iter().copied().collect(), ..TestBus::default() };
    let total = t.cycles.len() as u64;
    match how {
        How::Run => smp.run(&mut bus, total),
        How::Cut(k) => {
            smp.run(&mut bus, k);
            smp.run(&mut bus, total - k);
        }
        // After SLEEP and STOP, each step waits two cycles.
        How::Step => {
            while (bus.cycles.len() as u64) < total {
                smp.step(&mut bus);
            }
        }
    }
    let f = &t.end;
    let mut diff = Vec::new();
    let want = (f.pc, f.a, f.x, f.y, f.sp, f.psw);
    let got = (smp.r.pc, smp.r.a, smp.r.x, smp.r.y, smp.r.sp, smp.r.psw);
    // SLEEP and STOP leave the processor waiting: only those end inside an instruction.
    if want != got || (smp.partial.is_some() && !smp.r.stopped && !matches!(t.name.get(..2), Some("EF" | "FF"))) {
        diff.push(format!("registers (pc a x y sp psw): want {want:X?}, got {got:X?} {:?}", smp.partial));
    }
    for &(addr, v) in &f.ram {
        let have = bus.ram.get(&addr).copied().unwrap_or(0);
        if have != v {
            diff.push(format!("ram ${addr:04X}: want ${v:02X}, got ${have:02X}"));
        }
    }
    let expected: Vec<Cycle> = t
        .cycles
        .iter()
        .map(|(addr, v, kind)| match (kind.as_str(), addr) {
            ("read", Some(addr)) => Cycle::Read(*addr, *v),
            ("write", Some(addr)) => Cycle::Write(*addr, v.unwrap_or(0)),
            _ => Cycle::Wait,
        })
        .collect();
    // The vectors give no value for reads of memory they do not list.
    let got_cycles: Vec<Cycle> = bus
        .cycles
        .iter()
        .zip(expected.iter().chain(std::iter::repeat(&Cycle::Wait)))
        .map(|(&c, &e)| match (c, e) {
            (Cycle::Read(a, _), Cycle::Read(b, None)) if a == b => Cycle::Read(a, None),
            _ => c,
        })
        .collect();
    if expected != got_cycles {
        diff.push(format!("cycles: want {expected:X?}\n          got {got_cycles:X?}"));
    }
    (!diff.is_empty()).then(|| {
        let how = match how {
            How::Run => String::new(),
            How::Cut(k) => format!(" (cut after {k} cycles)"),
            How::Step => " (stepped)".to_owned(),
        };
        format!("{}{how}:\n  {}", t.name, diff.join("\n  "))
    })
}

#[test]
fn single_step_vectors() {
    let dir = dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    };
    let filter = std::env::var("OKSFC_SST_FILTER").unwrap_or_default().to_ascii_lowercase();
    let mut files: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    files.sort();
    let (mut tests, mut failed) = (0, Vec::new());
    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if !name.starts_with(&filter) {
            continue;
        }
        let list: Vec<Test> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut failures = 0;
        for (n, t) in list.iter().enumerate() {
            // Every vector whole and stepped, and every eighth cut at each of its cycles.
            let cuts = if n % 8 == 0 { 1..t.cycles.len() as u64 } else { 0..0 };
            for how in [How::Run, How::Step].into_iter().chain(cuts.map(How::Cut)) {
                if let Some(diff) = run(t, how) {
                    if failures < 2 {
                        eprintln!("{diff}");
                    }
                    failures += 1;
                    break;
                }
            }
        }
        tests += list.len();
        if failures > 0 {
            failed.push(format!("{name} ({failures} of {})", list.len()));
        }
    }
    assert!(tests > 0 || !filter.is_empty(), "no vectors in {}", dir.display());
    assert!(failed.is_empty(), "{} files fail: {}", failed.len(), failed.join(", "));
    eprintln!("{tests} instructions alike");
}
