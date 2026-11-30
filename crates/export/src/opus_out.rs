//! Stream the sequence's mono or stereo mix into Ogg Opus (RFC 7845).

use std::{sync::Arc, sync::atomic::Ordering};

use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;
use opus_pure::{Application, MAX_PACKET_BYTES, OggOpusWriter, OpusEncoder, OpusHead};

use crate::audio_out::{AudioOut, interleave};
use crate::{ExportError, ExportSettings, Out, Progress, Result};

pub(crate) const RATE: u32 = 48_000;
const FRAME: u32 = RATE / 50;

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
        return Err(ExportError::Unsupported("Opus export requires at least one audio sample".into()));
    }
    let encode_error = |e| ExportError::Encode(format!("Opus: {e}"));
    let mut encoder = OpusEncoder::new(RATE as i32, audio.channels, Application::Audio).map_err(encode_error)?;
    encoder.bitrate_bps = settings.opus_bitrate_kbps() as i32 * 1_000;
    let head = OpusHead::for_encoder(&encoder, RATE);

    // The encoder delay consumes the first pre_skip samples. Flush enough zero
    // padding to retain the last source sample, then trim the final Ogg granule.
    let granule_end = frames + u64::from(head.pre_skip);
    if granule_end > i64::MAX as u64 {
        return Err(ExportError::Unsupported("Opus audio exceeds the Ogg granule limit".into()));
    }
    let packets = granule_end.div_ceil(u64::from(FRAME));
    if !settings.part_of_batch {
        progress.total.store(packets, Ordering::Relaxed);
        progress.set_status("Exporting audio (Opus)".to_string());
    }
    audio.measure(settings, sources, &cancelled)?;
    *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
    let ogg_error = |e| ExportError::Io(format!("Ogg Opus: {e}"));
    let mut out = OggOpusWriter::new(Out::create(settings)?, head).map_err(ogg_error)?;
    let mut packet = [0; MAX_PACKET_BYTES];
    for i in 0..packets {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let mut input = audio.pull(audio.out.saturating_add(i64::from(FRAME)), sources).map_or_else(Vec::new, |planes| interleave(&planes));
        input.resize(FRAME as usize * audio.channels, 0.0);
        input.iter_mut().for_each(|s| *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
        let n = encoder.encode(&input, FRAME as usize, &mut packet).map_err(encode_error)?;
        let duration = (granule_end - i * u64::from(FRAME)).min(u64::from(FRAME)) as u32;
        out.write_packet_with_duration(&packet[..n], duration).map_err(ogg_error)?;
        if !settings.part_of_batch {
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok((out.finish().map_err(ogg_error)?.finish(settings)?, frames))
}
