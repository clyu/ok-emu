//! The debugging aids of ok-emu's cores that name no console: breakpoint conditions
//! ([`expr`]), breakpoints and the instruction trace ([`breakpoints`]), value search and
//! watched values ([`search`]), and the images of debug views ([`image`]). Each core gives
//! them its registers, its address spaces and its formats, and makes the MCP tools of them.

pub mod breakpoints;
pub mod expr;
pub mod image;
pub mod search;

pub use breakpoints::{BreakKind, Breakpoint, Breakpoints, TraceRing};
pub use expr::{Expr, ExprEnv, Names};
pub use image::Image;
pub use search::{Candidate, Filter, MemSearch, Memory, ValueType, Watch};
