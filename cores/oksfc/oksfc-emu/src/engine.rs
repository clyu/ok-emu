//! What runs the S-CPU.

use oksfc_core::Snes;
use oksfc_jit::{Jit, JitConfig, JitStats};

/// Which engine to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// The cycle-exact interpreter.
    Interp,
    /// The JIT compiler, which leaves to the interpreter what it does not compile.
    #[default]
    Jit,
}

/// An engine running a console.
#[derive(Debug)]
pub enum Engine {
    Interp,
    Jit(Box<Jit>),
}

impl Engine {
    /// The engine of `kind`, to run `snes`.
    pub fn new(kind: EngineKind, snes: &Snes) -> Self {
        match kind {
            EngineKind::Interp => Engine::Interp,
            EngineKind::Jit => match Jit::new(JitConfig::default()) {
                Ok(mut jit) => {
                    jit.prepare(snes);
                    Engine::Jit(Box::new(jit))
                }
                Err(e) => {
                    tracing::warn!("cannot start the JIT ({e}); using the interpreter");
                    Engine::Interp
                }
            },
        }
    }

    pub fn run_frame(&mut self, snes: &mut Snes) {
        match self {
            Engine::Interp => snes.run_frame(),
            Engine::Jit(jit) => jit.run_frame(snes),
        }
    }

    /// Drop compiled code (after the console's memory changed behind it, or a new console).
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
