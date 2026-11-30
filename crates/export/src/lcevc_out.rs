//! MPEG-5 LCEVC export with a native AVC base and a reference-model enhancement layer.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, atomic::Ordering};

use filmcraft_codecs::{CodecError, codec_tool, lcevc};
use filmcraft_h264enc::{Encoder, EncoderConfig, Profile, RateControl, YuvFrame};
use filmcraft_isobmff::boxes::{BoxHeader, boxes};
use filmcraft_isobmff::{AvcConfig, Brand, Mp4Writer, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::output::Out;
use crate::pipeline::Pipeline;
use crate::{ExportError, ExportSettings, Progress, Result, Stage, frame_span, rgba_to_yuv420_8, timed};

const MAX_GROUP_STREAM_BYTES: u64 = 256 << 20;

pub(crate) fn available() -> bool {
    codec_tool::configured(lcevc::ENCODER_ENV).is_some()
}

fn io_error(e: impl std::fmt::Display) -> ExportError {
    ExportError::Io(format!("LCEVC: {e}"))
}

fn encode_error(e: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("LCEVC: {e}"))
}

fn tool_error(e: CodecError) -> ExportError {
    match e {
        CodecError::Cancelled => ExportError::Cancelled,
        e => encode_error(e),
    }
}

pub(crate) fn export(
    project: &Arc<Project>,
    sequence: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let program = codec_tool::configured(lcevc::ENCODER_ENV).ok_or_else(|| ExportError::Unsupported(format!("set {} to ModelEncoder", lcevc::ENCODER_ENV)))?;
    let pipe = Pipeline::new(project.clone(), sequence, settings, false)?;
    let (w, h) = (pipe.w, pipe.h);
    if w == 0 || h == 0 || w > 8192 || h > 4320 || !w.is_multiple_of(4) || !h.is_multiple_of(4) {
        return Err(ExportError::Unsupported("LCEVC dimensions must be multiples of four, up to 8192 by 4320".into()));
    }
    let (first, end) = frame_span(pipe.rate, range);
    if first >= end {
        return Err(encode_error("no frames in the requested range"));
    }
    let timescale = u32::try_from(pipe.rate.num).map_err(encode_error)?;
    let duration = u32::try_from(pipe.rate.den).map_err(encode_error)?;
    let keyint = settings.keyframe_distance.unwrap_or(48).max(1);
    if keyint as usize > lcevc::MAX_GOP_FRAMES {
        return Err(ExportError::Unsupported(format!("LCEVC keyframe interval is limited to {} frames", lcevc::MAX_GOP_FRAMES)));
    }

    let quality = f32::from(settings.quality.clamp(1, 100));
    let mut config = EncoderConfig::new(w / 2, h / 2, timescale, duration);
    config.profile = Profile::Baseline;
    config.bframes = 0;
    config.keyint = keyint;
    config.scenecut = false;
    config.rate = RateControl::Crf(36.0 - 0.18 * quality);
    config.threads = settings.max_threads as usize;
    let mut encoder = Encoder::new(config).map_err(encode_error)?;
    encoder.set_recon_capture(true);
    let (sps, pps) = encoder.sps_pps();
    let avc = SampleEntry::avc(AvcConfig::new(vec![sps], vec![pps], 4), (w / 2) as u16, (h / 2) as u16);

    let mut options = WriterOptions::new(Brand::Mp4);
    options.metadata = settings.metadata.udta();
    let mut mux = Mp4Writer::new(Out::create(settings)?, options).map_err(io_error)?;
    let base_track = mux.add_track(TrackConfig::new(avc, timescale)).map_err(io_error)?;
    let mut enhancement_track = None;

    let count = (end - first) as u64;
    if !settings.part_of_batch {
        progress.total.store(count, Ordering::Relaxed);
    }
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let dimensions = (w as usize, h as usize);
    let mut full = [Vec::new(), Vec::new(), Vec::new()];
    let mut base = [Vec::new(), Vec::new(), Vec::new()];
    let mut start = first;
    while start < end {
        let limit = (start + i64::from(keyint)).min(end);
        let group_count = (limit - start) as usize;
        let files = codec_tool::scratch("filmcraft-lcevc-").map_err(tool_error)?;
        let create = |name| File::create(files.path().join(name)).map(BufWriter::new).map_err(io_error);
        let mut input = create("input.yuv")?;
        let mut base_stream = create("base.h264")?;
        let mut recon = create("base.yuv")?;
        progress.set_status("Encoding LCEVC base video");
        for index in start..limit {
            if cancelled() {
                return Err(ExportError::Cancelled);
            }
            let (rgba, _) = timed(Stage::Render, || pipe.frame(index, sources));
            let [y, u, v] = &mut full;
            timed(Stage::Convert, || rgba_to_yuv420_8(&rgba, dimensions.0, dimensions.1, y, u, v));
            for (c, (src, dst)) in full.iter().zip(base.iter_mut()).enumerate() {
                let (stride, height) = if c == 0 { dimensions } else { (dimensions.0 / 2, dimensions.1 / 2) };
                if src.len() != stride * height {
                    return Err(encode_error("rendered an incomplete source frame"));
                }
                input.write_all(src).map_err(io_error)?;
                downsample_2x(src, stride, dst);
            }
            let yuv = YuvFrame { y: &base[0], u: &base[1], v: &base[2], y_stride: dimensions.0 / 2, uv_stride: dimensions.0 / 4 };
            let packets = timed(Stage::Encode, || encoder.try_encode(&yuv, index - first)).map_err(encode_error)?;
            let rec = encoder.take_recon();
            let ([packet], [frame]) = (packets.as_slice(), rec.as_slice()) else {
                return Err(encode_error("the AVC base did not return exactly one coded and reconstructed picture"));
            };
            if packet.keyframe != (index == start) || packet.pts != frame.pts {
                return Err(encode_error("the AVC base GOP does not match its enhancement range"));
            }
            base_stream.write_all(&packet.data).map_err(io_error)?;
            for plane in [&frame.y, &frame.u, &frame.v] {
                recon.write_all(plane).map_err(io_error)?;
            }
            let mut sample = Vec::new();
            for nal in filmcraft_bitstream::annexb_nals(&packet.data).into_iter().filter(|n| n.first().is_some_and(|&b| !matches!(b & 31, 7 | 8))) {
                sample.extend_from_slice(&u32::try_from(nal.len()).map_err(encode_error)?.to_be_bytes());
                sample.extend_from_slice(nal);
            }
            mux.write_sample(base_track, WriteSample { data: &sample, duration, composition_offset: 0, is_sync: packet.keyframe }).map_err(io_error)?;
        }
        for spool in [&mut input, &mut base_stream, &mut recon] {
            spool.flush().map_err(io_error)?;
        }
        drop((input, base_stream, recon));

        let step = 64 + 22 * (100 - u32::from(settings.quality.clamp(1, 100)));
        let flags = [
            format!("--width={w}"),
            format!("--height={h}"),
            // The model's rate controls its diagnostics. MP4 stores the exact rational rate.
            format!("--fps={}", ((u64::from(timescale) + u64::from(duration) / 2) / u64::from(duration)).max(1)),
            format!("--limit={group_count}"),
            format!("--cq_step_width_loq_0={step}"),
        ];
        let mut args: Vec<&OsStr> = [
            "--base_encoder=avc",
            "--format=yuv420p",
            "--encapsulation=nal",
            "--input_file=input.yuv",
            "--base=base.h264",
            "--base_recon=base.yuv",
            "--output_file=enhanced.lvc",
        ]
        .into_iter()
        .map(OsStr::new)
        .collect();
        args.extend(flags.iter().map(OsStr::new));
        progress.set_status("Encoding LCEVC enhancement");
        timed(Stage::Encode, || codec_tool::run(&program, files.path(), &args, cancelled)).map_err(tool_error)?;
        let encoded = read_group(files.path())?;
        let mut frames = 0;
        for (nal, is_sync) in filmcraft_bitstream::annexb_nals(&encoded).into_iter().filter_map(|nal| lcevc::sync_nal(nal).map(|sync| (nal, sync))) {
            if cancelled() {
                return Err(ExportError::Cancelled);
            }
            if nal.len() > lcevc::MAX_SAMPLE_BYTES || frames >= group_count || is_sync != (frames == 0) {
                return Err(encode_error("the enhancement pictures do not match the base GOP"));
            }
            let track = if let Some(track) = enhancement_track {
                track
            } else {
                let entry = lcevc::sample_entry(w as u16, h as u16, nal).map_err(tool_error)?;
                let track = mux.add_track(TrackConfig::new(entry, timescale)).map_err(io_error)?;
                enhancement_track = Some(track);
                track
            };
            let mut sample = Vec::with_capacity(4 + nal.len());
            sample.extend_from_slice(&u32::try_from(nal.len()).map_err(encode_error)?.to_be_bytes());
            sample.extend_from_slice(nal);
            mux.write_sample(track, WriteSample { data: &sample, duration, composition_offset: 0, is_sync }).map_err(io_error)?;
            frames += 1;
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
        if frames != group_count {
            return Err(encode_error(format!("expected {group_count} enhancement pictures, received {frames}")));
        }
        start = limit;
    }
    let mut out = mux.finish().map_err(io_error)?;
    // The base and enhancement tracks are written in that order, so their MP4 track IDs are 1 and 2.
    link_base_track(&mut out)?;
    Ok((out.finish(settings)?, count))
}

fn downsample_2x(src: &[u8], stride: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(src.len() / 4);
    for rows in src.chunks_exact(stride * 2) {
        let (a, b) = rows.split_at(stride);
        for (a, b) in a.as_chunks::<2>().0.iter().zip(b.as_chunks::<2>().0.iter()) {
            let sum: u16 = a.iter().chain(b).map(|&v| u16::from(v)).sum();
            out.push(((sum + 2) / 4) as u8);
        }
    }
}

fn read_group(dir: &Path) -> Result<Vec<u8>> {
    let file = File::open(dir.join("enhanced.lvc")).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() > MAX_GROUP_STREAM_BYTES {
        return Err(encode_error("enhancement stream exceeds the group size limit"));
    }
    let mut data = Vec::new();
    file.take(MAX_GROUP_STREAM_BYTES + 1).read_to_end(&mut data).map_err(io_error)?;
    if data.len() as u64 > MAX_GROUP_STREAM_BYTES {
        return Err(encode_error("enhancement stream exceeds the group size limit"));
    }
    Ok(data)
}

/// Add the ISO/IEC 14496-15 scalable-base reference to the second track. The existing writer
/// places the movie box last, so increasing its size leaves every media offset intact.
fn link_base_track(out: &mut (impl Read + Write + Seek)) -> Result<()> {
    let end = out.stream_position().map_err(io_error)?;
    let mut pos = 0;
    while pos < end {
        out.seek(SeekFrom::Start(pos)).map_err(io_error)?;
        let mut prefix = [0; BoxHeader::MAX_LEN];
        let n = (end - pos).min(prefix.len() as u64) as usize;
        out.read_exact(&mut prefix[..n]).map_err(io_error)?;
        let b = BoxHeader::parse(&prefix[..n]).map_err(io_error)?;
        let size = b.size.unwrap_or(end - pos);
        if size > end - pos {
            break;
        }
        if b.kind.0 == *b"moov" {
            if b.header_len != 8 || pos + size != end || size > (64 << 20) {
                return Err(encode_error("unexpected MP4 movie metadata layout"));
            }
            let mut movie = vec![0; size as usize];
            out.seek(SeekFrom::Start(pos)).map_err(io_error)?;
            out.read_exact(&mut movie).map_err(io_error)?;
            let mut tracks = boxes(&movie[8..]).filter_map(|b| match b {
                Ok(b) if b.kind.0 != *b"trak" => None,
                b => Some(b),
            });
            let track = tracks.nth(1).ok_or_else(|| encode_error("missing enhancement track"))?.map_err(io_error)?;
            let (track_offset, track_end) = (track.offset + 8, track.end() + 8);
            if track.header_len != 8 || track.extends_to_end || tracks.next().is_some() {
                return Err(encode_error("unexpected MP4 video track layout"));
            }
            let reference = b"\x00\x00\x00\x14tref\x00\x00\x00\x0csbas\x00\x00\x00\x01";
            let track_size = (track_end - track_offset + reference.len()) as u32;
            movie[track_offset..track_offset + 4].copy_from_slice(&track_size.to_be_bytes());
            movie.splice(track_end..track_end, reference.iter().copied());
            let movie_size = movie.len() as u32;
            movie[..4].copy_from_slice(&movie_size.to_be_bytes());
            out.seek(SeekFrom::Start(pos)).map_err(io_error)?;
            return out.write_all(&movie).map_err(io_error);
        }
        pos += size;
    }
    Err(encode_error("missing MP4 movie metadata"))
}
