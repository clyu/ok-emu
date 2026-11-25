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

/// Where the screenshots of every ROM go: `<data>/screenshots`.
pub fn screenshot_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("screenshots")
}

/// Screenshot of a ROM taken at `stamp` (`YYYYMMDD-HHMMSS`, local time):
/// `<data>/screenshots/<rom name>-<stamp>.png`. Of several in the same second, the `n`th
/// (counting from 1) is `<rom name>-<stamp>-<n>.png`.
pub fn screenshot_path(data_dir: &Path, rom_name: &str, stamp: &str, n: u32) -> PathBuf {
    let name = if n <= 1 { format!("{rom_name}-{stamp}.png") } else { format!("{rom_name}-{stamp}-{n}.png") };
    screenshot_dir(data_dir).join(name)
}

/// The local time now as `YYYYMMDD-HHMMSS`, for the names of files. If the system has no local
/// time to give, the seconds since 1970 stand in for it.
pub fn local_stamp() -> String {
    // SAFETY: `time` may be given a null pointer, and `localtime_r` only writes the `tm` it
    // is given, which is zeroed (a valid value of the all-integer struct) and then its own.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        (!libc::localtime_r(&now, &mut tm).is_null()).then_some(tm)
    };
    match tm {
        Some(tm) => format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        ),
        None => {
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            secs.to_string()
        }
    }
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
    fn screenshots_are_named_after_the_rom_and_the_time() {
        let shot = |n| screenshot_path(Path::new("data"), "Zelda no Densetsu (Japan)", "20261125-143502", n);
        assert_eq!(shot(1), Path::new("data/screenshots/Zelda no Densetsu (Japan)-20261125-143502.png"));
        assert_eq!(shot(2), Path::new("data/screenshots/Zelda no Densetsu (Japan)-20261125-143502-2.png"));
    }

    #[test]
    fn the_stamp_is_a_date_and_a_time() {
        let stamp = local_stamp();
        let shape: Vec<bool> = stamp.chars().map(|c| c.is_ascii_digit()).collect();
        let mut want = vec![true; 8];
        want.push(false);
        want.extend([true; 6]);
        assert_eq!(shape, want, "{stamp} is not YYYYMMDD-HHMMSS");
        assert_eq!(stamp.as_bytes()[8], b'-');
        let month: u32 = stamp[4..6].parse().unwrap();
        let day: u32 = stamp[6..8].parse().unwrap();
        let hour: u32 = stamp[9..11].parse().unwrap();
        assert!((1..=12).contains(&month) && (1..=31).contains(&day) && hour < 24, "{stamp}");
    }

    #[test]
    fn battery_save_is_named_after_the_rom() {
        let sav = |rom: &str| battery_path(Path::new(rom));
        assert_eq!(sav("roms/Zelda no Densetsu (Japan).nes"), Path::new("roms/Zelda no Densetsu (Japan).sav"));
        assert_eq!(sav("v1.0/game"), Path::new("v1.0/game.sav"));
        assert_eq!(sav("game.sav"), Path::new("game.sav.sav"), "never the ROM itself");
    }
}
