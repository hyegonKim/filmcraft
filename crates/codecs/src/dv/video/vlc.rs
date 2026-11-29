//! DV25 AC codes, IEC 61834-2:1998 Table 25 and SMPTE 314M-2005 Table 25.

pub(super) enum Symbol {
    End,
    Coefficient { run: u8, amplitude: u8 },
}

struct Group {
    first: u16,
    values: &'static [(u8, u8)],
}

// The prefixes of each length are consecutive. A nonzero amplitude has one more bit for sign.
// The entry with amplitude 255 in the four-bit group stands for EOB.
const SHORT: [Group; 11] = [
    Group { first: 0, values: &[(0, 1)] },
    Group { first: 2, values: &[(0, 2)] },
    Group { first: 6, values: &[(0, 255), (1, 1), (0, 3), (0, 4)] },
    Group { first: 20, values: &[(2, 1), (1, 2), (0, 5), (0, 6)] },
    Group { first: 48, values: &[(3, 1), (4, 1), (0, 7), (0, 8)] },
    Group { first: 104, values: &[(5, 1), (6, 1), (2, 2), (1, 3), (1, 4), (0, 9), (0, 10), (0, 11)] },
    Group {
        first: 224,
        values: &[(7, 1), (8, 1), (9, 1), (10, 1), (3, 2), (4, 2), (2, 3), (1, 5), (1, 6), (1, 7), (0, 12), (0, 13), (0, 14), (0, 15), (0, 16), (0, 17)],
    },
    Group {
        first: 480,
        values: &[(11, 1), (12, 1), (13, 1), (14, 1), (5, 2), (6, 2), (3, 3), (4, 3), (2, 4), (2, 5), (1, 8), (0, 18), (0, 19), (0, 20), (0, 21), (0, 22)],
    },
    Group { first: 992, values: &[(5, 3), (3, 4), (3, 5), (2, 6), (1, 9), (1, 10), (1, 11)] },
    Group { first: 1998, values: &[(0, 0), (1, 0), (6, 3), (4, 4), (3, 6), (1, 12), (1, 13), (1, 14)] },
    Group {
        first: 4012,
        values: &[
            (2, 0),
            (3, 0),
            (4, 0),
            (5, 0),
            (7, 2),
            (8, 2),
            (9, 2),
            (10, 2),
            (7, 3),
            (8, 3),
            (4, 5),
            (3, 7),
            (2, 7),
            (2, 8),
            (2, 9),
            (2, 10),
            (2, 11),
            (1, 15),
            (1, 16),
            (1, 17),
        ],
    },
];

pub(super) fn symbol(prefix: u16, bits: u8) -> Option<Symbol> {
    if bits == 4 && prefix == 0b0110 {
        return Some(Symbol::End);
    }
    let (run, amplitude) = match bits {
        2..=12 => {
            let group = &SHORT[usize::from(bits - 2)];
            let index = usize::from(prefix.checked_sub(group.first)?);
            *group.values.get(index)?
        }
        13 if prefix >> 6 == 0b1111110 => ((prefix & 63) as u8, 0),
        15 if prefix >> 8 == 0b1111111 && prefix & 255 != 0 => (0, (prefix & 255) as u8),
        _ => return None,
    };
    // The short forms are preferred on encode. On decode also accept their long equivalents
    // for the same coefficient and reject runs that cannot fit any 8x8 block.
    (run <= 61).then_some(Symbol::Coefficient { run, amplitude })
}

#[derive(Clone, Copy)]
pub(super) struct Code {
    pub bits: u16,
    pub len: u8,
}

const EMPTY: Code = Code { bits: 0, len: 0 };
pub(super) const END: Code = Code { bits: 0b0110, len: 4 };

const ENCODE: [[Code; 23]; 15] = {
    let mut table = [[EMPTY; 23]; 15];
    let mut group = 0;
    while group < SHORT.len() {
        let mut index = 0;
        while index < SHORT[group].values.len() {
            let (run, amplitude) = SHORT[group].values[index];
            if amplitude < 23 {
                table[run as usize][amplitude as usize] = Code { bits: SHORT[group].first + index as u16, len: group as u8 + 2 };
            }
            index += 1;
        }
        group += 1;
    }
    table
};

pub(super) fn magnitude(run: u8, amplitude: u8) -> Option<Code> {
    let code = ENCODE.get(usize::from(run)).and_then(|row| row.get(usize::from(amplitude))).copied().unwrap_or(EMPTY);
    if code.len > 0 {
        return Some(code);
    }
    if amplitude == 0 {
        return Some(Code { bits: (0b1111110 << 6) | u16::from(run), len: 13 });
    }
    if run == 0 {
        return Some(Code { bits: (0b1111111 << 8) | u16::from(amplitude), len: 15 });
    }
    None
}
