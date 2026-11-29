//! Video-segment coefficient distribution, IEC 61834-2:1998 §7.7–7.8.

use super::dct;
use super::vlc::{self, Code, Symbol};
use super::{BLOCKS_PER_MACROBLOCK, BLOCKS_PER_SEGMENT, MACROBLOCKS_PER_SEGMENT, invalid};
use filmcraft_media::Result;

// Four Y blocks of 14 bytes and two chroma blocks of 10 bytes, each with a 12-bit header.
const BLOCK_BYTES: [usize; BLOCKS_PER_MACROBLOCK] = [14, 14, 14, 14, 10, 10];
const AC_BUDGET: usize = MACROBLOCKS_PER_SEGMENT * (76 * 8 - BLOCKS_PER_MACROBLOCK * 12);

#[derive(Clone, Copy)]
struct Cell {
    start: usize,
    end: usize,
}

fn cell_offsets(offsets: [usize; MACROBLOCKS_PER_SEGMENT]) -> [Cell; BLOCKS_PER_SEGMENT] {
    std::array::from_fn(|index| {
        let block = index % BLOCKS_PER_MACROBLOCK;
        let header = offsets[index / BLOCKS_PER_MACROBLOCK] + 4 + BLOCK_BYTES[..block].iter().sum::<usize>();
        Cell { start: header * 8 + 12, end: (header + BLOCK_BYTES[block]) * 8 }
    })
}

fn bit(bytes: &[u8], index: usize) -> u8 {
    (bytes[index / 8] >> (7 - index % 8)) & 1
}

fn set_bit(bytes: &mut [u8], index: usize, value: u8) {
    let mask = 1 << (7 - index % 8);
    let byte = &mut bytes[index / 8];
    *byte = (*byte & !mask) | (value * mask);
}

#[derive(Clone, Copy)]
pub(super) struct CodedBlock {
    pub codes: [i16; 64],
    pub field: bool,
    pub qno: u8,
    pub class: u8,
    next: usize,
    prefix: u16,
    bits: u8,
    pending: Option<(u8, u8)>,
    done: bool,
}

impl CodedBlock {
    fn new(frame: &[u8], block: Cell, qno: u8) -> Self {
        let header = block.start / 8 - 1;
        let word = u16::from_be_bytes([frame[header], frame[header + 1]]);
        let mut codes = [0; 64];
        codes[0] = word as i16 >> 7;
        Self { codes, field: word & 0x40 != 0, qno, class: ((word >> 4) & 3) as u8, next: 1, prefix: 0, bits: 0, pending: None, done: false }
    }

    fn feed(&mut self, frame: &[u8], cell: &mut Cell) -> Result<()> {
        while cell.start < cell.end && !self.done {
            let value = bit(frame, cell.start);
            cell.start += 1;
            if let Some((run, amplitude)) = self.pending.take() {
                self.next += usize::from(run);
                let destination = self.codes.get_mut(self.next).ok_or_else(|| invalid("AC coefficient outside its DCT block"))?;
                *destination = i16::from(amplitude) * if value == 0 { 1 } else { -1 };
                self.next += 1;
                continue;
            }
            self.prefix = (self.prefix << 1) | u16::from(value);
            self.bits += 1;
            let Some(symbol) = vlc::symbol(self.prefix, self.bits) else {
                if self.bits == 15 {
                    return Err(invalid("invalid video variable-length code"));
                }
                continue;
            };
            self.prefix = 0;
            self.bits = 0;
            match symbol {
                Symbol::End => self.done = true,
                Symbol::Coefficient { run, amplitude: 0 } => {
                    self.next += usize::from(run) + 1;
                    if self.next > self.codes.len() {
                        return Err(invalid("zero run outside its DCT block"));
                    }
                }
                Symbol::Coefficient { run, amplitude } => self.pending = Some((run, amplitude)),
            }
        }
        Ok(())
    }
}

// A codeword can straddle two cells. The prefix (or pending sign bit) stays with its block.
fn decode_tails(frame: &[u8], blocks: &mut [CodedBlock], cells: &mut [Cell]) -> Result<()> {
    let mut tails = cells.iter_mut();
    let mut cell = tails.next();
    for block in blocks.iter_mut().filter(|b| !b.done) {
        while !block.done {
            let Some(tail) = cell.as_deref_mut() else { return Ok(()) };
            block.feed(frame, tail)?;
            if tail.start == tail.end {
                cell = tails.next();
            }
        }
    }
    Ok(())
}

pub(super) fn decode(frame: &[u8], offsets: [usize; MACROBLOCKS_PER_SEGMENT]) -> Result<[CodedBlock; BLOCKS_PER_SEGMENT]> {
    let mut cells = cell_offsets(offsets);
    let mut blocks = std::array::from_fn(|i| CodedBlock::new(frame, cells[i], frame[offsets[i / BLOCKS_PER_MACROBLOCK] + 3] & 15));
    for (block, cell) in blocks.iter_mut().zip(&mut cells) {
        block.feed(frame, cell)?;
    }
    for (group, tails) in blocks.as_chunks_mut::<BLOCKS_PER_MACROBLOCK>().0.iter_mut().zip(cells.as_chunks_mut::<BLOCKS_PER_MACROBLOCK>().0) {
        decode_tails(frame, group, tails)?;
    }
    decode_tails(frame, &mut blocks, &mut cells)?;
    if blocks.iter().any(|block| !block.done) {
        return Err(invalid("video segment ended before an AC end-of-block code"));
    }
    Ok(blocks)
}

pub(super) struct WeightedBlock {
    coeffs: [i16; 64],
    class: u8,
}

impl WeightedBlock {
    pub(super) fn new(coeffs: [i16; 64], colour: u8) -> Self {
        let max = coeffs[1..].iter().map(|c| c.unsigned_abs()).max().unwrap_or(0);
        let class = (max / 12).min(3) as u8;
        Self { coeffs, class: (class + colour).min(3) }
    }
}

struct Packet {
    // In the longest case, 63 nonzero coefficients use 16 bits each, followed by EOB.
    // Replacing a nonzero coefficient with zeros never increases that upper bound.
    data: [u8; 128],
    len: usize,
    used: usize,
}

impl Packet {
    const fn new() -> Self {
        Self { data: [0; 128], len: 0, used: 0 }
    }

    fn push(&mut self, code: Code) {
        for shift in (0..code.len).rev() {
            set_bit(&mut self.data, self.len, ((code.bits >> shift) & 1) as u8);
            self.len += 1;
        }
    }

    fn coefficient(&mut self, run: u8, value: i16) -> Result<()> {
        let amplitude = value.unsigned_abs() as u8;
        let code = match vlc::magnitude(run, amplitude) {
            Some(code) => code,
            None => {
                let skip = vlc::magnitude(run - 1, 0).ok_or_else(|| invalid("unrepresentable video zero run"))?;
                self.push(skip);
                vlc::magnitude(0, amplitude).ok_or_else(|| invalid("unrepresentable video coefficient"))?
            }
        };
        self.push(Code { bits: (code.bits << 1) | u16::from(value < 0), len: code.len + 1 });
        Ok(())
    }

    fn quantize(&mut self, block: &WeightedBlock, qno: u8, limit: usize) -> Result<()> {
        self.len = 0;
        let steps = dct::quant_steps(qno, block.class);
        let mut run = 0;
        for (i, &coeff) in block.coeffs.iter().enumerate().take(limit).skip(1) {
            let step = steps[dct::area(i)];
            let magnitude = ((coeff.abs() + step / 2) / step).min(255);
            if magnitude == 0 {
                run += 1;
            } else {
                self.coefficient(run, magnitude * coeff.signum())?;
                run = 0;
            }
        }
        self.push(vlc::END);
        Ok(())
    }

    fn copy_to(&mut self, frame: &mut [u8], cell: &mut Cell) {
        let count = (self.len - self.used).min(cell.end - cell.start);
        for i in 0..count {
            set_bit(frame, cell.start + i, bit(&self.data, self.used + i));
        }
        self.used += count;
        cell.start += count;
    }
}

fn packets_fit(packets: &mut [Packet], blocks: &[WeightedBlock], qno: u8, limit: usize) -> Result<bool> {
    let mut bits = 0;
    for (packet, block) in packets.iter_mut().zip(blocks) {
        packet.quantize(block, qno, limit)?;
        bits += packet.len;
        if bits > AC_BUDGET {
            return Ok(false);
        }
    }
    Ok(true)
}

fn choose_quantizer(packets: &mut [Packet], blocks: &[WeightedBlock]) -> Result<u8> {
    for qno in (0..=15).rev() {
        if packets_fit(packets, blocks, qno, 64)? {
            return Ok(qno);
        }
    }
    // High-frequency noise can exceed the segment budget even at the coarsest QNO.
    // Retain the lower frequencies and DC, which always fit.
    for limit in (1..64).rev().step_by(4).chain(std::iter::once(1)) {
        if packets_fit(packets, blocks, 0, limit)? {
            return Ok(0);
        }
    }
    Err(invalid("video coefficients exceed the fixed DV25 segment size"))
}

fn encode_tails(frame: &mut [u8], packets: &mut [Packet], cells: &mut [Cell]) {
    let mut tails = cells.iter_mut();
    let mut cell = tails.next();
    for packet in packets {
        while packet.used < packet.len {
            let Some(tail) = cell.as_deref_mut() else { return };
            packet.copy_to(frame, tail);
            if tail.start == tail.end {
                cell = tails.next();
            }
        }
    }
}

pub(super) fn encode(frame: &mut [u8], offsets: [usize; MACROBLOCKS_PER_SEGMENT], blocks: &[WeightedBlock; BLOCKS_PER_SEGMENT]) -> Result<()> {
    let mut packets: [Packet; BLOCKS_PER_SEGMENT] = std::array::from_fn(|_| Packet::new());
    let qno = choose_quantizer(&mut packets, blocks)?;
    for offset in offsets {
        frame[offset + 3] = qno;
    }
    let mut cells = cell_offsets(offsets);
    for ((packet, cell), block) in packets.iter_mut().zip(&mut cells).zip(blocks) {
        let header = cell.start / 8 - 1;
        let dc = ((block.coeffs[0] as u16 & 511) << 7) | (u16::from(block.class) << 4);
        let [hi, lo] = dc.to_be_bytes();
        frame[header..header + 2].copy_from_slice(&[hi, lo | 15]);
        packet.copy_to(frame, cell);
    }
    for (group, tails) in packets.as_chunks_mut::<BLOCKS_PER_MACROBLOCK>().0.iter_mut().zip(cells.as_chunks_mut::<BLOCKS_PER_MACROBLOCK>().0) {
        encode_tails(frame, group, tails);
    }
    encode_tails(frame, &mut packets, &mut cells);
    if packets.iter().any(|packet| packet.used < packet.len) {
        return Err(invalid("unwritten DV25 video coefficients"));
    }
    Ok(())
}
