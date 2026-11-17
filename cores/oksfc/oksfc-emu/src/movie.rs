//! OK-SFC's input movies (`ok_run::movie` describes the file): the record of a frame is the
//! buttons of controllers 1 and 2, a little-endian word each (`oksfc_core::io::buttons`), and
//! the [`FrameCommand`] byte.

use ok_api::FrameCommand;

use crate::Emulator;
use crate::machine::NoEvent;

/// The first 8 bytes of a movie file.
pub const MAGIC: &[u8; 8] = b"OKSFCMOV";
pub const VERSION: u32 = 1;

/// The input of one frame: the buttons of the two controllers, a reset or power cycle.
pub type FrameInput = ok_api::FrameInput<[u16; 2], NoEvent>;
/// A movie read from a file.
pub type Movie = ok_run::movie::Movie<Emulator>;

/// Append the record of a frame.
pub(crate) fn encode_frame(frame: &FrameInput, out: &mut Vec<u8>) {
    out.extend_from_slice(&frame.input[0].to_le_bytes());
    out.extend_from_slice(&frame.input[1].to_le_bytes());
    out.push(match frame.command {
        FrameCommand::None => 0,
        FrameCommand::Reset => 1,
        FrameCommand::PowerCycle => 2,
    });
}

/// The record at the start of `data` and its length; `None` if `data` ends within it.
pub(crate) fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput, usize)>, String> {
    let Some(&[p0, p1, p2, p3, command]) = data.first_chunk::<5>() else { return Ok(None) };
    let command = match command {
        0 => FrameCommand::None,
        1 => FrameCommand::Reset,
        2 => FrameCommand::PowerCycle,
        _ => return Err(format!("corrupt movie: unknown frame command {command}")),
    };
    let input = [u16::from_le_bytes([p0, p1]), u16::from_le_bytes([p2, p3])];
    Ok(Some((FrameInput { input, command, event: None }, 5)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_read_back_as_written() {
        let frames = [
            FrameInput { input: [0x8000, 0x0010], command: FrameCommand::None, event: None },
            FrameInput { input: [0, 0], command: FrameCommand::Reset, event: None },
            FrameInput { input: [0xFFF0, 0], command: FrameCommand::PowerCycle, event: None },
        ];
        let mut data = Vec::new();
        for f in &frames {
            encode_frame(f, &mut data);
        }
        let mut at = 0;
        for f in &frames {
            let (read, len) = decode_frame(&data[at..]).unwrap().unwrap();
            assert_eq!(&read, f);
            at += len;
        }
        assert_eq!(at, data.len());
        assert_eq!(decode_frame(&data[..4]), Ok(None), "a record cut short");
        assert!(decode_frame(&[0, 0, 0, 0, 7]).is_err());
    }
}
