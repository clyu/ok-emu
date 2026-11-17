//! 65816 → x86-64 JIT compiler for OK-SFC: runs the S-CPU's code in compiled blocks between the
//! console's events, and leaves the rest to the core's cycle-exact interpreter, so that both
//! engines produce the same results. [`frontend`] says what is compiled.

pub mod frontend;
