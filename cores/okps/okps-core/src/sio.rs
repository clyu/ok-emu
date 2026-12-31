//! The two serial interfaces: that of the controllers and memory cards, and that of the link
//! cable, which nothing is plugged into.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::memcard::MemoryCard;
use crate::pad::{Pad, PadKind};
use crate::sched::{Event, Irq, Line, NEVER, Scheduler};

/// Bits of the control register.
mod control {
    pub const TX_ENABLE: u16 = 1 << 0;
    pub const SELECT: u16 = 1 << 1;
    pub const RX_ENABLE: u16 = 1 << 2;
    pub const ACKNOWLEDGE: u16 = 1 << 4;
    pub const RESET: u16 = 1 << 6;
    pub const TX_IRQ: u16 = 1 << 10;
    pub const RX_IRQ: u16 = 1 << 11;
    pub const DSR_IRQ: u16 = 1 << 12;
    pub const PORT: u16 = 1 << 13;
}

/// Cycles for which a device holds its line for an acknowledgement.
const ACK_LENGTH: u64 = 100;

/// Who listens to the bytes that are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Listener {
    /// All, for the address.
    #[default]
    All,
    Pad,
    Card,
    /// The device with the address that came is not there, or it has had enough.
    Nobody,
}

/// The interface of the controllers and memory cards (SIO0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controllers {
    pub pads: [Pad; 2],
    pub cards: [Option<MemoryCard>; 2],
    mode: u16,
    control: u16,
    baud: u16,
    received: VecDeque<u8>,
    /// The byte that waits to be sent, and the one that is being sent.
    waiting: Option<u8>,
    sending: Option<u8>,
    listener: Listener,
    irq: bool,
    /// When the byte is sent, and between which cycles the device acknowledges it.
    sent: u64,
    ack: (u64, u64),
    /// The console looked at a controller since this was cleared.
    pub polled: bool,
}

impl Controllers {
    pub fn new(pads: [Pad; 2], cards: [Option<MemoryCard>; 2]) -> Self {
        Self {
            pads,
            cards,
            mode: 0,
            control: 0,
            baud: 0,
            received: VecDeque::new(),
            waiting: None,
            sending: None,
            listener: Listener::All,
            irq: false,
            sent: NEVER,
            ack: (NEVER, NEVER),
            polled: false,
        }
    }

    fn port(&self) -> usize {
        usize::from(self.control & control::PORT != 0)
    }

    fn acknowledged(&self, now: u64) -> bool {
        (self.ack.0..self.ack.1).contains(&now)
    }

    pub fn status(&self, now: u64) -> u32 {
        u32::from(self.waiting.is_none())
            | u32::from(!self.received.is_empty()) << 1
            | u32::from(self.waiting.is_none() && self.sending.is_none()) << 2
            | u32::from(self.acknowledged(now)) << 7
            | u32::from(self.irq) << 9
    }

    /// When [`Controllers::status`] may give something else than at `now`, unless an event or a store comes
    /// before: one does where an acknowledgement begins.
    pub fn steady_until(&self, now: u64) -> u64 {
        if self.acknowledged(now) { self.ack.1 } else { NEVER }
    }

    /// Reads a byte of what came in; `more` bytes after it are seen too.
    pub fn read_data(&mut self) -> u32 {
        let v = self.peek_data();
        self.received.pop_front();
        v
    }

    pub fn peek_data(&self) -> u32 {
        let last = self.received.back().copied().unwrap_or(0xFF);
        let byte = |i| self.received.get(i).copied().unwrap_or(last);
        u32::from_le_bytes(std::array::from_fn(byte))
    }

    pub fn mode(&self) -> u16 {
        self.mode
    }

    pub fn control(&self) -> u16 {
        self.control
    }

    pub fn baud(&self) -> u16 {
        self.baud
    }

    pub fn write_data(&mut self, v: u8, now: u64, irq: &mut Irq, sched: &mut Scheduler) {
        self.waiting = Some(v);
        self.go_on(now, irq, sched);
    }

    pub fn write_mode(&mut self, v: u16) {
        self.mode = v & 0x013F;
    }

    pub fn write_baud(&mut self, v: u16) {
        self.baud = v;
    }

    pub fn write_control(&mut self, v: u16, now: u64, irq: &mut Irq, sched: &mut Scheduler) {
        if v & control::RESET != 0 {
            (self.mode, self.control, self.baud) = (0, 0, 0);
            self.received.clear();
            (self.waiting, self.sending, self.irq) = (None, None, false);
            (self.sent, self.ack) = (NEVER, (NEVER, NEVER));
            self.deselect();
            sched.set(Event::Sio, NEVER);
            return;
        }
        if (v ^ self.control) & (control::SELECT | control::PORT) != 0 || v & control::SELECT == 0 {
            self.deselect();
        }
        self.control = v & !(control::ACKNOWLEDGE | control::RESET) & 0x3FFF;
        if v & control::ACKNOWLEDGE != 0 {
            self.irq = false;
        }
        self.go_on(now, irq, sched);
    }

    /// Reads the controller in `port` at once, as the BIOS does with the interface's registers:
    /// its ID and what it says, while it is sent `motors`.
    pub fn poll(&mut self, port: usize, motors: [u8; 2]) -> Option<Vec<u8>> {
        self.polled = true;
        let pad = &mut self.pads[port];
        if pad.kind == PadKind::None {
            return None;
        }
        pad.deselect();
        let mut state = vec![pad.exchange(0x42).0];
        pad.exchange(0);
        for v in motors.into_iter().chain([0; 30]) {
            let (reply, ack) = pad.exchange(v);
            state.push(reply);
            if ack.is_none() {
                break;
            }
        }
        pad.deselect();
        Some(state)
    }

    fn deselect(&mut self) {
        self.listener = Listener::All;
        for pad in &mut self.pads {
            pad.deselect();
        }
        for card in self.cards.iter_mut().flatten() {
            card.deselect();
        }
    }

    /// Cycles that a byte takes.
    fn byte_time(&self) -> u64 {
        let factor = [1, 1, 16, 64][usize::from(self.mode & 3)];
        8 * ((u64::from(self.baud) * factor) & !1).max(1)
    }

    /// Starts to send what waits, requests an interrupt if there is reason to, and sets when
    /// something happens next.
    fn go_on(&mut self, now: u64, irq: &mut Irq, sched: &mut Scheduler) {
        if self.sending.is_none()
            && self.control & control::TX_ENABLE != 0
            && let Some(v) = self.waiting.take()
        {
            self.sending = Some(v);
            self.sent = now + self.byte_time();
        }
        let level = 1 << (self.control >> 8 & 3);
        let reason = self.control & control::TX_IRQ != 0 && self.waiting.is_none()
            || self.control & control::RX_IRQ != 0 && self.received.len() >= level
            || self.control & control::DSR_IRQ != 0 && self.acknowledged(now);
        if reason && !self.irq {
            self.irq = true;
            irq.raise(Line::Controllers);
        }
        let ack = if now < self.ack.0 { self.ack.0 } else { NEVER };
        sched.set(Event::Sio, self.sent.min(ack));
    }

    /// A byte is sent, or a device acknowledges one, at `now`, which may lie behind the processor's
    /// time.
    pub fn event(&mut self, now: u64, irq: &mut Irq, sched: &mut Scheduler) {
        if now >= self.sent {
            self.sent = NEVER;
            if let Some(v) = self.sending.take() {
                let (reply, ack) = if self.control & control::SELECT != 0 { self.exchange(v) } else { (0xFF, None) };
                if self.control & (control::SELECT | control::RX_ENABLE) != 0 {
                    if self.received.len() == 8 {
                        self.received.pop_back();
                    }
                    self.received.push_back(reply);
                    self.control &= !control::RX_ENABLE;
                }
                if let Some(delay) = ack {
                    let from = now + u64::from(delay);
                    self.ack = (from, from + ACK_LENGTH);
                }
            }
        }
        self.go_on(now, irq, sched);
    }

    /// A byte goes to the devices of the port: the one that comes back, and the cycles until it is
    /// acknowledged.
    fn exchange(&mut self, v: u8) -> (u8, Option<u32>) {
        let port = self.port();
        let (pad, card) = (&mut self.pads[port], &mut self.cards[port]);
        let reply = match (self.listener, card) {
            (Listener::All, card) => {
                self.listener = match v {
                    0x01 => {
                        self.polled = true;
                        if pad.kind == crate::pad::PadKind::None { Listener::Nobody } else { Listener::Pad }
                    }
                    0x81 if card.is_some() => Listener::Card,
                    _ => Listener::Nobody,
                };
                return (0xFF, (self.listener != Listener::Nobody).then_some(420));
            }
            (Listener::Pad, _) => pad.exchange(v),
            (Listener::Card, Some(card)) => card.exchange(v),
            _ => (0xFF, None),
        };
        if reply.1.is_none() {
            self.listener = Listener::Nobody;
        }
        reply
    }
}

/// The interface of the link cable (SIO1), with nothing at its other end: what is written is
/// gone.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Link {
    pub mode: u16,
    pub control: u16,
    pub unknown: u16,
    pub baud: u16,
}

impl Link {
    /// The status: ready to send, and nothing received.
    pub fn status(&self) -> u32 {
        5
    }

    pub fn write_control(&mut self, v: u16) {
        if v & control::RESET != 0 {
            *self = Self::default();
        } else {
            self.control = v & !(control::ACKNOWLEDGE | control::RESET) & 0x1FFF;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pad::PadKind;
    use crate::system::{PlayStation, Setup};

    #[test]
    fn a_pad_is_read_byte_by_byte() {
        let pads = [PadKind::Digital, PadKind::None].map(Pad::new);
        let mut sio = Controllers::new(pads, [None, None]);
        let (mut irq, mut sched) = (Irq::default(), Scheduler::default());
        let mut now = 0;
        sio.write_baud(0x88);
        sio.write_mode(0xD);
        let mut read = |sio: &mut Controllers, port: u16| {
            sio.write_control(0x1003 | port, now, &mut irq, &mut sched);
            let mut out = Vec::new();
            for v in [1, 0x42, 0, 0, 0] {
                irq.status = 0;
                sio.write_data(v, now, &mut irq, &mut sched);
                assert_eq!(sio.status(now) & 5, 1);
                now = sched.deadline();
                assert!(sched.take(Event::Sio, now));
                sio.event(now, &mut irq, &mut sched);
                assert_eq!(sio.status(now) & 6, 6);
                out.push(sio.read_data() as u8);
                assert_eq!(irq.status, 0);
                if sched.deadline() == NEVER {
                    break;
                }
                now = sched.deadline();
                sio.event(now, &mut irq, &mut sched);
                assert_eq!((irq.status, sio.status(now) >> 7 & 5), (1 << 7, 5));
                now += 200;
                sio.write_control(0x1013 | port, now, &mut irq, &mut sched);
            }
            sio.write_control(0, now, &mut irq, &mut sched);
            out
        };
        assert_eq!(read(&mut sio, 0), [0xFF, 0x41, 0x5A, 0xFF, 0xFF]);
        assert_eq!(read(&mut sio, 0x2000), [0xFF]);
    }

    #[test]
    fn an_acknowledgement_while_the_processor_stands_still_requests_its_interrupt() {
        let mut board = PlayStation::new(Setup::default()).unwrap().bus;
        board.controllers.pads = [PadKind::Digital, PadKind::None].map(Pad::new);
        let (irq, sched) = (&mut board.irq, &mut board.sched);
        board.controllers.write_baud(0x88);
        board.controllers.write_mode(0xD);
        board.controllers.write_control(0x1003, board.clock, irq, sched);
        board.controllers.write_data(1, board.clock, irq, sched);
        let sent = board.sched.time(Event::Sio);
        // Two DMA transfers: the byte is sent during one, and acknowledged during the other.
        board.clock = sent + 200;
        board.events();
        let ack = board.sched.time(Event::Sio);
        assert_eq!((ack - sent, board.irq.status & 1 << 7), (420, 0));
        board.clock = ack + ACK_LENGTH + 400;
        board.events();
        assert_eq!(board.irq.status & 1 << 7, 1 << 7);
        assert_eq!(board.controllers.status(board.clock) >> 7 & 5, 4, "it is over, and the interrupt is there");
    }
}
