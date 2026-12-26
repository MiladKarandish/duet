//! Minimal QR Code generator (Model 2, version 5, error correction M, byte
//! mode) used for the phone-remote links.
//!
//! A remote link is `http://<ipv4>:<port>/r/<32 hex>` — at most 62 bytes — so
//! a fixed 37×37 version-5 symbol with 86 data codewords (two interleaved
//! RS blocks of 43 data + 24 error-correction codewords) always fits and
//! keeps the implementation self-contained (no external QR dependency).

use std::fmt;

/// Side length of the QR symbol in modules (version 5).
pub const SIZE: usize = 37;
/// Quiet zone required around the symbol, in modules.
pub const QUIET_ZONE: usize = 4;
/// Maximum byte-mode payload for version 5-M.
pub const MAX_DATA_BYTES: usize = 84;

const DATA_CODEWORDS: usize = 86; // 2 blocks × 43
const BLOCK_DATA_CODEWORDS: usize = 43;
const BLOCK_COUNT: usize = 2;
const ECC_PER_BLOCK: usize = 24;
const REMAINDER_BITS: usize = 7;
const FORMAT_MASK: u32 = 0x5412;
const FORMAT_GENERATOR: u32 = 0x537;

/// Why the text could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrError {
    TooLong { bytes: usize, max: usize },
}

impl fmt::Display for QrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QrError::TooLong { bytes, max } => {
                write!(f, "text is {bytes} bytes; a QR link can hold at most {max}")
            }
        }
    }
}

impl std::error::Error for QrError {}

/// A square QR symbol: `SIZE × SIZE` modules, `true` meaning dark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    modules: Vec<bool>,
}

impl QrCode {
    pub fn size(&self) -> usize {
        SIZE
    }

    /// Whether the module at column `x`, row `y` is dark.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        self.modules[y * SIZE + x]
    }

    pub fn modules(&self) -> &[bool] {
        &self.modules
    }
}

/// Encode `text` as a version-5-M QR symbol using byte mode.
pub fn encode(text: &str) -> Result<QrCode, QrError> {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_DATA_BYTES {
        return Err(QrError::TooLong {
            bytes: bytes.len(),
            max: MAX_DATA_BYTES,
        });
    }

    let data = data_codewords(bytes);
    let mut blocks: Vec<&[u8]> = Vec::with_capacity(BLOCK_COUNT);
    let mut eccs: Vec<Vec<u8>> = Vec::with_capacity(BLOCK_COUNT);
    let divisor = rs_divisor(ECC_PER_BLOCK);
    for block in data.chunks(BLOCK_DATA_CODEWORDS) {
        blocks.push(block);
        eccs.push(rs_remainder(block, &divisor));
    }
    debug_assert_eq!(blocks.len(), BLOCK_COUNT);

    // Interleave data codewords across the blocks, then the EC codewords.
    let mut codewords = Vec::with_capacity(DATA_CODEWORDS + ECC_PER_BLOCK * BLOCK_COUNT);
    for i in 0..BLOCK_DATA_CODEWORDS {
        for block in &blocks {
            codewords.push(block[i]);
        }
    }
    for i in 0..ECC_PER_BLOCK {
        for ecc in &eccs {
            codewords.push(ecc[i]);
        }
    }

    let mut modules = vec![false; SIZE * SIZE];
    let mut functions = vec![false; SIZE * SIZE];

    draw_function_patterns(&mut modules, &mut functions);
    place_data(&mut modules, &functions, &codewords);

    // Pick the mask with the lowest penalty score.
    let mut best: Option<(u32, Vec<bool>)> = None;
    for mask in 0..8u8 {
        let mut candidate = modules.clone();
        for y in 0..SIZE {
            for x in 0..SIZE {
                let idx = y * SIZE + x;
                if !functions[idx] && mask_bit(mask, x, y) {
                    candidate[idx] = !candidate[idx];
                }
            }
        }
        draw_format(&mut candidate, mask);
        let score = penalty(&candidate);
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score < *best_score)
        {
            best = Some((score, candidate));
        }
    }

    Ok(QrCode {
        modules: best.expect("all eight masks were evaluated").1,
    })
}

fn bit(modules: &[bool], x: usize, y: usize) -> bool {
    modules[y * SIZE + x]
}

fn set_function(modules: &mut [bool], functions: &mut [bool], x: i32, y: i32, dark: bool) {
    if x < 0 || y < 0 || x >= SIZE as i32 || y >= SIZE as i32 {
        return;
    }
    let idx = y as usize * SIZE + x as usize;
    modules[idx] = dark;
    functions[idx] = true;
}

fn draw_function_patterns(modules: &mut [bool], functions: &mut [bool]) {
    // Finder patterns plus their one-module light separators.
    for (fx, fy) in [(0i32, 0i32), (SIZE as i32 - 7, 0), (0, SIZE as i32 - 7)] {
        for dy in -1..=7 {
            for dx in -1..=7 {
                let x = fx + dx;
                let y = fy + dy;
                if x < 0 || y < 0 || x >= SIZE as i32 || y >= SIZE as i32 {
                    continue;
                }
                let in_finder = (0..=6).contains(&dx) && (0..=6).contains(&dy);
                let dark = in_finder
                    && (dx == 0
                        || dx == 6
                        || dy == 0
                        || dy == 6
                        || ((2..=4).contains(&dx) && (2..=4).contains(&dy)));
                set_function(modules, functions, x, y, dark);
            }
        }
    }

    // Timing patterns (row 6 and column 6), skipping finder/separator modules.
    for i in 0..SIZE as i32 {
        let dark = i % 2 == 0;
        if !functions[6 * SIZE + i as usize] {
            set_function(modules, functions, i, 6, dark);
        }
        if !functions[i as usize * SIZE + 6] {
            set_function(modules, functions, 6, i, dark);
        }
    }

    // Version 5 has a single alignment pattern, centred at (30, 30).
    let center = SIZE as i32 - 7;
    for dy in -2i32..=2 {
        for dx in -2i32..=2 {
            let dark = dx.abs() == 2 || dy.abs() == 2 || (dx == 0 && dy == 0);
            set_function(modules, functions, center + dx, center + dy, dark);
        }
    }

    // Reserve the format-information strips (filled in once a mask is chosen)
    // and the always-dark module.
    for &(x, y, _) in &format_positions() {
        set_function(modules, functions, x as i32, y as i32, false);
    }
    set_function(modules, functions, 8, (SIZE - 8) as i32, true);
}

/// Positions of the 15 format bits (twice), as `(x, y, bit_index)` where bit 0
/// is the least significant bit of the 15-bit format string.
fn format_positions() -> Vec<(usize, usize, u8)> {
    let mut positions = Vec::with_capacity(30);
    // First copy, around the top-left finder.
    for i in 0..6 {
        positions.push((8, i, i as u8));
    }
    positions.push((8, 7, 6));
    positions.push((8, 8, 7));
    positions.push((7, 8, 8));
    for i in 9..15 {
        positions.push((14 - i, 8, i as u8));
    }
    // Second copy: below the top-right finder and beside the bottom-left one.
    for i in 0..8 {
        positions.push((SIZE - 1 - i, 8, i as u8));
    }
    for i in 8..15 {
        positions.push((8, SIZE - 15 + i, i as u8));
    }
    positions
}

fn draw_format(modules: &mut [bool], mask: u8) {
    let bits = format_bits(mask);
    for (x, y, bit_index) in format_positions() {
        modules[y * SIZE + x] = (bits >> bit_index) & 1 != 0;
    }
    modules[(SIZE - 8) * SIZE + 8] = true;
}

fn format_bits(mask: u8) -> u32 {
    // Error-correction level M has format indicator 00.
    let data = (mask as u32) & 0b111;
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * FORMAT_GENERATOR);
    }
    ((data << 10) | rem) ^ FORMAT_MASK
}

fn place_data(modules: &mut [bool], functions: &[bool], codewords: &[u8]) {
    let total_bits = codewords.len() * 8;
    let mut bit_index = 0usize;
    let mut upward = true;
    let mut right = SIZE as isize - 1;
    while right >= 1 {
        // Column 6 is the vertical timing pattern.
        if right == 6 {
            right -= 1;
        }
        for step in 0..SIZE {
            let y = if upward { SIZE - 1 - step } else { step };
            for offset in 0..2 {
                let x = (right - offset) as usize;
                let idx = y * SIZE + x;
                if functions[idx] {
                    continue;
                }
                if bit_index < total_bits {
                    let codeword = codewords[bit_index / 8];
                    modules[idx] = (codeword >> (7 - (bit_index % 8))) & 1 != 0;
                }
                bit_index += 1;
            }
        }
        upward = !upward;
        right -= 2;
    }
    debug_assert_eq!(bit_index, total_bits + REMAINDER_BITS);
}

fn mask_bit(mask: u8, x: usize, y: usize) -> bool {
    let x = x as i32;
    let y = y as i32;
    match mask {
        0 => (x + y) % 2 == 0,
        1 => y % 2 == 0,
        2 => x % 3 == 0,
        3 => (x + y) % 3 == 0,
        4 => (x / 3 + y / 2) % 2 == 0,
        5 => (x * y % 2) + (x * y % 3) == 0,
        6 => ((x * y % 2) + (x * y % 3)) % 2 == 0,
        7 => ((x + y) % 2 + (x * y % 3)) % 2 == 0,
        _ => false,
    }
}

fn line_penalty(line: &[bool]) -> u32 {
    let mut score = 0;
    // Rule 1: runs of five or more equal modules.
    let mut i = 0;
    while i < line.len() {
        let mut j = i + 1;
        while j < line.len() && line[j] == line[i] {
            j += 1;
        }
        let run = (j - i) as u32;
        if run >= 5 {
            score += 3 + (run - 5);
        }
        i = j;
    }
    // Rule 3: finder-like 1:1:3:1:1 patterns with four light modules on one
    // side (plus the mirrored pattern).
    const FORWARD: [bool; 11] = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    const BACKWARD: [bool; 11] = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    if line.len() >= 11 {
        for start in 0..=line.len() - 11 {
            let window = &line[start..start + 11];
            if window == FORWARD || window == BACKWARD {
                score += 40;
            }
        }
    }
    score
}

fn penalty(modules: &[bool]) -> u32 {
    let mut score = 0;
    for y in 0..SIZE {
        let row: Vec<bool> = (0..SIZE).map(|x| bit(modules, x, y)).collect();
        score += line_penalty(&row);
    }
    for x in 0..SIZE {
        let col: Vec<bool> = (0..SIZE).map(|y| bit(modules, x, y)).collect();
        score += line_penalty(&col);
    }
    // Rule 2: 2×2 blocks of one colour.
    for y in 0..SIZE - 1 {
        for x in 0..SIZE - 1 {
            let c = bit(modules, x, y);
            if bit(modules, x + 1, y) == c
                && bit(modules, x, y + 1) == c
                && bit(modules, x + 1, y + 1) == c
            {
                score += 3;
            }
        }
    }
    // Rule 4: balance of dark and light modules.
    let dark = modules.iter().filter(|dark| **dark).count() as i64;
    let total = (SIZE * SIZE) as i64;
    let deviation = (dark * 100 - total * 50).abs() / (total * 5);
    score += deviation as u32 * 10;
    score
}

fn data_codewords(bytes: &[u8]) -> Vec<u8> {
    let capacity_bits = DATA_CODEWORDS * 8;
    let mut bits: Vec<bool> = Vec::with_capacity(capacity_bits);
    push_bits(&mut bits, 0b0100, 4); // byte mode
    push_bits(&mut bits, bytes.len() as u32, 8); // versions 1..9 use 8 bits
    for &byte in bytes {
        push_bits(&mut bits, byte as u32, 8);
    }
    // Terminator (up to four zero bits), then pad to a byte boundary.
    let terminator = 4.min(capacity_bits - bits.len());
    bits.extend(std::iter::repeat_n(false, terminator));
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut codewords: Vec<u8> = bits
        .chunks(8)
        .map(|chunk| {
            chunk
                .iter()
                .fold(0u8, |value, &bit| (value << 1) | u8::from(bit))
        })
        .collect();
    let mut pad = [0xECu8, 0x11u8].into_iter().cycle();
    while codewords.len() < DATA_CODEWORDS {
        codewords.push(pad.next().expect("pad cycle is infinite"));
    }
    codewords
}

fn push_bits(bits: &mut Vec<bool>, value: u32, count: u32) {
    for shift in (0..count).rev() {
        bits.push((value >> shift) & 1 != 0);
    }
}

// --- Reed–Solomon over GF(256), primitive polynomial 0x11D -----------------

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        let high = a & 0x80 != 0;
        a <<= 1;
        if high {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    product
}

/// Generator polynomial coefficients without the leading 1, highest degree
/// first, for `(x - α^0)(x - α^1)…(x - α^(degree-1))`.
fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut poly = vec![1u8];
    let mut root = 1u8;
    for _ in 0..degree {
        let mut next = vec![0u8; poly.len() + 1];
        for (index, &coefficient) in poly.iter().enumerate() {
            next[index] ^= coefficient;
            next[index + 1] ^= gf_mul(coefficient, root);
        }
        poly = next;
        root = gf_mul(root, 2);
    }
    debug_assert_eq!(poly.first(), Some(&1));
    poly[1..].to_vec()
}

fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let degree = divisor.len();
    let mut remainder = vec![0u8; degree];
    for &byte in data {
        let factor = byte ^ remainder[0];
        remainder.copy_within(1.., 0);
        remainder[degree - 1] = 0;
        for (slot, &coefficient) in remainder.iter_mut().zip(divisor) {
            *slot ^= gf_mul(coefficient, factor);
        }
    }
    remainder
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gf_pow(mut base: u8, mut exponent: u32) -> u8 {
        let mut result = 1u8;
        while exponent > 0 {
            if exponent & 1 != 0 {
                result = gf_mul(result, base);
            }
            base = gf_mul(base, base);
            exponent >>= 1;
        }
        result
    }

    #[test]
    fn format_info_matches_the_specification() {
        // ECC level M with mask 0 is the well-known 101010000010010 string.
        assert_eq!(format_bits(0), 0x5412);
        for mask in 0..8 {
            let bits = format_bits(mask);
            assert!(bits < (1 << 15));
        }
    }

    #[test]
    fn galois_multiplication_reduces_modulo_0x11d() {
        assert_eq!(gf_mul(0x02, 0x80), 0x1D);
        assert_eq!(gf_mul(0x80, 0x02), 0x1D);
        assert_eq!(gf_mul(0x57, 0x02), 0xAE);
        assert_eq!(gf_mul(0x00, 0xFF), 0x00);
        assert_eq!(gf_mul(0x01, 0xFF), 0xFF);
    }

    #[test]
    fn reed_solomon_remainder_makes_the_codeword_divisible_by_the_generator() {
        let divisor = rs_divisor(24);
        assert_eq!(divisor.len(), 24);
        let data: Vec<u8> = (0..43).map(|i| (i * 7 + 3) as u8).collect();
        let ecc = rs_remainder(&data, &divisor);
        assert_eq!(ecc.len(), 24);

        // Evaluate the full codeword polynomial at every generator root α^i.
        let mut codeword = data.clone();
        codeword.extend_from_slice(&ecc);
        for i in 0..24 {
            let root = gf_pow(2, i);
            let value = codeword
                .iter()
                .fold(0u8, |acc, &coefficient| gf_mul(acc, root) ^ coefficient);
            assert_eq!(value, 0, "codeword must vanish at α^{i}");
        }
    }

    #[test]
    fn encodes_a_remote_url_with_valid_geometry() {
        let url = "http://192.168.70.106:54321/r/0123456789abcdef0123456789abcdef";
        assert!(url.len() <= MAX_DATA_BYTES);
        let code = encode(url).unwrap();
        assert_eq!(code.size(), SIZE);
        assert_eq!(code.modules().len(), SIZE * SIZE);

        // Finder pattern corners: dark outer ring, light ring, dark 3×3 core.
        for (ox, oy) in [(0, 0), (SIZE - 7, 0), (0, SIZE - 7)] {
            assert!(code.is_dark(ox, oy));
            assert!(code.is_dark(ox + 3, oy + 3));
            assert!(!code.is_dark(ox + 1, oy + 1));
            assert!(code.is_dark(ox + 6, oy + 6));
        }
        // Timing pattern alternates starting dark at index 8.
        assert!(code.is_dark(8, 6));
        assert!(!code.is_dark(9, 6));
        // Alignment pattern centre at (30, 30).
        assert!(code.is_dark(30, 30));
        assert!(!code.is_dark(29, 30));
        assert!(code.is_dark(28, 30));
        // The always-dark module.
        assert!(code.is_dark(8, SIZE - 8));
    }

    #[test]
    fn byte_capacity_boundary_is_enforced() {
        assert!(encode(&"a".repeat(MAX_DATA_BYTES)).is_ok());
        assert_eq!(
            encode(&"a".repeat(MAX_DATA_BYTES + 1)),
            Err(QrError::TooLong {
                bytes: MAX_DATA_BYTES + 1,
                max: MAX_DATA_BYTES
            })
        );
    }

    #[test]
    fn data_placement_skips_function_modules_and_uses_remainder_bits() {
        let mut modules = vec![false; SIZE * SIZE];
        let mut functions = vec![false; SIZE * SIZE];
        draw_function_patterns(&mut modules, &mut functions);
        let free = functions
            .iter()
            .filter(|is_function| !**is_function)
            .count();
        assert_eq!(free, 134 * 8 + REMAINDER_BITS);
        let codewords = vec![0xA5u8; DATA_CODEWORDS + ECC_PER_BLOCK * BLOCK_COUNT];
        place_data(&mut modules, &functions, &codewords);
        // Function modules are untouched by placement.
        for i in 0..SIZE {
            assert!(functions[6 * SIZE + i]);
            assert!(functions[i * SIZE + 6]);
        }
    }
}
