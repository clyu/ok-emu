//! Sessions as the command line asks for them.

use std::path::{Path, PathBuf};

use anyhow::Context;
use ok_api::Machine;

use crate::Session;

/// An input movie to record or play from the start (`--record` / `--play`).
#[derive(Debug, Clone)]
pub enum MovieStart {
    Record(PathBuf),
    Play(PathBuf),
}

/// A session that keeps the user's data in `data_dir`, with the ROM (and command-line
/// cheats) loaded, if one was given, recording or playing `movie`.
pub fn open_session<M: Machine>(
    rom: Option<&Path>,
    config: M::Config,
    data_dir: &Path,
    cheats: &[String],
    movie: Option<&MovieStart>,
) -> anyhow::Result<Session<M>> {
    let mut session = Session::new(config, Some(data_dir.to_owned()));
    if let Some(rom) = rom {
        session.load_rom(rom)?;
        add_cheats(&mut session, cheats)?;
    } else if !cheats.is_empty() {
        anyhow::bail!("--cheat needs a ROM");
    }
    start_movie(&mut session, movie)?;
    Ok(session)
}

/// Enable the cheats given on the command line.
pub fn add_cheats<M: Machine>(session: &mut Session<M>, cheats: &[String]) -> anyhow::Result<()> {
    for code in cheats {
        session.machine()?.add_cheat(code).with_context(|| format!("bad cheat '{code}'"))?;
    }
    Ok(())
}

/// Start recording or playing a movie given on the command line.
pub fn start_movie<M: Machine>(session: &mut Session<M>, movie: Option<&MovieStart>) -> anyhow::Result<()> {
    match movie {
        None => {}
        Some(_) if session.machine.is_none() => anyhow::bail!("--record and --play need a ROM"),
        Some(MovieStart::Record(path)) => session.start_recording(path)?,
        Some(MovieStart::Play(path)) => {
            let p = session.start_playback(path)?;
            if !p.cheats_match {
                tracing::warn!(
                    "{} was recorded with the cheats {:?}; other cheats can make it play differently",
                    path.display(),
                    p.header.cheats
                );
            }
        }
    }
    Ok(())
}
