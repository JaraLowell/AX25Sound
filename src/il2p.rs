use crate::modem::fcs;
use anyhow::{Result, bail, ensure};
use reed_solomon::{Decoder, Encoder};

pub const MAX_PAYLOAD: usize = 1023;
pub const SYNC: u32 = 0xf15e48;
const HEADER_BYTES: usize = 15;

fn whiten(bytes: &[u8], decoding: bool) -> Vec<u8> {
    let mut state = 0x1f0u16;
    bytes
        .iter()
        .map(|byte| {
            let mut output = 0;
            for bit in (0..8).rev() {
                let input = u16::from((byte >> bit) & 1);
                let transformed = input ^ (state & 1);
                let feedback = if decoding { input } else { transformed };
                state = (state >> 1) ^ (feedback * 0x108);
                output = (output << 1) | transformed as u8;
            }
            output
        })
        .collect()
}

fn hamming(nibble: u8) -> u8 {
    let bit = |i: u32| -> u8 { (nibble >> i) & 1 };
    nibble
        | ((bit(0) ^ bit(2) ^ bit(3)) << 4)
        | ((bit(0) ^ bit(1) ^ bit(3)) << 5)
        | ((bit(0) ^ bit(1) ^ bit(2)) << 6)
}

fn crc_bytes(frame: &[u8]) -> [u8; 4] {
    let crc = fcs(frame);
    [12, 8, 4, 0].map(|shift| hamming(((crc >> shift) & 15) as u8))
}

fn check_crc(frame: &[u8], bytes: &[u8]) -> Result<usize> {
    ensure!(bytes.len() == 4, "IL2P CRC must contain four bytes");
    let mut received = 0u16;
    let mut corrected = 0;
    for &byte in bytes {
        let (distance, nibble) = (0..16u8)
            .map(|n| (((hamming(n) ^ byte) & 0x7f).count_ones(), n))
            .min()
            .expect("sixteen Hamming codewords");
        corrected += distance as usize + usize::from(byte & 0x80 != 0);
        received = (received << 4) | u16::from(nibble);
    }
    ensure!(received == fcs(frame), "IL2P CRC mismatch");
    Ok(corrected)
}

fn block_sizes(length: usize, maximum_fec: bool) -> (Vec<usize>, usize) {
    if length == 0 {
        return (Vec::new(), 16);
    }
    let count = length.div_ceil(if maximum_fec { 239 } else { 247 });
    let small = length / count;
    let large_count = length % count;
    let sizes = (0..count)
        .map(|i| small + usize::from(i < large_count))
        .collect();
    let parity = if maximum_fec {
        16
    } else {
        match small {
            0..=61 => 2,
            62..=123 => 4,
            124..=185 => 6,
            _ => 8,
        }
    };
    (sizes, parity)
}

fn rs_encode(bytes: &[u8], parity: usize) -> Vec<u8> {
    Encoder::new(parity).encode(bytes).to_vec()
}

fn rs_decode(bytes: &[u8], parity: usize) -> Result<(Vec<u8>, usize)> {
    ensure!(
        bytes.len() > parity && bytes.len() <= 255,
        "Invalid IL2P RS block length"
    );
    // Include shortened-away zeros so corrections in nonexistent symbols are rejected.
    let padding = 255 - bytes.len();
    let mut block = [0; 255];
    block[padding..].copy_from_slice(bytes);
    let (decoded, count) = Decoder::new(parity)
        .correct_err_count(&block, None)
        .map_err(|error| anyhow::anyhow!("Uncorrectable IL2P RS block: {error:?}"))?;
    ensure!(
        decoded[..padding].iter().all(|&b| b == 0),
        "IL2P RS corrected padding"
    );
    Ok((decoded.data()[padding..].to_vec(), count))
}

/// Type 0 encapsulation preserves all KISS bytes, including extended-mode AX.25.
pub fn encode(frame: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        !frame.is_empty() && frame.len() <= MAX_PAYLOAD,
        "IL2P transparent frames must contain 1..=1023 bytes (without AX.25 FCS)"
    );
    let mut header = [0u8; 13];
    // Retain the deployed maximum-FEC bit for older IL2P implementations.
    header[0] = 0x80;
    for (i, byte) in header[2..12].iter_mut().enumerate() {
        *byte |= (((frame.len() >> (9 - i)) & 1) as u8) << 7;
    }
    let mut encoded = vec![0xf1, 0x5e, 0x48];
    encoded.extend(rs_encode(&whiten(&header, false), 2));
    let (sizes, parity) = block_sizes(frame.len(), true);
    let mut cursor = 0;
    for length in sizes {
        encoded.extend(rs_encode(
            &whiten(&frame[cursor..cursor + length], false),
            parity,
        ));
        cursor += length;
    }
    encoded.extend(crc_bytes(frame));
    Ok(encoded)
}

#[derive(Clone)]
struct Header {
    raw: [u8; 13],
    length: usize,
    corrected: usize,
    candidates: Vec<(usize, bool)>,
}

impl Header {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let (corrected, count) = rs_decode(bytes, 2)?;
        let raw: [u8; 13] = whiten(&corrected, true).try_into().expect("13 byte header");
        let length = raw[2..12]
            .iter()
            .fold(0, |value, byte| (value << 1) | usize::from(byte >> 7));
        if raw[1] & 0x80 == 0 {
            ensure!(
                length > 0 && raw[12] == 0 && raw[..12].iter().all(|b| b & 0x7f == 0),
                "Invalid transparent IL2P header"
            );
        }
        let encoded_size = |maximum| {
            let (sizes, parity) = block_sizes(length, maximum);
            length + sizes.len() * parity + 4
        };
        let mut candidates = Vec::new();
        if raw[0] & 0x80 == 0 && encoded_size(false) != encoded_size(true) {
            // Older baseline-FEC senders and v0.6 reserved-bit-zero senders coexist.
            candidates.push((encoded_size(false), false));
        }
        candidates.push((encoded_size(true), true));
        Ok(Self {
            raw,
            length,
            corrected: count,
            candidates,
        })
    }

    fn frame_prefix(&self) -> Result<Vec<u8>> {
        if self.raw[1] & 0x80 == 0 {
            return Ok(Vec::new());
        }
        let field = |range: std::ops::Range<usize>| {
            self.raw[range]
                .iter()
                .fold(0u8, |value, byte| (value << 1) | ((byte >> 6) & 1))
        };
        let pid = field(1..5);
        let control = field(5..12);
        let ui = self.raw[0] & 0x40 != 0;
        let is_information = pid >= 2 && !ui;
        let command = is_information || control & 4 != 0;
        let pf = (control >> 2) & 0x10;
        let mut prefix = Vec::with_capacity(16);
        for address in 0..2 {
            let call = &self.raw[address * 6..address * 6 + 6];
            ensure!(call.iter().any(|b| b & 0x3f != 0), "Empty IL2P callsign");
            let mut padding = false;
            for byte in call {
                let ascii = (byte & 0x3f) + 0x20;
                ensure!(
                    ascii == b' ' || (!padding && ascii.is_ascii_alphanumeric()),
                    "Invalid IL2P callsign"
                );
                padding |= ascii == b' ';
                prefix.push(ascii << 1);
            }
            let ssid = if address == 0 {
                self.raw[12] >> 4
            } else {
                self.raw[12] & 15
            };
            let c_bit = if address == 0 { command } else { !command };
            prefix.push(0x60 | (ssid << 1) | (u8::from(c_bit) << 7) | address as u8);
        }
        match pid {
            0 => {
                ensure!(!ui, "Invalid IL2P supervisory UI flag");
                prefix.push(((control & 0x38) << 2) | pf | ((control & 3) << 2) | 1);
            }
            1 => {
                ensure!(!ui, "Invalid IL2P unnumbered UI flag");
                let opcode = (control >> 3) & 7;
                prefix.push([0x2f, 0x43, 0x0f, 0x63, 0x87, 0x03, 0xaf, 0xe3][opcode as usize] | pf);
                if opcode == 5 {
                    prefix.push(0xf0);
                }
            }
            _ => {
                let ax_pid = match pid {
                    2 => 0x20,
                    3 => 0x01,
                    4 => 0x06,
                    5 => 0x07,
                    6 => 0x08,
                    11 => 0xcc,
                    12 => 0xcd,
                    13 => 0xce,
                    14 => 0xcf,
                    15 => 0xf0,
                    _ => bail!("Reserved IL2P PID"),
                };
                prefix.push(if ui {
                    0x03 | pf
                } else {
                    ((control & 0x38) << 2) | pf | ((control & 7) << 1)
                });
                prefix.push(ax_pid);
            }
        }
        Ok(prefix)
    }

    fn decode(&self, bytes: &[u8], maximum_fec: bool) -> Result<Decoded> {
        let mut frame = self.frame_prefix()?;
        let (sizes, parity) = block_sizes(self.length, maximum_fec);
        let mut cursor = 0;
        let mut corrected = self.corrected;
        for size in sizes {
            let end = cursor + size + parity;
            ensure!(end <= bytes.len(), "Truncated IL2P payload");
            let (decoded, count) = rs_decode(&bytes[cursor..end], parity)?;
            frame.extend(whiten(&decoded, true));
            corrected += count;
            cursor = end;
        }
        let crc_corrections = check_crc(&frame, &bytes[cursor..])?;
        Ok(Decoded {
            frame,
            corrected_symbols: corrected,
            corrected_crc_bits: crc_corrections,
        })
    }
}

pub struct Decoded {
    pub frame: Vec<u8>,
    pub corrected_symbols: usize,
    pub corrected_crc_bits: usize,
}

#[derive(Default)]
pub struct Receiver {
    shift: u32,
    receiving: bool,
    inverted: bool,
    byte_bits: u8,
    bytes: Vec<u8>,
    header: Option<Header>,
    pub frames: u64,
    pub corrected_frames: u64,
    pub corrected_symbols: u64,
    pub rejected: u64,
}

impl Receiver {
    pub fn push(&mut self, bit: bool) -> Option<Decoded> {
        self.shift = ((self.shift << 1) | u32::from(bit)) & 0xffffff;
        if !self.receiving {
            let distance = (self.shift ^ SYNC).count_ones();
            if distance <= 1 || distance >= 23 {
                self.receiving = true;
                self.inverted = distance >= 23;
                self.byte_bits = 0;
                self.bytes.clear();
                self.header = None;
            }
            return None;
        }
        self.byte_bits += 1;
        if self.byte_bits != 8 {
            return None;
        }
        self.byte_bits = 0;
        self.bytes
            .push(self.shift as u8 ^ if self.inverted { 0xff } else { 0 });
        if self.bytes.len() == HEADER_BYTES {
            match Header::parse(&self.bytes) {
                Ok(header) => self.header = Some(header),
                Err(_) => {
                    self.rejected += 1;
                    self.receiving = false;
                }
            }
        } else if let Some(header) = &self.header {
            for &(size, maximum_fec) in &header.candidates {
                if self.bytes.len() == HEADER_BYTES + size
                    && let Ok(decoded) = header.decode(&self.bytes[HEADER_BYTES..], maximum_fec)
                {
                    self.frames += 1;
                    self.corrected_symbols += decoded.corrected_symbols as u64;
                    self.corrected_frames += u64::from(
                        decoded.corrected_symbols != 0 || decoded.corrected_crc_bits != 0,
                    );
                    self.receiving = false;
                    return Some(decoded);
                }
            }
            if self.bytes.len()
                >= HEADER_BYTES + header.candidates.last().expect("maximum FEC candidate").0
            {
                self.rejected += 1;
                self.receiving = false;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(input: &str) -> Vec<u8> {
        input
            .split_whitespace()
            .map(|s| u8::from_str_radix(s, 16).unwrap())
            .collect()
    }

    fn receive(wire: &[u8], inverted: bool) -> (Receiver, Vec<Vec<u8>>) {
        let mut receiver = Receiver::default();
        let mut frames = Vec::new();
        for byte in wire {
            for bit in (0..8).rev() {
                if let Some(decoded) = receiver.push((byte & (1 << bit) != 0) ^ inverted) {
                    frames.push(decoded.frame);
                }
            }
        }
        (receiver, frames)
    }

    #[test]
    fn specification_scrambler_and_rs_vector() {
        // IL2P specification examples verify the wire format independently of round trips.
        let plain = hex("63 f1 40 40 40 00 6b 2b 54 28 25 2a 0f");
        let scrambled = hex("6a ea 9c c2 01 11 fc 14 1f da 6e f2 53");
        assert_eq!(whiten(&plain, false), scrambled);
        assert_eq!(whiten(&scrambled, true), plain);
        let mut code = scrambled.clone();
        code.extend([0x91, 0xbd]);
        assert_eq!(rs_encode(&scrambled, 2), code);
        code[3] ^= 0x87;
        assert_eq!(rs_decode(&code, 2).unwrap(), (scrambled, 1));
    }

    #[test]
    fn specification_v06_information_frame_with_trailing_crc() {
        // Specification v0.6 page 15, with the three-byte sync prepended.
        let frame =
            hex("96 82 64 88 8a ae e4 96 96 68 90 8a 94 65 b8 cf 30 31 32 33 34 35 36 37 38");
        let wire = hex(
            "f1 5e 48 26 13 6d 02 8c fe fb e8 aa 94 2d 6a 34 43 35 3c 69 9f 0c 75 5a 38 a1 7f a5 da d8 f6 ea 57 37 3d b1 2a b0 de 44 a8 20 d0 1d 5a 2b 38",
        );
        for inverted in [false, true] {
            let (_, frames) = receive(&wire, inverted);
            assert_eq!(frames, std::slice::from_ref(&frame));
        }
    }

    #[test]
    fn specification_v06_supervisory_and_unnumbered_frames() {
        for (frame, encoded) in [
            (
                "96 82 64 88 8a ae e4 96 96 68 90 8a 94 6f 81",
                "26 57 4d 57 f1 d2 a8 f0 6a f2 7b ad 23 bd c0 7f 00 1d 2b",
            ),
            (
                "86 a2 40 40 40 40 60 96 96 68 90 8a 94 ff 03 f0",
                "6a ea 9c c2 01 11 fc 14 1f da 6e f2 53 91 bd 47 6c 54 54",
            ),
        ] {
            let mut wire = vec![0xf1, 0x5e, 0x48];
            wire.extend(hex(encoded));
            assert_eq!(receive(&wire, false).1, [hex(frame)]);
        }
    }

    #[test]
    fn corrects_header_eight_symbols_per_payload_block_and_hamming_crc() {
        for size in [1, 239, 240, 478, 479, 1023] {
            let frame: Vec<_> = (0..size).map(|i| i as u8).collect();
            let mut wire = encode(&frame).unwrap();
            wire[0] ^= 1;
            wire[7] ^= 0x71;
            let (sizes, parity) = block_sizes(size, true);
            let mut cursor = 3 + HEADER_BYTES;
            for length in sizes {
                for i in 0..8 {
                    wire[cursor + i] ^= 0xa5;
                }
                cursor += length + parity;
            }
            wire[cursor + 2] ^= 0x20;
            let (receiver, frames) = receive(&wire, false);
            assert_eq!(frames, [frame], "size {size}");
            assert_eq!(receiver.corrected_frames, 1);
        }
    }

    #[test]
    fn receives_reserved_bit_zero_maximum_and_legacy_baseline_fec_with_crc() {
        for maximum in [false, true] {
            for size in [1, 61, 62, 123, 124, 185, 186, 239, 240, 247, 248, 512, 1023] {
                let frame: Vec<_> = (0..size).map(|i| i as u8).collect();
                let mut header = [0; 13];
                for (i, byte) in header[2..12].iter_mut().enumerate() {
                    *byte = (((size >> (9 - i)) & 1) as u8) << 7;
                }
                let mut wire = vec![0xf1, 0x5e, 0x48];
                wire.extend(rs_encode(&whiten(&header, false), 2));
                let (sizes, parity) = block_sizes(size, maximum);
                let mut cursor = 0;
                for length in sizes {
                    wire.extend(rs_encode(
                        &whiten(&frame[cursor..cursor + length], false),
                        parity,
                    ));
                    cursor += length;
                }
                wire.extend(crc_bytes(&frame));
                assert_eq!(
                    receive(&wire, false).1,
                    [frame],
                    "size={size}, maximum={maximum}"
                );
            }
        }
    }

    #[test]
    fn rejects_bad_crc_excess_errors_and_missing_crc_then_recovers() {
        let frame: Vec<_> = (0..=255).collect();
        let valid = encode(&frame).unwrap();
        let mut bad_crc = valid.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] = hamming((bad_crc[last] & 15) ^ 1);
        let mut excessive = valid.clone();
        for byte in &mut excessive[18..30] {
            *byte ^= 0xfe;
        }
        for mut bad in [bad_crc, excessive] {
            assert!(receive(&bad, false).1.is_empty());
            bad.extend(&valid);
            assert_eq!(receive(&bad, false).1, std::slice::from_ref(&frame));
        }
        assert!(receive(&valid[..valid.len() - 4], false).1.is_empty());
        assert!(encode(&vec![0; MAX_PAYLOAD + 1]).is_err());
    }
}
