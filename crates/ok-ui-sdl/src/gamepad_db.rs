//! Gamepad mappings for controllers that SDL does not know.
//!
//! A joystick's mapping comes from the first of these sources that has one:
//!
//! 1. `SDL_GAMECONTROLLERCONFIG` or `SDL_GAMECONTROLLERCONFIG_FILE` (the user's own choice);
//! 2. SDL's built-in database and drivers such as HIDAPI;
//! 3. `gamecontrollerdb.txt` in ok-emu's configuration directory (the community
//!    SDL_GameControllerDB);
//! 4. a mapping SDL guesses from the Linux input driver. The guess takes the kernel's
//!    `BTN_SOUTH`/`BTN_EAST` codes as physical positions, but generic HID pads get those codes
//!    in HID button order, so it often swaps A and B (e.g. an 8BitDo Lite 2 over Bluetooth).
//!
//! SDL resolves 1 and 2 itself but ranks its guess with 2, so the backend checks each new
//! joystick: if SDL has no mapping or only a guess, the matching entry of ok-emu's database is
//! added, keyed to the device's exact GUID so that it replaces the guess. The database is
//! never loaded as a whole, because SDL ranks mappings added through its API above its
//! built-in ones and that would put 3 before 2.

use std::collections::HashSet;
use std::ffi::CStr;
use std::path::{Path, PathBuf};

use sdl3_sys::joystick::SDL_JoystickID;

use crate::sdl;

/// Where users get the community database.
const DB_URL: &str = "https://github.com/mdqinc/SDL_GameControllerDB";
const CONFIG_HINT: &CStr = c"SDL_GAMECONTROLLERCONFIG";
const CONFIG_FILE_HINT: &CStr = c"SDL_GAMECONTROLLERCONFIG_FILE";

/// Gamepad mapping sources besides SDL's built-in ones.
#[derive(Debug)]
pub struct GamepadDb {
    /// ok-emu's database, read whenever a joystick needs it (so a downloaded file works after
    /// reconnecting the controller).
    path: PathBuf,
    /// `SDL_GAMECONTROLLERCONFIG` as SDL loaded it at startup.
    config: Option<String>,
    /// `SDL_GAMECONTROLLERCONFIG_FILE` and its text (`None` if it cannot be read).
    config_file: Option<(String, Option<String>)>,
    /// GUIDs of the devices mapped from `path`.
    added: Vec<[u8; 16]>,
    /// Joysticks already checked.
    checked: HashSet<SDL_JoystickID>,
}

impl GamepadDb {
    /// Snapshot the user's mapping hints; call after SDL is initialized, which is when SDL
    /// loads them. ok-emu's database is `gamecontrollerdb.txt` in `config_dir`.
    pub fn new(config_dir: &Path) -> Self {
        let config_file = sdl::hint(CONFIG_FILE_HINT).map(|path| {
            let text = std::fs::read_to_string(&path).ok();
            (path, text)
        });
        Self {
            path: config_dir.join("gamecontrollerdb.txt"),
            config: sdl::hint(CONFIG_HINT),
            config_file,
            added: Vec::new(),
            checked: HashSet::new(),
        }
    }

    /// Check a newly connected joystick, on whichever of its `SDL_EVENT_JOYSTICK_ADDED` and
    /// `SDL_EVENT_GAMEPAD_ADDED` comes first (SDL sends `GAMEPAD_ADDED` first when it guesses
    /// a mapping for a hotplugged device). Unless the mapping comes from the user or from
    /// SDL's own database, use ok-emu's database (SDL then sends `SDL_EVENT_GAMEPAD_ADDED` or
    /// `SDL_EVENT_GAMEPAD_REMAPPED`), or warn that the joystick is unusable or guessed.
    pub fn check(&mut self, id: SDL_JoystickID) {
        // SDL never reuses instance ids, so the set needs no cleanup.
        if !self.checked.insert(id) {
            return;
        }
        let guid = sdl::joystick_guid(id);
        if guid == [0; 16] || self.added.contains(&guid) {
            return;
        }
        let current = sdl::gamepad_mapping(id);
        if current.as_deref().is_some_and(|m| self.user_source(m).is_some() || sdl_knows(&guid)) {
            return;
        }
        let mut reasons = Vec::new();
        if self.config.is_some() {
            reasons.push(format!("{} has no usable entry for it", hint_name(CONFIG_HINT)));
        }
        if let Some((path, text)) = &self.config_file {
            let problem = if text.is_some() { "has no usable entry for it" } else { "cannot be read" };
            reasons.push(format!("{} ({path}) {problem}", hint_name(CONFIG_FILE_HINT)));
        }
        match self.add_from_db(id, &guid, current.as_deref()) {
            Ok(()) => return,
            Err(reason) => reasons.push(reason),
        }
        let name = sdl::joystick_name(id);
        let (guid, reasons) = (guid_hex(&guid), reasons.join("; "));
        if current.is_some() {
            tracing::warn!(
                "gamepad \"{name}\" (GUID {guid}) uses a mapping SDL guessed from its input driver, so buttons \
                 may be swapped: {reasons}"
            );
        } else {
            tracing::warn!("joystick \"{name}\" (GUID {guid}) has no gamepad mapping and is ignored: {reasons}");
        }
    }

    /// Map joystick `id` from ok-emu's database, replacing SDL's mapping `before` (a guess).
    fn add_from_db(&mut self, id: SDL_JoystickID, guid: &[u8; 16], before: Option<&str>) -> Result<(), String> {
        let path = self.path.display();
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "{path} does not exist; download gamecontrollerdb.txt from {DB_URL} to that path and \
                     reconnect the controller"
                ));
            }
            Err(e) => return Err(format!("cannot read {path}: {e}")),
        };
        let Some(entry) = best_entry(&text, guid, &sdl::platform()) else {
            return Err(format!(
                "{path} has no entry for this GUID; update it from {DB_URL} or add one, then reconnect the controller"
            ));
        };
        // Keyed to the device's GUID including its name CRC: SDL stores its guess under that
        // key and replaces it only with a mapping for the same key.
        let line = format!("{},{},{}", guid_hex(guid), entry.name, entry.mapping);
        sdl::add_gamepad_mapping(&line).map_err(|e| format!("SDL rejected its entry in {path}: {e}"))?;
        let after = sdl::gamepad_mapping(id);
        if after.as_deref().is_some_and(|a| Some(a) != before || same_mapping(&line, a)) {
            self.added.push(*guid);
            Ok(())
        } else {
            Err(format!("SDL did not use its entry in {path}"))
        }
    }

    /// Where the mapping SDL uses for gamepad `id` came from, for the log.
    pub fn source(&self, id: SDL_JoystickID) -> String {
        let Some(mapping) = sdl::gamepad_mapping(id) else { return "none".into() };
        if let Some(source) = self.user_source(&mapping) {
            return source;
        }
        let guid = sdl::joystick_guid(id);
        if self.added.contains(&guid) {
            self.path.display().to_string()
        } else if sdl_knows(&guid) {
            "SDL built-in".into()
        } else {
            "guessed by SDL".into()
        }
    }

    /// The user's hint that provides `mapping` (as SDL reports it), if any.
    fn user_source(&self, mapping: &str) -> Option<String> {
        if self.config.as_deref().is_some_and(|text| contains_mapping(text, mapping)) {
            return Some(hint_name(CONFIG_HINT).into());
        }
        if let Some((path, Some(text))) = &self.config_file
            && contains_mapping(text, mapping)
        {
            return Some(format!("{} ({path})", hint_name(CONFIG_FILE_HINT)));
        }
        None
    }
}

/// Whether SDL has a mapping for joysticks with this GUID from its database, a hint or a driver
/// such as HIDAPI, as opposed to one it guessed for a single device. SDL stores a guess under
/// the GUID with the device's name CRC (bytes 2-3), so a lookup without the CRC skips it.
fn sdl_knows(guid: &[u8; 16]) -> bool {
    let mut guid = *guid;
    guid[2..4].fill(0);
    sdl::gamepad_mapping_for_guid(guid).is_some()
}

fn hint_name(hint: &CStr) -> &str {
    hint.to_str().unwrap_or_default()
}

/// A GUID in the lowercase hex form mapping entries use.
fn guid_hex(guid: &[u8; 16]) -> String {
    guid.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_guid(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut guid = [0; 16];
    for (i, b) in guid.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(guid)
}

/// Split a mapping entry into GUID, name and mapping, the way SDL does.
fn split_entry(entry: &str) -> Option<(&str, &str, &str)> {
    let (guid, rest) = entry.split_once(',')?;
    let (name, mapping) = rest.split_once(',')?;
    Some((guid, name, mapping.trim()))
}

/// Value of a `key:value` field of a mapping.
fn field<'a>(mapping: &'a str, key: &str) -> Option<&'a str> {
    mapping.split(',').find_map(|f| f.trim().strip_prefix(key)?.strip_prefix(':'))
}

/// A mapping database entry.
#[derive(Debug, Clone, Copy)]
struct Entry<'a> {
    /// GUID without the name CRC.
    guid: [u8; 16],
    /// Device name CRC the entry is limited to: a `crc:` field or a nonzero CRC in its GUID.
    crc: Option<u16>,
    name: &'a str,
    mapping: &'a str,
}

impl<'a> Entry<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (guid, name, mapping) = split_entry(line)?;
        let mut guid = parse_guid(guid)?;
        let crc = field(mapping, "crc")
            .and_then(|c| u16::from_str_radix(c, 16).ok())
            .or_else(|| Some(u16::from_le_bytes([guid[2], guid[3]])).filter(|&c| c != 0));
        guid[2..4].fill(0);
        Some(Self { guid, crc, name, mapping })
    }

    /// Whether SDL would consider this entry for a joystick with GUID `device` (as in
    /// `SDL_PrivateMatchGamepadMappingForGUID`, SDL 3.2). Entries without a `platform:` field
    /// apply everywhere: SDL skips them when loading a file, but hand-written lines often omit
    /// it.
    fn applies(&self, device: &[u8; 16], platform: &str) -> bool {
        if field(self.mapping, "platform").is_some_and(|p| !p.eq_ignore_ascii_case(platform)) {
            return false;
        }
        if self.crc.is_some_and(|c| c != u16::from_le_bytes([device[2], device[3]])) {
            return false;
        }
        let mut device = *device;
        device[2..4].fill(0);
        let mut entry = self.guid;
        if uses_version(&device) {
            device[12..14].fill(0);
            entry[12..14].fill(0);
        }
        device == entry
    }

    fn same_version(&self, device: &[u8; 16]) -> bool {
        self.guid[12..14] == device[12..14]
    }
}

/// The entry of `db` SDL would pick for a joystick with GUID `device`: entries for the
/// device's exact version before other versions; within each group, the first entry limited
/// to the device's name CRC, else the first entry.
fn best_entry<'a>(db: &'a str, device: &[u8; 16], platform: &str) -> Option<Entry<'a>> {
    let entries: Vec<Entry> = db
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(Entry::parse)
        .filter(|e| e.applies(device, platform))
        .collect();
    let pick = |group: Vec<&Entry<'a>>| group.iter().find(|e| e.crc.is_some()).or(group.first()).map(|e| **e);
    pick(entries.iter().filter(|e| e.same_version(device)).collect()).or_else(|| pick(entries.iter().collect()))
}

/// `SDL_JoystickGUIDUsesVersion`: the GUID has the standard bus/vendor/product/version form
/// and the version bytes are not a capability mask (Apple MFi controllers).
fn uses_version(guid: &[u8; 16]) -> bool {
    let word = |i: usize| u16::from_le_bytes([guid[2 * i], guid[2 * i + 1]]);
    let bus = word(0);
    let standard = (bus < 0x20 || bus == 0xff) && word(3) == 0 && word(5) == 0;
    standard && word(2) != 0 && word(4) != 0 && guid[14] != b'm'
}

/// The fields of a mapping, without the name CRC SDL adds when it stores an entry for a GUID
/// that has one.
fn mapping_fields(mapping: &str) -> Vec<&str> {
    mapping.split(',').map(str::trim).filter(|f| !f.is_empty() && !f.starts_with("crc:")).collect()
}

/// Whether two `GUID,name,mapping` entries have the same name and mapping (GUIDs may differ:
/// one entry matches several device versions).
fn same_mapping(a: &str, b: &str) -> bool {
    match (split_entry(a.trim()), split_entry(b.trim())) {
        (Some((_, name_a, a)), Some((_, name_b, b))) => name_a == name_b && mapping_fields(a) == mapping_fields(b),
        _ => false,
    }
}

/// Whether `db` contains the entry SDL reports as a joystick's mapping. SDL keeps the name and
/// mapping text of the entry it uses, so equal text identifies the source; entries SDL
/// rewrote when adding them (button-label hints) are not found.
fn contains_mapping(db: &str, reported: &str) -> bool {
    db.lines().any(|line| same_mapping(line, reported))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Excerpt of SDL_GameControllerDB: one GUID with a macOS and a Linux entry.
    const DB: &str = "\
# Game Controller DB for SDL in 2.0.16 format

03000000790000000600000007010000,Marvo GT-004,a:b2,b:b1,start:b9,platform:Mac OS X,
03000000790000000600000007010000,USB Gamepad,a:b2,b:b1,back:b8,start:b9,platform:Linux,
030000005e0400008e02000014010000,Xbox 360 Controller,a:b0,b:b1,platform:Linux,
";

    /// A DragonRise pad (0079:0006) as Linux reports it: name CRC a1c4, version 0110.
    fn dragonrise() -> [u8; 16] {
        parse_guid("0300c4a1790000000600000010010000").unwrap()
    }

    fn entry(line: &str) -> Entry<'_> {
        Entry::parse(line).unwrap()
    }

    #[test]
    fn guid_hex_round_trip() {
        let g = dragonrise();
        assert_eq!(guid_hex(&g), "0300c4a1790000000600000010010000");
        assert_eq!(parse_guid(&guid_hex(&g)), Some(g));
        assert_eq!(parse_guid("xinput"), None);
        assert_eq!(parse_guid("0300c4a179000000060000001001000g"), None);
    }

    #[test]
    fn matches_like_sdl() {
        // CRC and version differences are ignored; the platform must match.
        assert_eq!(best_entry(DB, &dragonrise(), "Linux").map(|e| e.name), Some("USB Gamepad"));
        assert_eq!(best_entry(DB, &dragonrise(), "Mac OS X").map(|e| e.name), Some("Marvo GT-004"));
        assert!(best_entry(DB, &dragonrise(), "Windows").is_none());

        let other_product = parse_guid("0300c4a1790000000700000010010000").unwrap();
        assert!(best_entry(DB, &other_product, "Linux").is_none());
    }

    #[test]
    fn best_entry_prefers_exact_version_then_crc() {
        let db = "\
03000000790000000600000007010000,Other Version,a:b0,
03000000790000000600000010010000,Exact,a:b1,
03000000790000000600000010010000,Exact CRC,a:b2,crc:a1c4,
";
        let g = dragonrise();
        assert_eq!(best_entry(db, &g, "Linux").map(|e| e.name), Some("Exact CRC"));
        let without_crc: String = db.lines().take(2).map(|l| format!("{l}\n")).collect();
        assert_eq!(best_entry(&without_crc, &g, "Linux").map(|e| e.name), Some("Exact"));
        // Another device version: any version, still preferring the CRC match.
        let mut v0200 = g;
        v0200[12..14].copy_from_slice(&0x0200u16.to_le_bytes());
        assert_eq!(best_entry(db, &v0200, "Linux").map(|e| e.name), Some("Exact CRC"));
        assert_eq!(best_entry(&without_crc, &v0200, "Linux").map(|e| e.name), Some("Other Version"));
    }

    #[test]
    fn crc_and_platform_fields() {
        let g = dragonrise();
        assert!(entry("03000000790000000600000007010000,Pad,a:b0,crc:a1c4,").applies(&g, "Linux"));
        assert!(!entry("03000000790000000600000007010000,Pad,a:b0,crc:1234,").applies(&g, "Linux"));
        // A CRC inside the entry's GUID counts like a crc: field.
        assert!(!entry("03003412790000000600000007010000,Pad,a:b0,").applies(&g, "Linux"));
        assert!(entry("0300c4a1790000000600000007010000,Pad,a:b0,").applies(&g, "Linux"));
        // No platform field: applies everywhere.
        assert!(entry("03000000790000000600000007010000,Pad,a:b0").applies(&g, "Linux"));
        assert!(Entry::parse("03000000790000000600000007010000").is_none());
    }

    #[test]
    fn version_needs_vendor_and_product() {
        // Name-based GUID (no vendor ID): the trailing bytes are part of the name.
        let named = parse_guid("05000000476f6f676c652047616d6500").unwrap();
        assert!(!uses_version(&named));
        assert!(entry("05000000476f6f676c652047616d6500,Pad,a:b0,").applies(&named, "Linux"));
        assert!(!entry("05000000476f6f676c65204700006500,Pad,a:b0,").applies(&named, "Linux"));
        assert!(uses_version(&dragonrise()));
    }

    #[test]
    fn finds_reported_mapping() {
        let reported = "0300c4a1790000000600000010010000,USB Gamepad,a:b2,b:b1,back:b8,start:b9,platform:Linux,";
        assert!(contains_mapping(DB, reported));
        // SDL adds the name CRC to entries it stores for a GUID with one.
        assert!(contains_mapping(DB, &format!("{reported}crc:a1c4,")));
        assert!(!contains_mapping(DB, "0300c4a1790000000600000010010000,USB Gamepad,a:b1,platform:Linux,"));
        assert!(!contains_mapping("", reported));
    }
}
