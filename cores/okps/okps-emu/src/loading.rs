//! What a file on the command line becomes: the discs or the program of a console, and its BIOS.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ok_disc::Disc;
use okps_core::bios::Font;
use okps_core::bus::ROM_SIZE;
use okps_core::cdrom::{DATA_MODE, Region};
use okps_core::exe::Exe;
use okps_core::memcard::MemoryCard;
use okps_core::system::Setup;

use crate::{Bios, Config, EmuError};

/// What the start of a program's file is.
const PROGRAM: &[u8] = b"PS-X EXE";

fn invalid(path: &Path, e: &dyn std::fmt::Display) -> EmuError {
    EmuError::Invalid(format!("cannot load {}: {e}", path.display()))
}

/// The files that a playlist names, a line each.
fn playlist(path: &Path) -> Result<Vec<PathBuf>, EmuError> {
    let text = std::fs::read(path).map_err(|e| invalid(path, &e))?;
    let text = String::from_utf8_lossy(&text).into_owned();
    let lines = text.trim_start_matches('\u{FEFF}').lines().map(str::trim);
    // Some name a label or a savestate after the file.
    let files = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    let files: Vec<PathBuf> =
        files.map(|line| path.with_file_name(line.split('|').next().unwrap_or(line).replace('\\', "/"))).collect();
    if files.is_empty() { Err(invalid(path, &"it names no discs")) } else { Ok(files) }
}

/// The bytes of the file `path`, if it has this many.
fn read_sized(path: &Path, size: usize) -> Option<Vec<u8>> {
    let is_size = std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == size as u64);
    is_size.then(|| std::fs::read(path).ok())?
}

/// The BIOS in the file `path`, if that is one.
fn bios(path: &Path) -> Option<Box<[u8; ROM_SIZE]>> {
    let rom: Box<[u8; ROM_SIZE]> = read_sized(path, ROM_SIZE)?.into_boxed_slice().try_into().ok()?;
    // What the first instructions of all of them lead past.
    rom[..0x200].windows(4).any(|w| w == b"Sony").then_some(rom)
}

/// The characters in the file `path`, if that is a font of okps's replacement for the BIOS.
fn font(path: &Path) -> Option<Font> {
    Font::parse(&read_sized(path, Font::FILE_SIZE)?)
}

/// What `read` gives of the first file that it is something of: next to the file `path`, in `bios`
/// there, then in each of `dirs`.
fn find<T>(path: &Path, dirs: &[PathBuf], read: impl Fn(&Path) -> Option<T>) -> Option<(PathBuf, T)> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    [dir.to_owned(), dir.join("bios")].iter().chain(dirs).find_map(|dir| {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
        // The same one every time.
        files.sort();
        files.into_iter().find_map(|file| read(&file).map(|found| (file, found)))
    })
}

/// The BIOS of a console of `region`, by [`find`].
fn find_bios(path: &Path, dirs: &[PathBuf], region: Region) -> Option<(PathBuf, Box<[u8; ROM_SIZE]>)> {
    find(path, dirs, |file| bios(file).filter(|rom| Region::of_bios(&rom[..]) == region))
}

/// The parts of a console with what is in the file `path`: a program, a disc, a playlist of discs,
/// or a BIOS, which then runs with nothing in the drive.
pub fn setup(path: &Path, config: &Config) -> Result<Setup, EmuError> {
    let mut setup = Setup {
        skip_shell: config.fast_boot,
        pads: config.pads,
        cards: std::array::from_fn(|slot| (slot < config.cards).then(MemoryCard::formatted)),
        ..Setup::default()
    };
    let mut start = [0; 8];
    let mut file = std::fs::File::open(path).map_err(|e| invalid(path, &e))?;
    let is_program = std::io::Read::read_exact(&mut file, &mut start).is_ok() && start == *PROGRAM;
    let ends_in = |name: &str| path.extension().is_some_and(|e| e.eq_ignore_ascii_case(name));
    let alone = bios(path);
    let region = if is_program {
        let file = std::fs::read(path).map_err(|e| invalid(path, &e))?;
        setup.program = Some(Arc::new(Exe::parse(&file).map_err(|e| invalid(path, &e))?));
        Region::of_program(&file)
    } else if let Some(rom) = &alone {
        Some(Region::of_bios(&rom[..]))
    } else {
        if ["exe", "psexe", "ps-exe", "psx"].iter().any(|name| ends_in(name)) {
            return Err(invalid(path, &"it is no PlayStation program (it does not start with \"PS-X EXE\")"));
        }
        let files = if ends_in("m3u") { playlist(path)? } else { vec![path.to_owned()] };
        for file in files {
            setup.discs.push(Arc::new(Disc::open(&file, DATA_MODE).map_err(|e| EmuError::Invalid(e.to_string()))?));
        }
        setup.discs.first().and_then(|disc| Region::of(disc))
    };
    setup.region = config.region.or(region).unwrap_or_default();
    setup.bios = match &config.bios {
        _ if alone.is_some() => alone,
        Bios::Replacement => None,
        Bios::File(file) => {
            let rom = bios(file).ok_or_else(|| invalid(file, &"it is no dump of a PlayStation's BIOS (512 KiB)"))?;
            if config.region.is_none() && region.is_none() {
                setup.region = Region::of_bios(&rom[..]);
            }
            Some(rom)
        }
        Bios::Search => find_bios(path, &config.bios_dirs, setup.region).map(|(file, rom)| {
            tracing::info!("the BIOS is {}", file.display());
            rom
        }),
    };
    let characters = match &config.font {
        Some(file) => {
            let font = font(file).ok_or_else(|| invalid(file, &"it is no font that scripts/okps-font.py made"))?;
            Some((file.clone(), font))
        }
        None if setup.bios.is_none() => find(path, &config.bios_dirs, font),
        None => None,
    };
    if setup.bios.is_none() {
        let from =
            characters.as_ref().map_or("none: question marks".to_owned(), |(file, _)| file.display().to_string());
        tracing::info!("no dump of a BIOS: okps's replacement takes its place (font: {from})");
    }
    setup.font = characters.map(|(_, font)| font).unwrap_or_default();
    Ok(setup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists_name_files_next_to_them() {
        let dir = std::env::temp_dir().join(format!("okps-playlist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let list = dir.join("game.m3u");
        std::fs::write(&list, "# discs\r\ndisc 1.cue|first\r\n\r\nsub\\disc 2.cue\r\n").unwrap();
        assert_eq!(playlist(&list).unwrap(), [dir.join("disc 1.cue"), dir.join("sub/disc 2.cue")]);
        std::fs::write(&list, "#\n").unwrap();
        assert!(playlist(&list).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bios_is_found_by_what_it_is_and_its_region() {
        let dir = std::env::temp_dir().join(format!("okps-bios-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bios")).unwrap();
        for (name, version) in [("a.bin", "4.1 12/16/97 A"), ("b.bin", "4.1 12/16/97 E")] {
            let mut rom = vec![0; ROM_SIZE];
            rom[0x108..][..4].copy_from_slice(b"Sony");
            let text = format!("System ROM Version {version}\0Copyright");
            rom[0x7FF32..][..text.len()].copy_from_slice(text.as_bytes());
            std::fs::write(dir.join("bios").join(name), rom).unwrap();
        }
        std::fs::write(dir.join("other.bin"), vec![0; ROM_SIZE]).unwrap();
        std::fs::write(dir.join("bios/font.bin"), vec![0; Font::FILE_SIZE]).unwrap();
        let found = |region| find_bios(&dir.join("game.cue"), &[], region).map(|(path, _)| path);
        assert_eq!(found(Region::America), Some(dir.join("bios/a.bin")));
        assert_eq!(found(Region::Europe), Some(dir.join("bios/b.bin")));
        assert_eq!(found(Region::Japan), None);
        assert_eq!(find(&dir.join("game.cue"), &[], font), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn directories_are_searched_in_order() {
        let root = std::env::temp_dir().join(format!("okps-search-{}", std::process::id()));
        let dirs = ["game", "game/bios", "bios", "a"].map(|dir| root.join(dir));
        for dir in &dirs {
            std::fs::create_dir_all(dir).unwrap();
            for name in ["c.x", "b.x", "a.y"] {
                std::fs::write(dir.join(name), "").unwrap();
            }
        }
        let find = || find(&root.join("game/game.cue"), &dirs[2..], |file| (file.extension()? == "x").then_some(()));
        for dir in &dirs {
            for name in ["b.x", "c.x"] {
                assert_eq!(find(), Some((dir.join(name), ())));
                std::fs::remove_file(dir.join(name)).unwrap();
            }
        }
        assert_eq!(find(), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_replacement_draws_with_a_font_from_a_file() {
        let dir = std::env::temp_dir().join(format!("okps-font-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bios")).unwrap();
        let game = dir.join("game.exe");
        let mut program = vec![0; okps_core::exe::HEADER + 0x800];
        program[..8].copy_from_slice(PROGRAM);
        program[0x1C..][..4].copy_from_slice(&0x800u32.to_le_bytes());
        std::fs::write(&game, program).unwrap();
        let file = |fill| {
            let mut file = vec![fill; Font::FILE_SIZE];
            file[..12].copy_from_slice(b"OKPSFONT\x01\0\0\0");
            file
        };
        let font_of = |config: Config| setup(&game, &config).map(|setup| setup.font);
        assert_eq!(font_of(Config::default()).unwrap(), Font::default());
        std::fs::write(dir.join("bios/some.font"), file(1)).unwrap();
        assert_eq!(font_of(Config::default()).unwrap(), Font::parse(&file(1)).unwrap());
        std::fs::write(dir.join("other"), file(2)).unwrap();
        let named = |name| Config { font: Some(dir.join(name)), ..Config::default() };
        assert_eq!(font_of(named("other")).unwrap(), Font::parse(&file(2)).unwrap());
        assert!(font_of(named("game.exe")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
