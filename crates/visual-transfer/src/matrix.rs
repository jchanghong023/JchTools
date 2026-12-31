//! VFT 矩阵：193×193 数据区，四周各 4 格白边。四角各保留 17×17 格定位标，
//! 顶部保留四个 3×3 灰阶标。其余按行填入 35 个 RS 码字的逐列交织数据：每字节
//! 从最高位开始占 4 格，灰阶分别为 0/85/170/255；剩余格留白。

use super::packet::{self, Bytes, LANES, WORD_BYTES};

/// 解码所需的最小宽度和高度（像素），每个有效单元至少占一个像素。
pub const MIN_DECODE_SIZE: usize = 193;
const ACTIVE: usize = MIN_DECODE_SIZE;
const QUIET: usize = 4;
const MARK: usize = 17;
const LAST_MARK: usize = ACTIVE - MARK;
const PALETTE_X: usize = 20;
const LEVELS: [u8; 4] = [0, 85, 170, 255];
const CELLS: usize = LANES * WORD_BYTES * 4;

/// 含四周留白的正方形边长（单元格）。
pub const MATRIX_SIZE: usize = ACTIVE + 2 * QUIET;

#[derive(Clone, Copy)]
enum Format {
    Gray,
    Rgb,
    Rgba,
    Bgra,
}

impl Format {
    fn pixel_bytes(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Rgba | Self::Bgra => 4,
        }
    }
}

/// 自上向下、可包含行尾填充的借用画面；不保存、不复制截图。
#[derive(Clone, Copy)]
pub struct Image<'a> {
    width: usize,
    height: usize,
    stride: usize,
    pixels: &'a [u8],
    format: Format,
}

impl<'a> Image<'a> {
    pub fn gray(width: usize, height: usize, stride: usize, pixels: &'a [u8]) -> Option<Self> {
        Self::new(width, height, stride, pixels, Format::Gray)
    }

    pub fn rgb(width: usize, height: usize, stride: usize, pixels: &'a [u8]) -> Option<Self> {
        Self::new(width, height, stride, pixels, Format::Rgb)
    }

    pub fn rgba(width: usize, height: usize, stride: usize, pixels: &'a [u8]) -> Option<Self> {
        Self::new(width, height, stride, pixels, Format::Rgba)
    }

    pub fn bgra(width: usize, height: usize, stride: usize, pixels: &'a [u8]) -> Option<Self> {
        Self::new(width, height, stride, pixels, Format::Bgra)
    }

    fn new(width: usize, height: usize, stride: usize, pixels: &'a [u8], format: Format) -> Option<Self> {
        let row = width.checked_mul(format.pixel_bytes())?;
        let needed = height.checked_sub(1)?.checked_mul(stride)?.checked_add(row)?;
        (width != 0 && row <= stride && needed <= pixels.len()).then_some(Self {
            width, height, stride, pixels, format,
        })
    }

    fn luma(self, x: usize, y: usize) -> u8 {
        let index = y * self.stride + x * self.format.pixel_bytes();
        let first = self.pixels[index];
        let (red, blue) = match self.format {
            Format::Gray => return first,
            Format::Rgb | Format::Rgba => (first, self.pixels[index + 2]),
            Format::Bgra => (self.pixels[index + 2], first),
        };
        let green = self.pixels[index + 1];
        ((77 * u16::from(red) + 150 * u16::from(green) + 29 * u16::from(blue)) >> 8).to_le_bytes()[0]
    }
}

fn corner_coordinate(n: usize) -> Option<usize> {
    if n < MARK { Some(n) } else if n >= LAST_MARK { Some(n - LAST_MARK) } else { None }
}

fn fixed_cell(x: usize, y: usize) -> Option<u8> {
    if let (Some(x), Some(y)) = (corner_coordinate(x), corner_coordinate(y)) {
        let radius = x.abs_diff(MARK / 2).max(y.abs_diff(MARK / 2));
        return Some(if radius <= 2 || (5..=7).contains(&radius) { 0 } else { 255 });
    }
    if y < 3 && (PALETTE_X..PALETTE_X + 12).contains(&x) {
        return Some(LEVELS[(x - PALETTE_X) / 3]);
    }
    None
}

pub(super) fn encode(bytes: &Bytes) -> Vec<u8> {
    let words = packet::words(bytes);
    let mut matrix = vec![255; MATRIX_SIZE * MATRIX_SIZE];
    let mut cell = 0;
    for y in 0..ACTIVE {
        for x in 0..ACTIVE {
            let luma = if let Some(luma) = fixed_cell(x, y) {
                luma
            } else if cell < CELLS {
                let byte = cell / 4;
                let symbol = words[byte % LANES][byte / LANES] >> (6 - 2 * (cell % 4)) & 3;
                cell += 1;
                LEVELS[usize::from(symbol)]
            } else {
                255
            };
            matrix[(y + QUIET) * MATRIX_SIZE + x + QUIET] = luma;
        }
    }
    matrix
}

pub(super) fn decode(image: Image<'_>) -> Option<Bytes> {
    let mut grid = Grid::find(image)?;
    decode_grid(image, &grid).or_else(|| {
        let horizontal = refine_axis(&mut grid.x, &mut grid.dx, image.width);
        let vertical = refine_axis(&mut grid.y, &mut grid.dy, image.height);
        if horizontal || vertical { decode_grid(image, &grid) } else { None }
    })
}

fn decode_grid(image: Image<'_>, grid: &Grid) -> Option<Bytes> {
    let palette = grid.palette(image);
    // 缩放混合相邻像素时，最亮和最暗的单元只会向中间偏移，略扩大这两个判定区间。
    let blur_bias = (palette[3] - palette[0]) / 30;
    let boundaries = [
        palette[0].midpoint(palette[1]) + blur_bias,
        palette[1].midpoint(palette[2]),
        palette[2].midpoint(palette[3]) - blur_bias,
    ];
    let mut words = [[0; WORD_BYTES]; LANES];
    let mut cell = 0;
    for y in 0..ACTIVE {
        for x in 0..ACTIVE {
            if fixed_cell(x, y).is_some() || cell >= CELLS {
                continue;
            }
            let luma = grid.sample(image, x, y);
            let digit = u8::from(luma > boundaries[0]) + u8::from(luma > boundaries[1]) + u8::from(luma > boundaries[2]);
            let byte = cell / 4;
            words[byte % LANES][byte / LANES] |= digit << (6 - 2 * (cell % 4));
            cell += 1;
        }
    }
    packet::repair(&mut words)
}

#[derive(Clone, Copy)]
struct Mark {
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
    score: u16,
}

struct Grid {
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
}

impl Grid {
    fn find(image: Image<'_>) -> Option<Self> {
        if image.width < MIN_DECODE_SIZE || image.height < MIN_DECODE_SIZE {
            return None;
        }
        let threshold = contrast_threshold(image)?;
        let tl = find_mark(image, threshold, false, false)?;
        let tr = find_mark(image, threshold, true, false)?;
        let bl = find_mark(image, threshold, false, true)?;
        let br = find_mark(image, threshold, true, true)?;
        let dx = ((tr.x - tl.x) + (br.x - bl.x)) / (2.0 * as_f64(LAST_MARK));
        let dy = ((bl.y - tl.y) + (br.y - tr.y)) / (2.0 * as_f64(LAST_MARK));
        for mark in [tl, tr, bl, br] {
            if (mark.dx - dx).abs() > dx * 0.18 || (mark.dy - dy).abs() > dy * 0.18 {
                return None;
            }
        }
        if (tl.x - bl.x).abs().max((tr.x - br.x).abs()) > 1.5 * dx
            || (tl.y - tr.y).abs().max((bl.y - br.y).abs()) > 1.5 * dy
        {
            return None;
        }
        let first_cell = as_f64(MARK / 2) + 0.5;
        let x = f64::midpoint(tl.x, bl.x) - first_cell * dx;
        let y = f64::midpoint(tl.y, tr.y) - first_cell * dy;
        let last_cell = as_f64(ACTIVE) - 0.5;
        if x + 0.5 * dx < 0.0 || y + 0.5 * dy < 0.0
            || x + last_cell * dx >= as_f64(image.width) || y + last_cell * dy >= as_f64(image.height)
        {
            return None;
        }
        Some(Self { x, y, dx, dy })
    }

    fn sample(&self, image: Image<'_>, x: usize, y: usize) -> u8 {
        image.luma(pixel(self.x + (as_f64(x) + 0.5) * self.dx), pixel(self.y + (as_f64(y) + 0.5) * self.dy))
    }

    fn palette(&self, image: Image<'_>) -> [u8; 4] {
        // 从四个定位标取黑白基准，抗单个标记像素损坏。
        let mut dark = [0; 4];
        let mut light = [0; 4];
        for (i, dy) in [0, LAST_MARK].into_iter().enumerate() {
            for (j, dx) in [0, LAST_MARK].into_iter().enumerate() {
                dark[i * 2 + j] = self.sample(image, dx + 8, dy + 8);
                light[i * 2 + j] = self.sample(image, dx + 12, dy + 8);
            }
        }
        dark.sort_unstable();
        light.sort_unstable();
        let low = dark[1].midpoint(dark[2]);
        let high = light[1].midpoint(light[2]);
        let step = high.saturating_sub(low) / 3;
        let mut palette = [low, low + step, high - step, high];
        if step == 0 {
            return LEVELS;
        }
        for (digit, level) in palette.iter_mut().enumerate() {
            let mut swatch = [0; 9];
            for y in 0..3 {
                for x in 0..3 {
                    swatch[y * 3 + x] = self.sample(image, PALETTE_X + digit * 3 + x, y);
                }
            }
            swatch.sort_unstable();
            *level = swatch[4].clamp(level.saturating_sub(step / 3), level.saturating_add(step / 3));
        }
        palette
    }
}

// 每格不足两像素时，定位标边缘取整的误差可能使整列或整行落入相邻格。
// 最近邻按 floor(像素 * 格数 / 边长) 取源格，所以格边界在 ceil(格号 * 边长 / 格数)。
// 两端中心的取整误差之差小于一像素，折算到整幅边长不足两像素。
fn refine_axis(start: &mut f64, pitch: &mut f64, extent: usize) -> bool {
    if *pitch >= 2.0 {
        return false;
    }
    let first = *start + (as_f64(MARK) / 2.0) * *pitch;
    let last = first + as_f64(LAST_MARK) * *pitch;
    let estimate = pixel(*pitch * as_f64(MATRIX_SIZE));
    for size in estimate.saturating_sub(1).max(MATRIX_SIZE)..=(estimate + 2).min(extent) {
        if size.is_multiple_of(MATRIX_SIZE) {
            continue;
        }
        // 与 run_fit 相同，取外圈和中心的四条边；两端必须给出同一个整数偏移。
        let center = |base: usize| {
            let edges = [1, 6, MARK - 6, MARK - 1];
            let sum: usize = edges.into_iter().map(|edge| ((base + edge) * size).div_ceil(MATRIX_SIZE)).sum();
            as_f64(sum) / 4.0
        };
        let origin = first - center(QUIET);
        let offset = origin.round();
        if offset < 0.0 || offset + as_f64(size) > as_f64(extent)
            || (origin - offset).abs() > 0.01
            || (last - offset - center(QUIET + LAST_MARK)).abs() > 0.01
        {
            continue;
        }
        *pitch = as_f64(size) / as_f64(MATRIX_SIZE);
        *start = offset + as_f64(QUIET) * *pitch + 0.5;
        return true;
    }
    false
}

fn contrast_threshold(image: Image<'_>) -> Option<u8> {
    let mut low = 255;
    let mut high = 0;
    for y in (0..image.height).step_by((image.height / 20).max(1)) {
        for x in (0..image.width).step_by((image.width / 20).max(1)) {
            let value = image.luma(x, y);
            low = low.min(value);
            high = high.max(value);
        }
    }
    (high - low >= 30).then(|| low.midpoint(high))
}

fn find_mark(image: Image<'_>, threshold: u8, right: bool, bottom: bool) -> Option<Mark> {
    let (left, right_edge) = end_third(image.width, right);
    let (top, bottom_edge) = end_third(image.height, bottom);
    let mut best: Option<Mark> = None;
    let row_step = (image.height / MATRIX_SIZE).max(1);
    for y in (top..bottom_edge).step_by(row_step) {
        let mut edges = [left; 6];
        let mut dark = image.luma(left, y) <= threshold;
        for x in left + 1..right_edge {
            let next = image.luma(x, y) <= threshold;
            if next == dark {
                continue;
            }
            dark = next;
            edges.rotate_left(1);
            edges[5] = x;
            if dark || edges[0] == left {
                continue;
            }
            let Some((cx, dx)) = run_fit(edges, image.width) else { continue };
            let Some((cy, dy)) = vertical_run(image, pixel(cx), y, threshold) else { continue };
            let mut candidate = Mark { x: cx, y: cy, dx, dy, score: 0 };
            if let Some(score) = mark_score(image, threshold, candidate) {
                candidate.score = score;
                if best.is_none_or(|mark| score > mark.score) {
                    best = Some(candidate);
                }
            }
        }
    }
    best
}

fn end_third(length: usize, far: bool) -> (usize, usize) {
    if far { (length - length / 3, length) } else { (0, length / 3) }
}

fn run_fit(edges: [usize; 6], extent: usize) -> Option<(f64, f64)> {
    let pitch = as_f64(edges[5] - edges[0]) / 15.0;
    let max_pitch = as_f64(extent) / as_f64(ACTIVE) + 0.1;
    if !(0.9..=max_pitch).contains(&pitch) {
        return None;
    }
    for (pair, cells) in edges.windows(2).zip([3.0, 2.0, 5.0, 2.0, 3.0]) {
        if (as_f64(pair[1] - pair[0]) - cells * pitch).abs() > 0.85 + 0.15 * pitch {
            return None;
        }
    }
    // 外圈和中心同时估计标记中心，减小非整数缩放的取整误差。
    let center = (as_f64(edges[0]) + as_f64(edges[2]) + as_f64(edges[3]) + as_f64(edges[5])) / 4.0;
    Some((center, pitch))
}

fn vertical_run(image: Image<'_>, x: usize, y: usize, threshold: u8) -> Option<(f64, f64)> {
    let mut edges = [0; 6];
    let mut dark = true;
    let mut next = y;
    let mut prev = y;
    let max = (image.height / ACTIVE + 1) * 7;
    for i in 0..3 {
        let lower = next.saturating_sub(max);
        let upper = (prev + max).min(image.height - 1);
        let above = (lower..next).rev().find(|&y| (image.luma(x, y) <= threshold) != dark)?;
        let below = (prev + 1..=upper).find(|&y| (image.luma(x, y) <= threshold) != dark)?;
        edges[2 - i] = above + 1;
        edges[3 + i] = below;
        next = above;
        prev = below;
        dark = !dark;
    }
    run_fit(edges, image.height)
}

fn mark_score(image: Image<'_>, threshold: u8, mark: Mark) -> Option<u16> {
    let mut wrong = 0;
    let mut score = 0;
    for (y, ry) in [-6.0_f64, -4.0, 0.0, 4.0, 6.0].into_iter().zip([6, 4, 0, 4, 6]) {
        for (x, rx) in [-6.0_f64, -4.0, 0.0, 4.0, 6.0].into_iter().zip([6, 4, 0, 4, 6]) {
            let px = mark.x + x * mark.dx;
            let py = mark.y + y * mark.dy;
            if px < 0.0 || py < 0.0 || px >= as_f64(image.width) || py >= as_f64(image.height) {
                return None;
            }
            let value = image.luma(pixel(px), pixel(py));
            if (value <= threshold) == (rx.max(ry) != 4) {
                score += u16::from(value.abs_diff(threshold));
            } else {
                wrong += 1;
            }
        }
    }
    (wrong <= 2).then_some(score)
}

#[allow(clippy::cast_precision_loss)] // 像素坐标远小于 f64 可精确表示的整数范围。
fn as_f64(n: usize) -> f64 { n as f64 }

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 几何检测后取所在像素。
fn pixel(n: f64) -> usize { n as usize }
