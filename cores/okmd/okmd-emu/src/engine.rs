//! What runs the 68000 and the Z80.

use okmd_core::system::MegaDrive;
use okmd_jit::{Jit, JitConfig, JitStats};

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
    /// The engine of `kind`.
    pub fn new(kind: EngineKind) -> Self {
        match kind {
            EngineKind::Interp => Engine::Interp,
            EngineKind::Jit => match Jit::new(JitConfig::default()) {
                Ok(mut jit) => {
                    jit.prepare();
                    Engine::Jit(Box::new(jit))
                }
                Err(e) => {
                    tracing::warn!("cannot start the JIT ({e}); using the interpreter");
                    Engine::Interp
                }
            },
        }
    }

    pub fn run_frame(&mut self, console: &mut MegaDrive) {
        match self {
            Engine::Interp => console.run_frame(),
            Engine::Jit(jit) => jit.run_frame(console),
        }
    }

    /// Drop compiled code (after the console's ROM changed behind it, or for another console).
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
