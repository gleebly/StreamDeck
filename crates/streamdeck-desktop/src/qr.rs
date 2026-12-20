//! A QR Code encoder for the browser/TV link: byte mode, versions 1 to 6, error correction level M (ISO/IEC 18004),
//! with no dependency. It follows the structure of Project Nayuki's reference encoder: data and Reed-Solomon codewords
//! over GF(256) (polynomial 0x11D), interleaved per block; finder, separator, timing and alignment patterns and the
//! dark module; codewords placed in the standard zigzag; each of the eight masks scored with the four penalty rules
//! and the lowest kept; then the BCH-coded format information. Versions 1 to 6 carry no version information block
//! (that starts at version 7), which is why links are capped at `MAX_INPUT_BYTES`.

/// Bytes a version 6-M symbol holds in byte mode: 108 data codewords less 12 bits of mode and length, rounded down.
pub const MAX_INPUT_BYTES: usize = 106;
const MAX_VERSION: usize = 6;
/// Error correction codewords per block, level M, by version (index 0 unused).
const ECC_PER_BLOCK: [usize; MAX_VERSION + 1] = [0, 10, 16, 26, 18, 24, 16];
/// Error correction blocks, level M, by version.
const BLOCKS: [usize; MAX_VERSION + 1] = [0, 1, 1, 1, 2, 2, 4];
/// Light modules around the symbol, as the standard asks.
pub const QUIET_ZONE: usize = 4;
/// Level M's two format bits.
const ECL_M_BITS: u32 = 0b00;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrError {
    Empty,
    TooLong { len: usize },
}

impl std::fmt::Display for QrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "nothing to encode"),
            Self::TooLong { len } => write!(
                f,
                "{len} bytes is more than a QR code here holds ({MAX_INPUT_BYTES})"
            ),
        }
    }
}

impl std::error::Error for QrError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    version: usize,
    size: usize,
    mask: u8,
    modules: Vec<bool>,
    function: Vec<bool>,
}

/// Bits of a version's symbol that carry codewords (data and error correction) rather than patterns.
fn raw_data_modules(version: usize) -> usize {
    let mut result = (16 * version + 128) * version + 64;
    if version >= 2 {
        let align = version / 7 + 2;
        result -= (25 * align - 10) * align - 55;
    }
    result
}

fn data_codewords(version: usize) -> usize {
    raw_data_modules(version) / 8 - ECC_PER_BLOCK[version] * BLOCKS[version]
}

/// Multiplication in GF(2^8) modulo x^8 + x^4 + x^3 + x^2 + 1.
fn gf_mul(x: u8, y: u8) -> u8 {
    let mut z: u8 = 0;
    for i in (0..8).rev() {
        z = (z << 1) ^ ((z >> 7) * 0x1D);
        z ^= ((y >> i) & 1) * x;
    }
    z
}

/// The Reed-Solomon generator polynomial of `degree`, highest coefficient (always 1) left out.
fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];
    if let Some(last) = result.last_mut() {
        *last = 1;
    }
    let mut root: u8 = 1;
    for _ in 0..degree {
        for j in 0..degree {
            result[j] = gf_mul(result[j], root);
            if j + 1 < degree {
                result[j] ^= result[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    result
}

/// The error correction codewords for `data`.
fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0u8; divisor.len()];
    for &b in data {
        let factor = b ^ result.first().copied().unwrap_or(0);
        result.rotate_left(1);
        if let Some(last) = result.last_mut() {
            *last = 0;
        }
        for (r, &d) in result.iter_mut().zip(divisor) {
            *r ^= gf_mul(d, factor);
        }
    }
    result
}

/// Splits data codewords into blocks, adds each block's error correction, and interleaves them.
fn add_ecc_and_interleave(version: usize, data: &[u8]) -> Vec<u8> {
    let blocks = BLOCKS[version];
    let ecc_len = ECC_PER_BLOCK[version];
    let raw = raw_data_modules(version) / 8;
    let short_blocks = blocks - raw % blocks;
    let short_len = raw / blocks;
    let divisor = rs_divisor(ecc_len);
    let mut all = Vec::with_capacity(blocks);
    let mut k = 0;
    for i in 0..blocks {
        let len = short_len - ecc_len + usize::from(i >= short_blocks);
        let mut block = data[k..k + len].to_vec();
        k += len;
        let ecc = rs_remainder(&block, &divisor);
        if i < short_blocks {
            block.push(0);
        }
        block.extend(ecc);
        all.push(block);
    }
    let mut out = Vec::with_capacity(raw);
    for i in 0..=short_len {
        for (j, block) in all.iter().enumerate() {
            // The padding byte of a short block is not sent.
            if (i != short_len - ecc_len || j >= short_blocks)
                && let Some(&b) = block.get(i)
            {
                out.push(b);
            }
        }
    }
    out
}

/// The 15 format bits for level M and `mask`: BCH(15,5) and the standard's XOR mask.
fn format_bits(mask: u8) -> u32 {
    let data = (ECL_M_BITS << 3) | u32::from(mask);
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    ((data << 10) | rem) ^ 0x5412
}

fn bit(value: u32, i: u32) -> bool {
    (value >> i) & 1 != 0
}

fn mask_bit(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => (x / 3 + y / 2).is_multiple_of(2),
        5 => x * y % 2 + x * y % 3 == 0,
        6 => (x * y % 2 + x * y % 3).is_multiple_of(2),
        _ => ((x + y) % 2 + x * y % 3).is_multiple_of(2),
    }
}

impl QrCode {
    /// The smallest symbol (version 1 to 6, level M) that holds `text`.
    pub fn encode(text: &str) -> Result<Self, QrError> {
        let data = text.as_bytes();
        if data.is_empty() {
            return Err(QrError::Empty);
        }
        let version = (1..=MAX_VERSION)
            .find(|&v| 4 + 8 + data.len() * 8 <= data_codewords(v) * 8)
            .ok_or(QrError::TooLong { len: data.len() })?;
        let capacity = data_codewords(version);

        // Mode (byte), length, data, terminator, then padding to the full capacity.
        let mut bits: Vec<bool> = Vec::with_capacity(capacity * 8);
        let mut push = |value: u32, len: u32| (0..len).rev().for_each(|i| bits.push(bit(value, i)));
        push(0b0100, 4);
        push(data.len() as u32, 8);
        data.iter().for_each(|&b| push(u32::from(b), 8));
        let terminator = (capacity * 8 - bits.len()).min(4);
        bits.extend(std::iter::repeat_n(false, terminator));
        bits.extend(std::iter::repeat_n(false, (8 - bits.len() % 8) % 8));
        let mut codewords: Vec<u8> = bits
            .chunks(8)
            .map(|byte| byte.iter().fold(0u8, |acc, &b| (acc << 1) | u8::from(b)))
            .collect();
        for pad in [0xEC, 0x11].into_iter().cycle() {
            if codewords.len() >= capacity {
                break;
            }
            codewords.push(pad);
        }

        let size = version * 4 + 17;
        let mut qr = Self {
            version,
            size,
            mask: 0,
            modules: vec![false; size * size],
            function: vec![false; size * size],
        };
        qr.draw_function_patterns();
        qr.draw_codewords(&add_ecc_and_interleave(version, &codewords));
        let mut best = (u32::MAX, 0u8);
        for mask in 0..8 {
            qr.apply_mask(mask);
            qr.draw_format_bits(mask);
            let penalty = qr.penalty();
            if penalty < best.0 {
                best = (penalty, mask);
            }
            qr.apply_mask(mask); // XOR again: undone.
        }
        qr.mask = best.1;
        qr.apply_mask(qr.mask);
        qr.draw_format_bits(qr.mask);
        Ok(qr)
    }

    pub fn version(&self) -> usize {
        self.version
    }

    /// Modules per side, without the quiet zone.
    pub fn size(&self) -> usize {
        self.size
    }

    pub fn mask(&self) -> u8 {
        self.mask
    }

    /// Whether the module at (`x`, `y`) is dark; outside the symbol (the quiet zone) it is light.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }

    fn set_function(&mut self, x: usize, y: usize, dark: bool) {
        let i = y * self.size + x;
        self.modules[i] = dark;
        self.function[i] = true;
    }

    fn alignment_positions(&self) -> Vec<usize> {
        if self.version == 1 {
            return Vec::new();
        }
        let count = self.version / 7 + 2;
        let step = (self.version * 4 + count * 2 + 1) / (count * 2 - 2) * 2;
        let mut result = vec![6];
        let mut pos = self.size - 7;
        for _ in 0..count - 1 {
            result.insert(1, pos);
            pos -= step;
        }
        result
    }

    fn draw_function_patterns(&mut self) {
        for i in 0..self.size {
            self.set_function(6, i, i % 2 == 0);
            self.set_function(i, 6, i % 2 == 0);
        }
        let far = self.size - 4;
        for (x, y) in [(3, 3), (far, 3), (3, far)] {
            self.draw_finder(x, y);
        }
        let positions = self.alignment_positions();
        let n = positions.len();
        for (i, &ay) in positions.iter().enumerate() {
            for (j, &ax) in positions.iter().enumerate() {
                let on_finder =
                    (i == 0 && j == 0) || (i == 0 && j == n - 1) || (i == n - 1 && j == 0);
                if !on_finder {
                    self.draw_alignment(ax, ay);
                }
            }
        }
        // Reserve the format areas (and set the dark module) before codewords are placed.
        self.draw_format_bits(0);
    }

    /// A finder pattern centred on (`cx`, `cy`), with its light separator, clipped to the symbol.
    fn draw_finder(&mut self, cx: usize, cy: usize) {
        for dy in -4isize..=4 {
            for dx in -4isize..=4 {
                let dist = dx.abs().max(dy.abs());
                let (x, y) = (cx as isize + dx, cy as isize + dy);
                if (0..self.size as isize).contains(&x) && (0..self.size as isize).contains(&y) {
                    self.set_function(x as usize, y as usize, dist != 2 && dist != 4);
                }
            }
        }
    }

    fn draw_alignment(&mut self, cx: usize, cy: usize) {
        for dy in 0..5 {
            for dx in 0..5 {
                let dist = (dx as isize - 2).abs().max((dy as isize - 2).abs());
                self.set_function(cx + dx - 2, cy + dy - 2, dist != 1);
            }
        }
    }

    fn draw_format_bits(&mut self, mask: u8) {
        let bits = format_bits(mask);
        let size = self.size;
        // Around the top-left finder.
        for i in 0..=5 {
            self.set_function(8, i, bit(bits, i as u32));
        }
        self.set_function(8, 7, bit(bits, 6));
        self.set_function(8, 8, bit(bits, 7));
        self.set_function(7, 8, bit(bits, 8));
        for i in 9..15 {
            self.set_function(14 - i, 8, bit(bits, i as u32));
        }
        // The copy split between the other two finders.
        for i in 0..8 {
            self.set_function(size - 1 - i, 8, bit(bits, i as u32));
        }
        for i in 8..15 {
            self.set_function(8, size - 15 + i, bit(bits, i as u32));
        }
        self.set_function(8, size - 8, true);
    }

    /// The (x, y) of every codeword module, in placement order: two-column strips from the right, alternately up
    /// and down, skipping the vertical timing column.
    fn placement_order(&self) -> Vec<(usize, usize)> {
        let mut order = Vec::new();
        let mut right = self.size as isize - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            for vert in 0..self.size {
                for j in 0..2 {
                    let x = (right - j) as usize;
                    let upward = (right + 1) & 2 == 0;
                    let y = if upward { self.size - 1 - vert } else { vert };
                    if !self.function[y * self.size + x] {
                        order.push((x, y));
                    }
                }
            }
            right -= 2;
        }
        order
    }

    fn draw_codewords(&mut self, data: &[u8]) {
        for (i, (x, y)) in self.placement_order().into_iter().enumerate() {
            // Modules past the last codeword (remainder bits) stay light.
            if let Some(&byte) = data.get(i / 8) {
                self.modules[y * self.size + x] = (byte >> (7 - i % 8)) & 1 != 0;
            }
        }
    }

    fn apply_mask(&mut self, mask: u8) {
        for y in 0..self.size {
            for x in 0..self.size {
                let i = y * self.size + x;
                if !self.function[i] && mask_bit(mask, x, y) {
                    self.modules[i] = !self.modules[i];
                }
            }
        }
    }

    /// The standard's four penalty rules: long runs, 2x2 blocks, finder-like patterns, and dark/light imbalance.
    fn penalty(&self) -> u32 {
        let n = self.size;
        let mut score = 0u32;
        let rows = (0..n).map(|y| (0..n).map(|x| self.is_dark(x, y)).collect::<Vec<_>>());
        let cols = (0..n).map(|x| (0..n).map(|y| self.is_dark(x, y)).collect::<Vec<_>>());
        const FINDER_LIKE: [bool; 11] = [
            true, false, true, true, true, false, true, false, false, false, false,
        ];
        for line in rows.chain(cols) {
            let mut run = 1u32;
            for w in line.windows(2) {
                if w[0] == w[1] {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += 3 + run - 5;
                    }
                    run = 1;
                }
            }
            if run >= 5 {
                score += 3 + run - 5;
            }
            for w in line.windows(11) {
                if w == FINDER_LIKE || w.iter().rev().eq(FINDER_LIKE.iter()) {
                    score += 40;
                }
            }
        }
        for y in 0..n - 1 {
            for x in 0..n - 1 {
                let c = self.is_dark(x, y);
                if c == self.is_dark(x + 1, y)
                    && c == self.is_dark(x, y + 1)
                    && c == self.is_dark(x + 1, y + 1)
                {
                    score += 3;
                }
            }
        }
        let total = n * n;
        let dark = self.modules.iter().filter(|&&d| d).count();
        let k = ((dark * 20).abs_diff(total * 10))
            .div_ceil(total)
            .saturating_sub(1);
        score + k as u32 * 10
    }

    /// The symbol as SVG: one unit per module, a white background with the quiet zone, and each run of dark modules
    /// in a row as one integer `<rect>`.
    pub fn to_svg(&self) -> String {
        let dim = self.size + 2 * QUIET_ZONE;
        let mut svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" width=\"{dim}\" height=\"{dim}\" \
             shape-rendering=\"crispEdges\"><rect width=\"{dim}\" height=\"{dim}\" fill=\"#ffffff\"/><g fill=\"#000000\">"
        );
        for y in 0..self.size {
            let mut x = 0;
            while x < self.size {
                if !self.is_dark(x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < self.size && self.is_dark(x, y) {
                    x += 1;
                }
                svg.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"1\"/>",
                    start + QUIET_ZONE,
                    y + QUIET_ZONE,
                    x - start
                ));
            }
        }
        svg.push_str("</g></svg>");
        svg
    }
}

/// `text` as an SVG QR code.
pub fn svg_for(text: &str) -> Result<String, QrError> {
    QrCode::encode(text).map(|qr| qr.to_svg())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reed_solomon_matches_the_standard_worked_example() {
        // "HELLO WORLD" as version 1-M (alphanumeric), the well-known worked example: 16 data codewords, 10 ECC.
        let data = [
            32, 91, 11, 120, 209, 114, 220, 77, 67, 64, 236, 17, 236, 17, 236, 17,
        ];
        assert_eq!(
            rs_remainder(&data, &rs_divisor(10)),
            [196, 35, 39, 119, 235, 215, 231, 226, 93, 23]
        );
    }

    #[test]
    fn format_bits_match_the_standard_table() {
        // Level M, masks 0 to 7 (ISO/IEC 18004 Table C.1).
        let table = [
            0b101010000010010,
            0b101000100100101,
            0b101111001111100,
            0b101101101001011,
            0b100010111111001,
            0b100000011001110,
            0b100111110010111,
            0b100101010100000,
        ];
        for (mask, want) in table.into_iter().enumerate() {
            assert_eq!(format_bits(mask as u8), want, "mask {mask}");
        }
    }

    #[test]
    fn capacities_and_codeword_counts_match_the_standard() {
        let raw: Vec<_> = (1..=6).map(|v| raw_data_modules(v) / 8).collect();
        assert_eq!(raw, [26, 44, 70, 100, 134, 172]);
        let data: Vec<_> = (1..=6).map(data_codewords).collect();
        assert_eq!(data, [16, 28, 44, 64, 86, 108]);
        for (len, version) in [
            (1, 1),
            (14, 1),
            (15, 2),
            (26, 2),
            (27, 3),
            (42, 3),
            (43, 4),
            (62, 4),
            (63, 5),
            (84, 5),
            (85, 6),
            (106, 6),
        ] {
            let qr = QrCode::encode(&"a".repeat(len)).unwrap();
            assert_eq!(
                (qr.version(), qr.size()),
                (version, version * 4 + 17),
                "{len} bytes"
            );
        }
    }

    #[test]
    fn rejects_empty_and_overlong_input() {
        assert_eq!(QrCode::encode("").unwrap_err(), QrError::Empty);
        assert_eq!(
            QrCode::encode(&"a".repeat(MAX_INPUT_BYTES + 1)).unwrap_err(),
            QrError::TooLong { len: 107 }
        );
        // Multi-byte characters count as their bytes.
        assert!(QrCode::encode(&"é".repeat(53)).is_ok());
        assert!(QrCode::encode(&"é".repeat(54)).is_err());
    }

    fn finder_at(qr: &QrCode, left: usize, top: usize) -> bool {
        (0..7).all(|dy| {
            (0..7).all(|dx| {
                // Distance from the pattern's edge: dark border, light ring, dark 3x3 core.
                let dist = [dx, dy, 6 - dx, 6 - dy].into_iter().min().unwrap_or(0);
                qr.is_dark(left + dx, top + dy) == (dist != 1)
            })
        })
    }

    #[test]
    fn function_patterns_are_where_the_standard_puts_them() {
        for url in [
            "https://192.168.5.13:47990",
            "https://[2403:581b:8899:0:fb47:2d60:c387:45dd]:47990",
            "x",
        ] {
            let qr = QrCode::encode(url).unwrap();
            let s = qr.size();
            assert!(
                finder_at(&qr, 0, 0) && finder_at(&qr, s - 7, 0) && finder_at(&qr, 0, s - 7),
                "{url}"
            );
            // Separators are light, timing patterns alternate, the dark module is dark.
            for i in 0..8 {
                assert!(
                    !qr.is_dark(7, i)
                        && !qr.is_dark(i, 7)
                        && !qr.is_dark(s - 8, i)
                        && !qr.is_dark(i, s - 8),
                    "{url}"
                );
            }
            for i in 8..s - 8 {
                assert_eq!(qr.is_dark(i, 6), i % 2 == 0, "{url}");
                assert_eq!(qr.is_dark(6, i), i % 2 == 0, "{url}");
            }
            assert!(qr.is_dark(8, s - 8));
            if qr.version() >= 2 {
                let c = s - 7;
                assert!(
                    qr.is_dark(c, c) && !qr.is_dark(c + 1, c) && qr.is_dark(c + 2, c + 2),
                    "alignment pattern"
                );
            }
            // Both copies of the format bits say level M and the chosen mask.
            let bits = format_bits(qr.mask());
            let mut first = Vec::new();
            (0..=5).for_each(|i| first.push(qr.is_dark(8, i)));
            first.extend([qr.is_dark(8, 7), qr.is_dark(8, 8), qr.is_dark(7, 8)]);
            (9..15).for_each(|i| first.push(qr.is_dark(14 - i, 8)));
            let mut second: Vec<_> = (0..8).map(|i| qr.is_dark(s - 1 - i, 8)).collect();
            (8..15).for_each(|i| second.push(qr.is_dark(8, s - 15 + i)));
            let want: Vec<_> = (0..15).map(|i| bit(bits, i)).collect();
            assert_eq!((first, second), (want.clone(), want), "{url}");
        }
    }

    /// Reads the data back the way a reader would after locating the symbol: unmask, collect codewords in placement
    /// order, de-interleave, check every block's Reed-Solomon remainder, and parse the byte-mode segment.
    fn read_back(qr: &QrCode) -> Vec<u8> {
        let mut plain = qr.clone();
        plain.apply_mask(qr.mask());
        let order = plain.placement_order();
        let raw = raw_data_modules(qr.version()) / 8;
        let stream: Vec<u8> = order
            .chunks(8)
            .take(raw)
            .map(|byte| {
                byte.iter().fold(0u8, |acc, &(x, y)| {
                    (acc << 1) | u8::from(plain.is_dark(x, y))
                })
            })
            .collect();
        let (blocks, ecc_len) = (BLOCKS[qr.version()], ECC_PER_BLOCK[qr.version()]);
        let data_per_block = (raw - ecc_len * blocks) / blocks;
        let mut data = Vec::new();
        for b in 0..blocks {
            let block: Vec<u8> = (0..data_per_block + ecc_len)
                .map(|i| stream[i * blocks + b])
                .collect();
            let (d, e) = block.split_at(data_per_block);
            assert_eq!(
                rs_remainder(d, &rs_divisor(ecc_len)),
                e,
                "block {b} checks out"
            );
            data.extend_from_slice(d);
        }
        assert_eq!(data[0] >> 4, 0b0100, "byte mode");
        let len = usize::from(((data[0] & 0x0F) << 4) | (data[1] >> 4));
        (0..len)
            .map(|i| (data[1 + i] << 4) | (data[2 + i] >> 4))
            .collect()
    }

    #[test]
    fn data_reads_back_for_every_length_and_version() {
        for len in [
            1, 7, 14, 15, 26, 27, 30, 42, 43, 52, 62, 63, 84, 85, 100, 106,
        ] {
            let text: String = (0..len)
                .map(|i| char::from(b"https://0123456789.:[]/abcdef"[i % 29]))
                .collect();
            let qr = QrCode::encode(&text).unwrap();
            assert_eq!(
                read_back(&qr),
                text.as_bytes(),
                "{len} bytes, version {}",
                qr.version()
            );
        }
    }

    #[test]
    fn the_same_text_gives_the_same_symbol() {
        let a = QrCode::encode("https://192.168.5.13:47990").unwrap();
        assert_eq!(a, QrCode::encode("https://192.168.5.13:47990").unwrap());
        assert_ne!(a, QrCode::encode("https://192.168.5.14:47990").unwrap());
    }

    #[test]
    fn svg_has_the_quiet_zone_and_integer_modules() {
        let qr = QrCode::encode("https://192.168.5.13:47990").unwrap();
        let svg = qr.to_svg();
        let dim = qr.size() + 2 * QUIET_ZONE;
        assert!(
            svg.starts_with(&format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\""
            )),
            "{svg}"
        );
        assert!(svg.ends_with("</g></svg>"));
        assert!(
            !svg.contains("script") && !svg.contains("href"),
            "shapes only"
        );
        // Every dark module is covered by exactly one rect, and every rect lies inside the symbol, off the quiet zone.
        let mut covered = vec![false; qr.size() * qr.size()];
        for rect in svg.split("<rect x=\"").skip(1) {
            let nums: Vec<usize> = rect.split('"').filter_map(|p| p.parse().ok()).collect();
            let (x, y, w) = (nums[0], nums[1], nums[2]);
            assert!(
                x >= QUIET_ZONE
                    && y >= QUIET_ZONE
                    && x + w <= QUIET_ZONE + qr.size()
                    && y < QUIET_ZONE + qr.size()
            );
            for dx in 0..w {
                let i = (y - QUIET_ZONE) * qr.size() + x - QUIET_ZONE + dx;
                assert!(!covered[i]);
                covered[i] = true;
            }
        }
        for y in 0..qr.size() {
            for x in 0..qr.size() {
                assert_eq!(covered[y * qr.size() + x], qr.is_dark(x, y), "({x},{y})");
            }
        }
        assert!(svg_for("").is_err());
    }
}
