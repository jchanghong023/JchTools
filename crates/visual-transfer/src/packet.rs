//! VFT 数据包及逐列交织的系统型 RS(255,239)。GF(256) 本原多项式 0x11d，
//! 生成多项式的根为 α⁰…α¹⁵（α = 2）。每个码字可修正最多 8 个错误字节。

use sha2::{Digest, Sha256};

pub(super) const LANES: usize = 35;
pub(super) const WORD_BYTES: usize = 255;
const DATA: usize = 239;
const PARITY: usize = WORD_BYTES - DATA;
const CORRECTABLE: usize = PARITY / 2;
const PACKET_BYTES: usize = LANES * DATA;
const NAME_START: usize = 46;
const SHORT_NAME_BYTES: usize = 255;
// 一个合法 Windows 文件名最多 255 个 UTF-16 单元，转 UTF-8 后最多占 765 字节。
pub(super) const NAME_BYTES: usize = 3 * SHORT_NAME_BYTES;
const HASH_START: usize = PACKET_BYTES - 32;

/// 使用短名称布局 (VFT1) 时，一个满载帧的净文件字节数。
pub const PAYLOAD_BYTES: usize = Layout::Short.capacity();

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Short,
    Long,
}

impl Layout {
    pub(super) fn for_name(name: &[u8]) -> Self {
        if name.len() <= SHORT_NAME_BYTES {
            Self::Short
        } else {
            Self::Long
        }
    }

    const fn data_start(self) -> usize {
        NAME_START + match self {
            Self::Short => SHORT_NAME_BYTES,
            Self::Long => NAME_BYTES,
        }
    }

    pub(super) const fn capacity(self) -> usize {
        HASH_START - self.data_start()
    }

    pub(super) fn frame_count(self, total: usize) -> usize {
        total.div_ceil(self.capacity()).max(1)
    }
}

pub(super) type Bytes = [u8; PACKET_BYTES];
pub(super) type Word = [u8; WORD_BYTES];

pub(super) struct Frame<'a> {
    pub(super) index: usize,
    pub(super) total: usize,
    pub(super) name: &'a [u8],
    pub(super) digest: [u8; 32],
    pub(super) payload: &'a [u8],
    pub(super) layout: Layout,
}

pub(super) fn encode(name: &[u8], payload: &[u8], digest: [u8; 32], index: usize) -> Bytes {
    let mut bytes = [0; PACKET_BYTES];
    let layout = Layout::for_name(name);
    bytes[..4].copy_from_slice(match layout {
        Layout::Short => b"VFT1",
        Layout::Long => b"VFT2",
    });
    // 调用方已检查文件大小、帧索引和名称；固定以小端写入。
    bytes[4..8].copy_from_slice(&payload.len().to_le_bytes()[..4]);
    bytes[8..12].copy_from_slice(&index.to_le_bytes()[..4]);
    bytes[12..44].copy_from_slice(&digest);
    bytes[44..46].copy_from_slice(&name.len().to_le_bytes()[..2]);
    bytes[NAME_START..NAME_START + name.len()].copy_from_slice(name);
    let capacity = layout.capacity();
    let start = index * capacity;
    let chunk = &payload[start..(start + capacity).min(payload.len())];
    let data_start = layout.data_start();
    bytes[data_start..data_start + chunk.len()].copy_from_slice(chunk);
    seal(&mut bytes);
    bytes
}

pub(super) fn decode(bytes: &Bytes) -> Option<Frame<'_>> {
    let layout = match &bytes[..4] {
        b"VFT1" => Layout::Short,
        b"VFT2" => Layout::Long,
        _ => return None,
    };
    if Sha256::digest(&bytes[..HASH_START]).as_slice() != &bytes[HASH_START..] {
        return None;
    }
    let name_length = usize::from(u16::from_le_bytes(bytes[44..46].try_into().ok()?));
    let data_start = layout.data_start();
    // 同一文件名只能使用一种分片大小，防止不同布局的分片混入同一次接收。
    let name = if matches!(layout, Layout::Long) && name_length <= SHORT_NAME_BYTES {
        &[]
    } else {
        bytes[NAME_START..data_start].get(..name_length).unwrap_or_default()
    };
    Some(Frame {
        total: usize::try_from(u32::from_le_bytes(bytes[4..8].try_into().ok()?)).ok()?,
        index: usize::try_from(u32::from_le_bytes(bytes[8..12].try_into().ok()?)).ok()?,
        digest: bytes[12..44].try_into().ok()?,
        name,
        payload: &bytes[data_start..HASH_START],
        layout,
    })
}

pub(super) fn seal(bytes: &mut Bytes) {
    let (body, checksum) = bytes.split_at_mut(HASH_START);
    checksum.copy_from_slice(&Sha256::digest(body));
}

// 预计算常见乘法，既避免逐位长除，也不用初始化运行时全局状态。
const FIELD: ([u8; 510], [usize; 256]) = field_tables();

#[allow(clippy::cast_lossless)] // 常量求值中用上转换索引。
const fn field_tables() -> ([u8; 510], [usize; 256]) {
    let mut exp = [0; 510];
    let mut log = [0; 256];
    let mut value = 1_u8;
    let mut i = 0;
    while i < 255 {
        exp[i] = value;
        exp[i + 255] = value;
        log[value as usize] = i;
        value = if value & 0x80 == 0 { value << 1 } else { (value << 1) ^ 0x1d };
        i += 1;
    }
    (exp, log)
}

#[allow(clippy::cast_lossless)] // 在同一常量切面中复用 GF 运算。
const fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 { 0 } else { FIELD.0[FIELD.1[a as usize] + FIELD.1[b as usize]] }
}

fn div(a: u8, b: u8) -> u8 {
    if a == 0 { 0 } else { FIELD.0[255 + FIELD.1[usize::from(a)] - FIELD.1[usize::from(b)]] }
}

const GENERATOR: [u8; PARITY + 1] = generator();

const fn generator() -> [u8; PARITY + 1] {
    let mut p = [0; PARITY + 1];
    p[0] = 1;
    let mut i = 0;
    while i < PARITY {
        let mut j = i + 1;
        while j > 0 {
            p[j] ^= mul(p[j - 1], FIELD.0[i]);
            j -= 1;
        }
        i += 1;
    }
    p
}

pub(super) fn words(bytes: &Bytes) -> [Word; LANES] {
    let mut output = [[0; WORD_BYTES]; LANES];
    for (data, word) in bytes.chunks_exact(DATA).zip(&mut output) {
        word[..DATA].copy_from_slice(data);
        for i in 0..DATA {
            let factor = word[i];
            if factor != 0 {
                for (slot, coefficient) in word[i + 1..=i + PARITY].iter_mut().zip(&GENERATOR[1..]) {
                    *slot ^= mul(factor, *coefficient);
                }
            }
        }
        word[..DATA].copy_from_slice(data);
    }
    output
}

pub(super) fn repair(words: &mut [Word; LANES]) -> Option<Bytes> {
    let mut bytes = [0; PACKET_BYTES];
    for (data, word) in bytes.chunks_exact_mut(DATA).zip(words) {
        correct(word)?;
        data.copy_from_slice(&word[..DATA]);
    }
    Some(bytes)
}

fn correct(word: &mut Word) -> Option<()> {
    let syndrome: [u8; PARITY] = std::array::from_fn(|i| {
        let root = FIELD.0[i];
        word.iter().fold(0, |value, &b| mul(value, root) ^ b)
    });
    if syndrome.iter().all(|&s| s == 0) {
        return Some(());
    }
    let (locator, errors) = locate(&syndrome);
    if !(1..=CORRECTABLE).contains(&errors) {
        return None;
    }
    let mut positions = [0; CORRECTABLE];
    let mut count = 0;
    for i in 0..WORD_BYTES {
        let inverse = FIELD.0[255 - (WORD_BYTES - 1 - i)];
        let value = locator[..=errors].iter().rev().fold(0, |value, &b| mul(value, inverse) ^ b);
        if value == 0 {
            *positions.get_mut(count)? = i;
            count += 1;
        }
    }
    if count != errors {
        return None;
    }
    // 以最前面的错误综合值组成 Vandermonde 方程，解每个已知位置的错误幅度。
    let mut system = [[0; CORRECTABLE + 1]; CORRECTABLE];
    for (power, row) in system[..errors].iter_mut().enumerate() {
        for (coefficient, &position) in row[..errors].iter_mut().zip(&positions) {
            *coefficient = FIELD.0[((WORD_BYTES - 1 - position) * power) % 255];
        }
        row[errors] = syndrome[power];
    }
    for col in 0..errors {
        let pivot = (col..errors).find(|&row| system[row][col] != 0)?;
        system.swap(col, pivot);
        let pivot = system[col][col];
        for item in &mut system[col][col..=errors] {
            *item = div(*item, pivot);
        }
        let normalized = system[col];
        for (i, row) in system[..errors].iter_mut().enumerate() {
            let scale = row[col];
            if i != col && scale != 0 {
                for (item, &coefficient) in row[col..=errors].iter_mut().zip(&normalized[col..=errors]) {
                    *item ^= mul(scale, coefficient);
                }
            }
        }
    }
    for (&position, row) in positions[..errors].iter().zip(&system) {
        word[position] ^= row[errors];
    }
    Some(())
}

// Berlekamp–Massey 从错误综合值求最短递推；多项式系数按低次到高次存储。
fn locate(syndrome: &[u8; PARITY]) -> ([u8; PARITY + 1], usize) {
    let mut current = [0; PARITY + 1];
    let mut previous = [0; PARITY + 1];
    current[0] = 1;
    previous[0] = 1;
    let mut degree = 0;
    let mut gap = 1;
    let mut baseline = 1;
    for (i, &value) in syndrome.iter().enumerate() {
        let delta = (1..=degree).fold(value, |sum, j| sum ^ mul(current[j], syndrome[i - j]));
        if delta == 0 {
            gap += 1;
            continue;
        }
        let before = current;
        let scale = div(delta, baseline);
        for (slot, factor) in current[gap..].iter_mut().zip(previous) {
            *slot ^= mul(scale, factor);
        }
        if 2 * degree <= i {
            degree = i + 1 - degree;
            previous = before;
            baseline = delta;
            gap = 1;
        } else {
            gap += 1;
        }
    }
    (current, degree)
}
