//! Counts of the work behind emulation, for finding where its time goes: how often the PPU
//! caught up and by which path it processed its dots, how often the forecasts that spare
//! catch-ups were computed or reused, and the CPU accesses that left fastmem. `ok-emu bench`
//! reports them per frame. They count the work of this console object since it was built:
//! emulation never reads them, and loading a state leaves them as they are.
//!
//! Only builds with the `counters` feature or debug assertions keep them ([`ENABLED`]);
//! elsewhere they stay 0. Each is an add on a path that does far more, yet kept in release
//! builds they took 0.5% more host instructions on average and 2.4% in one game, as the
//! compiler inlined differently around them in hot paths; held in the PPU and the bus but
//! never counted, they still cost that game 2%. Builds that do not keep them have neither
//! the code nor the fields, and run the instructions they ran without them.

/// Whether this build keeps the counters.
pub const ENABLED: bool = cfg!(any(feature = "counters", debug_assertions));

/// Count something, as in `count!(self.counters.catch_ups += 1)`, if this build keeps the
/// counters ([`ENABLED`]); otherwise expand to nothing. Whether it does is settled when this
/// crate is compiled, so other crates count or not with it.
#[cfg(any(feature = "counters", debug_assertions))]
#[macro_export]
macro_rules! count {
    ($($count:tt)*) => {
        $($count)*;
    };
}

/// See the other definition.
#[cfg(not(any(feature = "counters", debug_assertions)))]
#[macro_export]
macro_rules! count {
    ($($count:tt)*) => {};
}

/// Declare a struct of `u64` counters, with [`std::ops::Sub`] for the counts between two
/// snapshots and `fields()` listing each counter with its name.
#[macro_export]
macro_rules! counters {
    ($(#[$meta:meta])* pub struct $name:ident { $($(#[$fmeta:meta])* pub $field:ident,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct $name {
            $($(#[$fmeta])* pub $field: u64,)*
        }

        impl $name {
            /// Each counter with its name.
            pub fn fields(&self) -> impl Iterator<Item = (&'static str, u64)> {
                [$((stringify!($field), self.$field)),*].into_iter()
            }
        }

        impl std::ops::Sub for $name {
            type Output = Self;

            fn sub(self, earlier: Self) -> Self {
                Self { $($field: self.$field - earlier.$field,)* }
            }
        }
    };
}

counters! {
    /// The PPU's work ([`crate::ppu::Ppu::run_until`] and the reads of $2002).
    pub struct PpuCounters {
        /// Catch-ups that processed at least one dot.
        pub catch_ups,
        /// Dots processed as whole lines, by the batched renderer or as lines without
        /// rendering (vblank, or rendering off).
        pub line_dots,
        /// Dots processed by the batched renderer in parts of a line, around a catch-up that
        /// ends in the line.
        pub span_dots,
        /// Dots skipped at once in which the PPU neither fetches nor changes a flag (rendering
        /// off, or vblank), around a catch-up that ends in the line.
        pub idle_dots,
        /// Dots processed one by one: in a tile group where a catch-up ends, dots 337-340 of
        /// rendered lines, dots 0 and 1 of the vblank and pre-render lines outside whole
        /// lines, and every dot with the fast path off.
        pub ticked_dots,
        /// CPU reads of $2002 that reached the PPU (not those that compiled code answered from
        /// an earlier read, or that the JIT skipped with a polling loop).
        pub status_reads,
        /// Forecasts of when $2002 may change, computed for such reads.
        pub status_forecasts,
        /// Reads of $2002 that caught the PPU up, as the flags may have changed by then.
        pub status_catch_ups,
    }
}

counters! {
    /// The work of the system bus besides the PPU's own.
    pub struct BusCounters {
        /// CPU reads of PPU registers ($2000-$3FFF).
        pub ppu_reads,
        /// CPU writes to PPU registers.
        pub ppu_writes,
        /// CPU writes to the board's registers.
        pub board_writes,
        /// Scheduled PPU events serviced: vblank start and end, and the board's IRQs.
        pub ppu_events,
        /// Computations of the next PPU event: after every PPU event, write to $2000 or $2001,
        /// and access that changed the board's IRQ forecast.
        pub ppu_schedules,
        /// IRQ forecasts of boards that count A12 rises, computed by replaying the fetches
        /// ahead.
        pub a12_forecasts,
        /// Dots those forecasts replayed, up to the IRQ or the next PPU event.
        pub a12_forecast_dots,
        /// A12 IRQ forecasts taken from the last one, as nothing it depends on changed.
        pub a12_forecasts_kept,
        /// `mmap` and `mprotect` calls that rebuilt fastmem windows (bank switches), which
        /// cost kernel time ([`crate::arena::Arena::remap_count`]).
        pub remaps,
    }
}

/// Snapshot of a console's counters ([`crate::Nes::counters`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub ppu: PpuCounters,
    pub bus: BusCounters,
}

impl std::ops::Sub for Counters {
    type Output = Self;

    fn sub(self, earlier: Self) -> Self {
        Self { ppu: self.ppu - earlier.ppu, bus: self.bus - earlier.bus }
    }
}
