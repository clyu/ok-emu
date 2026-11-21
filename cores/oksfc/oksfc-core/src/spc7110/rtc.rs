//! The RTC-4513 clock on one SPC7110 board (fullsnes, "SNES Cart SPC7110 with RTC-4513 Real Time
//! Clock").
//!
//! The clock has to count the console's master cycles rather than the host's time: input
//! movies, `--hash` and `lockstep` need a run to play the same every time.
//!
//! Sixteen 4-bit registers hold the time in BCD and three control words. A session raises the
//! chip-select at $4840, sends a command nibble (3 to write, $C to read), a start index, and then
//! data, the index advancing and wrapping after each nibble.
//!
//! Where the clock's fullsnes table does not settle something, Tengai Makyou Zero's check program
//! does (its tests at $CF:E4D9, which set the time, and $CF:E534, which reads it back):
//!
//! - F bit 1 stops the clock when set. The table's "0=Stop" cannot be right: the program runs
//!   the clock with F=4, and expects 23:59:59 on 31/12/99 to have rolled over to 00:00:00 on
//!   01/01/00, weekday 0, by its next test.
//! - The weekday counts 0 to 6: the same test expects 6 to have become 0.
//!
//! F bit 0 zeroes the seconds as fullsnes says. The program sets it before reading, but does not
//! show it: it reads less than two seconds after setting the time, when they are 00 anyway.
//!
//! The interrupt output and its flag (D bit 2) are not modelled: it reads 0, and neither the game
//! nor the check program looks at it except with the mask in E set.

use serde::{Deserialize, Serialize};

/// What the battery's file keeps of the clock, after the SRAM.
pub const IMAGE_SIZE: usize = 16;

const SECOND_LOW: usize = 0x0;
const SECOND_HIGH: usize = 0x1;
const MINUTE_LOW: usize = 0x2;
const HOUR_LOW: usize = 0x4;
const HOUR_HIGH: usize = 0x5;
const DAY_LOW: usize = 0x6;
const MONTH_LOW: usize = 0x8;
const YEAR_LOW: usize = 0xA;
const WEEKDAY: usize = 0xC;
const CONTROL_D: usize = 0xD;
const CONTROL_F: usize = 0xF;

/// Second-high bit 3: the battery failed, until software writes 0.
const LOST: u8 = 0x8;
/// Bit 3 of the minute, hour, day, month and weekday registers: a second passed during this
/// session, so what was read may be torn.
const WRAP: u8 = 0x8;
/// The registers that show [`WRAP`].
const WRAP_REGISTERS: [usize; 5] = [0x3, 0x5, 0x7, 0x9, 0xC];
/// Hour-high bit 2, in 12-hour mode.
const PM: u8 = 0x4;

const D_HOLD: u8 = 0x1;
const D_CALENDAR: u8 = 0x2;
const D_ADJUST: u8 = 0x8;

const F_RESET: u8 = 0x1;
const F_STOP: u8 = 0x2;
const F_24_HOUR: u8 = 0x4;
const F_TEST: u8 = 0x8;

/// Where a session is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    /// The next nibble is the command.
    #[default]
    Command,
    /// The next nibble is the start index.
    Index { writing: bool },
    /// Data nibbles follow.
    Data { writing: bool },
    /// The command was neither read nor write: the session ignores the rest.
    Ignored,
}

/// The clock. `Default` is a clock whose battery has never kept it. A save state holds it
/// through serde.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rtc4513 {
    /// The registers, a nibble each, without the [`WRAP`] bits.
    regs: [u8; IMAGE_SIZE],
    selected: bool,
    phase: Phase,
    index: u8,
    /// A second passed while selected.
    wrapped: bool,
    /// A second passed under HOLD, and counts when HOLD ends.
    held: bool,
    /// The master cycle that the clock has been brought up to.
    last: u64,
    /// Master cycles into the current second.
    fraction: u64,
}

impl Default for Rtc4513 {
    fn default() -> Self {
        let mut regs = [0; IMAGE_SIZE];
        regs[SECOND_HIGH] = LOST;
        Self {
            regs,
            selected: false,
            phase: Phase::Command,
            index: 0,
            wrapped: false,
            held: false,
            last: 0,
            fraction: 0,
        }
    }
}

/// How many days month `month` (1-12) of year `year` (0-99) has. Every fourth year is a leap
/// year, the only rule a two-digit year can follow.
fn days_in_month(month: u8, year: u8) -> u8 {
    match month {
        2 if year.is_multiple_of(4) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl Rtc4513 {
    /// Bring the clock up to master cycle `now`, of `hz` per second. The bus calls this before
    /// each register access.
    pub fn catch_up(&mut self, now: u64, hz: u64) {
        let elapsed = now.saturating_sub(self.last);
        self.last = now;
        if self.regs[CONTROL_F] & (F_STOP | F_RESET) != 0 || hz == 0 {
            return;
        }
        self.fraction += elapsed;
        while self.fraction >= hz {
            self.fraction -= hz;
            if self.regs[CONTROL_D] & D_HOLD != 0 {
                self.held = true;
            } else {
                self.wrapped |= self.selected;
                self.count_second();
            }
        }
    }

    /// Read $4840-$4842.
    pub fn read(&mut self, reg: u16) -> u8 {
        match reg {
            0x4840 => u8::from(self.selected),
            0x4841 => self.read_data(),
            // Ready for the next nibble: a transfer takes no time here.
            _ => 0x80,
        }
    }

    /// Write $4840-$4842.
    pub fn write(&mut self, reg: u16, value: u8) {
        match reg {
            0x4840 => {
                let select = value & 1 != 0;
                if select && !self.selected {
                    self.selected = true;
                    self.phase = Phase::Command;
                } else if !select {
                    self.deselect();
                }
            }
            0x4841 => self.write_nibble(value & 0xF),
            _ => {}
        }
    }

    /// The chip-select falls: the session ends, and what lasts only while selected clears.
    pub(super) fn deselect(&mut self) {
        self.selected = false;
        self.phase = Phase::Command;
        self.wrapped = false;
        self.regs[CONTROL_F] &= !(F_RESET | F_TEST);
    }

    /// The console was powered off and on at master cycle `now`, after which its master cycles
    /// count from 0 again. The clock keeps running on its battery.
    pub fn power_cycle(&mut self, now: u64, hz: u64) {
        self.catch_up(now, hz);
        self.deselect();
        self.last = 0;
    }

    /// What the battery's file keeps, at master cycle `now`: the registers, with the seconds
    /// digits stored as 0 and the lost-time flag that shares their register kept. The file is
    /// rewritten whenever this changes, so a running clock changes it only once a minute. A
    /// clock loaded from it therefore resumes at the start of the saved minute.
    pub fn battery_image(&self, now: u64, hz: u64) -> [u8; IMAGE_SIZE] {
        let mut clock = self.clone();
        clock.catch_up(now, hz);
        clock.set_field(SECOND_LOW, 0x7, 0);
        clock.regs
    }

    /// Set the clock from the battery's file, at master cycle `now`.
    pub fn load_battery_image(&mut self, image: &[u8; IMAGE_SIZE], now: u64) {
        self.regs = image.map(|nibble| nibble & 0xF);
        for reg in WRAP_REGISTERS {
            self.regs[reg] &= !WRAP;
        }
        self.regs[CONTROL_D] &= D_HOLD | D_CALENDAR;
        self.regs[CONTROL_F] &= !(F_RESET | F_TEST);
        self.selected = false;
        self.phase = Phase::Command;
        self.wrapped = false;
        self.held = false;
        self.last = now;
        self.fraction = 0;
    }

    fn read_data(&mut self) -> u8 {
        let Phase::Data { writing: false } = self.phase else { return 0 };
        let index = usize::from(self.index);
        self.index = (self.index + 1) & 0xF;
        let wrap = if self.wrapped && WRAP_REGISTERS.contains(&index) { WRAP } else { 0 };
        self.regs[index] | wrap
    }

    fn write_nibble(&mut self, nibble: u8) {
        match self.phase {
            Phase::Command => {
                self.phase = match nibble {
                    0x3 => Phase::Index { writing: true },
                    0xC => Phase::Index { writing: false },
                    _ => Phase::Ignored,
                };
            }
            Phase::Index { writing } => {
                self.index = nibble;
                self.phase = Phase::Data { writing };
            }
            Phase::Data { writing: true } => {
                let index = usize::from(self.index);
                self.index = (self.index + 1) & 0xF;
                self.write_register(index, nibble);
            }
            Phase::Data { writing: false } | Phase::Ignored => {}
        }
    }

    fn write_register(&mut self, index: usize, nibble: u8) {
        match index {
            CONTROL_D => self.write_control_d(nibble),
            CONTROL_F => {
                self.regs[CONTROL_F] = nibble;
                if nibble & F_RESET != 0 {
                    self.fraction = 0;
                    self.held = false;
                    self.set_field(SECOND_LOW, 0x7, 0);
                }
            }
            _ if WRAP_REGISTERS.contains(&index) => self.regs[index] = nibble & !WRAP,
            _ => self.regs[index] = nibble,
        }
    }

    fn write_control_d(&mut self, nibble: u8) {
        let released = self.regs[CONTROL_D] & D_HOLD != 0 && nibble & D_HOLD == 0;
        self.regs[CONTROL_D] = nibble & (D_HOLD | D_CALENDAR);
        if released && self.held {
            self.held = false;
            self.count_second();
        }
        if nibble & D_ADJUST != 0 {
            // To the nearest minute.
            let carry = self.field(SECOND_LOW, 0x7) >= 30;
            self.set_field(SECOND_LOW, 0x7, 0);
            self.fraction = 0;
            if carry {
                self.count_minute();
            }
        }
    }

    /// The BCD field in registers `low` and `low + 1`, of which `high_mask` are the high
    /// digit's bits.
    fn field(&self, low: usize, high_mask: u8) -> u8 {
        (self.regs[low + 1] & high_mask) * 10 + (self.regs[low] & 0xF)
    }

    /// Set that field, leaving the high register's other bits.
    fn set_field(&mut self, low: usize, high_mask: u8, value: u8) {
        self.regs[low] = value % 10;
        self.regs[low + 1] = (self.regs[low + 1] & !high_mask) | ((value / 10) & high_mask);
    }

    /// Count one up in a field that runs from `first` to `last`; whether it wrapped.
    fn advance_field(&mut self, low: usize, high_mask: u8, first: u8, last: u8) -> bool {
        let value = self.field(low, high_mask);
        let wrapped = value >= last;
        self.set_field(low, high_mask, if wrapped { first } else { value + 1 });
        wrapped
    }

    fn count_second(&mut self) {
        if self.advance_field(SECOND_LOW, 0x7, 0, 59) {
            self.count_minute();
        }
    }

    fn count_minute(&mut self) {
        if self.advance_field(MINUTE_LOW, 0x7, 0, 59) {
            self.count_hour();
        }
    }

    fn count_hour(&mut self) {
        if self.regs[CONTROL_F] & F_24_HOUR != 0 {
            if self.advance_field(HOUR_LOW, 0x3, 0, 23) {
                self.count_day();
            }
            return;
        }
        // 12-hour mode runs 12, 1, ... 11, and the half of the day changes on reaching 12.
        let hour = self.field(HOUR_LOW, 0x3);
        if hour == 11 {
            self.set_field(HOUR_LOW, 0x3, 12);
            self.regs[HOUR_HIGH] ^= PM;
            if self.regs[HOUR_HIGH] & PM == 0 {
                self.count_day();
            }
        } else {
            self.set_field(HOUR_LOW, 0x3, if hour >= 12 { 1 } else { hour + 1 });
        }
    }

    fn count_day(&mut self) {
        self.regs[WEEKDAY] = ((self.regs[WEEKDAY] & 0x7) + 1) % 7;
        if self.regs[CONTROL_D] & D_CALENDAR == 0 {
            return;
        }
        let (month, year) = (self.field(MONTH_LOW, 0x1), self.field(YEAR_LOW, 0xF));
        if self.advance_field(DAY_LOW, 0x3, 1, days_in_month(month, year)) && self.advance_field(MONTH_LOW, 0x1, 1, 12)
        {
            self.advance_field(YEAR_LOW, 0xF, 0, 99);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: u64 = 21_477_272;

    /// One write session: the nibbles of `data` from register `index`.
    fn set(rtc: &mut Rtc4513, index: u8, data: &[u8]) {
        rtc.write(0x4840, 1);
        rtc.write(0x4841, 0x3);
        rtc.write(0x4841, index);
        for &nibble in data {
            rtc.write(0x4841, nibble);
        }
        rtc.write(0x4840, 0);
    }

    /// One read session of `n` nibbles from register `index`.
    fn get(rtc: &mut Rtc4513, index: u8, n: usize) -> Vec<u8> {
        rtc.write(0x4840, 1);
        rtc.write(0x4841, 0xC);
        rtc.write(0x4841, index);
        let out = (0..n).map(|_| rtc.read(0x4841)).collect();
        rtc.write(0x4840, 0);
        out
    }

    /// A running 24-hour clock with the calendar on, at the given 13 time nibbles.
    fn clock_at(time: &[u8; 13]) -> Rtc4513 {
        let mut rtc = Rtc4513::default();
        set(&mut rtc, 0xD, &[D_HOLD, 0xF, F_24_HOUR | F_STOP | F_RESET]);
        set(&mut rtc, 0, time);
        set(&mut rtc, 0xF, &[F_24_HOUR]);
        set(&mut rtc, 0xD, &[D_CALENDAR]);
        rtc
    }

    const LAST_SECOND: [u8; 13] = [9, 5, 9, 5, 3, 2, 1, 3, 2, 1, 9, 9, 6];

    #[test]
    fn a_session_moves_through_the_registers_and_wraps() {
        let mut rtc = Rtc4513::default();
        set(&mut rtc, 0xA, &[1, 2]);
        assert_eq!(get(&mut rtc, 0xA, 2), [1, 2]);
        set(&mut rtc, 0xE, &[0x5, F_24_HOUR, 0x7]);
        assert_eq!(get(&mut rtc, 0xE, 3), [0x5, F_24_HOUR, 0x7]);
        assert_eq!(rtc.read(0x4842), 0x80);
    }

    #[test]
    fn the_last_second_of_the_century_rolls_everything_over() {
        // What Tengai Makyou Zero's check program expects ($CF:E4D9, $CF:E534).
        let mut rtc = clock_at(&LAST_SECOND);
        rtc.catch_up(HZ - 1, HZ);
        assert_eq!(get(&mut rtc, 0, 13), LAST_SECOND);
        rtc.catch_up(HZ, HZ);
        assert_eq!(get(&mut rtc, 0, 13), [0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn february_follows_the_leap_years() {
        // 23:59:59 on 28/02 of '96 and of '95.
        for (year, next) in [([6, 9], [9, 2, 2, 0]), ([5, 9], [1, 0, 3, 0])] {
            let mut rtc = clock_at(&[9, 5, 9, 5, 3, 2, 8, 2, 2, 0, year[0], year[1], 0]);
            rtc.catch_up(HZ, HZ);
            assert_eq!(get(&mut rtc, 6, 4), next);
        }
    }

    #[test]
    fn twelve_hour_mode_turns_at_noon_and_midnight() {
        let mut rtc = Rtc4513::default();
        set(&mut rtc, 0xD, &[D_CALENDAR]);
        set(&mut rtc, 0xF, &[0]);
        // 11:59:59 AM on the 1st.
        set(&mut rtc, 0, &[9, 5, 9, 5, 1, 1, 1, 0, 1, 0, 0, 0, 0]);
        rtc.catch_up(HZ, HZ);
        assert_eq!(get(&mut rtc, 4, 4), [2, 1 | PM, 1, 0]);
        // 11:59:59 PM.
        set(&mut rtc, 0, &[9, 5, 9, 5, 1, 1 | PM]);
        rtc.catch_up(2 * HZ, HZ);
        assert_eq!(get(&mut rtc, 4, 4), [2, 1, 2, 0]);
    }

    #[test]
    fn hold_keeps_one_second_back() {
        let mut rtc = clock_at(&[0; 13]);
        set(&mut rtc, 0xD, &[D_CALENDAR | D_HOLD]);
        rtc.catch_up(3 * HZ, HZ);
        assert_eq!(get(&mut rtc, 0, 1), [0]);
        set(&mut rtc, 0xD, &[D_CALENDAR]);
        assert_eq!(get(&mut rtc, 0, 1), [1]);
    }

    #[test]
    fn stop_and_reset_control_the_count() {
        let mut rtc = clock_at(&[5, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        set(&mut rtc, 0xF, &[F_24_HOUR | F_STOP]);
        rtc.catch_up(5 * HZ, HZ);
        assert_eq!(get(&mut rtc, 0, 1), [5]);
        set(&mut rtc, 0xF, &[F_24_HOUR | F_STOP | F_RESET]);
        assert_eq!(get(&mut rtc, 0, 1), [0]);
        // The chip-select falling cleared the reset bit, and the stop bit stays.
        assert_eq!(get(&mut rtc, 0xF, 1), [F_24_HOUR | F_STOP]);
    }

    #[test]
    fn a_second_during_a_session_shows_until_it_ends() {
        let mut rtc = clock_at(&[0; 13]);
        rtc.write(0x4840, 1);
        rtc.write(0x4841, 0xC);
        rtc.write(0x4841, 3);
        rtc.catch_up(HZ, HZ);
        assert_eq!(rtc.read(0x4841) & WRAP, WRAP);
        rtc.write(0x4840, 0);
        assert_eq!(get(&mut rtc, 3, 1), [0]);
    }

    #[test]
    fn the_thirty_second_adjustment_rounds_to_the_minute() {
        let mut rtc = clock_at(&[5, 3, 2, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        set(&mut rtc, 0xD, &[D_CALENDAR | D_ADJUST]);
        assert_eq!(get(&mut rtc, 0, 4), [0, 0, 3, 0]);
        set(&mut rtc, 0, &[9, 2]);
        set(&mut rtc, 0xD, &[D_CALENDAR | D_ADJUST]);
        assert_eq!(get(&mut rtc, 0, 4), [0, 0, 3, 0]);
    }

    #[test]
    fn the_battery_keeps_the_time_across_a_save_and_a_power_cycle() {
        // 12:09:50.
        let mut rtc = clock_at(&[0, 5, 9, 0, 2, 1, 2, 2, 2, 1, 5, 9, 5]);
        rtc.catch_up(5 * HZ, HZ);
        // The image is that of the moment asked for, 12:10:02 without its seconds, and does not
        // move the clock itself.
        let image = rtc.battery_image(12 * HZ, HZ);
        assert_eq!(image[..4], [0, 0, 0, 1]);
        assert_eq!(get(&mut rtc, 0, 4), [5, 5, 9, 0]);

        // Loaded, it starts from the beginning of that minute.
        let mut loaded = Rtc4513::default();
        loaded.load_battery_image(&image, 100);
        assert_eq!(loaded.battery_image(100, HZ), image);
        assert_eq!(get(&mut loaded, 0, 4), [0, 0, 0, 1]);
        loaded.catch_up(100 + HZ, HZ);
        assert_eq!(get(&mut loaded, 0, 2), [1, 0]);

        // Off and on: the master cycles start from 0 and the seconds go on from where they were.
        loaded.power_cycle(100 + 2 * HZ, HZ);
        assert_eq!(get(&mut loaded, 0, 2), [2, 0]);
        loaded.catch_up(HZ, HZ);
        assert_eq!(get(&mut loaded, 0, 2), [3, 0]);
    }

    #[test]
    fn the_battery_image_changes_only_with_the_minute() {
        // 12:09:00.
        let rtc = clock_at(&[0, 0, 9, 0, 2, 1, 2, 2, 2, 1, 5, 9, 5]);
        let first = rtc.battery_image(0, HZ);
        for second in 1..60 {
            assert_eq!(rtc.battery_image(second * HZ, HZ), first, "at second {second}");
        }
        assert_eq!(rtc.battery_image(60 * HZ - 1, HZ), first);
        let next = rtc.battery_image(60 * HZ, HZ);
        assert_eq!(next[..4], [0, 0, 0, 1]);
        assert_eq!(next[4..], first[4..]);
    }

    #[test]
    fn the_battery_image_keeps_the_lost_flag_beside_the_seconds() {
        let mut rtc = Rtc4513::default();
        set(&mut rtc, 0xF, &[F_24_HOUR]);
        rtc.catch_up(37 * HZ, HZ);
        assert_eq!(get(&mut rtc, 0, 2), [7, 3 | LOST]);
        let image = rtc.battery_image(37 * HZ, HZ);
        assert_eq!(image[..2], [0, LOST]);

        let mut loaded = Rtc4513::default();
        set(&mut loaded, 1, &[0]);
        loaded.load_battery_image(&image, 0);
        assert_eq!(get(&mut loaded, 0, 2), [0, LOST]);
    }

    #[test]
    fn a_new_battery_reports_the_time_as_lost() {
        let mut rtc = Rtc4513::default();
        assert_eq!(get(&mut rtc, 1, 1), [LOST]);
        set(&mut rtc, 1, &[0]);
        assert_eq!(get(&mut rtc, 1, 1), [0]);
    }
}
