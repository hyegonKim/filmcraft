//! Single-layer AV2 video written as IVF, the packetized format used by AVM.

use std::io::Write;
use std::sync::{Arc, atomic::Ordering};

use filmcraft_codecs::codec_worker::CodecWorker;
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;
use nanocodec::av2::Av2Backend;
use nanocodec::{Codec, Encoder, EncoderConfig, ParamOverrides, RawFrame, StreamSignal};

use crate::output::Out;
use crate::pipeline::Pipeline;
use crate::{ExportError, ExportSettings, Progress, Result, Stage, frame_span, rgba_to_yuv420_8, timed};

fn encode_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("AV2: {error}"))
}

fn io_error(error: std::io::Error) -> ExportError {
    ExportError::Io(format!("AV2 IVF: {error}"))
}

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
    let frames = u32::try_from(end - first).map_err(encode_error)?;
    let (width, height) = (u16::try_from(pipe.w).map_err(encode_error)?, u16::try_from(pipe.h).map_err(encode_error)?);
    let (num, den) = (u32::try_from(pipe.rate.num).map_err(encode_error)?, u32::try_from(pipe.rate.den).map_err(encode_error)?);
    let (w, h) = (usize::from(width), usize::from(height));
    let cfg = EncoderConfig {
        codec: Codec::Av2,
        width: w,
        height: h,
        frame_rate: nanocodec::FrameRate { num, den },
        quantizer: ((100 - u32::from(settings.quality.clamp(1, 100))) * 255 + 49) / 99,
        intra_period: settings.keyframe_distance.unwrap_or(48).max(1),
        block_log2: 3,
        key_qp_offset: None,
        temporal_layers: 1,
        signal: StreamSignal::default(),
        params: ParamOverrides::default().coding_every_frame(),
    };
    let worker = CodecWorker::start("filmcraft-av2-encode", move || Encoder::<Av2Backend>::new(cfg).map_err(|e| e.to_string())).map_err(encode_error)?;
    let mut out = Out::create(settings)?;
    out.write_all(b"DKIF\x00\x00\x20\x00AV02").map_err(io_error)?;
    out.write_all(&width.to_le_bytes()).map_err(io_error)?;
    out.write_all(&height.to_le_bytes()).map_err(io_error)?;
    out.write_all(&num.to_le_bytes()).map_err(io_error)?;
    out.write_all(&den.to_le_bytes()).map_err(io_error)?;
    out.write_all(&frames.to_le_bytes()).map_err(io_error)?;
    out.write_all(&[0; 4]).map_err(io_error)?;

    if !settings.part_of_batch {
        progress.total.store(u64::from(frames), Ordering::Relaxed);
        progress.set_status(format!("Exporting {frames} frames (AV2)"));
    }
    let mut planes = [Vec::new(), Vec::new(), Vec::new()];
    for frame in first..end {
        if progress.cancel.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        let (rgba, _) = timed(Stage::Render, || pipe.frame(frame, sources));
        let [y, u, v] = &mut planes;
        timed(Stage::Convert, || rgba_to_yuv420_8(&rgba, w, h, y, u, v));
        let (returned, packet) = timed(Stage::Encode, || {
            worker.call(move |encoder| {
                let packet = (|| {
                    let plane = |i: usize, w, h| nanocodec::common::PlaneView::new(&planes[i], w, w, h).ok_or_else(|| encode_error("invalid input plane"));
                    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                    encoder.encode_raw(&RawFrame::i420(plane(0, w, h)?, plane(1, cw, ch)?, plane(2, cw, ch)?)).map(|frame| frame.data).map_err(encode_error)
                })();
                (planes, packet)
            })
        })
        .map_err(encode_error)?;
        planes = returned;
        let packet = packet?;
        let bytes = u32::try_from(packet.len()).map_err(encode_error)?;
        if bytes == 0 {
            return Err(encode_error("encoder omitted the picture"));
        }
        out.write_all(&bytes.to_le_bytes()).map_err(io_error)?;
        out.write_all(&(frame.abs_diff(first)).to_le_bytes()).map_err(io_error)?;
        out.write_all(&packet).map_err(io_error)?;
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    Ok((out.finish(settings)?, u64::from(frames)))
}
