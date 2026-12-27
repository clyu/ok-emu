//! Where the picture is: lines of video clocks, and how these go with the processor's cycles.

use serde::{Deserialize, Serialize};

use crate::sched::NEVER;

/// Hz of the processor's clock.
pub const CPU_CLOCK: u64 = 33_868_800;

/// Video clocks for every [`Video::CPU`] cycles of the processor: the clock of a console for NTSC
/// countries is of 53.693175 MHz, that of a PAL one of 53.203425 MHz, whatever mode it shows.
const NTSC_CONSOLE: u64 = 715_909;
const PAL_CONSOLE: u64 = 709_379;

/// The picture's place in its frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Video {
    /// The console is one for PAL countries.
    pal_console: bool,
    /// The mode is PAL's.
    pub pal: bool,
    pub interlaced: bool,
    /// The line of the field.
    pub line: u32,
    /// The odd field runs, in an interlaced mode.
    pub odd: bool,
    /// Lines started since power-on.
    pub lines: u64,
    /// The cycle in which the line started, and how much later, in video clocks of
    /// [`Video::CPU`] parts.
    start: u64,
    late: u64,
    /// The video clocks of a line between which it shows the picture.
    pub shown: (u32, u32),
    /// The lines between which it is shown.
    pub shown_lines: (u32, u32),
    /// Video clocks to a dot.
    pub dot: u32,
}

impl Video {
    /// Parts of a video clock that the ratio of the clocks counts in.
    const CPU: u64 = 451_584;

    pub fn new(pal_console: bool) -> Self {
        Self {
            pal_console,
            pal: false,
            interlaced: false,
            line: 0,
            odd: false,
            lines: 0,
            start: 0,
            late: 0,
            shown: (0x200, 0x200 + 256 * 10),
            shown_lines: (0x10, 0x10 + 240),
            dot: 10,
        }
    }

    /// Video clocks a line.
    pub fn line_clocks(&self) -> u32 {
        if self.pal { 3406 } else { 3413 }
    }

    /// Lines of the field.
    pub fn field_lines(&self) -> u32 {
        self.lines_of(self.odd)
    }

    fn lines_of(&self, odd: bool) -> u32 {
        match (self.pal, self.interlaced) {
            (false, false) => 263,
            (false, true) => 262 + u32::from(!odd),
            (true, false) => 314,
            (true, true) => 312 + u32::from(!odd),
        }
    }

    /// Parts of a video clock in a cycle of the processor.
    fn rate(&self) -> u64 {
        if self.pal_console { PAL_CONSOLE } else { NTSC_CONSOLE }
    }

    /// Fields a second.
    pub fn frame_rate(&self) -> f64 {
        let lines = match (self.pal, self.interlaced) {
            (false, false) => 263.0,
            (false, true) => 262.5,
            (true, false) => 314.0,
            (true, true) => 312.5,
        };
        let clocks = f64::from(self.line_clocks()) * lines;
        CPU_CLOCK as f64 * self.rate() as f64 / Self::CPU as f64 / clocks
    }

    /// The video clock of the line at `now`.
    pub fn clock(&self, now: u64) -> u32 {
        (((now - self.start) * self.rate() + self.late) / Self::CPU) as u32
    }

    /// The first cycle at which `lines` more lines have started and `clock` video clocks after.
    fn time(&self, lines: u64, clock: u32) -> u64 {
        let parts = (lines * u64::from(self.line_clocks()) + u64::from(clock)) * Self::CPU;
        self.start + parts.saturating_sub(self.late).div_ceil(self.rate())
    }

    /// When the next line starts.
    pub fn next_line(&self) -> u64 {
        self.time(1, 0)
    }

    /// The next line starts now; whether it is the first of a field.
    pub fn start_line(&mut self) -> bool {
        let at = self.next_line();
        self.late += (at - self.start) * self.rate();
        self.late -= u64::from(self.line_clocks()) * Self::CPU;
        self.start = at;
        self.lines += 1;
        self.line += 1;
        let ended = self.line >= self.field_lines();
        if ended {
            self.line = 0;
            self.odd = self.interlaced && !self.odd;
        }
        ended
    }

    /// The line, which starts now, is the first after the picture, with which the interrupt comes.
    /// Programs that ran on a console wait for it with a picture that ends a line past the field:
    /// it comes with the field's end then. If the picture's end is much too late it does not come;
    /// where that starts is not known.
    pub fn picture_ended(&self) -> bool {
        const LATE: u32 = 8;
        let end = self.shown_lines.1;
        let late = end.checked_sub(self.lines_of(!self.odd));
        self.line == end || self.line == 0 && late.is_some_and(|lines| lines < LATE)
    }

    /// The line shows none of the picture.
    pub fn vblank(&self) -> bool {
        !(self.shown_lines.0..self.shown_lines.1).contains(&self.line)
    }

    /// The video clocks at which horizontal blanking ends and starts again.
    fn edges(&self) -> (u32, u32) {
        let end = self.line_clocks();
        (self.shown.0.min(end - 1), self.shown.1.min(end - 1))
    }

    /// Whether the line is in horizontal blanking at `now`.
    pub fn hblank(&self, now: u64) -> bool {
        let (from, to) = self.edges();
        !(from..to).contains(&self.clock(now))
    }

    /// Horizontal blankings started up to `now`.
    pub fn hblanks(&self, now: u64) -> u64 {
        self.lines + u64::from(self.clock(now) >= self.edges().1)
    }

    /// When [`Video::hblanks`] reaches `count`.
    pub fn hblank_time(&self, count: u64) -> u64 {
        if count <= self.lines {
            return self.start;
        }
        self.time(count - 1 - self.lines, self.edges().1)
    }

    /// When horizontal blanking next starts or ends after `now`.
    pub fn next_edge(&self, now: u64) -> u64 {
        let (from, to) = self.edges();
        if from >= to {
            return NEVER;
        }
        [self.time(0, from), self.time(0, to), self.time(1, from)].into_iter().find(|&t| t > now).unwrap_or(NEVER)
    }

    /// Dots up to `now`. Each line has a whole number: what is left of it at the end is none.
    pub fn dots(&self, now: u64) -> u64 {
        let (clock, line) = (self.clock(now), self.line_clocks());
        let dots = line / self.dot;
        (self.lines + u64::from(clock / line)) * u64::from(dots) + u64::from((clock % line / self.dot).min(dots))
    }

    /// When [`Video::dots`] reaches `count`.
    pub fn dot_time(&self, count: u64) -> u64 {
        let dots = u64::from(self.line_clocks() / self.dot);
        match count.checked_sub(self.lines * dots + 1) {
            None => self.start,
            Some(more) => self.time(more / dots, (more % dots + 1) as u32 * self.dot),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_take_their_time() {
        let mut v = Video::new(false);
        assert!((v.frame_rate() - 59.817).abs() < 0.01, "{}", v.frame_rate());
        // A second of lines.
        let mut fields = 0;
        while v.next_line() < CPU_CLOCK {
            fields += u32::from(v.start_line());
        }
        assert_eq!(fields, 59);
        let mut pal = Video::new(true);
        pal.pal = true;
        assert!((pal.frame_rate() - 49.746).abs() < 0.01, "{}", pal.frame_rate());
    }

    #[test]
    fn a_picture_ends_once_a_field() {
        for interlaced in [false, true] {
            for (end, ends) in [(100, 10), (262, 10), (263, 10), (264, 10), (0x3FF, 0)] {
                let mut v = Video { interlaced, shown_lines: (24, end), ..Video::new(false) };
                let (mut fields, mut count) = (0, 0);
                while fields < 10 {
                    fields += u32::from(v.start_line());
                    count += u32::from(v.picture_ended());
                }
                assert_eq!(count, ends, "{end}, {interlaced}");
            }
        }
    }

    #[test]
    fn dots_come_at_their_cycles() {
        let mut v = Video::new(false);
        v.start_line();
        // 341 dots of 10 clocks, and 3 clocks that are none.
        let first = v.dots(v.start);
        assert_eq!(first, 341);
        for count in first + 1..first + 1000 {
            let at = v.dot_time(count);
            assert!(v.dots(at - 1) < count && v.dots(at) == count, "{count}");
        }
    }

    #[test]
    fn blankings_come_at_their_cycles() {
        let mut v = Video::new(false);
        v.start_line();
        let count = v.hblanks(v.start);
        let at = v.hblank_time(count + 1);
        assert!(v.hblanks(at - 1) == count && v.hblanks(at) == count + 1);
        assert!(!v.hblank(at - 1) && v.hblank(at));
        assert_eq!(v.next_edge(at - 1), at);
        let far = v.hblank_time(count + 300);
        for _ in 0..299 {
            v.start_line();
        }
        assert!(v.hblanks(far - 1) == count + 299 && v.hblanks(far) == count + 300);
    }
}
