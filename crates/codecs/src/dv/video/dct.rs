//! DV25 weighted frame and field DCT (IEC 61834-2:1998 §7.5–7.6).

use std::f32::consts::{FRAC_1_SQRT_2, PI};
use std::sync::OnceLock;

// Figure 35 gives the positions in scan order, numbered from one.
const FRAME_ORDER: [usize; 64] = [
    1, 2, 6, 7, 15, 16, 28, 29, 3, 5, 8, 14, 17, 27, 30, 43, 4, 9, 13, 18, 26, 31, 42, 44, 10, 12, 19, 25, 32, 41, 45, 54, 11, 20, 24, 33, 40, 46, 53, 55, 21,
    23, 34, 39, 47, 52, 56, 61, 22, 35, 38, 48, 51, 57, 60, 62, 36, 37, 49, 50, 58, 59, 63, 64,
];

const FIELD_ORDER: [usize; 64] = [
    1, 3, 7, 19, 21, 35, 37, 51, 5, 9, 17, 23, 33, 39, 49, 53, 11, 15, 25, 31, 41, 47, 55, 61, 13, 27, 29, 43, 45, 57, 59, 63, 2, 4, 8, 20, 22, 36, 38, 52, 6,
    10, 18, 24, 34, 40, 50, 54, 12, 16, 26, 32, 42, 48, 56, 62, 14, 28, 30, 44, 46, 58, 60, 64,
];

const fn scan(order: [usize; 64]) -> [usize; 64] {
    let mut out = [0; 64];
    let mut coord = 0;
    while coord < 64 {
        out[order[coord] - 1] = coord;
        coord += 1;
    }
    out
}
const SCAN: [[usize; 64]; 2] = [scan(FRAME_ORDER), scan(FIELD_ORDER)];

type Basis = [[f32; 8]; 8];

pub(super) struct Transform {
    frame: Basis,
    field: Basis,
    weight: [[f32; 64]; 2],
}

pub(super) fn transform() -> &'static Transform {
    static DCT: OnceLock<Transform> = OnceLock::new();
    DCT.get_or_init(|| {
        let normalise = |f| if f == 0 { 0.5 * FRAC_1_SQRT_2 } else { 0.5 };
        let frame = std::array::from_fn(|f| std::array::from_fn(|x| normalise(f) * ((f * (2 * x + 1)) as f32 * PI / 16.0).cos()));
        let field = std::array::from_fn(|v| {
            let u = v % 4;
            std::array::from_fn(|y| {
                let sign = if v >= 4 && y % 2 != 0 { -1.0 } else { 1.0 };
                sign * normalise(u) * ((u * (2 * (y / 2) + 1)) as f32 * PI / 8.0).cos()
            })
        });
        let cs = |n: u32| (n as f32 * PI / 16.0).cos();
        let w = [1.0, cs(4) / (4.0 * cs(7) * cs(2)), cs(4) / (2.0 * cs(6)), 0.5 / cs(5), 0.875, cs(4) / cs(3), cs(4) / cs(2), cs(4) / cs(1)];
        let weight = std::array::from_fn(|mode| {
            std::array::from_fn(|i| {
                let pos = SCAN[mode][i];
                let (v, h) = (pos / 8, pos % 8);
                if pos == 0 { 0.25 } else { w[h] * w[if mode == 1 { (v % 4) * 2 } else { v }] * 0.5 }
            })
        });
        Transform { frame, field, weight }
    })
}

// IEC 61834-2 Table 23. Equal adjacent rows share the same quantizer steps.
const STEPS: [[i16; 4]; 22] = [
    [1, 1, 1, 1],
    [1, 1, 1, 1],
    [1, 1, 1, 1],
    [1, 1, 1, 1],
    [1, 1, 1, 1],
    [1, 1, 1, 1],
    [1, 1, 1, 1],
    [1, 1, 1, 2],
    [1, 1, 2, 2],
    [1, 1, 2, 2],
    [1, 2, 2, 4],
    [1, 2, 2, 4],
    [2, 2, 4, 4],
    [2, 2, 4, 4],
    [2, 4, 4, 8],
    [2, 4, 4, 8],
    [4, 4, 8, 8],
    [4, 4, 8, 8],
    [4, 8, 8, 16],
    [4, 8, 8, 16],
    [8, 8, 16, 16],
    [8, 8, 16, 16],
];

pub(super) fn quant_steps(qno: u8, class: u8) -> [i16; 4] {
    let row = usize::from(15 - qno) + [0, 3, 6, 5][usize::from(class)];
    // Class 3 shifts AC coefficients right one bit ahead of the regular quantization.
    STEPS[row].map(|step| step * if class == 3 { 2 } else { 1 })
}

pub(super) fn area(i: usize) -> usize {
    usize::from(i >= 6) + usize::from(i >= 21) + usize::from(i >= 43)
}

impl Transform {
    pub(super) fn inverse(&self, codes: &[i16; 64], field: bool, qno: u8, class: u8) -> [u8; 64] {
        let mode = usize::from(field);
        let vertical = if field { &self.field } else { &self.frame };
        let steps = quant_steps(qno, class);
        let mut coeff = [[0.0; 8]; 8];
        for (i, &value) in codes.iter().enumerate() {
            let pos = SCAN[mode][i];
            let step = if i == 0 { 1 } else { steps[area(i)] };
            coeff[pos / 8][pos % 8] = f32::from(value) * f32::from(step) / self.weight[mode][i];
        }
        let horizontal: [[f32; 8]; 8] = std::array::from_fn(|v| std::array::from_fn(|x| coeff[v].iter().zip(&self.frame).map(|(c, m)| c * m[x]).sum()));
        std::array::from_fn(|i| {
            let (y, x) = (i / 8, i % 8);
            let pixel = horizontal.iter().zip(vertical).map(|(row, m)| row[x] * m[y]).sum::<f32>();
            (pixel + 128.0).round().clamp(0.0, 255.0) as u8
        })
    }

    pub(super) fn forward(&self, pixels: &[u8; 64]) -> [i16; 64] {
        let horizontal: [[f32; 8]; 8] = std::array::from_fn(|y| {
            std::array::from_fn(|h| pixels[y * 8..y * 8 + 8].iter().zip(&self.frame[h]).map(|(&p, m)| (f32::from(p) - 128.0) * m).sum())
        });
        std::array::from_fn(|i| {
            let pos = SCAN[0][i];
            let (v, h) = (pos / 8, pos % 8);
            let c = horizontal.iter().zip(&self.frame[v]).map(|(row, m)| row[h] * m).sum::<f32>();
            let limit = if i == 0 { 255.0 } else { 511.0 };
            (c * self.weight[0][i]).round().clamp(-limit, limit) as i16
        })
    }
}
