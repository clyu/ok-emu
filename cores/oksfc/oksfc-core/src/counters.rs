//! Counts of the work behind emulation, for finding where its time goes: how often the PPU
//! drew a line or part of one, and with what (forced blank, BG mode, hi-res, colour math,
//! windows, BG and sprite tiles). `ok-emu bench` reports them per frame. They count the work
//! of this console object since the emulator was built: emulation never reads them, and
//! power cycles and state loads leave them as they are.
//!
//! Only builds with the `counters` feature or debug assertions keep them ([`ENABLED`]);
//! elsewhere they stay 0, and the code and fields that keep them are not there, so those
//! builds run the instructions they ran without them. They are counted a few times a line,
//! not a dot: kept in release builds, they changed the host instructions that games took by
//! -0.2% to +0.1%, and their cycles by -2.7% to +0.2%, no more than the same code placed
//! elsewhere in the binary changes them.

/// Whether this build keeps the counters.
pub const ENABLED: bool = cfg!(any(feature = "counters", debug_assertions));

/// Count something, as in `count!(self.counters.lines += 1)`, if this build keeps the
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
    /// The PPU's work drawing the picture ([`crate::ppu::render`]). A draw puts the dots of
    /// a line from the first not drawn yet, either all the rest as the line's horizontal
    /// blanking starts or up to a register written in its middle; each works out the whole
    /// line, whatever part of it it puts. The S-CPU writes the registers at the same cycles
    /// with the JIT and the interpreter, so both count the same.
    pub struct PpuCounters {
        /// Draws that ended a line: the lines drawn.
        pub lines,
        /// Draws of part of a line, up to a register written in its middle.
        pub line_parts,
        /// Draws in forced blank, which put black dots and nothing more.
        pub blank_draws,
        /// Draws in each BG mode, out of forced blank.
        pub mode0_draws,
        pub mode1_draws,
        pub mode2_draws,
        pub mode3_draws,
        pub mode4_draws,
        pub mode5_draws,
        pub mode6_draws,
        pub mode7_draws,
        /// Draws in a hi-res mode or pseudo-hires, which put 512 dots.
        pub hires_draws,
        /// Draws with colour math or the colour window making dots black, which work out each
        /// dot's colour from the two screens.
        pub math_draws,
        /// Draws below full brightness (also in forced blank), which scale each dot's colour.
        pub dim_draws,
        /// Draws in which a window covers a layer.
        pub window_draws,
        /// Where the windows cover a layer (BG1-BG4, OBJ, colour), worked out for the dots of
        /// a draw: up to 6 a draw.
        pub window_masks,
        /// Of them, those that nothing looks at: of a layer that no screen draws with its
        /// window (TMW, TSW), or of the colour window without clipping or colour math that
        /// depend on it.
        pub unused_masks,
        /// Lines of BGs worked out for draws, up to 4 a draw.
        pub bg_lines,
        /// Rows of 8 dots of tiles read for them from VRAM (not Mode 7's, whose dots are
        /// read one by one): about 33 for a BG line, 65 in the hi-res modes.
        pub bg_slivers,
        /// Draws with sprites on a screen, which find the sprites on the line.
        pub obj_draws,
        /// Sprites on the lines of those draws, up to 32 a draw.
        pub sprites,
        /// Rows of 8 dots of their tiles drawn, up to 34 a draw.
        pub obj_slivers,
        /// Times the sprites on each line were worked out again, as OAM or the sprite sizes
        /// had changed since.
        pub sprite_layouts,
    }
}

impl PpuCounters {
    /// The counter of draws in BG mode `mode`.
    pub fn mode_draws(&mut self, mode: u8) -> &mut u64 {
        match mode & 7 {
            0 => &mut self.mode0_draws,
            1 => &mut self.mode1_draws,
            2 => &mut self.mode2_draws,
            3 => &mut self.mode3_draws,
            4 => &mut self.mode4_draws,
            5 => &mut self.mode5_draws,
            6 => &mut self.mode6_draws,
            _ => &mut self.mode7_draws,
        }
    }

    /// The draws in each BG mode.
    pub fn modes(&self) -> [u64; 8] {
        [
            self.mode0_draws,
            self.mode1_draws,
            self.mode2_draws,
            self.mode3_draws,
            self.mode4_draws,
            self.mode5_draws,
            self.mode6_draws,
            self.mode7_draws,
        ]
    }
}

/// Counters held in a part of the console that compares by its state, which they are not
/// part of: any two are equal.
#[derive(Debug, Clone, Copy, Default)]
pub struct Uncompared<T>(pub T);

impl<T> PartialEq for Uncompared<T> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<T> Eq for Uncompared<T> {}

impl<T> std::ops::Deref for Uncompared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Uncompared<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}
