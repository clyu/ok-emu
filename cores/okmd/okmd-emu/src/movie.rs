//! OK-MD's input movies (`ok_run::movie` describes the file): the record of a frame is the buttons
//! of controllers 1 and 2, a little-endian word each (`okmd_core::io::buttons`), and the
//! [`FrameCommand`] byte. The kinds of controllers and the console's region are not in it: a movie
//! made with other than the default ones plays back with the same options.

use ok_api::FrameCommand;

use crate::Emulator;
use crate::machine::NoEvent;

/// The first 8 bytes of a movie file.
pub const MAGIC: &[u8; 8] = b"OKMDMOVI";
pub const VERSION: u32 = 1;

/// The input of one frame: the buttons of the two controllers, a reset or power cycle.
pub type FrameInput = ok_api::FrameInput<[u16; 2], NoEvent>;
/// A movie read from a file.
pub type Movie = ok_run::movie::Movie<Emulator>;

/// Append the record of a frame.
pub(crate) fn encode_frame(frame: &FrameInput, out: &mut Vec<u8>) {
    for buttons in frame.input {
        out.extend_from_slice(&buttons.to_le_bytes());
    }
    out.push(match frame.command {
        FrameCommand::None => 0,
        FrameCommand::Reset => 1,
        FrameCommand::PowerCycle => 2,
    });
}

/// The record at the start of `data` and its length; `None` if `data` ends within it.
pub(crate) fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput, usize)>, String> {
    let Some(&[a0, a1, b0, b1, command]) = data.first_chunk::<5>() else { return Ok(None) };
    let input = [u16::from_le_bytes([a0, a1]), u16::from_le_bytes([b0, b1])];
    let command = match command {
        0 => FrameCommand::None,
        1 => FrameCommand::Reset,
        2 => FrameCommand::PowerCycle,
        _ => return Err(format!("corrupt movie: unknown frame command {command}")),
    };
    Ok(Some((FrameInput { input, command, event: None }, 5)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_read_back_as_written() {
        let frame = |input, command| FrameInput { input, command, event: None };
        let frames = [
            frame([0x0801, 0x0010], FrameCommand::None),
            frame([0, 0], FrameCommand::Reset),
            frame([0, 0x0FFF], FrameCommand::PowerCycle),
        ];
        let mut data = Vec::new();
        for f in &frames {
            encode_frame(f, &mut data);
        }
        for (f, record) in frames.iter().zip(data.chunks(5)) {
            assert_eq!(decode_frame(record), Ok(Some((*f, 5))));
        }
        assert_eq!(decode_frame(&data[..4]), Ok(None), "a record cut short");
        assert!(decode_frame(&[0, 0, 0, 0, 7]).is_err());
    }
}
