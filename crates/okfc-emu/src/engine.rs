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
            EngineKind::Jit if Jit::supported() => Engine::Jit(Box::new(Jit::new(JitConfig::default())?)),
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
