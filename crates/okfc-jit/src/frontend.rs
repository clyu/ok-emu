//! Architecture-independent frontend: decodes 6502 basic blocks into [`BlockIr`].
//!
//! # What the JIT compiles
//!
//! Compiled code only ever touches memory that has no side effects: RAM, PRG-RAM and
//! PRG-ROM. Everything else is handed to the cycle-exact interpreter:
//!
//! * instructions whose static operand address is in $2000–$5FFF (PPU/APU/IO/expansion),
//!   or that write to PRG-ROM (mapper registers),
//! * indexed instructions whose dummy read could land in $2000–$5FFF,
//! * instructions that change the I flag or take interrupts (CLI, SEI, PLP, RTI, BRK),
//!   JAM, and the unstable unofficial opcodes.
//!
//! Dynamic addresses (indexed / indirect) are compiled as host-mapped fastmem accesses. If one
//! of them turns out to hit a protected page (MMIO, ROM write, read-protected cheat page), the
//! hardware fault is caught, the access site is backpatched to a thunk, and the instruction is
//! re-executed by the interpreter. Because compiled code never performs I/O and no scheduled
//! event can fall inside a block (see [`BlockIr::max_cycles`]), interrupt lines are constant
//! while compiled code runs, which keeps the interrupt timing exact.

use okfc_core::arena::{Arena, GUEST_PAGE_SHIFT, Region};
use okfc_core::cpu::disasm::Decoded;
use okfc_core::cpu::opcodes::{Access, AddrMode, Mnemonic};

/// Maximum number of instructions per block.
pub const MAX_BLOCK_INSNS: usize = 48;

/// Physical location of code: backing region and offset, plus the guest PC it was compiled
/// for (mirrored code at different PCs gets different blocks because branch targets and
/// pushed return addresses depend on the PC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub pc: u16,
    pub region: Region,
    pub offset: u32,
}

/// How an instruction reaches its data operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemClass {
    /// No data memory access (implied, immediate, accumulator, branches).
    None,
    /// The address is always in internal RAM ($0000–$1FFF): plain host access, never faults.
    Ram,
    /// May hit a protected page: emitted as a backpatchable fastmem site.
    Fastmem,
}

/// One decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insn {
    pub d: Decoded,
    pub mem: MemClass,
}

impl Insn {
    pub fn pc(&self) -> u16 {
        self.d.pc
    }
    pub fn mnemonic(&self) -> Mnemonic {
        self.d.info.mnemonic
    }
    pub fn mode(&self) -> AddrMode {
        self.d.info.mode
    }
    pub fn next_pc(&self) -> u16 {
        self.d.pc.wrapping_add(u16::from(self.d.size()))
    }
}

/// How a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// Continue at a statically known PC (block split, `JMP abs`, `JSR`).
    Static(u16),
    /// Conditional branch (the last instruction).
    Branch { taken: u16, not_taken: u16, taken_cycles: u8 },
    /// Target computed at run time (`RTS`, `JMP (ind)`).
    Indirect,
    /// The next instruction (at this PC) must be executed by the interpreter.
    Interpret(u16),
}

/// A decoded basic block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockIr {
    pub key: BlockKey,
    pub insns: Vec<Insn>,
    pub end: BlockEnd,
    /// Worst-case cycle count (page-cross penalties and taken branches included). A block is
    /// only entered when this many cycles fit before the next scheduled event.
    pub max_cycles: u32,
    /// The code lives in writable memory and must be revalidated on entry.
    pub self_check: bool,
    /// Guest code bytes, for self-modifying-code checks.
    pub bytes: Vec<u8>,
}

/// Static address classes.
fn is_io(addr: u16) -> bool {
    (0x2000..0x6000).contains(&addr)
}

fn range_is_ram(first: u16, last: u16) -> bool {
    first <= last && last < 0x2000
}

fn range_is_io(first: u16, last: u16) -> bool {
    first <= last && is_io(first) && is_io(last)
}

/// Classify the data access of an instruction, or `None` if the JIT must not compile it.
fn classify(d: &Decoded) -> Option<MemClass> {
    use Mnemonic::*;
    let m = d.info.mnemonic;
    if matches!(m, BRK | RTI | CLI | SEI | PLP | JAM | SHA | SHX | SHY | TAS | XAA | LXA) {
        return None;
    }
    let write = matches!(d.info.access, Access::Write | Access::Rmw);
    match d.info.mode {
        AddrMode::Imp | AddrMode::Acc | AddrMode::Imm | AddrMode::Rel => Some(MemClass::None),
        AddrMode::Zp | AddrMode::Zpx | AddrMode::Zpy => Some(MemClass::Ram),
        AddrMode::Abs => {
            if matches!(m, JMP | JSR) {
                return Some(MemClass::None);
            }
            let a = d.op16();
            if a < 0x2000 {
                Some(MemClass::Ram)
            } else if is_io(a) || (write && a >= 0x8000) {
                None
            } else {
                Some(MemClass::Fastmem)
            }
        }
        AddrMode::Abx | AddrMode::Aby => {
            let base = d.op16();
            // The dummy read (on page crossing, always for writes) hits base's page.
            if is_io(base & 0xFF00) || is_io((base & 0xFF00) | 0x00FF) {
                return None;
            }
            let last = base.wrapping_add(0xFF);
            if base <= last && range_is_ram(base, last) {
                Some(MemClass::Ram)
            } else if range_is_io(base, last) || (write && base >= 0x8000 && base <= last) {
                None
            } else {
                Some(MemClass::Fastmem)
            }
        }
        AddrMode::Izx | AddrMode::Izy => Some(MemClass::Fastmem),
        AddrMode::Ind => {
            let p = d.op16();
            let p2 = (p & 0xFF00) | (p.wrapping_add(1) & 0x00FF);
            if is_io(p) || is_io(p2) {
                None
            } else if p < 0x2000 {
                Some(MemClass::Ram)
            } else {
                Some(MemClass::Fastmem)
            }
        }
    }
}

/// Worst-case cycles of one instruction (excluding the branch outcome).
fn worst_cycles(d: &Decoded) -> u32 {
    u32::from(d.info.cycles) + u32::from(d.info.page_penalty)
}

/// Decode the block starting at `pc`. Returns `None` if the first instruction cannot be
/// compiled (the caller must interpret it).
pub fn build_block(arena: &Arena, pc: u16) -> Option<BlockIr> {
    let (region, offset) = arena.resolve(pc)?;
    let page = pc >> GUEST_PAGE_SHIFT;
    let self_check = region != Region::PrgRom;
    let peek = |a: u16| arena.peek(a).unwrap_or(0xFF);

    let mut insns: Vec<Insn> = Vec::new();
    let mut max_cycles = 0u32;
    let mut cur = pc;
    let mut end = loop {
        let d = Decoded::decode(cur, peek);
        let last_byte = cur.wrapping_add(u16::from(d.size()) - 1);
        // Instructions must lie entirely inside the block's guest page (one mapping).
        if last_byte >> GUEST_PAGE_SHIFT != page || last_byte < cur {
            break BlockEnd::Interpret(cur);
        }
        let Some(mem) = classify(&d) else {
            break BlockEnd::Interpret(cur);
        };
        let insn = Insn { d, mem };
        let next = insn.next_pc();
        // Implied/accumulator instructions and branches dummy-read the byte after them; if
        // that byte is in another page (possibly I/O), leave the instruction to the interpreter.
        let reads_next = matches!(insn.mode(), AddrMode::Imp | AddrMode::Acc) || insn.mnemonic().is_branch();
        if reads_next && (next >> GUEST_PAGE_SHIFT != page || next < cur) {
            break BlockEnd::Interpret(cur);
        }
        max_cycles += worst_cycles(&insn.d);
        let m = insn.mnemonic();
        let mode = insn.mode();

        let end = if m.is_branch() {
            let taken = insn.d.branch_target();
            let crossed = (next & 0xFF00) != (taken & 0xFF00);
            let taken_cycles = 1 + u8::from(crossed);
            max_cycles += u32::from(taken_cycles);
            Some(BlockEnd::Branch { taken, not_taken: next, taken_cycles })
        } else if m == Mnemonic::JMP && mode == AddrMode::Abs || m == Mnemonic::JSR {
            Some(BlockEnd::Static(insn.d.op16()))
        } else if m == Mnemonic::RTS || m == Mnemonic::JMP {
            Some(BlockEnd::Indirect)
        } else if next >> GUEST_PAGE_SHIFT != page || next < cur || insns.len() + 1 >= MAX_BLOCK_INSNS {
            Some(BlockEnd::Static(next))
        } else {
            None
        };
        insns.push(insn);
        if let Some(e) = end {
            break e;
        }
        cur = next;
    };
    if insns.is_empty() {
        return None;
    }
    // Self-modifying code: compiled code keeps running the bytes it was compiled from, so a
    // store that may hit the block's own code ends the block. The code after it is then
    // validated again on entry. Stores into instructions already executed matter as well:
    // the block may branch back to itself.
    if self_check {
        let block_end = insns.last().map_or(pc, Insn::next_pc);
        if let Some(i) = insns.iter().position(|insn| stores_into(insn, pc, block_end))
            && i + 1 < insns.len()
        {
            insns.truncate(i + 1);
            end = BlockEnd::Static(insns[i].next_pc());
            max_cycles = insns.iter().map(|insn| worst_cycles(&insn.d)).sum();
        }
    }
    let first = pc;
    let last = insns.last().map(|i| i.next_pc()).unwrap_or(pc);
    let len = last.wrapping_sub(first) as usize;
    let bytes = (0..len).map(|i| peek(first.wrapping_add(i as u16))).collect();
    Some(BlockIr { key: BlockKey { pc, region, offset: offset as u32 }, insns, end, max_cycles, self_check, bytes })
}

/// May this instruction write into the code range `[start, end)` (one guest page)?
fn stores_into(insn: &Insn, start: u16, end: u16) -> bool {
    // RAM mirrors: compare within the 2 KiB RAM.
    let norm = |a: u16| if a < 0x2000 { a & 0x07FF } else { a };
    let (first, last) = (norm(start), norm(end.wrapping_sub(1)));
    if matches!(insn.mnemonic(), Mnemonic::PHA | Mnemonic::PHP) {
        // Pushes write somewhere in the stack page.
        return start < 0x2000 && first <= 0x01FF && last >= 0x0100;
    }
    if !matches!(insn.d.info.access, Access::Write | Access::Rmw) {
        return false;
    }
    let target = match insn.mode() {
        AddrMode::Zp => u16::from(insn.d.op8()),
        AddrMode::Abs => insn.d.op16(),
        // Indexed/indirect stores may alias too; be conservative.
        AddrMode::Acc => return false,
        _ => return true,
    };
    (first..=last).contains(&norm(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use okfc_core::arena::{Access as PageAccess, ArenaLayout};

    fn arena_with(code_at: u16, code: &[u8]) -> Arena {
        let mut a = Arena::new(ArenaLayout { ram: 0x800, prg_ram: 0x2000, prg_rom: 0x8000 }).unwrap();
        for p in 0..4 {
            a.map(p, 1, Region::Ram, 0, PageAccess::ReadWrite).unwrap();
        }
        a.map(12, 4, Region::PrgRam, 0, PageAccess::ReadWrite).unwrap();
        a.map(16, 16, Region::PrgRom, 0, PageAccess::Read).unwrap();
        for (i, &b) in code.iter().enumerate() {
            assert!(a.poke(code_at + i as u16, b));
        }
        a
    }

    #[test]
    fn splits_at_io_access() {
        // LDA #1; STA $2000; NOP
        let a = arena_with(0x8000, &[0xA9, 0x01, 0x8D, 0x00, 0x20, 0xEA]);
        let b = build_block(&a, 0x8000).unwrap();
        assert_eq!(b.insns.len(), 1);
        assert_eq!(b.end, BlockEnd::Interpret(0x8002));
        assert!(build_block(&a, 0x8002).is_none());
        assert!(!b.self_check);
    }

    #[test]
    fn branch_end_and_cycles() {
        // loop: DEX; BNE loop
        let a = arena_with(0x80FD, &[0xCA, 0xD0, 0xFD]);
        let b = build_block(&a, 0x80FD).unwrap();
        assert_eq!(b.end, BlockEnd::Branch { taken: 0x80FD, not_taken: 0x8100, taken_cycles: 2 });
        assert_eq!(b.max_cycles, 2 + 2 + 2);
    }

    #[test]
    fn classifies_memory_operands() {
        let cases: &[(&[u8], Option<MemClass>)] = &[
            (&[0xA5, 0x10], Some(MemClass::Ram)),           // LDA zp
            (&[0xAD, 0x00, 0x03], Some(MemClass::Ram)),     // LDA $0300
            (&[0xAD, 0x02, 0x20], None),                    // LDA $2002
            (&[0xAD, 0x00, 0x80], Some(MemClass::Fastmem)), // LDA $8000
            (&[0x8D, 0x00, 0x80], None),                    // STA $8000 (mapper)
            (&[0x8D, 0x00, 0x60], Some(MemClass::Fastmem)), // STA $6000
            (&[0xBD, 0x00, 0x03], Some(MemClass::Ram)),     // LDA $0300,X
            (&[0xBD, 0xF0, 0x1F], Some(MemClass::Fastmem)), // LDA $1FF0,X may reach $20xx
            (&[0xBD, 0x00, 0x20], None),                    // LDA $2000,X
            (&[0xB1, 0x10], Some(MemClass::Fastmem)),       // LDA ($10),Y
            (&[0x78], None),                                // SEI
            (&[0x6C, 0x00, 0x03], Some(MemClass::Ram)),     // JMP ($0300)
        ];
        for (code, want) in cases {
            let d = Decoded::decode(0, |a| code.get(usize::from(a)).copied().unwrap_or(0));
            assert_eq!(classify(&d), *want, "{:02X?}", code);
        }
    }

    #[test]
    fn ram_blocks_self_check_and_stop_after_self_store() {
        // $0200: LDA #0; STA $0203 (stores into the block itself); NOP
        let a = arena_with(0x0200, &[0xA9, 0x00, 0x8D, 0x03, 0x02, 0xEA]);
        let b = build_block(&a, 0x0200).unwrap();
        assert!(b.self_check);
        assert_eq!(b.insns.len(), 2);
        assert_eq!(b.end, BlockEnd::Static(0x0205));
        assert_eq!(b.bytes, vec![0xA9, 0x00, 0x8D, 0x03, 0x02]);
    }

    #[test]
    fn ram_blocks_stop_after_stores_into_later_code() {
        // $0200: STA $0204 (the INX after the NOP); NOP; INX; NOP
        let a = arena_with(0x0200, &[0x8D, 0x04, 0x02, 0xEA, 0xE8, 0xEA]);
        let b = build_block(&a, 0x0200).unwrap();
        assert_eq!(b.insns.len(), 1);
        assert_eq!(b.end, BlockEnd::Static(0x0203));
        assert_eq!(b.max_cycles, 4);
        // Stores elsewhere in RAM do not split the block.
        let a = arena_with(0x0200, &[0x8D, 0x00, 0x03, 0xEA, 0xE8, 0xEA, 0x4C, 0x00, 0x02]);
        assert_eq!(build_block(&a, 0x0200).unwrap().insns.len(), 5);
    }

    #[test]
    fn pushes_end_blocks_in_the_stack_page() {
        // PHP; NOP; NOP; JMP: in the stack page the push may overwrite the NOPs.
        let code = [0x08, 0xEA, 0xEA, 0x4C, 0x00, 0x02];
        let b = build_block(&arena_with(0x0180, &code), 0x0180).unwrap();
        assert_eq!((b.insns.len(), b.end), (1, BlockEnd::Static(0x0181)));
        let b = build_block(&arena_with(0x0980, &code), 0x0980).unwrap();
        assert_eq!(b.insns.len(), 1, "stack page mirror");
        let b = build_block(&arena_with(0x0280, &code), 0x0280).unwrap();
        assert_eq!(b.insns.len(), 4);
    }
}
