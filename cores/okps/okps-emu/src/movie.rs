//! OK-PS's input movies (`ok_run::movie` describes the file): the record of a frame is what is held
//! on the controllers of ports 1 and 2, seven bytes each (the buttons, `okps_core::pad::button`, in
//! three little-endian bytes, and the sticks), the [`FrameCommand`] byte, and a byte for the drive's
//! lid: 0 for nothing, 1 opens it, 2 closes it over the next disc, and from 3 on, disc n - 3 goes
//! in. The BIOS, its font, the kinds of controllers and the console's region are not in it: a movie
//! made with other than the default ones plays back with the same options.

use ok_api::FrameCommand;
use okps_core::pad::PadInput;

use crate::Emulator;
use crate::machine::{DriveEvent, Pads};

/// The first 8 bytes of a movie file.
pub const MAGIC: &[u8; 8] = b"OKPSMOVI";
pub const VERSION: u32 = 1;

/// The input of one frame: the controllers, a reset or power cycle, what is done to the drive.
pub type FrameInput = ok_api::FrameInput<Pads, DriveEvent>;
/// A movie read from a file.
pub type Movie = ok_run::movie::Movie<Emulator>;

const RECORD: usize = 16;

/// Appends the record of a frame.
pub(crate) fn encode_frame(frame: &FrameInput, out: &mut Vec<u8>) {
    for pad in frame.input.0 {
        out.extend_from_slice(&pad.buttons.to_le_bytes()[..3]);
        out.extend_from_slice(&pad.sticks);
    }
    out.push(match frame.command {
        FrameCommand::None => 0,
        FrameCommand::Reset => 1,
        FrameCommand::PowerCycle => 2,
    });
    out.push(match frame.event {
        None => 0,
        Some(DriveEvent::Open) => 1,
        Some(DriveEvent::Next) => 2,
        Some(DriveEvent::Insert(n)) => 3 + n,
    });
}

/// The record at the start of `data` and its length; `None` if `data` ends within it.
pub(crate) fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput, usize)>, String> {
    let Some(record) = data.first_chunk::<RECORD>() else { return Ok(None) };
    let pad = |at: usize| {
        let b = &record[at..][..7];
        PadInput { buttons: u32::from_le_bytes([b[0], b[1], b[2], 0]), sticks: [b[3], b[4], b[5], b[6]] }
    };
    let command = match record[14] {
        0 => FrameCommand::None,
        1 => FrameCommand::Reset,
        2 => FrameCommand::PowerCycle,
        command => return Err(format!("corrupt movie: unknown frame command {command}")),
    };
    let event = match record[15] {
        0 => None,
        1 => Some(DriveEvent::Open),
        2 => Some(DriveEvent::Next),
        n => Some(DriveEvent::Insert(n - 3)),
    };
    Ok(Some((FrameInput { input: Pads([pad(0), pad(7)]), command, event }, RECORD)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_read_back_as_written() {
        let pad = |buttons, sticks| PadInput { buttons, sticks };
        let input = Pads([pad(0x1_4008, [1, 2, 3, 4]), pad(0x8000, [0x80; 4])]);
        let frames = [
            FrameInput { input, command: FrameCommand::None, event: Some(DriveEvent::Insert(1)) },
            FrameInput { input: Pads::default(), command: FrameCommand::Reset, event: None },
            FrameInput { input, command: FrameCommand::PowerCycle, event: Some(DriveEvent::Open) },
            FrameInput { input, command: FrameCommand::None, event: Some(DriveEvent::Next) },
        ];
        let mut data = Vec::new();
        for f in &frames {
            encode_frame(f, &mut data);
        }
        for (f, record) in frames.iter().zip(data.chunks(RECORD)) {
            assert_eq!(decode_frame(record), Ok(Some((*f, RECORD))));
        }
        assert_eq!(decode_frame(&data[..RECORD - 1]), Ok(None), "a record cut short");
        data[14] = 7;
        assert!(decode_frame(&data).is_err());
    }
}
