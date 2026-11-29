//! SD DV25 video, IEC 61834-2:1998 §7 and Annex B, with SMPTE 314M-2005 for 525/60.

mod dct;
mod segment;
mod vlc;

use filmcraft_media::{MediaError, Result};

use super::{BLOCK, Dv25, SEQUENCE, WIDTH, block_id, invalid};

pub(super) const VIDEO_BLOCKS: usize = 135;
const MACROBLOCKS_PER_SEGMENT: usize = 5;
const BLOCKS_PER_MACROBLOCK: usize = 6;
const BLOCKS_PER_SEGMENT: usize = MACROBLOCKS_PER_SEGMENT * BLOCKS_PER_MACROBLOCK;

pub(super) const fn video_slot(block: usize) -> usize {
    7 + block + block / 15
}

fn offsets(sequence: usize, segment: usize) -> [usize; MACROBLOCKS_PER_SEGMENT] {
    std::array::from_fn(|i| sequence * SEQUENCE + video_slot(segment * MACROBLOCKS_PER_SEGMENT + i) * BLOCK)
}

struct Macroblock {
    x: usize,
    y: usize,
    wide: bool,
    folded: bool,
}

impl Macroblock {
    fn at(system: Dv25, sequence: usize, position: usize, block: usize) -> Self {
        // Each segment draws one macroblock from each of five superblocks.
        let row = (sequence + [2, 6, 8, 0, 4][block]) % system.sequences();
        let col = [2, 1, 3, 0, 4][block];
        if system == Dv25::Pal {
            let x = position / 3;
            let y = position % 3;
            let y = if x.is_multiple_of(2) { y } else { 2 - y };
            return Self { x: (col * 9 + x) * 16, y: (row * 3 + y) * 16, wide: false, folded: false };
        }
        if col == 4 && position >= 24 {
            return Self { x: 704, y: row * 48 + (position - 24) * 16, wide: false, folded: true };
        }
        // The two pairs of superblocks straddle a column of 32x8 macroblocks.
        // The last superblock ends in three 16x16 macroblocks at the right edge.
        let base = [0, 4, 9, 13, 18][col];
        let (x, y) = if col % 2 == 0 {
            let (x, y) = (position / 6, position % 6);
            (base + x, if x.is_multiple_of(2) { y } else { 5 - y })
        } else if position < 3 {
            (base, 3 + position)
        } else {
            let i = position - 3;
            let (x, y) = (i / 6, i % 6);
            (base + 1 + x, if x.is_multiple_of(2) { 5 - y } else { y })
        };
        Self { x: x * 32, y: (row * 6 + y) * 8, wide: true, folded: false }
    }

    fn block(&self, system: Dv25, index: usize) -> Location {
        if index < 4 {
            let (cols, rows) = if self.wide { (index, 0) } else { (index % 2, index / 2) };
            return Location { plane: 0, x: self.x + 8 * cols, y: self.y + 8 * rows, folded: false };
        }
        let (x_factor, y_factor) = factors(system);
        Location { plane: 6 - index, x: self.x / x_factor, y: self.y / y_factor, folded: self.folded }
    }
}

struct Location {
    plane: usize,
    x: usize,
    y: usize,
    folded: bool,
}

impl Location {
    fn index(&self, i: usize, stride: usize) -> usize {
        let (x, y) = (i % 8, i / 8);
        if self.folded { (self.y + y + (x / 4) * 8) * stride + self.x + x % 4 } else { (self.y + y) * stride + self.x + x }
    }
}

const fn factors(system: Dv25) -> (usize, usize) {
    match system {
        Dv25::Ntsc => (4, 1),
        Dv25::Pal => (2, 2),
    }
}

struct Planes {
    planes: [Vec<u8>; 3],
    strides: [usize; 3],
}

impl Planes {
    fn new(system: Dv25) -> Self {
        let (sx, sy) = factors(system);
        let (width, height) = (WIDTH as usize, system.height() as usize);
        let strides = [width, width / sx, width / sx];
        let chroma_len = strides[1] * (height / sy);
        Self { planes: [vec![16; width * height], vec![128; chroma_len], vec![128; chroma_len]], strides }
    }

    fn from_rgba(system: Dv25, rgba: &[u8]) -> Result<Self> {
        let width = WIDTH as usize;
        if rgba.len() != width * system.height() as usize * 4 {
            return Err(invalid("DV25 input must be a complete 720-pixel-wide RGBA frame"));
        }
        let mut image = Self::new(system);
        let [luma, blue, red] = &mut image.planes;
        let (sx, sy) = factors(system);
        let c_width = image.strides[1];
        for (i, p) in rgba.as_chunks::<4>().0.iter().enumerate() {
            let [r, g, b] = std::array::from_fn(|c| i32::from(p[c]));
            luma[i] = (16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)).clamp(16, 235) as u8;
        }
        for (i, (cb, cr)) in blue.iter_mut().zip(red).enumerate() {
            let x = (i % c_width) * sx;
            let y = (i / c_width) * sy;
            let mut u = 0;
            let mut v = 0;
            for row in y..y + sy {
                for col in x..x + sx {
                    let pos = (row * width + col) * 4;
                    let [r, g, b] = std::array::from_fn(|c| i32::from(rgba[pos + c]));
                    u += -38 * r - 74 * g + 112 * b;
                    v += 112 * r - 94 * g - 18 * b;
                }
            }
            // Both systems use one chroma sample for four luma samples.
            *cb = (128 + ((u + 512) >> 10)).clamp(16, 240) as u8;
            *cr = (128 + ((v + 512) >> 10)).clamp(16, 240) as u8;
        }
        Ok(image)
    }

    fn write(&mut self, loc: &Location, pixels: &[u8; 64]) {
        let dst = &mut self.planes[loc.plane];
        for (i, &value) in pixels.iter().enumerate() {
            dst[loc.index(i, self.strides[loc.plane])] = value;
        }
    }

    fn read(&self, loc: &Location) -> [u8; 64] {
        let src = &self.planes[loc.plane];
        std::array::from_fn(|i| src[loc.index(i, self.strides[loc.plane])])
    }
}

/// Return the coded Y, Cb and Cr planes at their original sampling rates.
pub(super) fn decode(system: Dv25, frame: &[u8]) -> Result<[Vec<u8>; 3]> {
    system.frame_header(frame)?;
    let mut planes = Planes::new(system);
    let transform = dct::transform();
    for sequence in 0..system.sequences() {
        if filmcraft_media::cancel::cancelled() {
            return Err(MediaError::Cancelled);
        }
        for block in 0..VIDEO_BLOCKS {
            if !block_id(frame, sequence, video_slot(block), 4, block as u8) {
                return Err(invalid("invalid video DIF block ID"));
            }
        }
        for position in 0..VIDEO_BLOCKS / MACROBLOCKS_PER_SEGMENT {
            let blocks = segment::decode(frame, offsets(sequence, position))?;
            for (i, block) in blocks.iter().enumerate() {
                let loc = Macroblock::at(system, sequence, position, i / BLOCKS_PER_MACROBLOCK).block(system, i % BLOCKS_PER_MACROBLOCK);
                let pixels = transform.inverse(&block.codes, block.field, block.qno, block.class);
                planes.write(&loc, &pixels);
            }
        }
    }
    Ok(planes.planes)
}

pub(super) fn encode(system: Dv25, rgba: &[u8], frame: &mut [u8]) -> Result<()> {
    let planes = Planes::from_rgba(system, rgba)?;
    let transform = dct::transform();
    for sequence in 0..system.sequences() {
        for position in 0..VIDEO_BLOCKS / MACROBLOCKS_PER_SEGMENT {
            let blocks = std::array::from_fn(|i| {
                let index = i % BLOCKS_PER_MACROBLOCK;
                let loc = Macroblock::at(system, sequence, position, i / BLOCKS_PER_MACROBLOCK).block(system, index);
                let pixels = planes.read(&loc);
                let chroma_class = index.saturating_sub(3) as u8;
                segment::WeightedBlock::new(transform.forward(&pixels), chroma_class)
            });
            segment::encode(frame, offsets(sequence, position), &blocks)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macroblocks_cover_all_planes_exactly_once() {
        for system in [Dv25::Ntsc, Dv25::Pal] {
            let mut planes = Planes::new(system);
            for plane in &mut planes.planes {
                plane.fill(0);
            }
            for sequence in 0..system.sequences() {
                for position in 0..VIDEO_BLOCKS / MACROBLOCKS_PER_SEGMENT {
                    for macroblock in 0..MACROBLOCKS_PER_SEGMENT {
                        let mb = Macroblock::at(system, sequence, position, macroblock);
                        for block in 0..BLOCKS_PER_MACROBLOCK {
                            let loc = mb.block(system, block);
                            assert_eq!(planes.read(&loc), [0; 64]);
                            planes.write(&loc, &[1; 64]);
                        }
                    }
                }
            }
            assert!(planes.planes.iter().flatten().all(|&p| p == 1));
        }
    }
}
