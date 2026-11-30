//! Assign JPEG-family essence labels to the existing frame-wrapped CDCI, PCM and index layout.

use std::io::{self, Read, Seek, SeekFrom, Write};

/// The picture container, coding and content package element specified by an MXF mapping.
pub(crate) struct PictureLabels {
    container: [u8; 16],
    coding: [u8; 16],
    item: [u8; 16],
}

pub(crate) const JPEG_XS: PictureLabels = PictureLabels {
    container: *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x0d\x01\x03\x01\x02\x21\x01\x00",
    coding: *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x04\x01\x02\x02\x03\x08\x02\x00",
    item: *b"\x06\x0e\x2b\x34\x01\x02\x01\x01\x0d\x01\x03\x01\x15\x01\x1a\x01",
};

// SMPTE ST 422:2022 §6.1–6.3, progressive P1 wrapping and unrestricted Part 1 coding.
pub(crate) const JPEG_2000: PictureLabels = PictureLabels {
    container: *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x0d\x01\x03\x01\x02\x0c\x06\x00",
    coding: *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x04\x01\x02\x02\x03\x01\x01\x7f",
    item: *b"\x06\x0e\x2b\x34\x01\x02\x01\x01\x0d\x01\x03\x01\x15\x01\x08\x01",
};

// The craft-media writer generates this CDCI layout using its ProRes 422 mapping. The fields
// replaced below have identical sizes, which preserves the partition, index and essence offsets.
const CRAFT_PICTURE_CONTAINER: [u8; 16] = *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x0d\x01\x03\x01\x02\x1c\x01\x00";
const CRAFT_PICTURE_CODING: [u8; 16] = *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x04\x01\x02\x02\x03\x06\x03\x00";
const CRAFT_PICTURE_ITEM: [u8; 16] = *b"\x06\x0e\x2b\x34\x01\x02\x01\x01\x0d\x01\x03\x01\x15\x01\x17\x01";

const METADATA_LIMIT: u64 = 1024 * 1024;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected MXF metadata while assigning picture essence labels")
}

fn replace_label_batch(batch: &mut [u8], labels: &PictureLabels) -> io::Result<()> {
    let (header, items) = batch.split_first_chunk_mut::<8>().ok_or_else(invalid)?;
    let count = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if header[4..] != [0, 0, 0, 16] || count.checked_mul(16) != Some(items.len()) {
        return Err(invalid());
    }
    for label in items.as_chunks_mut::<16>().0 {
        if *label == CRAFT_PICTURE_CONTAINER {
            *label = labels.container;
        }
    }
    Ok(())
}

fn relabel_set(mut local: &mut [u8], class: u8, labels: &PictureLabels) -> io::Result<()> {
    while !local.is_empty() {
        let (header, rest) = local.split_first_chunk_mut::<4>().ok_or_else(invalid)?;
        let tag = u16::from_be_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let (field, next) = rest.split_at_mut_checked(len).ok_or_else(invalid)?;
        match (class, tag) {
            (0x2f, 0x3b0a) => replace_label_batch(field, labels)?,
            (0x28, 0x3004) if field == CRAFT_PICTURE_CONTAINER => field.copy_from_slice(&labels.container),
            (0x28, 0x3201) if field == CRAFT_PICTURE_CODING => field.copy_from_slice(&labels.coding),
            (0x3b, 0x4804) if field == &CRAFT_PICTURE_ITEM[12..] => field.copy_from_slice(&labels.item[12..]),
            _ => {}
        }
        local = next;
    }
    Ok(())
}

fn ber_length(out: &mut impl Read, first: u8) -> io::Result<u64> {
    if first < 0x80 {
        return Ok(u64::from(first));
    }
    let n = usize::from(first & 0x7f);
    if !(1..=8).contains(&n) {
        return Err(invalid());
    }
    let mut bytes = [0u8; 8];
    out.read_exact(&mut bytes[8 - n..])?;
    Ok(u64::from_be_bytes(bytes))
}

pub(crate) fn apply(out: &mut (impl Read + Write + Seek), labels: &PictureLabels) -> io::Result<()> {
    let end = out.seek(SeekFrom::End(0))?;
    let mut offset = 0;
    let mut pictures = 0u64;
    while offset < end {
        out.seek(SeekFrom::Start(offset))?;
        let mut head = [0u8; 17];
        out.read_exact(&mut head)?;
        let key = &head[..16];
        let size = ber_length(out, head[16])?;
        let start = out.stream_position()?;
        let next = start.checked_add(size).filter(|&n| n <= end).ok_or_else(invalid)?;
        if key == CRAFT_PICTURE_ITEM {
            out.seek(SeekFrom::Start(offset))?;
            out.write_all(&labels.item)?;
            pictures += 1;
        } else {
            let partition = key[..13] == *b"\x06\x0e\x2b\x34\x02\x05\x01\x01\x0d\x01\x02\x01\x01" && matches!(key[13], 2..=4);
            let set = key[..14] == *b"\x06\x0e\x2b\x34\x02\x53\x01\x01\x0d\x01\x01\x01\x01\x01" && matches!(key[14], 0x2f | 0x28 | 0x3b);
            if partition || set {
                if size > METADATA_LIMIT {
                    return Err(invalid());
                }
                let mut value = vec![0; size as usize];
                out.read_exact(&mut value)?;
                if partition {
                    replace_label_batch(value.get_mut(80..).ok_or_else(invalid)?, labels)?;
                } else {
                    relabel_set(&mut value, key[14], labels)?;
                }
                out.seek(SeekFrom::Start(start))?;
                out.write_all(&value)?;
            }
        }
        offset = next;
    }
    if pictures == 0 {
        return Err(invalid());
    }
    out.seek(SeekFrom::End(0))?;
    Ok(())
}
