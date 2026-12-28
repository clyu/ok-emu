//! The PlayStation: the console without anything of the host.
//!
//! - [`cpu`]: the R3000A with its delay slots, exceptions, hardware breakpoints and the times of
//!   its multiplier; [`gte`], its coprocessor for geometry;
//! - [`bus`]: the address space, the instruction cache, the queue of stores and the time of each
//!   access, on the memory of [`arena`], whose RAM is mapped for compiled code's use;
//! - [`dma`], [`timers`], [`sched`] (events and interrupts), [`sio`] with [`pad`] (digital
//!   controller, DualShock) and [`memcard`];
//! - [`gpu`]: commands, rasterizer with its times, and the picture, a line at a time;
//! - [`spu`]: 24 voices, noise, reverb, the capture buffers, CD audio;
//! - [`cdrom`]: the drive with its commands, data, XA and CD audio, on the images that [`disc`]
//!   reads, CHD files among them; [`mdec`];
//! - [`bios`]: a replacement for the BIOS, for a console without a dump of one;
//! - [`exe`]: programs that start without a disc;
//! - [`system`]: all of it together; [`savestate`].
//!
//! Known gaps: a load holds the processor up until its data has come, while the hardware runs what
//! does not need it meanwhile, which makes some loops a few cycles faster there; the link cable's
//! port has nothing on it; the multitap, the light gun and the mouse are not there.

mod arrays;
mod chd;
mod reader;

pub mod arena;
pub mod asm;
pub mod bios;
pub mod bus;
pub mod cdrom;
pub mod counters;
pub mod cpu;
pub mod disc;
pub mod dma;
pub mod exe;
pub mod gpu;
pub mod gte;
pub mod mdec;
pub mod memcard;
pub mod pad;
pub mod savestate;
pub mod sched;
pub mod sio;
pub mod spu;
pub mod system;
pub mod testing;
pub mod timers;
pub mod watch;
