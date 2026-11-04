//! The IRQ counter of Konami's VRC4, VRC6 and VRC7.
//!
//! Three registers (where they are depends on the board):
//!
//! * Latch: the 8-bit reload value.
//! * Control: bit 0 (A) is the enable that an acknowledgement restores, bit 1 (E) enables
//!   counting, bit 2 (M) selects cycle mode. A write acknowledges the IRQ and resets the
//!   prescaler; with E set it also reloads the counter from the latch.
//! * Acknowledge: acknowledges the IRQ and copies A into E, which leaves the counter and the
//!   prescaler alone.
//!
//! While E is set, every CPU cycle (M2) clocks the prescaler, and the prescaler or the cycle
//! itself clocks the 8-bit counter. A clock that finds the counter at $FF reloads it from the
//! latch and asserts the IRQ, which stays asserted until a control or acknowledge write;
//! other clocks increment it. In cycle mode the counter is clocked in every cycle, so a latch
//! of L gives an IRQ every 256 - L cycles. In scanline mode the prescaler divides the cycles
//! by 114, 114, 113, ..., which is 113 2/3, a scanline of the NTSC PPU: it starts at 341 after
//! a reset, loses 3 in every cycle, and clocks the counter when that takes it to 0 or below,
//! gaining 341 again.
//!
//! The nesdev wiki has the prescaler reset by every control write in its description of the
//! register, and only by those that set E in its description of the operation. They differ
//! only for a game that enables the counter through an acknowledgement after a control write
//! that cleared E; this follows the register description.
//!
//! Like the other CPU-cycle counters, it is clocked lazily: the console brings it up to date
//! before register writes ([`VrcIrq::run`]) and schedules an event for the IRQ
//! ([`VrcIrq::irq_cycle`]).
//!
//! Reference: <https://www.nesdev.org/wiki/VRC_IRQ>

use serde::{Deserialize, Serialize};

/// Prescaler value after a reset, and what it gains when it clocks the counter.
const PRESCALER_PERIOD: u16 = 341;
/// What the prescaler loses in every CPU cycle.
const PRESCALER_STEP: u64 = 3;

/// IRQ counter state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VrcIrq {
    pub latch: u8,
    /// The counter after the clocks of all CPU cycles before `synced`.
    pub counter: u8,
    /// The prescaler after the cycles before `synced` (1-341).
    pub prescaler: u16,
    /// E: counting.
    pub enabled: bool,
    /// A: E after an acknowledgement.
    pub enable_after_ack: bool,
    /// M: the counter is clocked in every cycle rather than by the prescaler.
    pub cycle_mode: bool,
    /// IRQ output, held until a control or acknowledge write.
    pub pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub synced: u64,
}

impl Default for VrcIrq {
    fn default() -> Self {
        Self::new()
    }
}

impl VrcIrq {
    /// Power-on state: not counting.
    pub fn new() -> Self {
        Self {
            latch: 0,
            counter: 0,
            prescaler: PRESCALER_PERIOD,
            enabled: false,
            enable_after_ack: false,
            cycle_mode: false,
            pending: false,
            synced: 0,
        }
    }

    /// Is the state one that the counter can be in (after deserializing)?
    pub fn is_consistent(&self) -> bool {
        (1..=PRESCALER_PERIOD).contains(&self.prescaler)
    }

    /// Latch register write.
    pub fn write_latch(&mut self, value: u8) {
        self.latch = value;
    }

    /// Control register write.
    pub fn write_control(&mut self, value: u8) {
        self.enable_after_ack = value & 1 != 0;
        self.enabled = value & 2 != 0;
        self.cycle_mode = value & 4 != 0;
        self.pending = false;
        self.prescaler = PRESCALER_PERIOD;
        if self.enabled {
            self.counter = self.latch;
        }
    }

    /// Acknowledge register write.
    pub fn acknowledge(&mut self) {
        self.pending = false;
        self.enabled = self.enable_after_ack;
    }

    /// The control register's bits as last written, with E as it is now.
    pub fn control(&self) -> u8 {
        u8::from(self.enable_after_ack) | u8::from(self.enabled) << 1 | u8::from(self.cycle_mode) << 2
    }

    /// Clock the counter for every CPU cycle before `cycles`.
    #[inline]
    pub fn run(&mut self, cycles: u64) {
        let Some(n) = cycles.checked_sub(self.synced).filter(|&n| n > 0) else { return };
        self.synced = cycles;
        if !self.enabled {
            return;
        }
        let clocks = if self.cycle_mode {
            n
        } else {
            // The prescaler reaches 0 or below after p, p + 341, ... of its losses.
            let (p, loss) = (u64::from(self.prescaler), PRESCALER_STEP * n);
            if loss < p {
                self.prescaler = (p - loss) as u16;
                return;
            }
            let k = (loss - p) / u64::from(PRESCALER_PERIOD) + 1;
            self.prescaler = (p + k * u64::from(PRESCALER_PERIOD) - loss) as u16;
            k
        };
        // The clock that finds $FF is the (256 - counter)th.
        let to_irq = 256 - u64::from(self.counter);
        if clocks < to_irq {
            self.counter += clocks as u8;
        } else {
            self.pending = true;
            let period = 256 - u64::from(self.latch);
            self.counter = self.latch + ((clocks - to_irq) % period) as u8;
        }
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if it
    /// is not asserted already and the counter is running.
    pub fn irq_cycle(&self) -> Option<u64> {
        if !self.enabled || self.pending {
            return None;
        }
        let clocks = 256 - u64::from(self.counter);
        let cycles = if self.cycle_mode {
            clocks
        } else {
            // The cycle whose loss takes the prescaler to its last clock's threshold.
            (u64::from(self.prescaler) + (clocks - 1) * u64::from(PRESCALER_PERIOD)).div_ceil(PRESCALER_STEP)
        };
        Some(self.synced + cycles)
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn at(&self, cycles: u64) -> Self {
        let mut irq = *self;
        irq.run(cycles);
        irq
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One CPU cycle, as the hardware does it.
    fn clock(irq: &mut VrcIrq) {
        if irq.enabled {
            let tick = if irq.cycle_mode {
                true
            } else if irq.prescaler <= 3 {
                irq.prescaler = irq.prescaler + PRESCALER_PERIOD - 3;
                true
            } else {
                irq.prescaler -= 3;
                false
            };
            if tick {
                if irq.counter == 0xFF {
                    irq.counter = irq.latch;
                    irq.pending = true;
                } else {
                    irq.counter += 1;
                }
            }
        }
        irq.synced += 1;
    }

    #[test]
    fn prescaler_divides_by_114_114_113() {
        // Latch $FF: every clock of the counter asserts the IRQ.
        let mut irq = VrcIrq::new();
        irq.write_latch(0xFF);
        irq.write_control(0x02);
        let mut clocks = Vec::new();
        for cycle in 1..=800 {
            clock(&mut irq);
            if irq.pending {
                clocks.push(cycle);
                irq.pending = false;
            }
        }
        assert_eq!(clocks, [114, 228, 341, 455, 569, 682, 796]);
        // A control write starts the sequence again; an acknowledgement does not.
        let mut irq = VrcIrq::new();
        irq.write_latch(0xFE);
        irq.write_control(0x03);
        for _ in 0..200 {
            clock(&mut irq);
        }
        assert_eq!((irq.counter, irq.prescaler), (0xFF, 341 + 341 - 3 * 200));
        irq.acknowledge();
        assert_eq!((irq.counter, irq.prescaler, irq.enabled), (0xFF, 82, true));
        irq.write_control(0x02);
        assert_eq!((irq.counter, irq.prescaler), (0xFE, 341));
        assert_eq!(irq.irq_cycle(), Some(irq.synced + 228));
        // In cycle mode, the counter counts the cycles.
        irq.write_control(0x06);
        assert_eq!(irq.irq_cycle(), Some(irq.synced + 2));
    }

    #[test]
    fn lazy_counting_matches_cycle_by_cycle() {
        let mut seed = 0x0F00_D1E5u32;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut irqs = 0;
        for round in 0..200 {
            let (mut lazy, mut slow) = (VrcIrq::new(), VrcIrq::new());
            for _ in 0..200 {
                let n = u64::from(rand() % [3, 40, 400, 3000][(rand() % 4) as usize]);
                let target = slow.synced + n;
                // The forecast holds while nothing is written.
                let forecast = lazy.irq_cycle();
                while slow.synced < target {
                    let was = slow.pending;
                    clock(&mut slow);
                    if slow.pending && !was {
                        assert_eq!(forecast, Some(slow.synced), "round {round}: IRQ forecast");
                        irqs += 1;
                    }
                }
                if let Some(f) = forecast {
                    assert!(f > target || slow.pending, "round {round}: IRQ forecast at {f} missed");
                }
                lazy.run(target);
                assert_eq!(lazy, slow, "round {round}");
                let (op, v) = (rand() % 4, rand() as u8);
                for irq in [&mut lazy, &mut slow] {
                    match op {
                        0 => irq.write_latch(v),
                        1 => irq.write_control(v),
                        2 => irq.acknowledge(),
                        _ => {}
                    }
                }
            }
        }
        assert!(irqs > 1000, "only {irqs} IRQs");
    }
}
