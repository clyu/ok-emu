//! The OBC1: the OBJ controller of Metal Combat: Falcon's Revenge's board, SHVC-2E3M-01.
//!
//! The board puts its 8 KiB of SRAM, repeated, at $6000-$7FFF of banks $00-$3F and $80-$BF and
//! where LoROM boards have theirs, at $0000-$7FFF of banks $70-$7D and $F0-$FD, where the game
//! keeps its saved data (at $70:6000-$6389). The chip keeps in it a copy of OAM for the game to
//! build and DMA to the PPU: a table of $220 bytes, at $7C00 or $7800. Five of the last bytes
//! are its ports, which reach the entry of one sprite in that table ([`read`], [`write`]):
//! - $7FF0-$7FF3: the 4 bytes of sprite Index's entry in the low table, at Base + Index × 4;
//! - $7FF4: the byte of the high table that holds its 2 bits, at Base + $200 + Index / 4. A
//!   write replaces those 2 bits, bits 2 × (Index & 3) and up, with the value's bits 0-1; a read
//!   gives the whole byte.
//!
//! Three more set them: $7FF5, whose bit 0 chooses Base ($7C00 if clear, $7800 if set); $7FF6,
//! whose bits 0-6 are Index; and $7FF7, which the game sets to $00 or $0A, to no known effect.
//! The other bytes are SRAM.
//!
//! Reference: fullsnes, "SNES Cart OBC1 (OBJ Controller) (1 game)", which gives the ports. It
//! says nothing of what $7FF5-$7FF7 read. Here the chip takes its two registers from the writes
//! to them, which also reach the SRAM below as writes to any other byte do: reads give back what
//! was written, and the SRAM alone keeps them, through save states, the battery and power
//! cycles. Fullsnes also reports, unconfirmed, that setting bits 7 and 5 of $7FF6 maps SRAM at
//! $6000-$77FF, which the ports would leave otherwise, and that $7FF7 may choose between SRAM
//! and the ports. Neither is emulated: SRAM and the ports are always there. It leaves open
//! whether banks $70-$7D have SRAM, which the game's saves show; the ports are at the same bytes
//! of SRAM there, which the game does not reach.

/// The SRAM of the board, which [`read`] and [`write`] take.
pub const SRAM: usize = 0x2000;
/// The offsets in SRAM of $7FF0, the first port, of $7FF4, the last of those that reach the
/// table, and of the registers $7FF5 and $7FF6.
pub const PORTS: usize = 0x1FF0;
pub const LAST_PORT: usize = 0x1FF4;
const BASE: usize = 0x1FF5;
const INDEX: usize = 0x1FF6;
/// The table's place in SRAM, as $7FF5's bit 0 chooses it, and its high part's in it.
const TABLES: [usize; 2] = [0x1C00, 0x1800];
const HIGH_TABLE: usize = 0x200;

/// Where an access to offset `o` of SRAM at $6000-$7FFF goes: the byte of the table that the
/// port there reaches, or the byte at `o` itself.
fn target(sram: &[u8], o: usize) -> usize {
    let base = TABLES[usize::from(sram[BASE] & 1)];
    let index = usize::from(sram[INDEX] & 0x7F);
    match o {
        PORTS..LAST_PORT => base + index * 4 + (o - PORTS),
        LAST_PORT => base + HIGH_TABLE + index / 4,
        _ => o,
    }
}

/// A read of offset `o` of the board's SRAM ([`SRAM`] bytes) at $6000-$7FFF.
pub fn read(sram: &[u8], o: usize) -> u8 {
    sram[target(sram, o)]
}

/// A write of offset `o` of the board's SRAM at $6000-$7FFF.
pub fn write(sram: &mut [u8], o: usize, value: u8) {
    let at = target(sram, o);
    sram[at] = if o == LAST_PORT {
        let shift = 2 * (sram[INDEX] & 3);
        sram[at] & !(3 << shift) | (value & 3) << shift
    } else {
        value
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write `value` to $7FF0 + `port`.
    fn put(sram: &mut [u8], port: usize, value: u8) {
        write(sram, PORTS + port, value);
    }

    fn get(sram: &[u8], port: usize) -> u8 {
        read(sram, PORTS + port)
    }

    #[test]
    fn the_ports_reach_a_sprite_s_entry_in_the_table() {
        let mut sram = vec![0; SRAM];
        put(&mut sram, 5, 0);
        put(&mut sram, 6, 9);
        for (port, value) in [0x11, 0x22, 0x33, 0x44].into_iter().enumerate() {
            put(&mut sram, port, value);
        }
        assert_eq!(sram[0x1C24..0x1C28], [0x11, 0x22, 0x33, 0x44], "at $7C00 + 9 × 4");
        assert_eq!(sram[PORTS..PORTS + 4], [0; 4], "not the SRAM under the ports");
        assert_eq!((0..4).map(|port| get(&sram, port)).collect::<Vec<_>>(), [0x11, 0x22, 0x33, 0x44]);
        // The other table, and the last sprite.
        put(&mut sram, 5, 0x01);
        put(&mut sram, 6, 0xFF);
        put(&mut sram, 3, 0x5A);
        assert_eq!(sram[0x1800 + 127 * 4 + 3], 0x5A, "Index has 7 bits");
        assert_eq!(get(&sram, 3), 0x5A);
    }

    #[test]
    fn the_high_table_s_port_writes_two_bits_and_reads_the_byte() {
        let mut sram = vec![0; SRAM];
        put(&mut sram, 5, 0);
        sram[0x1C00 + 0x200 + 2] = 0xFF;
        // Sprites 8 to 11 share the byte at $7E02.
        for (index, value) in [(8, 0xFC), (9, 0x01), (10, 0x02), (11, 0x03)] {
            put(&mut sram, 6, index);
            put(&mut sram, 4, value);
        }
        assert_eq!(sram[0x1E02], 0b11_10_01_00);
        put(&mut sram, 6, 9);
        assert_eq!(get(&sram, 4), 0b11_10_01_00, "the whole byte, not sprite 9's bits");
        assert_eq!(sram[LAST_PORT], 0, "not the SRAM under the port");
    }

    #[test]
    fn the_registers_are_written_to_sram_too() {
        let mut sram = vec![0; SRAM];
        for (port, value) in [(5, 0xFF), (6, 0xA5), (7, 0x0A)] {
            put(&mut sram, port, value);
            assert_eq!(get(&sram, port), value);
        }
        assert_eq!(sram[BASE..=0x1FF7], [0xFF, 0xA5, 0x0A]);
        // Other bytes are SRAM.
        for o in [0, 0x1C00, 0x1FEF, 0x1FF8, 0x1FFF] {
            write(&mut sram, o, 0x77);
            assert_eq!((sram[o], read(&sram, o)), (0x77, 0x77));
        }
    }
}
