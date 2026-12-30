//! CPU execution engines.

use okfc_core::Nes;
use okfc_jit::{Jit, JitConfig, JitStats};

/// Which engine to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// Cycle-exact interpreter.
    Interp,
    /// JIT compiler (falls back to the interpreter where unsupported).
    #[default]
    Jit,
}

/// A CPU execution engine driving a console.
#[derive(Debug)]
pub enum Engine {
    Interp,
    Jit(Box<Jit>),
}

impl Engine {
    pub fn new(kind: EngineKind) -> Result<Self, okfc_jit::JitError> {
        Ok(match kind {
            EngineKind::Interp => Engine::Interp,
            EngineKind::Jit if Jit::supported() => {
                let mut jit = Jit::new(JitConfig::default())?;
                jit.prepare();
                Engine::Jit(Box::new(jit))
            }
            EngineKind::Jit => {
                tracing::warn!("JIT not supported on this platform; using the interpreter");
                Engine::Interp
            }
        })
    }

    pub fn run_frame(&mut self, nes: &mut Nes) {
        match self {
            Engine::Interp => nes.run_frame(),
            Engine::Jit(jit) => jit.run_frame(nes),
        }
    }

    /// Drop compiled code (after ROM modifications).
    pub fn flush(&mut self) {
        if let Engine::Jit(jit) = self {
            jit.flush();
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Engine::Interp => "interpreter",
            Engine::Jit(_) => "jit",
        }
    }

    pub fn stats(&self) -> Option<JitStats> {
        match self {
            Engine::Interp => None,
            Engine::Jit(jit) => Some(jit.stats()),
        }
    }
}

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod tests {
    use okfc_core::cart::Cartridge;

    use super::*;

    /// KiB in memory of the mapping that `addr` lies in.
    fn resident(addr: u64) -> u64 {
        let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut lines = maps.lines().skip_while(|line| {
            let range = line.split(' ').next().and_then(|r| r.split_once('-'));
            let range =
                range.and_then(|(a, b)| Some(u64::from_str_radix(a, 16).ok()?..u64::from_str_radix(b, 16).ok()?));
            !range.is_some_and(|r| r.contains(&addr))
        });
        let rss = lines.find_map(|line| line.strip_prefix("Rss:")).expect("a mapping with the address");
        rss.trim().strip_suffix(" kB").unwrap().parse().unwrap()
    }

    /// Can the kernel fault in a range of pages? Linux has a call for it since 5.14.
    fn kernel_populates() -> bool {
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
        let mut numbers = release.split(['.', '-']).map(|n| n.parse::<u32>().unwrap_or(0));
        (numbers.next(), numbers.next()) >= (Some(5), Some(14))
    }

    #[test]
    fn the_jit_starts_with_memory_for_code() {
        if !kernel_populates() {
            eprintln!("skipping: the kernel does not populate pages");
            return;
        }
        // NROM-128 that jumps to itself.
        let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
        img.resize(16 + 0x4000 + 0x2000, 0);
        img[16..19].copy_from_slice(&[0x4C, 0x00, 0x80]);
        img[16 + 0x3FFC..16 + 0x3FFE].copy_from_slice(&[0x00, 0x80]);
        let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
        let mut engine = Engine::new(EngineKind::Jit).unwrap();
        engine.run_frame(&mut nes);
        let Engine::Jit(jit) = &engine else { panic!("the JIT is supported here") };
        let code = jit.block_info(&nes, 0x8000).and_then(|b| b.host).expect("the loop is compiled");
        let kib = resident(code.addr);
        assert!(kib >= 2 << 10, "{kib} KiB of the code cache in memory");
    }
}
