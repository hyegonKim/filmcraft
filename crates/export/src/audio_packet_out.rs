//! ALAC in ISO BMFF, and AC-3 and E-AC-3 in ISO BMFF or elementary syncframe streams.

use std::{io::Write, sync::Arc, sync::atomic::Ordering};

use craft_audio::{ac3::encoder as dolby, alac};
use filmcraft_isobmff::{Brand, CodecConfig, FourCc, Mp4Writer, SampleEntry, WriteSample, WriterOptions};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::audio_out::AudioOut;
use crate::{ExportError, ExportSettings, Format, Out, Progress, Result};

enum Encoder {
    Alac(Box<alac::Encoder>),
    Dolby(Box<dolby::Encoder>),
}

enum Sink {
    Mp4 { mux: Mp4Writer<Out>, track: usize },
    Raw(Out),
}

impl Sink {
    fn write(&mut self, data: &[u8], samples: u32) -> Result<()> {
        match self {
            Self::Mp4 { mux, track } => {
                mux.write_sample(*track, WriteSample { data, duration: samples, composition_offset: 0, is_sync: true }).map_err(mux_error)
            }
            Self::Raw(out) => out.write_all(data).map_err(mux_error),
        }
    }

    fn finish(self, settings: &ExportSettings) -> Result<u64> {
        match self {
            Self::Mp4 { mux, .. } => mux.finish().map_err(mux_error)?.finish(settings),
            Self::Raw(out) => out.finish(settings),
        }
    }
}

fn mux_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Io(error.to_string())
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let mut audio = AudioOut::new(project.clone(), seq, settings, range)?;
    let frames = audio.frames;
    if frames == 0 {
        return Err(ExportError::Unsupported("export requires at least one audio sample".into()));
    }
    let fmt = settings.audio.sample_format();
    let (mut enc, fourcc, config, priming, chunk, bits) = match settings.format {
        Format::Alac => {
            let cfg = alac::EncoderConfig::new(audio.sr, audio.channels as u8, fmt.bits() as u8);
            let enc = alac::Encoder::new(cfg).map_err(|e| ExportError::Unsupported(format!("ALAC: {e}")))?;
            let cookie = enc.cookie();
            (Encoder::Alac(Box::new(enc)), FourCc(*b"alac"), CodecConfig::Alac { cookie }, 0, i64::from(alac::DEFAULT_FRAME_LENGTH), fmt.bits())
        }
        Format::Ac3 | Format::Eac3 => {
            let enhanced = settings.format == Format::Eac3;
            let mode = match audio.channels {
                1 => dolby::CodingMode::Mono,
                6 => dolby::CodingMode::ThreeFrontTwoSurround,
                _ => dolby::CodingMode::Stereo,
            };
            let cfg = dolby::Config {
                codec: if enhanced { dolby::Codec::Eac3 } else { dolby::Codec::Ac3 },
                sample_rate: audio.sr,
                bitrate_kbps: settings.dolby_bitrate_kbps(),
                mode,
                lfe: audio.channels == 6,
            };
            let enc = dolby::Encoder::new(cfg).map_err(|e| ExportError::Unsupported(format!("{}: {e}", settings.format.label())))?;
            let record = enc.codec_configuration();
            let priming = enc.priming_samples();
            let (fourcc, config) =
                if enhanced { (FourCc(*b"ec-3"), CodecConfig::Eac3 { dec3: record }) } else { (FourCc(*b"ac-3"), CodecConfig::Ac3 { dac3: record }) };
            (Encoder::Dolby(Box::new(enc)), fourcc, config, priming, i64::from(audio.sr), 16)
        }
        _ => return Err(ExportError::Unsupported("unexpected packet-audio format".into())),
    };
    if !settings.part_of_batch {
        progress.total.store(frames.div_ceil(chunk as u64), Ordering::Relaxed);
        progress.set_status(format!("Exporting audio ({})", settings.format.label()));
    }
    audio.measure(settings, sources, &cancelled)?;
    *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
    let out = Out::create(settings)?;
    let mp4 = std::path::Path::new(&settings.path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ["m4a", "mp4", "m4v"].iter().any(|s| ext.eq_ignore_ascii_case(s)));
    let mut sink = if matches!(enc, Encoder::Alac(_)) || mp4 {
        // The Dolby ISO BMFF entries use a nominal two channels; the actual layout is in dac3/dec3.
        let channels = if matches!(enc, Encoder::Alac(_)) { audio.channels as u32 } else { 2 };
        let entry = SampleEntry::audio(fourcc, config, channels, f64::from(audio.sr), bits);
        let mut options = WriterOptions::new(Brand::Mp4);
        options.metadata = settings.metadata.udta();
        let track = crate::aac_out::mp4_track(&mut options, &audio, entry, priming);
        let mut mux = Mp4Writer::new(out, options).map_err(mux_error)?;
        let track = mux.add_track(track).map_err(mux_error)?;
        Sink::Mp4 { mux, track }
    } else {
        Sink::Raw(out)
    };
    while !cancelled() {
        let Some(mut planes) = audio.pull(audio.out.saturating_add(chunk), sources) else { break };
        match &mut enc {
            Encoder::Alac(enc) => {
                let ints: Vec<Vec<i32>> = planes.iter().map(|c| c.iter().map(|&s| fmt.quantise(finite_sample(s))).collect()).collect();
                let refs: Vec<&[i32]> = ints.iter().map(Vec::as_slice).collect();
                let data = enc.encode(&refs).map_err(|e| ExportError::Encode(format!("ALAC: {e}")))?;
                sink.write(&data, refs.first().map_or(0, |c| c.len() as u32))?;
            }
            Encoder::Dolby(enc) => {
                planes.iter_mut().flatten().for_each(|s| *s = finite_sample(*s));
                let refs: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
                for p in enc.push(&refs).map_err(|e| ExportError::Encode(format!("{}: {e}", settings.format.label())))? {
                    sink.write(&p.data, p.samples)?;
                }
            }
        }
        if !settings.part_of_batch {
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    if let Encoder::Dolby(enc) = &mut enc {
        for p in enc.finish().map_err(|e| ExportError::Encode(format!("{}: {e}", settings.format.label())))?.packets {
            sink.write(&p.data, p.samples)?;
        }
    }
    let bytes = sink.finish(settings)?;
    if settings.part_of_batch {
        progress.done.store(1, Ordering::Relaxed);
    }
    Ok((bytes, frames))
}

fn finite_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 }
}
