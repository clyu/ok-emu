//! Mapper numbers the NESdev wiki marks as bad are refused as deprecated, with the reason,
//! and no board takes them; numbers merely missing a board are refused as unsupported. The
//! deprecated NES 2.0 submappers of the boards okfc has are refused too.

use okfc_core::cart::Cartridge;
use okfc_core::mapper::{Mapper, MapperError};

/// The numbers marked bad on the NESdev wiki that name no board of their own.
const DEPRECATED: [u16; 26] = [
    20, 39, 84, 100, 101, 102, 109, 110, 129, 130, 131, 135, 151, 160, 161, 179, 181, 182, 186, 213, 220, 223, 248,
    251, 311, 431,
];

/// The deprecated submappers (NESdev wiki, "NES 2.0 submappers") of the boards okfc has.
const DEPRECATED_SUBMAPPERS: [(u16, u8); 9] =
    [(1, 1), (1, 2), (1, 3), (1, 4), (16, 1), (16, 2), (16, 3), (19, 1), (78, 2)];

/// A NES 2.0 cartridge for mapper `n` with 32 KiB of PRG-ROM and 8 KiB of CHR-ROM.
fn cart(n: u16) -> Cartridge {
    cart_sub(n, 0)
}

/// [`cart`] with submapper `sub`.
fn cart_sub(n: u16, sub: u8) -> Cartridge {
    let [lo, hi] = n.to_le_bytes();
    let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 1, lo << 4, lo & 0xF0 | 0x08, sub << 4 | hi & 0x0F];
    img.resize(16 + 2 * 0x4000 + 0x2000, 0);
    Cartridge::from_bytes(&img).unwrap()
}

#[test]
fn deprecated_numbers_are_refused_with_the_reason() {
    let refused: Vec<u16> =
        (0..0x1000).filter(|&n| matches!(Mapper::new(&cart(n)), Err(MapperError::Deprecated(..)))).collect();
    assert_eq!(refused, DEPRECATED);

    let err = Mapper::new(&cart(101)).unwrap_err();
    assert!(matches!(err, MapperError::Deprecated(101, _)));
    assert!(err.to_string().starts_with("mapper 101 is deprecated: "), "{err}");
    assert!(err.to_string().contains("mapper 87"), "{err}");
}

#[test]
fn reassigned_and_reserved_numbers_are_only_unsupported() {
    // 122, 146 and 224 are still marked bad in the wiki's list, but their pages describe real
    // boards; 98 is reserved for a board in development.
    for n in [98, 122, 146, 224] {
        assert!(matches!(Mapper::new(&cart(n)), Err(MapperError::Unsupported(m)) if m == n), "mapper {n}");
    }
}

#[test]
fn deprecated_submappers_are_refused() {
    for (n, sub) in DEPRECATED_SUBMAPPERS {
        assert!(Mapper::new(&cart_sub(n, 0)).is_ok(), "mapper {n} takes the cartridge with submapper 0");
        let err = Mapper::new(&cart_sub(n, sub)).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, MapperError::Invalid(_)), "{text}");
        assert!(text.contains(&format!(": mapper {n} submapper {sub} is deprecated; ")), "{text}");
    }
}
