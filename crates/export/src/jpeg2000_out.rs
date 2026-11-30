//! Lossless JPEG 2000 Part 1 in Matroska (RGB8) or MXF (10-bit 4:2:2).

use std::{sync::Arc, sync::atomic::Ordering};

use craft_media::matroska::{Color, MkvWriter, MuxOptions, TrackKind, TrackSpec};
use filmcraft_codecs::jpeg2000::{MATROSKA_CODEC_ID, MAX_PIXELS};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::{Tick, TimeRange};
use openjp2::{ColorSpace, EncodeOptions, Encoder, Image, ImageComponent};

use crate::audio_out::{AudioOut, interleave};
use crate::pcm::{self, PcmContainer};
use crate::{ExportError, ExportSettings, Out, Progress, Result, frame_span, pipeline::Pipeline};

const NS: i64 = 1_000_000_000;

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let pipe = Pipeline::new(project.clone(), seq, settings, false)?;
    let pixels = u64::from(pipe.w) * u64::from(pipe.h);
    if pixels > MAX_PIXELS {
        return Err(ExportError::Unsupported("JPEG 2000 frame exceeds the supported pixel count".into()));
    }
    let (first, end) = frame_span(pipe.rate, range);
    let frames = (end - first) as u64;
    let mut video = TrackSpec::new(TrackKind::Video, MATROSKA_CODEC_ID);
    video.video_size = Some((pipe.w, pipe.h));
    video.default_duration_ns = Some(pipe.rate.tick_of(1).to_units_floor(NS) as u64);
    video.color = Some(Color {
        matrix_coefficients: Some(0),
        bits_per_channel: Some(8),
        range: Some(2),
        primaries: Some(1),
        transfer_characteristics: Some(13),
        ..Default::default()
    });
    let mut tracks = vec![video];
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let mut audio = settings.has_audio().then(|| AudioOut::new(project.clone(), seq, settings, range)).transpose()?;
    let fmt = settings.audio.sample_format();
    if let Some(a) = &mut audio {
        a.measure(settings, sources, &cancelled)?;
        *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = a.loudness;
        let codec = if fmt.is_float() { "A_PCM/FLOAT/IEEE" } else { "A_PCM/INT/LIT" };
        let mut track = TrackSpec::new(TrackKind::Audio, codec);
        track.audio = Some((f64::from(a.sr), a.channels as u64, Some(u64::from(fmt.bits()))));
        tracks.push(track);
    }
    if !settings.part_of_batch {
        progress.total.store(frames, Ordering::Relaxed);
        progress.set_status("Exporting JPEG 2000");
    }
    let mux_options = MuxOptions { timestamp_scale: 1_000, writing_app: "FilmCraft".into(), ..Default::default() };
    let mux_error = |e| ExportError::Io(format!("Matroska: {e}"));
    let mut mux = MkvWriter::new(Out::create(settings)?, tracks, mux_options).map_err(mux_error)?;
    let resolutions = 1 + pipe.w.min(pipe.h).ilog2().min(5) as i32;
    let options = EncodeOptions { num_resolutions: Some(resolutions), ..Default::default() };
    let encode_error = |e| ExportError::Encode(format!("JPEG 2000: {e}"));
    let audio_start = audio.as_ref().map_or(0, |a| a.out);
    let mut pcm_bytes = Vec::new();
    for frame_index in first..end {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let index = frame_index - first;
        let rgba = pipe.frame(frame_index, sources).0;
        let components = (0..3)
            .map(|i| ImageComponent::new(pipe.w, pipe.h, 8, false, rgba.as_chunks::<4>().0.iter().map(|p| i32::from(p[i])).collect()))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(encode_error)?;
        let picture = Image::new(pipe.w, pipe.h, ColorSpace::Srgb, components).map_err(encode_error)?;
        let data = Encoder::encode(&picture, &options).map_err(encode_error)?;
        let pts = pipe.rate.tick_of(index).to_units_floor(NS);
        let next = pipe.rate.tick_of(index + 1);
        let duration = (next.to_units_floor(NS) - pts) as u64;
        mux.write_frame(0, pts, true, &data, Some(duration)).map_err(mux_error)?;
        if let Some(a) = &mut audio {
            let sr = i64::from(a.sr);
            let until = audio_start.saturating_add(next.to_units_floor(sr));
            let start = a.out;
            if let Some(planes) = a.pull(until, sources) {
                pcm_bytes.clear();
                pcm::encode(PcmContainer::Wav, &interleave(&planes), fmt, &mut pcm_bytes);
                let pts = Tick::from_units(start - audio_start, sr).to_units_floor(NS);
                let duration = Tick::from_units(a.out - start, sr).to_units_floor(NS);
                mux.write_frame(1, pts, true, &pcm_bytes, Some(duration as u64)).map_err(mux_error)?;
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    Ok((mux.finish().map_err(mux_error)?.finish(settings)?, frames))
}

pub(crate) fn mxf_factory(
    format: crate::Format,
    width: u32,
    height: u32,
    rate: filmcraft_time::FrameRate,
    settings: &ExportSettings,
) -> Option<Result<Box<dyn crate::VideoEncoder>>> {
    if format != crate::Format::Jpeg2000Mxf {
        return None;
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 || pixels > MAX_PIXELS || !width.is_multiple_of(2) || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return Some(Err(ExportError::Unsupported("JPEG 2000 MXF requires bounded dimensions and an even width for 4:2:2".into())));
    }
    let options = EncodeOptions {
        format: openjp2::Format::J2k,
        irreversible: false,
        use_mct: false,
        threads: settings.max_threads as usize,
        num_resolutions: Some(1 + (width / 2).min(height).ilog2().min(5) as i32),
        ..Default::default()
    };
    let pixels = pixels as usize;
    Some(Ok(Box::new(MxfEncoder { width, height, rate, options, planes: [vec![0; pixels], vec![0; pixels / 2], vec![0; pixels / 2]] })))
}

struct MxfEncoder {
    width: u32,
    height: u32,
    rate: filmcraft_time::FrameRate,
    options: EncodeOptions,
    planes: [Vec<u16>; 3],
}

impl crate::VideoEncoder for MxfEncoder {
    fn sample_entry(&self) -> filmcraft_isobmff::SampleEntry {
        use filmcraft_isobmff::{CodecConfig, FourCc, SampleEntry};
        let fourcc = FourCc(*b"mjp2");
        SampleEntry::video(fourcc, CodecConfig::Unknown { fourcc, raw: Vec::new() }, self.width as u16, self.height as u16)
    }

    fn timescale(&self) -> u32 {
        self.rate.num as u32
    }

    fn encode(&mut self, frame: &crate::EncoderFrame<'_>) -> Result<Vec<crate::EncodedPacket>> {
        let error = |e| ExportError::Encode(format!("JPEG 2000 MXF: {e}"));
        let [y, cb, cr] = &mut self.planes;
        crate::convert::rgba_to_yuv422_10(frame.rgba, self.width as usize, self.height as usize, y, cb, cr);
        let components = self
            .planes
            .iter()
            .zip([1, 2, 2])
            .map(|(plane, dx)| {
                let mut component =
                    ImageComponent::new(self.width / dx, self.height, 10, false, plane.iter().copied().map(i32::from).collect()).map_err(error)?;
                component.dx = dx;
                Ok(component)
            })
            .collect::<Result<Vec<_>>>()?;
        let image = Image::new(self.width, self.height, ColorSpace::Sycc, components).map_err(error)?;
        let data = Encoder::encode(&image, &self.options).map_err(error)?;
        Ok(vec![crate::EncodedPacket { data, key: true, duration: self.rate.den as u32, composition_offset: 0 }])
    }

    fn flush(&mut self) -> Result<Vec<crate::EncodedPacket>> {
        Ok(Vec::new())
    }
}
