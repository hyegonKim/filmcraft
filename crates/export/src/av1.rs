//! Native AV1 Main export through rav1e. MP4 binding follows AOMedia AV1-ISOBMFF v1.

use filmcraft_isobmff::{Av1Config, CodecConfig, FourCc, SampleEntry};
use filmcraft_time::FrameRate;
use rav1e::prelude::{ChromaSampling, ColorDescription, ColorPrimaries, MatrixCoefficients, PixelRange, Rational, TransferCharacteristics};
use rav1e::{Config, Context, EncoderConfig, EncoderStatus, Frame};

use crate::convert::covers;
use crate::{EncodedPacket, EncoderFrame, ExportError, ExportSettings, Format, Result, VideoEncoder, rgba_to_yuv420_8};

struct Av1Encoder {
    context: Context<u8>,
    entry: SampleEntry,
    size: (u16, u16),
    timescale: u32,
    duration: u32,
    sent: u64,
    received: u64,
    planes: [Vec<u8>; 3],
}

impl Av1Encoder {
    fn new(width: u32, height: u32, rate: FrameRate, settings: &ExportSettings) -> Result<Self> {
        let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
            return Err(ExportError::Unsupported("AV1 dimensions must fit an MP4 sample entry".into()));
        };
        let (Ok(timescale), Ok(duration)) = (u32::try_from(rate.num), u32::try_from(rate.den)) else {
            return Err(ExportError::Unsupported("invalid AV1 frame rate".into()));
        };
        if timescale == 0 || duration == 0 {
            return Err(ExportError::Unsupported("invalid AV1 frame rate".into()));
        }
        if settings.pixel_aspect.is_some_and(|(num, den)| num != den) {
            return Err(ExportError::Unsupported("AV1 export requires square pixels".into()));
        }
        let mut config = EncoderConfig::with_speed_preset(8);
        config.width = usize::from(width);
        config.height = usize::from(height);
        config.time_base = Rational::new(u64::from(duration), u64::from(timescale));
        config.bit_depth = 8;
        config.chroma_sampling = ChromaSampling::Cs420;
        config.pixel_range = PixelRange::Limited;
        config.color_description = Some(ColorDescription {
            color_primaries: ColorPrimaries::BT709,
            transfer_characteristics: TransferCharacteristics::BT709,
            matrix_coefficients: MatrixCoefficients::BT709,
        });
        // A low-latency stream has one presentation-ordered packet per input frame.
        config.low_latency = true;
        config.bitrate =
            i32::try_from(settings.bitrate_kbps.saturating_mul(1000)).map_err(|_| ExportError::Unsupported("AV1 target bitrate is out of range".into()))?;
        config.max_key_frame_interval = u64::from(settings.keyframe_distance.unwrap_or(48).max(1));
        config.min_key_frame_interval = 0;
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let threads = if settings.max_threads == 0 { cores.min(16) } else { (settings.max_threads as usize).min(cores) };
        let context: Context<u8> = Config::new()
            .with_encoder_config(config)
            .with_threads(threads)
            .new_context()
            .map_err(|e| ExportError::Unsupported(format!("AV1 configuration: {e}")))?;
        let config = Av1Config::parse(&context.container_sequence_header()).map_err(|e| ExportError::Encode(format!("AV1 configuration record: {e}")))?;
        let mut entry = SampleEntry::video(FourCc(*b"av01"), CodecConfig::Av1(config), width, height);
        settings.signal.apply_to(&mut entry, false);
        Ok(Self { context, entry, size: (width, height), timescale, duration, sent: 0, received: 0, planes: Default::default() })
    }

    fn receive(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        for _ in 0..=self.sent.saturating_sub(self.received).saturating_mul(2) {
            match self.context.receive_packet() {
                Ok(packet) if packet.input_frameno == self.received && self.received < self.sent => {
                    self.received += 1;
                    packets.push(EncodedPacket {
                        data: packet.data,
                        key: packet.frame_type == rav1e::prelude::FrameType::KEY,
                        duration: self.duration,
                        composition_offset: 0,
                    });
                }
                Ok(_) => return Err(ExportError::Encode("AV1 packets arrived out of presentation order".into())),
                Err(EncoderStatus::Encoded) => continue,
                Err(EncoderStatus::NeedMoreData | EncoderStatus::LimitReached) => return Ok(packets),
                Err(e) => return Err(ExportError::Encode(format!("AV1 packet: {e}"))),
            }
        }
        Err(ExportError::Encode("AV1 encoder did not finish draining its queued frames".into()))
    }
}

impl VideoEncoder for Av1Encoder {
    fn sample_entry(&self) -> SampleEntry {
        self.entry.clone()
    }

    fn timescale(&self) -> u32 {
        self.timescale
    }

    fn encode(&mut self, f: &EncoderFrame) -> Result<Vec<EncodedPacket>> {
        let (w, h) = (usize::from(self.size.0), usize::from(self.size.1));
        if (f.width, f.height) != (u32::from(self.size.0), u32::from(self.size.1)) || f.hdr.is_some() || !covers(f.rgba.len(), w, h, 4) {
            return Err(ExportError::Encode("AV1 requires a complete SDR picture matching the output dimensions".into()));
        }
        let [y, u, v] = &mut self.planes;
        crate::timed(crate::Stage::Convert, || rgba_to_yuv420_8(f.rgba, w, h, y, u, v));
        let mut frame = self.context.new_frame();
        for ((dst, src), stride) in frame.planes.iter_mut().zip([y, u, v]).zip([w, w.div_ceil(2), w.div_ceil(2)]) {
            dst.copy_from_raw_u8(src, stride, 1);
        }
        self.context.send_frame(frame).map_err(|e| ExportError::Encode(format!("AV1 input: {e}")))?;
        self.sent += 1;
        self.receive()
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        self.context.send_frame(None::<std::sync::Arc<Frame<u8>>>).map_err(|e| ExportError::Encode(format!("AV1 flush: {e}")))?;
        let packets = self.receive()?;
        if self.received != self.sent {
            return Err(ExportError::Encode("AV1 encoder did not return every submitted frame".into()));
        }
        Ok(packets)
    }
}

pub(crate) fn factory(format: Format, width: u32, height: u32, rate: FrameRate, settings: &ExportSettings) -> Option<Result<Box<dyn VideoEncoder>>> {
    (format == Format::Av1).then(|| Av1Encoder::new(width, height, rate, settings).map(|encoder| Box::new(encoder) as Box<dyn VideoEncoder>))
}
