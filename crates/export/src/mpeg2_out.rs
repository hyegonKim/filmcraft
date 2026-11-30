//! Progressive MPEG-2/H.262 elementary export through the native I/P encoder.

use std::{io::Write, sync::Arc, sync::atomic::Ordering};

use craft_video::mpeg2::{Encoder, EncoderConfig, RateControl, YuvFrame};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;
use rayon::prelude::*;

use crate::{ExportError, ExportSettings, Out, Progress, Result, frame_span, pipeline::Pipeline};

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let pipe = Pipeline::new(project.clone(), seq, settings, false)?;
    let (first, end) = frame_span(pipe.rate, range);
    let frames = (end - first) as u64;
    let num = u32::try_from(pipe.rate.num).map_err(|_| ExportError::Unsupported("MPEG-2 frame rate numerator is out of range".into()))?;
    let den = u32::try_from(pipe.rate.den).map_err(|_| ExportError::Unsupported("MPEG-2 frame rate denominator is out of range".into()))?;
    let mut config = EncoderConfig::new(pipe.w, pipe.h, num, den);
    if let Some(distance) = settings.keyframe_distance.filter(|&distance| distance > 0) {
        config.gop_size = distance;
    }
    let loss = u16::from(100 - settings.quality.clamp(1, 100));
    config.rate = RateControl::Quantiser((1 + loss * 30 / 99) as u8);
    let mut encoder = Encoder::new(config).map_err(|e| ExportError::Unsupported(format!("MPEG-2: {e}")))?;
    if !settings.part_of_batch {
        progress.total.store(frames, Ordering::Relaxed);
        progress.set_status("Exporting MPEG-2 video");
    }
    let mut out = Out::create(settings)?;
    let io = |e: std::io::Error| ExportError::Io(e.to_string());
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let batch = pipe.render_batch_limit(rayon::current_num_threads().clamp(1, 4) as i64);
    let (kr, kb) = filmcraft_frame::default_matrix(pipe.w, pipe.h).kr_kb();
    let matrix = crate::convert::Matrix::new(kr, kb);
    let (mut y, mut cb, mut cr) = (Vec::new(), Vec::new(), Vec::new());
    let mut rgb = Vec::new();
    for start in (first..end).step_by(batch as usize) {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let renders: Vec<_> = (start..(start + batch).min(end)).into_par_iter().map(|i| pipe.frame(i, sources).0).collect();
        for (offset, rgba) in renders.into_iter().enumerate() {
            if cancelled() {
                return Err(ExportError::Cancelled);
            }
            let (w, h) = (pipe.w as usize, pipe.h as usize);
            rgb.clear();
            rgb.extend(rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]].map(|s| f32::from(s) / 255.0)));
            crate::convert::rgbf_to_yuv420_8(&rgb, w, h, matrix, &mut y, &mut cb, &mut cr);
            let input = YuvFrame { y: &y, cb: &cb, cr: &cr, y_stride: w, c_stride: w / 2 };
            let pts = start - first + offset as i64;
            for packet in encoder.encode(&input, pts).map_err(|e| ExportError::Encode(format!("MPEG-2: {e}")))? {
                out.write_all(&packet.data).map_err(io)?;
            }
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    for packet in encoder.flush() {
        out.write_all(&packet.data).map_err(io)?;
    }
    out.write_all(encoder.end_of_sequence()).map_err(io)?;
    Ok((out.finish(settings)?, frames))
}
