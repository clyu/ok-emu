//! What runs the S-CPU.

use oksfc_core::Snes;

/// Which engine to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// The cycle-exact interpreter.
    Interp,
    /// The JIT compiler, which falls back to the interpreter where it cannot compile; until
    /// the 65816 has one, the interpreter.
    #[default]
    Jit,
}

/// An engine running a console.
#[derive(Debug)]
pub enum Engine {
    Interp,
}

impl Engine {
    pub fn new(kind: EngineKind) -> Self {
        match kind {
            EngineKind::Interp | EngineKind::Jit => Engine::Interp,
        }
    }

    pub fn run_frame(&mut self, snes: &mut Snes) {
        match self {
            Engine::Interp => snes.run_frame(),
        }
    }

    /// Drop compiled code (after the console's memory changed behind it).
    pub fn flush(&mut self) {}

    pub fn name(&self) -> &'static str {
        match self {
            Engine::Interp => "interpreter",
        }
    }
}
