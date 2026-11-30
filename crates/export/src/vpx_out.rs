//! Native VP8 and VP9 software export, muxed in Matroska with optional PCM audio.

use std::{sync::Arc, sync::atomic::Ordering};

use craft_media::matroska::{Color, MkvWriter, MuxOptions, TrackKind, TrackSpec};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::{Tick, TimeRange};
use rayon::prelude::*;
use zvidlib_core::{
    Codec, CodecProfile, ColorRange, CpuFrameSource, EncodedSample, FrameIndex, FrameSource, HardwarePreference, Limits, Orientation, PixelFormat, Plane,
    VideoDimensions, VideoEncoderConfig, VideoEncoderFactory, VideoFrame,
};

use crate::audio_out::{AudioOut, interleave};
use crate::output::Out;
use crate::pcm::{self, PcmContainer};
use crate::pipeline::Pipeline;
use crate::{ExportError, ExportSettings, Format, Progress, Result, frame_span};

const NS: i64 = 1_000_000_000;

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let sequence = project.sequence(seq).ok_or(ExportError::NoSequence)?;
    let ss = &sequence.settings;
    let resolved = settings.resolve(ss.width, ss.height, ss.frame_rate, ss.sample_rate);
    let pipe = Pipeline::new(project.clone(), seq, settings, false)?;
    let (first, end) = frame_span(pipe.rate, range);
    let frames = (end - first) as u64;

    let limits = Limits::default();
    let vp8 = settings.format == Format::Vp8;
    let (codec, profile, codec_id, configuration) = if vp8 {
        let mut configuration = Vec::with_capacity(8);
        configuration.extend_from_slice(&resolved.target_kbps.saturating_mul(1_000).to_be_bytes());
        configuration.extend_from_slice(&resolved.keyint.to_be_bytes());
        (Codec::Vp8, CodecProfile::Vp8, "V_VP8", configuration)
    } else {
        let keyint = resolved.keyint.min(u32::from(u16::MAX)) as u16;
        let [hi, lo] = keyint.to_be_bytes();
        (Codec::Vp9, CodecProfile::Vp9Profile0, "V_VP9", vec![settings.vp9_quantizer(), hi, lo])
    };
    let encode_error = |e| ExportError::Encode(format!("{}: {e}", settings.format.label()));
    let size = VideoDimensions::new(pipe.w, pipe.h, &limits).map_err(encode_error)?;
    let config = VideoEncoderConfig {
        codec,
        profile,
        coded_dimensions: size,
        input_format: PixelFormat::Rgba8,
        color_range: ColorRange::Limited,
        hardware: HardwarePreference::Avoid,
        timescale: u32::try_from(pipe.rate.num).map_err(|_| ExportError::Unsupported("VP8/VP9 frame rate numerator is out of range".into()))?,
        frame_duration: u32::try_from(pipe.rate.den).map_err(|_| ExportError::Unsupported("VP8/VP9 frame rate denominator is out of range".into()))?,
        configuration,
    };
    let mut encoder = if vp8 {
        zvidlib_vp8::native_vp8_video_encoder_factory().create(&config, &limits)
    } else {
        zvidlib_vp9_encoder::native_vp9_video_encoder_factory().create(&config, &limits)
    }
    .map_err(encode_error)?;

    let mut video_track = TrackSpec::new(TrackKind::Video, codec_id);
    video_track.video_size = Some((pipe.w, pipe.h));
    video_track.default_duration_ns = Some(pipe.rate.tick_of(1).to_units_floor(NS) as u64);
    // The VP codecs' RGBA input converter uses BT.601 coefficients on the sRGB render.
    video_track.color = Some(Color {
        matrix_coefficients: Some(6),
        bits_per_channel: Some(8),
        range: Some(1),
        primaries: Some(1),
        transfer_characteristics: Some(13),
        ..Default::default()
    });
    let mut tracks = vec![video_track];
    let mut audio = settings.has_audio().then(|| AudioOut::new(project.clone(), seq, settings, range)).transpose()?;
    let fmt = settings.audio.sample_format();
    if let Some(audio) = &mut audio {
        audio.measure(settings, sources, &cancelled)?;
        *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
        let codec = if fmt.is_float() { "A_PCM/FLOAT/IEEE" } else { "A_PCM/INT/LIT" };
        let mut track = TrackSpec::new(TrackKind::Audio, codec);
        track.audio = Some((f64::from(audio.sr), audio.channels as u64, Some(u64::from(fmt.bits()))));
        tracks.push(track);
    }
    if !settings.part_of_batch {
        progress.total.store(frames, Ordering::Relaxed);
        progress.set_status(format!("Exporting {frames} frames ({})", settings.format.label()));
    }

    let mux_error = |e| ExportError::Io(format!("Matroska: {e}"));
    // A microsecond timebase avoids quantizing each PCM block to the nearest millisecond.
    let opts = MuxOptions { timestamp_scale: 1_000, writing_app: "FilmCraft".into(), ..Default::default() };
    let mut mux = MkvWriter::new(Out::create(settings)?, tracks, opts).map_err(mux_error)?;
    let mux_video = |mux: &mut MkvWriter<Out>, samples: Vec<EncodedSample>| -> Result<()> {
        for sample in samples {
            let pts = Tick::from_units(sample.pts, i64::from(config.timescale)).to_units_floor(NS);
            let duration = Tick::from_units(i64::from(sample.duration), i64::from(config.timescale)).to_units_floor(NS);
            mux.write_frame(0, pts, sample.is_sync, &sample.data, Some(duration as u64)).map_err(mux_error)?;
        }
        Ok(())
    };

    let audio_start = audio.as_ref().map_or(0, |audio| audio.out);
    let batch = pipe.render_batch_limit(rayon::current_num_threads().clamp(1, 4) as i64);
    let mut pcm_bytes = Vec::new();
    let mut frame_index = first;
    while frame_index < end {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let batch_end = frame_index.saturating_add(batch).min(end);
        let renders: Vec<_> = (frame_index..batch_end).into_par_iter().map(|i| pipe.frame(i, sources).0).collect();
        for rgba in renders {
            if cancelled() {
                return Err(ExportError::Cancelled);
            }
            let index = frame_index - first;
            let frame = VideoFrame::new(size, PixelFormat::Rgba8, ColorRange::Limited, vec![Plane { data: rgba, stride: pipe.w as usize * 4 }], &limits)
                .map_err(encode_error)?;
            let frame = FrameSource::Cpu(CpuFrameSource { frame: &frame, orientation: Orientation::TopLeft });
            let packets = pollster::block_on(encoder.encode(FrameIndex(index as u64), frame)).map_err(encode_error)?;
            mux_video(&mut mux, packets)?;

            if let Some(audio) = &mut audio {
                let rate = i64::from(audio.sr);
                let until = audio_start.saturating_add(pipe.rate.tick_of(index + 1).to_units_floor(rate));
                let start = audio.out;
                if let Some(planes) = audio.pull(until, sources) {
                    pcm_bytes.clear();
                    pcm::encode(PcmContainer::Wav, &interleave(&planes), fmt, &mut pcm_bytes);
                    let pts = Tick::from_units(start - audio_start, rate).to_units_floor(NS);
                    let duration = Tick::from_units(audio.out - start, rate).to_units_floor(NS);
                    mux.write_frame(1, pts, true, &pcm_bytes, Some(duration as u64)).map_err(mux_error)?;
                }
            }
            frame_index += 1;
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    mux_video(&mut mux, pollster::block_on(encoder.finish()).map_err(encode_error)?)?;
    Ok((mux.finish().map_err(mux_error)?.finish(settings)?, frames))
}
