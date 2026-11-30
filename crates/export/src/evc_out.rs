//! MPEG-5 EVC Baseline software export through XEVE and the existing MP4 writer.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::{Arc, atomic::Ordering};

use filmcraft_codecs::{CodecError, codec_tool, evc};
use filmcraft_isobmff::{Brand, Mp4Writer, TrackConfig, WriteSample, WriterOptions};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::output::Out;
use crate::pipeline::Pipeline;
use crate::{ExportError, ExportSettings, Progress, Result, Stage, frame_span, rgba_to_yuv420_8, timed};

pub(crate) fn available() -> bool {
    codec_tool::configured(evc::ENCODER_ENV).is_some()
}

fn tool_error(error: CodecError) -> ExportError {
    match error {
        CodecError::Cancelled => ExportError::Cancelled,
        error => ExportError::Encode(error.to_string()),
    }
}

fn io_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Io(format!("EVC: {error}"))
}

fn encode_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("EVC: {error}"))
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let xeve = codec_tool::configured(evc::ENCODER_ENV).ok_or_else(|| ExportError::Unsupported(format!("set {} to the XEVE executable", evc::ENCODER_ENV)))?;
    let pipe = Pipeline::new(project.clone(), seq, settings, false)?;
    let (w, h) = (u16::try_from(pipe.w).map_err(encode_error)?, u16::try_from(pipe.h).map_err(encode_error)?);
    if !w.is_multiple_of(8) || !h.is_multiple_of(8) {
        return Err(ExportError::Unsupported("XEVE requires width and height divisible by eight".into()));
    }
    let (first, end) = frame_span(pipe.rate, range);
    let count = u32::try_from(end - first).map_err(encode_error)?;
    let timescale = u32::try_from(pipe.rate.num).map_err(encode_error)?;
    let duration = u32::try_from(pipe.rate.den).map_err(encode_error)?;
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let files = codec_tool::scratch("filmcraft-evc-").map_err(tool_error)?;
    let image = files.path().join("input.yuv");
    let stream = files.path().join("encoded.evc");
    if !settings.part_of_batch {
        progress.total.store(u64::from(count), Ordering::Relaxed);
        progress.set_status(format!("Preparing {count} frames for MPEG-5 EVC"));
    }
    let mut raw = BufWriter::new(File::create(&image).map_err(io_error)?);
    let (mut y, mut u, mut v) = (Vec::new(), Vec::new(), Vec::new());
    for index in first..end {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let (rgba, _) = timed(Stage::Render, || pipe.frame(index, sources));
        timed(Stage::Convert, || rgba_to_yuv420_8(&rgba, usize::from(w), usize::from(h), &mut y, &mut u, &mut v));
        for plane in [&y, &u, &v] {
            raw.write_all(plane).map_err(io_error)?;
        }
    }
    raw.flush().map_err(io_error)?;
    drop(raw);
    let key = settings.keyframe_distance.unwrap_or(48).max(1);
    let q = ((100 - u32::from(settings.quality.clamp(1, 100))) * 51 + 49) / 99;
    let values = [w.to_string(), h.to_string(), format!("{timescale}/{duration}"), count.to_string(), key.to_string(), q.to_string()];
    let mut args: Vec<OsString> = vec!["-i".into(), image.into_os_string(), "-o".into(), stream.as_os_str().into()];
    for (name, value) in ["-w", "-h", "-z", "--frames", "-I", "-q"].into_iter().zip(values) {
        args.push(name.into());
        args.push(value.into());
    }
    args.extend(
        ["--profile", "baseline", "--tune", "zerolatency", "--preset", "fast", "--input-depth", "8", "--codec-bit-depth", "10", "--closed-gop", "-v", "0"]
            .into_iter()
            .map(OsString::from),
    );
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    progress.set_status("Encoding MPEG-5 EVC");
    timed(Stage::Encode, || codec_tool::run(&xeve, files.path(), &args, cancelled)).map_err(tool_error)?;

    let mut in_file = BufReader::new(File::open(stream).map_err(io_error)?);
    let mut nals = Vec::new();
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut packet = Vec::new();
    let mut params = WriterOptions::new(Brand::Mp4);
    params.metadata = settings.metadata.udta();
    let mut mux = Mp4Writer::new(Out::create(settings)?, params).map_err(io_error)?;
    let mut video = None;
    let mut frames = 0u32;
    while let Some(len) = read_nal(&mut in_file, &mut nals)? {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        match evc::nal_type(&nals).ok_or_else(|| encode_error("invalid NAL header"))? {
            24 => {
                if sps.as_ref().is_some_and(|old| old != &nals) {
                    return Err(encode_error("sequence parameters changed during export"));
                }
                sps = Some(std::mem::take(&mut nals));
            }
            25 => {
                if pps.as_ref().is_some_and(|old| old != &nals) {
                    return Err(encode_error("picture parameters changed during export"));
                }
                pps = Some(std::mem::take(&mut nals));
            }
            kind => {
                packet.extend_from_slice(&len.to_be_bytes());
                packet.extend_from_slice(&nals);
                if kind > 1 {
                    continue;
                }
                let track = match video {
                    Some(track) => track,
                    None => {
                        let sps = sps.as_deref().ok_or_else(|| encode_error("missing sequence parameter set"))?;
                        let pps = pps.as_deref().ok_or_else(|| encode_error("missing picture parameter set"))?;
                        let entry = evc::sample_entry(w, h, sps, pps).map_err(tool_error)?;
                        let track = mux.add_track(TrackConfig::new(entry, timescale)).map_err(io_error)?;
                        video = Some(track);
                        track
                    }
                };
                mux.write_sample(track, WriteSample { data: &packet, duration, composition_offset: 0, is_sync: kind == 1 }).map_err(io_error)?;
                packet.clear();
                frames += 1;
                progress.done.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if count == 0 || frames != count {
        return Err(encode_error(format!("expected {count} pictures, XEVE returned {frames}")));
    }
    let out = mux.finish_faststart().map_err(io_error)?;
    Ok((out.finish(settings)?, u64::from(frames)))
}

fn read_nal(input: &mut impl Read, nal: &mut Vec<u8>) -> Result<Option<u32>> {
    let mut len = [0; 4];
    if input.read(&mut len[..1]).map_err(io_error)? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut len[1..]).map_err(io_error)?;
    let len = u32::from_be_bytes(len);
    if !(2..=(64 << 20)).contains(&len) {
        return Err(encode_error("invalid elementary stream length"));
    }
    nal.resize(len as usize, 0);
    input.read_exact(nal).map_err(io_error)?;
    Ok(Some(len))
}
