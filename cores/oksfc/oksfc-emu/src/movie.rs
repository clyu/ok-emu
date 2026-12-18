//! OK-SFC's input movies (`ok_run::movie` describes the file): the record of a frame is the
//! buttons of controllers 1 and 2, a little-endian word each (`oksfc_core::io::buttons`), and
//! the [`FrameCommand`] byte. With the Super Scope in port 2, the command byte has bit 7 set
//! and 3 bytes follow: its buttons (`oksfc_core::scope::buttons`) with bit 7 set if it aims at
//! the picture, then the dot and the line it aims at (0 if it does not).

use ok_api::FrameCommand;
use oksfc_core::scope::{ScopeInput, buttons};

use crate::Emulator;
use crate::machine::{NoEvent, SnesInput};

/// The first 8 bytes of a movie file.
pub const MAGIC: &[u8; 8] = b"OKSFCMOV";
pub const VERSION: u32 = 1;

/// The input of one frame: the buttons of the two controllers, a reset or power cycle.
pub type FrameInput = ok_api::FrameInput<SnesInput, NoEvent>;
/// A movie read from a file.
pub type Movie = ok_run::movie::Movie<Emulator>;

/// The command byte's flag of the Super Scope's bytes.
const SCOPE: u8 = 0x80;
/// The Super Scope's flag that it aims at the picture.
const AIMED: u8 = 0x80;
const SCOPE_BUTTONS: u8 = buttons::FIRE | buttons::CURSOR | buttons::TURBO | buttons::PAUSE;

/// Append the record of a frame.
pub(crate) fn encode_frame(frame: &FrameInput, out: &mut Vec<u8>) {
    out.extend_from_slice(&frame.input.pads[0].to_le_bytes());
    out.extend_from_slice(&frame.input.pads[1].to_le_bytes());
    let command = match frame.command {
        FrameCommand::None => 0,
        FrameCommand::Reset => 1,
        FrameCommand::PowerCycle => 2,
    };
    match frame.input.scope {
        None => out.push(command),
        Some(scope) => {
            let (aimed, (x, y)) = scope.aim.map_or((0, (0, 0)), |at| (AIMED, at));
            out.extend_from_slice(&[command | SCOPE, scope.buttons | aimed, x, y]);
        }
    }
}

/// The record at the start of `data` and its length; `None` if `data` ends within it.
pub(crate) fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput, usize)>, String> {
    let Some(&[p0, p1, p2, p3, command]) = data.first_chunk::<5>() else { return Ok(None) };
    let pads = [u16::from_le_bytes([p0, p1]), u16::from_le_bytes([p2, p3])];
    let (scope, command) = (command & SCOPE != 0, command);
    let command = match command & !SCOPE {
        0 => FrameCommand::None,
        1 => FrameCommand::Reset,
        2 => FrameCommand::PowerCycle,
        _ => return Err(format!("corrupt movie: unknown frame command {command}")),
    };
    let (scope, len) = if scope {
        let Some(&[held, x, y]) = data[5..].first_chunk::<3>() else { return Ok(None) };
        if held & !(SCOPE_BUTTONS | AIMED) != 0 {
            return Err(format!("corrupt movie: unknown Super Scope buttons {held:#04x}"));
        }
        let aim = (held & AIMED != 0).then_some((x, y));
        (Some(ScopeInput { aim, buttons: held & SCOPE_BUTTONS }), 8)
    } else {
        (None, 5)
    };
    Ok(Some((FrameInput { input: SnesInput { pads, scope }, command, event: None }, len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pads: [u16; 2], scope: Option<ScopeInput>, command: FrameCommand) -> FrameInput {
        FrameInput { input: SnesInput { pads, scope }, command, event: None }
    }

    #[test]
    fn frames_read_back_as_written() {
        let fire = buttons::FIRE | buttons::TURBO;
        let frames = [
            frame([0x8000, 0x0010], None, FrameCommand::None),
            frame([0, 0], None, FrameCommand::Reset),
            frame([0xFFF0, 0], Some(ScopeInput { aim: Some((255, 224)), buttons: fire }), FrameCommand::None),
            frame([0, 0], Some(ScopeInput { aim: None, buttons: buttons::CURSOR }), FrameCommand::PowerCycle),
            frame([0, 0], Some(ScopeInput::default()), FrameCommand::None),
            frame([0x0080, 0], None, FrameCommand::None),
        ];
        let mut data = Vec::new();
        for f in &frames {
            encode_frame(f, &mut data);
        }
        assert_eq!(data.len(), 3 * 5 + 3 * 8);
        let mut at = 0;
        for f in &frames {
            let (read, len) = decode_frame(&data[at..]).unwrap().unwrap();
            assert_eq!(&read, f);
            at += len;
        }
        assert_eq!(at, data.len());
        assert_eq!(decode_frame(&data[..4]), Ok(None), "a record cut short");
        assert_eq!(decode_frame(&data[10..17]), Ok(None), "the Super Scope's bytes cut short");
        assert!(decode_frame(&[0, 0, 0, 0, 7]).is_err());
        assert!(decode_frame(&[0, 0, 0, 0, 0x83]).is_err());
        assert!(decode_frame(&[0, 0, 0, 0, 0x80, 0x10, 0, 0]).is_err(), "an unknown Super Scope button");
    }
}
