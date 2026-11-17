//! Where a session keeps the files of a ROM: in the core's data directory, under the ROM's
//! id, and next to the ROM.

use std::path::{Path, PathBuf};

/// Save-state file of a ROM: `<data>/states/<id>.okst`.
pub fn state_path(data_dir: &Path, rom_id: &str) -> PathBuf {
    data_dir.join("states").join(format!("{rom_id}.okst"))
}

/// Cheat list of a ROM: `<data>/cheats/<id>.json`.
pub fn cheats_path(data_dir: &Path, rom_id: &str) -> PathBuf {
    data_dir.join("cheats").join(format!("{rom_id}.json"))
}

/// Default input movie of a ROM: `<data>/movies/<id>.okmv`.
pub fn movie_path(data_dir: &Path, rom_id: &str) -> PathBuf {
    data_dir.join("movies").join(format!("{rom_id}.okmv"))
}

/// Save file of a ROM's battery-backed memory: the ROM's path with the extension `.sav`, the
/// raw bytes, as cartridge dumpers and other programs keep them. A ROM that is itself named
/// `.sav` gets `.sav.sav` rather than being overwritten.
pub fn battery_path(rom: &Path) -> PathBuf {
    let sav = rom.with_extension("sav");
    if sav == rom {
        let mut name = rom.as_os_str().to_owned();
        name.push(".sav");
        return name.into();
    }
    sav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_save_is_named_after_the_rom() {
        let sav = |rom: &str| battery_path(Path::new(rom));
        assert_eq!(sav("roms/Zelda no Densetsu (Japan).nes"), Path::new("roms/Zelda no Densetsu (Japan).sav"));
        assert_eq!(sav("v1.0/game"), Path::new("v1.0/game.sav"));
        assert_eq!(sav("game.sav"), Path::new("game.sav.sav"), "never the ROM itself");
    }
}
