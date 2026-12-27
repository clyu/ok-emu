//! The processor against SingleStepTests' vectors for the R3000: the state after each instruction,
//! and its accesses. They are of a processor on its own: every address answers, and the time is not
//! that of the console.

use std::path::Path;

use okps_core::cpu::exec::{Bus, Size, Unanswered};
use okps_core::cpu::{CAUSE_IRQ, Cop0, Cpu, DELAY, DELAY_TAKEN, NO_DELAY};

/// The numbers of a file, in order.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let (first, rest) = self.0.split_first_chunk().expect("the file ends early");
        self.0 = rest;
        *first
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes())
    }

    /// The processor's state, and the cause register's bits that are the interrupt inputs.
    fn state(&mut self) -> (Cpu, u32) {
        let mut cpu = Cpu { r: std::array::from_fn(|_| self.u32()), ..Cpu::default() };
        (cpu.hi, cpu.lo) = (self.u32(), self.u32());
        let (epc, tar, cause) = (self.u32(), self.u32(), self.u32());
        cpu.cop0 = Cop0 { epc, tar, cause, ..Cop0::default() };
        cpu.pc = self.u32();
        let (target, slot, taken) = (self.u32(), self.u32() != 0, self.u32() != 0);
        cpu.delay = if !slot {
            NO_DELAY
        } else if taken {
            DELAY_TAKEN
        } else {
            DELAY
        };
        cpu.next_pc = if slot && taken { target } else { cpu.pc.wrapping_add(4) };
        let load = self.u32() as i32;
        let value = self.u32();
        // A load into register 0 is none.
        if load > 0 {
            (cpu.load, cpu.load_value) = (load as u32, value);
        }
        (cpu, cause)
    }
}

/// Memory that answers with what the vectors say.
struct Flat {
    clock: u64,
    irq: bool,
    /// The value, the kind (1 read, 2 written, 4 fetched), the address and the size.
    accesses: Vec<(u32, u32, u32, u32)>,
    seen: usize,
    wrong: Option<String>,
}

impl Flat {
    fn next(&mut self, kind: u32, addr: u32, size: u32) -> u32 {
        let access = self.accesses.get(self.seen).copied().unwrap_or_default();
        self.seen += 1;
        if (access.1, access.2, access.3) != (kind, addr, size) {
            self.wrong.get_or_insert(format!("access {kind} of {size} at {addr:08X} instead of {access:X?}"));
        }
        access.0
    }
}

impl Bus for Flat {
    fn clock(&mut self) -> &mut u64 {
        &mut self.clock
    }

    fn irq(&self) -> bool {
        self.irq
    }

    fn fetch(&mut self, addr: u32) -> Result<u32, Unanswered> {
        Ok(self.next(4, addr, 4))
    }

    fn read(&mut self, addr: u32, size: Size) -> Result<u32, Unanswered> {
        let v = self.next(1, addr, size as u32);
        Ok(match size {
            Size::Byte => v & 0xFF,
            Size::Half => v & 0xFFFF,
            Size::Word => v,
        })
    }

    fn write(&mut self, addr: u32, size: Size, value: u32) -> Result<(), Unanswered> {
        let v = self.next(2, addr, size as u32);
        if (v ^ value) & (u32::MAX >> (32 - 8 * size as u32)) != 0 {
            self.wrong.get_or_insert(format!("{value:08X} written instead of {v:08X}"));
        }
        Ok(())
    }

    fn isolate(&mut self, _isolated: bool) {}
}

/// The lines in which two processors differ.
fn differences(got: &Cpu, wanted: &Cpu) -> String {
    let [got, wanted] = [got, wanted].map(|cpu| format!("{cpu:#X?}"));
    let lines = got.lines().zip(wanted.lines()).filter(|(a, b)| a != b);
    lines.map(|(a, b)| format!("{} instead of {}", a.trim(), b.trim())).collect::<Vec<_>>().join("; ")
}

/// Runs the tests of a file; how many there are, and what the first that fails has different.
fn run(file: &Path) -> (usize, Option<String>) {
    let data = std::fs::read(file).unwrap();
    let mut data = Reader(&data);
    let count = data.u32() as usize;
    let mut failed = None;
    for _ in 0..count {
        let name: [u8; 51] = data.bytes();
        let (_op, _address) = (data.u32(), data.u32());
        let (mut cpu, cause) = data.state();
        let (mut wanted, cause_after) = data.state();
        let accesses = (0..data.u32())
            .map(|_| {
                let value = i64::from_le_bytes(data.bytes()) as u32;
                let kind = data.u32();
                let addr = i64::from_le_bytes(data.bytes()) as u32;
                (value, kind, addr, data.u32())
            })
            .collect();
        // The interrupt inputs, of which the console has one, stay as they are.
        cpu.cop0.sr = 0;
        cpu.cop0.cause = cause;
        let mut bus = Flat { clock: 0, irq: cause & CAUSE_IRQ != 0, accesses, seen: 0, wrong: None };
        cpu.step(&mut bus);
        cpu.cop0.cause = cpu.cop0.cause & !0xFC00 | cause & 0xFC00;
        wanted.cop0.cause = cause_after;
        for cpu in [&mut cpu, &mut wanted] {
            let Cop0 { sr, bad_vaddr, .. } = &mut cpu.cop0;
            (*sr, *bad_vaddr) = (0, 0);
            (cpu.product_ready, cpu.gte_ready, cpu.hold) = (0, 0, 0);
            if cpu.delay != DELAY_TAKEN {
                cpu.next_pc = 0;
            }
            if cpu.load == 0 {
                cpu.load_value = 0;
            }
        }
        let differs = bus.wrong.or_else(|| {
            (bus.seen != bus.accesses.len()).then(|| format!("{} accesses instead of {}", bus.seen, bus.accesses.len()))
        });
        let differs = differs.or_else(|| (cpu != wanted).then(|| differences(&cpu, &wanted)));
        if let (None, Some(differs)) = (&failed, differs) {
            let name = String::from_utf8_lossy(&name[1..=usize::from(name[0])]).into_owned();
            failed = Some(format!("{name}: {differs}"));
        }
    }
    (count, failed)
}

#[test]
fn single_step_tests() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external/singlestep");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    };
    let mut files: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
    files.sort();
    let results = std::sync::Mutex::new((0, Vec::new()));
    ok_test::each(&files, |file| {
        let (count, failed) = run(file);
        let mut results = results.lock().unwrap();
        results.0 += count;
        results.1.extend(failed);
    });
    let (count, failed) = results.into_inner().unwrap();
    println!("{count} instructions in {} files, {} files with failures", files.len(), failed.len());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
