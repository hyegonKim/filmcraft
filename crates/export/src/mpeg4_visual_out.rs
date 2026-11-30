//! ISO/IEC 14496-2:2004 MPEG-4 Visual with a Part 14 mp4v sample entry.

use filmcraft_isobmff::{CodecConfig, FourCc, SampleEntry};
use filmcraft_time::FrameRate;
use oxideav_core::{CodecId, CodecParameters, Frame, Rational, VideoFrame, VideoPlane};

use crate::{EncodedPacket, EncoderFrame, ExportError, ExportSettings, Format, Result, VideoEncoder, rgba_to_yuv420_8};

const MP4V: FourCc = FourCc(*b"mp4v");

fn error(message: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("MPEG-4 Visual: {message}"))
}

fn descriptor(tag: u8, bytes: &[u8], out: &mut Vec<u8>) {
    let n = bytes.len();
    out.extend_from_slice(&[tag, 0x80 | ((n >> 21) as u8 & 0x7f), 0x80 | ((n >> 14) as u8 & 0x7f), 0x80 | ((n >> 7) as u8 & 0x7f), (n as u8) & 0x7f]);
    out.extend_from_slice(bytes);
}

fn sample_entry(w: u16, h: u16, config: &[u8]) -> SampleEntry {
    // Visual object type 0x20, visual stream type 4, no claimed bitrate when using fixed QP.
    let mut decoder = vec![0x20, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    descriptor(5, config, &mut decoder);
    let mut es = vec![0, 1, 0];
    descriptor(4, &decoder, &mut es);
    descriptor(6, &[2], &mut es);
    let mut esds = vec![0; 4];
    descriptor(3, &es, &mut esds);

    let mut raw = vec![0; 78];
    raw[6..8].copy_from_slice(&1u16.to_be_bytes());
    raw[24..26].copy_from_slice(&w.to_be_bytes());
    raw[26..28].copy_from_slice(&h.to_be_bytes());
    raw[28..36].copy_from_slice(b"\x00\x48\x00\x00\x00\x48\x00\x00");
    raw[40..42].copy_from_slice(&1u16.to_be_bytes());
    raw[42..47].copy_from_slice(b"\x04MP4V");
    raw[74..78].copy_from_slice(b"\x00\x18\xff\xff");
    raw.extend_from_slice(&(esds.len() as u32 + 8).to_be_bytes());
    raw.extend_from_slice(b"esds");
    raw.extend_from_slice(&esds);
    // Export conversion is limited-range BT.709, including when the frame is SD-sized.
    raw.extend_from_slice(b"\x00\x00\x00\x13colrnclx\x00\x01\x00\x01\x00\x01\x00");
    SampleEntry::video(MP4V, CodecConfig::Unknown { fourcc: MP4V, raw }, w, h)
}

pub(crate) fn factory(format: Format, w: u32, h: u32, rate: FrameRate, settings: &ExportSettings) -> Option<Result<Box<dyn VideoEncoder>>> {
    if format != Format::Mpeg4Visual {
        return None;
    }
    Some(Encoder::new(w, h, rate, settings).map(|e| Box::new(e) as Box<dyn VideoEncoder>))
}

struct Encoder {
    inner: Box<dyn oxideav_core::Encoder>,
    dims: (u16, u16),
    entry: SampleEntry,
    configured: bool,
    timescale: u32,
    duration: u32,
    planes: [Vec<u8>; 3],
}

impl Encoder {
    fn new(w: u32, h: u32, rate: FrameRate, settings: &ExportSettings) -> Result<Self> {
        if w < 16 || h < 16 || !w.is_multiple_of(2) || !h.is_multiple_of(2) || w > 4094 || h > 4094 {
            return Err(ExportError::Unsupported("MPEG-4 Visual requires even dimensions from 16 through 4094".into()));
        }
        let timescale = u32::try_from(rate.num).map_err(error)?;
        let duration = u32::try_from(rate.den).map_err(error)?;
        let qp = 1 + u32::from(100 - settings.quality.clamp(1, 100)) * 30 / 99;
        let mut params = CodecParameters::video(CodecId::new("mpeg4video"));
        params.width = Some(w);
        params.height = Some(h);
        params.frame_rate = Some(Rational::new(rate.num, rate.den));
        params.options = params.options.set("qp", qp.to_string()).set("bf", "0").set("gop-size", settings.keyframe_distance.unwrap_or(12).to_string());
        let inner = oxideav_mpeg4video::make_encoder(&params).map_err(error)?;
        let dims = (w as u16, h as u16);
        let config = &inner.output_params().extradata;
        let (entry, configured) = (sample_entry(dims.0, dims.1, config), !config.is_empty());
        Ok(Self { inner, dims, entry, configured, timescale, duration, planes: Default::default() })
    }

    fn drain(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        loop {
            let packet = match self.inner.receive_packet() {
                Ok(packet) => packet,
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => return Ok(packets),
                Err(e) => return Err(error(e)),
            };
            if !self.configured {
                let config = &self.inner.output_params().extradata;
                let prefix = if config.is_empty() {
                    let end = packet.data.windows(4).position(|w| w == b"\x00\x00\x01\xb6").ok_or_else(|| error("missing VOP"))?;
                    &packet.data[..end]
                } else {
                    config.as_slice()
                };
                if prefix.is_empty() || prefix.len() > 1024 * 1024 {
                    return Err(error("invalid decoder configuration"));
                }
                self.entry = sample_entry(self.dims.0, self.dims.1, prefix);
                self.configured = true;
            }
            packets.push(EncodedPacket { data: packet.data, key: packet.flags.keyframe, duration: self.duration, composition_offset: 0 });
        }
    }
}

impl VideoEncoder for Encoder {
    fn sample_entry(&self) -> SampleEntry {
        self.entry.clone()
    }
    fn timescale(&self) -> u32 {
        self.timescale
    }

    fn encode(&mut self, f: &EncoderFrame) -> Result<Vec<EncodedPacket>> {
        let (w, h) = (f.width as usize, f.height as usize);
        let [y, cb, cr] = &mut self.planes;
        rgba_to_yuv420_8(f.rgba, w, h, y, cb, cr);
        let planes = self.planes.iter().zip([w, w / 2, w / 2]).map(|(data, stride)| VideoPlane { stride, data: data.clone() }).collect();
        let pts = i64::try_from(f.index).map_err(error)?;
        self.inner.send_frame(&Frame::Video(VideoFrame { pts: Some(pts), planes })).map_err(error)?;
        self.drain()
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        self.inner.flush().map_err(error)?;
        self.drain()
    }
}
