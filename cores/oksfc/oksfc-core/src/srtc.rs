//! The S-RTC: the Sharp real-time clock of Dai Kaiju Monogatari 2's board, SHVC-LJ3R-01.
//!
//! The S-CPU reaches it through two 4-bit ports, $2800 to read and $2801 to write. The nibbles
//! written carry commands ([`Srtc::write`]): one sets the time, three set a date each, and four
//! choose what reads give, the time or one of the dates, as 13 digits ([`Srtc::read`]). It
//! counts on a crystal of its own, whose frequency is not known and taken to be the 32.768 kHz
//! of clock crystals such as the RTC-4513's: here a count of ticks that the emulated master clock
//! gives ([`crate::clock::Timing::rtc_ticks`]). It catches up when it is accessed. The
//! cartridge's battery keeps it counting with the console off, and keeps the dates: a battery
//! file brings the time since it was written ([`Srtc::elapse`]). The reset button is taken not
//! to reach it.
//!
//! Reference: fullsnes, "SNES Cart S-RTC (Realtime Clock) (1 game)". It gives the nibbles with
//! which the game sets the time and then reads it, and the digits of the time; the rest it
//! calls unknown, the crystal's frequency among it. The game's program shows how it reads the
//! time ([`Srtc::read`]). The cartridge also holds a test of the chip, which runs with
//! controller 2's Left and Right held at power-on: it uses the other commands and checks what
//! the reads give after them, and after the next power-on ([`Srtc::write`]). Where these are
//! silent, the comment at the code says what is taken: the least that gives the game and its
//! test what their sequences imply.

use serde::{Deserialize, Serialize};

use crate::spc7110::{RTC_HZ, bcd_step};

/// Digits that a read gives, in their order: the seconds, the minutes, the hours (0 to 23) and
/// the day of the month in BCD, each low digit first; the month, 1 to 12; the year's last two
/// digits in BCD, the low one first; the century, 9 for 19xx and $A for 20xx; and the day of the
/// week, 0 to 6. Setting the time writes all but the last.
pub const DIGITS: usize = 13;
const SECOND: usize = 0;
const MINUTE: usize = 2;
const HOUR: usize = 4;
const DAY: usize = 6;
const MONTH: usize = 8;
const YEAR: usize = 9;
const CENTURY: usize = 11;
const WEEKDAY: usize = 12;
/// Digits that setting the time writes.
const SET_DIGITS: usize = 12;
/// Digits that setting a date writes: those of the time from the hour to the century.
const DATE_DIGITS: usize = SET_DIGITS - HOUR;
/// Dates that the chip holds besides the time.
const DATES: usize = 3;
/// Bytes of what the battery keeps ([`Srtc::battery`]).
pub const BATTERY: usize = DIGITS + DATES * DATE_DIGITS + 1;

/// The nibble that starts a command.
const START: u8 = 0xE;
/// The nibble that ends one.
const END: u8 = 0xD;
/// The command that sets the time; commands 1 to 3 set the dates.
const SET_TIME: u8 = 0;
/// The command after which reads give the time; after commands 5 to 7 they give the dates.
const SHOW_TIME: u8 = 4;
/// What a read gives before the digits, and after them.
const MARK: u8 = 0xF;
/// Ticks without a read or a write after which a reading under way starts over at the mark.
/// The game waits 5 frames (83 ms) between the mark and the first digit, and 1 between digits.
/// It also starts a reading anew at times while one is under way, and when the read that it
/// expects to give the mark gives something else, it reads again 13 frames (217 ms) later, up
/// to 8 times before it takes the clock to have failed. So the chip starts over after a time
/// between 83 and 217 ms; its own figure not being known, 1/8 s is taken.
const READ_TIMEOUT: u64 = RTC_HZ / 8;
/// Seconds in a day.
const DAY_SECONDS: u64 = 86_400;

/// Where the exchange through the ports has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Step {
    /// No command under way: reads give [`MARK`] (`None`), the digits from `Some(0)` on, and
    /// the mark again (`Some(DIGITS)`), and then start over.
    Read(Option<u8>),
    /// [`START`] has come: the command's number comes next.
    Command,
    /// [`SET_TIME`], or the command that sets date 1 to 3: the digits to set come, as many as
    /// it holds so far.
    Set(u8, u8),
    /// A command that has had all it takes, or one not known: it waits for [`END`].
    Ready,
}

/// The S-RTC's time, its dates and the state of its ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Srtc {
    /// The time, as its [`DIGITS`] are read.
    time: [u8; DIGITS],
    /// Ticks of the crystal into the current second.
    fraction: u32,
    /// The tick of the crystal that it has counted up to.
    seen: u64,
    step: Step,
    /// What reads gave when the mark was read ([`Srtc::shown`]): the reads after it give these
    /// digits, which a second going by in their midst does not change.
    latched: [u8; DIGITS],
    /// The digits that setting the time or a date has written so far.
    written: [u8; SET_DIGITS],
    /// The dates that commands 1 to 3 set, as they wrote them.
    dates: [[u8; DATE_DIGITS]; DATES],
    /// What reads give: 0 the time, 1 to 3 that date.
    shown: u8,
}

impl Default for Srtc {
    /// With no battery file: every digit 0, a time on no date (day 0 of month 0), the dates
    /// alike, as nothing tells what a chip whose battery was flat holds; reads give the time.
    fn default() -> Self {
        Self {
            time: [0; DIGITS],
            fraction: 0,
            seen: 0,
            step: Step::Read(None),
            latched: [0; DIGITS],
            written: [0; SET_DIGITS],
            dates: [[0; DATE_DIGITS]; DATES],
            shown: 0,
        }
    }
}

/// The number that BCD `value` stands for.
fn decimal(value: u8) -> i64 {
    i64::from(value >> 4) * 10 + i64::from(value & 0xF)
}

/// The BCD number in digits `low` and `low + 1` of `digits`, read as [`DIGITS`] are.
fn pair(digits: &[u8; DIGITS], low: usize) -> u8 {
    digits[low] | digits[low + 1] << 4
}

/// The year in `digits` with its century, whose digit counts hundreds from 1000: 9 is 19xx, $A
/// 20xx.
fn year(digits: &[u8; DIGITS]) -> i64 {
    1000 + i64::from(digits[CENTURY]) * 100 + decimal(pair(digits, YEAR))
}

/// The day of the week of the date in `digits`, 0 for Sunday; `None` for a month that does not
/// exist. Setting the time or a date writes no day of the week and reads give one, so the chip
/// finds it from the date. The cartridge's test of the chip reads five dates from 1282 to 2510
/// with the days of the week of the Gregorian calendar, its leap years every fourth but those of
/// three centuries in four, counted from Sunday.
fn weekday_of_date(digits: &[u8; DIGITS]) -> Option<u8> {
    // Tomohiko Sakamoto's method, which counts January and February with the year before.
    const MONTH_SHIFT: [i64; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let month = usize::from(digits[MONTH]);
    let shift = MONTH_SHIFT.get(month.checked_sub(1)?)?;
    let year = year(digits) - i64::from(month < 3);
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    Some((year + leap_days + shift + decimal(pair(digits, DAY))).rem_euclid(7) as u8)
}

impl Srtc {
    fn set_pair(&mut self, low: usize, value: u8) {
        self.time[low] = value & 0xF;
        self.time[low + 1] = value >> 4;
    }

    /// Days of the month that the time is in, as a BCD number. With the century the chip knows
    /// the whole year, and is taken to count the Gregorian calendar's leap years, whose days of
    /// the week it gives ([`weekday_of_date`]). A month that does not exist has 31.
    fn month_days(&self) -> u8 {
        match self.time[MONTH] {
            2 => {
                let year = year(&self.time);
                let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
                if leap { 0x29 } else { 0x28 }
            }
            4 | 6 | 9 | 11 => 0x30,
            _ => 0x31,
        }
    }

    /// One second more.
    fn second(&mut self) {
        let (sec, carry) = bcd_step(pair(&self.time, SECOND), 0, 0x59);
        self.set_pair(SECOND, sec);
        if !carry {
            return;
        }
        let (min, carry) = bcd_step(pair(&self.time, MINUTE), 0, 0x59);
        self.set_pair(MINUTE, min);
        if !carry {
            return;
        }
        let (hour, carry) = bcd_step(pair(&self.time, HOUR), 0, 0x23);
        self.set_pair(HOUR, hour);
        if carry {
            self.day();
        }
    }

    fn day(&mut self) {
        self.time[WEEKDAY] = if self.time[WEEKDAY] >= 6 { 0 } else { self.time[WEEKDAY] + 1 };
        let (day, carry) = bcd_step(pair(&self.time, DAY), 1, self.month_days());
        self.set_pair(DAY, day);
        if !carry {
            return;
        }
        if self.time[MONTH] < 12 {
            self.time[MONTH] += 1;
            return;
        }
        self.time[MONTH] = 1;
        let (year, carry) = bcd_step(pair(&self.time, YEAR), 0, 0x99);
        self.set_pair(YEAR, year);
        if carry {
            self.time[CENTURY] = (self.time[CENTURY] + 1) & 0xF;
        }
    }

    /// Count the crystal's ticks up to tick `now`.
    pub fn catch_up(&mut self, now: u64) {
        let mut ticks = u64::from(self.fraction) + now.saturating_sub(self.seen);
        self.seen = now;
        while ticks >= RTC_HZ {
            ticks -= RTC_HZ;
            self.second();
        }
        self.fraction = ticks as u32;
    }

    /// The digits that a reading gives: the time, or after command 5 to 7 the date that
    /// command 1 to 3 set, with 0 for its minutes and seconds and its day of the week, which
    /// the cartridge's test of the chip reads so. A date in a month that does not exist is taken
    /// to give 0 for its day of the week.
    fn shown(&self) -> [u8; DIGITS] {
        let Some(date) = self.shown.checked_sub(1).and_then(|i| self.dates.get(usize::from(i))) else {
            return self.time;
        };
        let mut digits = [0; DIGITS];
        digits[HOUR..SET_DIGITS].copy_from_slice(date);
        digits[WEEKDAY] = weekday_of_date(&digits).unwrap_or(0);
        digits
    }

    /// $2800 read, with the crystal at tick `now`: the low four bits.
    ///
    /// Outside a command, a reading: the mark, the digits then latched (the time's, or a
    /// date's: [`Srtc::shown`]), and the mark again; then the next reading, or the mark of a
    /// new one after [`READ_TIMEOUT`] without an access. The game reads a whole reading and
    /// starts the next at once, the mark coming twice between two readings' digits, and takes
    /// the clock to have failed when the first read of a reading is not the mark 8 times
    /// running. While a command is under way the chip is taken to give 0, as neither fullsnes
    /// nor the game tells.
    pub fn read(&mut self, now: u64) -> u8 {
        let idle = now.saturating_sub(self.seen);
        self.catch_up(now);
        let Step::Read(next) = self.step else { return 0 };
        match next.filter(|_| idle < READ_TIMEOUT) {
            None => {
                self.latched = self.shown();
                self.step = Step::Read(Some(0));
                MARK
            }
            Some(i) if usize::from(i) < DIGITS => {
                self.step = Step::Read(Some(i + 1));
                self.latched[usize::from(i)]
            }
            Some(_) => {
                self.step = Step::Read(None);
                MARK
            }
        }
    }

    /// $2801 write, with the crystal at tick `now`: the low four bits count.
    ///
    /// [`START`] starts a command and [`END`] ends it, wherever the exchange is, and a read
    /// after the end starts at the mark. Command 0 ([`SET_TIME`]) takes the digits of the time
    /// but the day of the week, which it sets, the second starting over, as the last digit
    /// comes. Commands 1 to 3 take a date as the last of its digits comes: those of the time
    /// from the hour to the century, which the chip keeps as they are, not counting. Command 4
    /// ([`SHOW_TIME`]) has the reads after it give the time, and commands 5 to 7 the dates that
    /// 1 to 3 set ([`Srtc::shown`]); neither changes what the chip holds. Other commands, and
    /// nibbles that come where none is awaited, do nothing.
    ///
    /// The game sets the time with `E 0 <12 digits> D`, and has reads give it with `E 4 D`. The
    /// commands' other numbers come from the cartridge's test of the chip. It sets the time to
    /// 2509-12-31 23:59:55 (the century's digit $F), reads 23:59:58 and a Tuesday nearly four
    /// seconds later, and sets the dates to 10h on 2046-09-17, 7h on 1664-02-29 and 1h on
    /// 1282-06-30. After the next power-on it sends `E 4 D` and reads hour 0 of 2510-01-01 and
    /// a Wednesday: the time went on. It then sends `E 5 D`, `E 6 D` and `E 7 D`, and after each
    /// reads that date at 00:00 with its day of the week, a Monday, a Friday and a Tuesday; and
    /// it ends with `E 4 D`. As it sends command 4 first after a power-on, and the game sends
    /// it before it reads, what the reads give is taken to be kept with the dates, by the
    /// battery.
    pub fn write(&mut self, value: u8, now: u64) {
        self.catch_up(now);
        let v = value & 0xF;
        self.step = match (v, self.step) {
            (END, _) => Step::Read(None),
            (START, _) => Step::Command,
            (SET_TIME..SHOW_TIME, Step::Command) => Step::Set(v, 0),
            (SHOW_TIME..=7, Step::Command) => {
                self.shown = v - SHOW_TIME;
                Step::Ready
            }
            (_, Step::Command) => Step::Ready,
            (_, Step::Set(what, count)) => {
                let count = usize::from(count);
                self.written[count] = v;
                let digits = if what == SET_TIME { SET_DIGITS } else { DATE_DIGITS };
                if count + 1 < digits {
                    Step::Set(what, count as u8 + 1)
                } else {
                    self.set(what);
                    Step::Ready
                }
            }
            (_, step @ (Step::Read(_) | Step::Ready)) => step,
        };
    }

    /// Take what command `what` has written: the time ([`SET_TIME`]), its day of the week
    /// found from the date and the second starting over, or date `what`.
    fn set(&mut self, what: u8) {
        if what != SET_TIME {
            self.dates[usize::from(what) - 1].copy_from_slice(&self.written[..DATE_DIGITS]);
            return;
        }
        self.time[..SET_DIGITS].copy_from_slice(&self.written);
        if let Some(weekday) = weekday_of_date(&self.time) {
            self.time[WEEKDAY] = weekday;
        }
        self.fraction = 0;
    }

    /// What the battery keeps, as a battery file keeps it, counted up to tick `now`: the
    /// time's digits in the order in which they are read, each date's in the order in which
    /// they are set, a byte each, and then what reads give, 0 to 3.
    pub fn battery(&self, now: u64) -> [u8; BATTERY] {
        let mut clock = self.clone();
        clock.catch_up(now);
        let mut kept = [0; BATTERY];
        kept[..DIGITS].copy_from_slice(&clock.time);
        kept[DIGITS..BATTERY - 1].copy_from_slice(clock.dates.as_flattened());
        kept[BATTERY - 1] = clock.shown;
        kept
    }

    /// Take what the battery keeps from a battery file ([`Srtc::battery`]), the crystal being
    /// at tick `now`.
    pub fn load_battery(&mut self, kept: &[u8; BATTERY], now: u64) {
        let (time, dates) = kept[..BATTERY - 1].split_at(DIGITS);
        for (d, v) in self.time.iter_mut().zip(time) {
            *d = v & 0xF;
        }
        for (d, v) in self.dates.as_flattened_mut().iter_mut().zip(dates) {
            *d = v & 0xF;
        }
        self.shown = kept[BATTERY - 1] & 3;
        self.seen = now;
    }

    /// Count `seconds` that went by with the console off, the crystal running on the battery
    /// (a battery file written that long ago). Whole days go by a day at a time.
    pub fn elapse(&mut self, seconds: u64) {
        for _ in 0..seconds % DAY_SECONDS {
            self.second();
        }
        for _ in 0..seconds / DAY_SECONDS {
            self.day();
        }
    }

    /// The same clock in a console that has just been switched on again, whose master clock
    /// starts over: it has counted up to tick `now` of the old one. The time runs on the
    /// battery, which keeps the dates and what reads give, and the ports start over as they do
    /// with no battery: no command under way, a read giving the mark.
    pub fn after_power_cycle(&self, now: u64) -> Self {
        let mut clock = self.clone();
        clock.catch_up(now);
        clock.step = Step::Read(None);
        clock.seen = 0;
        clock
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write `nibbles` at tick `now`.
    fn send(chip: &mut Srtc, nibbles: &[u8], now: u64) {
        for &v in nibbles {
            chip.write(v, now);
        }
    }

    /// Set the time as the game does, with `digits` written at tick `now`.
    fn set(chip: &mut Srtc, digits: [u8; SET_DIGITS], now: u64) {
        send(chip, &[START, SHOW_TIME, END, START, SET_TIME], now);
        send(chip, &digits, now);
        send(chip, &[END], now);
    }

    /// Set date `n` to `digits` at tick `now`.
    fn set_date(chip: &mut Srtc, n: u8, digits: [u8; DATE_DIGITS], now: u64) {
        send(chip, &[START, n], now);
        send(chip, &digits, now);
        send(chip, &[END], now);
    }

    /// What reads give at tick `now`, as the game reads it: the mark, the digits and the mark.
    fn read_time(chip: &mut Srtc, now: u64) -> [u8; DIGITS] {
        assert_eq!(chip.read(now), MARK, "the mark before the digits");
        let digits = std::array::from_fn(|_| chip.read(now));
        assert_eq!(chip.read(now), MARK, "the mark after them");
        digits
    }

    /// 1996-12-31 (a Tuesday) at 23:59:58.
    const NEW_YEARS_EVE: [u8; SET_DIGITS] = [8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9];

    /// The dates that the cartridge's test of the chip sets: 10h on 2046-09-17 (a Monday), 7h
    /// on 1664-02-29 (a Friday) and 1h on 1282-06-30 (a Tuesday), and their days of the week.
    const TEST_DATES: [([u8; DATE_DIGITS], u8); DATES] =
        [([0, 1, 7, 1, 9, 6, 4, 0xA], 1), ([7, 0, 9, 2, 2, 4, 6, 6], 5), ([1, 0, 0, 3, 6, 2, 8, 2], 2)];

    /// What reads give for date `digits` with day of the week `weekday`.
    fn date_read(digits: [u8; DATE_DIGITS], weekday: u8) -> [u8; DIGITS] {
        let mut read = [0; DIGITS];
        read[HOUR..SET_DIGITS].copy_from_slice(&digits);
        read[WEEKDAY] = weekday;
        read
    }

    #[test]
    fn a_reading_left_an_eighth_of_a_second_starts_over() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        assert_eq!([chip.read(0), chip.read(0)], [MARK, 8]);
        assert_eq!(chip.read(READ_TIMEOUT - 1), 5, "read again in time");
        assert_eq!(chip.read(2 * READ_TIMEOUT - 1), MARK, "left 1/8 s");
        assert_eq!(chip.read(2 * READ_TIMEOUT - 1), 8);
        chip.write(0, 3 * READ_TIMEOUT - 2);
        assert_eq!(chip.read(4 * READ_TIMEOUT - 3), 5, "a write is an access");
    }

    #[test]
    fn the_time_set_reads_back_with_its_day_of_the_week() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 100);
        assert_eq!(read_time(&mut chip, 100), [8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2]);
        assert_eq!(read_time(&mut chip, 100)[..SET_DIGITS], NEW_YEARS_EVE, "the next reading");
    }

    #[test]
    fn a_reading_ends_with_the_mark_and_the_next_starts_with_it() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        let reads: Vec<u8> = (0..2 * (DIGITS + 2) + 1).map(|_| chip.read(0)).collect();
        let reading = [MARK, 8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2, MARK];
        assert_eq!(reads[..DIGITS + 2], reading);
        assert_eq!(reads[DIGITS + 2..2 * (DIGITS + 2)], reading);
        assert_eq!(reads[2 * (DIGITS + 2)], MARK);
    }

    #[test]
    fn the_date_s_day_of_the_week_counts_from_sunday() {
        let mut chip = Srtc::default();
        // 2000-01-01 was a Saturday, 2000-03-01 a Wednesday, 1900-03-01 a Thursday (1900 had
        // no 29 February), 2024-02-29 a Thursday.
        for (date, weekday) in
            [([1, 0, 1, 0, 0, 0xA], 6), ([1, 0, 3, 0, 0, 0xA], 3), ([1, 0, 3, 0, 0, 9], 4), ([9, 2, 2, 4, 2, 0xA], 4)]
        {
            let mut digits = [0; SET_DIGITS];
            digits[DAY..].copy_from_slice(&date);
            set(&mut chip, digits, 0);
            assert_eq!(read_time(&mut chip, 0)[WEEKDAY], weekday, "{date:?}");
        }
    }

    #[test]
    fn seconds_carry_into_a_new_year_and_century() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        assert_eq!(read_time(&mut chip, 2 * RTC_HZ - 1), [9, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2]);
        assert_eq!(read_time(&mut chip, 2 * RTC_HZ), [0, 0, 0, 0, 0, 0, 1, 0, 1, 7, 9, 9, 3]);
        let mut century = NEW_YEARS_EVE;
        century[YEAR..].copy_from_slice(&[9, 9, 9]);
        set(&mut chip, century, 0);
        assert_eq!(read_time(&mut chip, 2 * RTC_HZ), [0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0xA, 6], "2000-01-01");
    }

    #[test]
    fn february_has_29_days_in_leap_years_only() {
        let mut chip = Srtc::default();
        // 23:59:59 on 28 February.
        for (year, next) in [([4, 2, 0xA], (9, 2)), ([0, 0, 0xA], (9, 2)), ([0, 0, 9], (1, 3)), ([3, 2, 0xA], (1, 3))] {
            let mut digits = [9, 5, 9, 5, 3, 2, 8, 2, 2, 0, 0, 0];
            digits[YEAR..].copy_from_slice(&year);
            set(&mut chip, digits, 0);
            let time = read_time(&mut chip, RTC_HZ);
            assert_eq!((time[DAY], time[MONTH]), next, "{year:?}");
        }
    }

    #[test]
    fn the_digits_read_are_those_of_the_time_at_the_mark() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        assert_eq!(chip.read(RTC_HZ - 1), MARK);
        let late: [u8; DIGITS] = std::array::from_fn(|_| chip.read(RTC_HZ + 1));
        assert_eq!(late[..4], [8, 5, 9, 5], "latched at 23:59:58");
        assert_eq!(chip.read(RTC_HZ + 1), MARK);
        assert_eq!(read_time(&mut chip, 3 * RTC_HZ)[..4], [1, 0, 0, 0], "00:00:01 at the next mark");
    }

    #[test]
    fn setting_the_time_starts_the_second_over() {
        let mut chip = Srtc::default();
        chip.catch_up(RTC_HZ / 2);
        set(&mut chip, NEW_YEARS_EVE, RTC_HZ / 2);
        assert_eq!(read_time(&mut chip, RTC_HZ + RTC_HZ / 2 - 1)[SECOND], 8);
        assert_eq!(read_time(&mut chip, RTC_HZ + RTC_HZ / 2)[SECOND], 9);
    }

    #[test]
    fn a_command_cut_short_or_unknown_changes_nothing() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        set_date(&mut chip, 1, TEST_DATES[0].0, 0);
        send(&mut chip, &[START, SET_TIME, 1, 2, 3, END, START, 1, 1, 2, END, START, 9, 1, 2, END, 7, 0], 0);
        assert_eq!(read_time(&mut chip, 0)[..SET_DIGITS], NEW_YEARS_EVE);
        send(&mut chip, &[START, 5, END], 0);
        assert_eq!(read_time(&mut chip, 0), date_read(TEST_DATES[0].0, 1));
    }

    #[test]
    fn command_4_leaves_the_time_as_it_is() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        send(&mut chip, &[START, SHOW_TIME, 1, 2, 3], RTC_HZ / 2);
        assert_eq!(chip.read(RTC_HZ / 2), 0, "still in the command");
        chip.write(END, RTC_HZ / 2);
        assert_eq!(read_time(&mut chip, RTC_HZ - 1)[..SET_DIGITS], NEW_YEARS_EVE, "the digits after it do nothing");
        assert_eq!(read_time(&mut chip, RTC_HZ)[SECOND], 9, "the second goes on");
    }

    #[test]
    fn commands_5_to_7_show_the_dates_that_1_to_3_set_until_command_4() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        for (n, (date, _)) in (1..).zip(TEST_DATES) {
            set_date(&mut chip, n, date, 0);
            assert_eq!(read_time(&mut chip, 0)[..SET_DIGITS], NEW_YEARS_EVE, "setting a date shows the time still");
        }
        for (n, (date, weekday)) in (5..).zip(TEST_DATES) {
            send(&mut chip, &[START, n, END], 0);
            assert_eq!(read_time(&mut chip, 0), date_read(date, weekday), "command {n}");
            assert_eq!(read_time(&mut chip, 3 * RTC_HZ), date_read(date, weekday), "a date does not count");
        }
        send(&mut chip, &[START, SET_TIME], 3 * RTC_HZ);
        send(&mut chip, &NEW_YEARS_EVE, 3 * RTC_HZ);
        send(&mut chip, &[END], 3 * RTC_HZ);
        let read = read_time(&mut chip, 3 * RTC_HZ);
        assert_eq!(read, date_read(TEST_DATES[2].0, 2), "setting the time shows a date still");
        send(&mut chip, &[START, SHOW_TIME, END], 3 * RTC_HZ);
        assert_eq!(read_time(&mut chip, 4 * RTC_HZ)[..SET_DIGITS], [9, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9]);
    }

    #[test]
    fn the_cartridge_s_test_of_the_chip_passes() {
        let mut chip = Srtc::default();
        send(&mut chip, &[START, SET_TIME, 5, 5, 9, 5, 3, 2, 1, 3, 12, 9, 0, 0xF, END], 0);
        // The reading that it checks ends 220 to 238 frames later.
        for frames in [220 - 18, 238 - 18] {
            let time = read_time(&mut chip, frames * RTC_HZ / 60);
            assert_eq!(time, [8, 5, 9, 5, 3, 2, 1, 3, 12, 9, 0, 0xF, 2], "2509-12-31 23:59:58, a Tuesday");
        }
        for (n, (date, _)) in (1..).zip(TEST_DATES) {
            set_date(&mut chip, n, date, 5 * RTC_HZ);
        }
        let mut on = chip.after_power_cycle(30 * RTC_HZ);
        send(&mut on, &[START, SHOW_TIME, END], 0);
        let time = read_time(&mut on, 0);
        assert_eq!(time[HOUR..], [0, 0, 1, 0, 1, 0, 1, 0xF, 3], "0h on 2510-01-01, a Wednesday");
        for (n, (date, weekday)) in (5..).zip(TEST_DATES) {
            send(&mut on, &[START, n, END], 0);
            assert_eq!(read_time(&mut on, 0), date_read(date, weekday), "command {n}");
        }
        send(&mut on, &[START, SHOW_TIME, END], 0);
        assert_eq!(read_time(&mut on, 0), time);
    }

    #[test]
    fn reads_give_0_in_a_command_and_the_mark_after_its_end() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        // The upper bits of a write do not count: $1E starts a command, $2D ends it.
        for (write, read) in [(START, 0), (0, 0), (5, 0), (END, MARK), (0xF2, 8), (0x1E, 0), (0x2D, MARK)] {
            chip.write(write, 0);
            assert_eq!(chip.read(0), read, "after ${write:02X}");
        }
    }

    #[test]
    fn the_battery_keeps_the_time_counted_up_to_now_and_the_dates() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        set_date(&mut chip, 2, TEST_DATES[1].0, 0);
        let kept = chip.battery(RTC_HZ);
        assert_eq!(kept[..DIGITS], [9, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2]);
        assert_eq!(kept[DIGITS..BATTERY - 1], [[0; DATE_DIGITS], TEST_DATES[1].0, [0; DATE_DIGITS]].concat());
        assert_eq!(kept[BATTERY - 1], 0, "reads give the time");
        let mut other = Srtc::default();
        other.load_battery(&kept, 5);
        assert_eq!(other.battery(5), kept);
        assert_eq!(other.battery(5 + RTC_HZ)[..2], [0, 0], "the next second counts from the load");
        send(&mut other, &[START, 6, END], 5);
        let kept = other.battery(5);
        assert_eq!(kept[BATTERY - 1], 2, "reads give date 2");
        let mut again = Srtc::default();
        again.load_battery(&kept, 0);
        assert_eq!(read_time(&mut again, 0), date_read(TEST_DATES[1].0, 5));
    }

    #[test]
    fn the_time_goes_on_while_the_console_is_off() {
        let mut chip = Srtc::default();
        let mut digits = NEW_YEARS_EVE;
        digits[YEAR..].copy_from_slice(&[9, 9, 9]);
        set(&mut chip, digits, 0);
        // 23:59:58 on 31 December 1999, then 365 days, an hour and 3 seconds: 2000 has 366.
        chip.elapse(365 * 86_400 + 3600 + 3);
        assert_eq!(read_time(&mut chip, 0), [1, 0, 0, 0, 1, 0, 1, 3, 12, 0, 0, 0xA, 0], "a Sunday");
        chip.elapse(0);
        assert_eq!(read_time(&mut chip, 0)[..2], [1, 0]);
    }

    #[test]
    fn a_power_cycle_keeps_the_time_and_the_dates_and_starts_the_ports_over() {
        let mut chip = Srtc::default();
        set(&mut chip, NEW_YEARS_EVE, 0);
        set_date(&mut chip, 3, TEST_DATES[2].0, 0);
        chip.write(START, 0);
        let mut on = chip.after_power_cycle(RTC_HZ);
        assert_eq!(read_time(&mut on, 0)[..2], [9, 5]);
        assert_eq!(read_time(&mut on, RTC_HZ)[..2], [0, 0]);
        send(&mut on, &[START, 7, END], RTC_HZ);
        assert_eq!(on.after_power_cycle(RTC_HZ).shown(), date_read(TEST_DATES[2].0, 2));
    }
}
