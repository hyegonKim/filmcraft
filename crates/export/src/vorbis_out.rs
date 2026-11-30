//! Streaming Ogg Vorbis export.

use std::{num::NonZeroU8, num::NonZeroU32, sync::Arc, sync::atomic::Ordering};

use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

use crate::audio_out::AudioOut;
use crate::{ExportError, ExportSettings, Out, Progress, Result};

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    const CHUNK: i64 = 4096;
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let mut audio = AudioOut::new(project.clone(), seq, settings, range)?;
    let frames = audio.frames;
    if frames == 0 {
        return Err(ExportError::Unsupported("Vorbis export requires at least one audio sample".into()));
    }
    let channels = u8::try_from(audio.channels).ok().and_then(NonZeroU8::new).ok_or_else(|| ExportError::Unsupported("invalid Vorbis channel count".into()))?;
    let rate = NonZeroU32::new(audio.sr).ok_or_else(|| ExportError::Unsupported("invalid Vorbis sample rate".into()))?;
    let bitrate = NonZeroU32::new(settings.vorbis_bitrate_kbps() * 1000).ok_or_else(|| ExportError::Unsupported("invalid Vorbis bit rate".into()))?;
    let enc_error = |error| ExportError::Encode(format!("Vorbis: {error}"));
    if !settings.part_of_batch {
        progress.total.store(frames.div_ceil(CHUNK as u64), Ordering::Relaxed);
        progress.set_status("Exporting audio (Vorbis)");
    }
    audio.measure(settings, sources, &cancelled)?;
    *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
    let mut builder = VorbisEncoderBuilder::new(rate, channels, Out::create(settings)?).map_err(enc_error)?;
    builder.bitrate_management_strategy(VorbisBitrateManagementStrategy::Vbr { target_bitrate: bitrate });
    let mut encoder = builder.build().map_err(enc_error)?;
    while !cancelled() {
        let Some(mut planes) = audio.pull(audio.out.saturating_add(CHUNK), sources) else { break };
        planes.iter_mut().flatten().for_each(|s| *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
        encoder.encode_audio_block(&planes).map_err(enc_error)?;
        if !settings.part_of_batch {
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    let bytes = encoder.finish().map_err(enc_error)?.finish(settings)?;
    if settings.part_of_batch {
        progress.done.store(1, Ordering::Relaxed);
    }
    Ok((bytes, frames))
}
