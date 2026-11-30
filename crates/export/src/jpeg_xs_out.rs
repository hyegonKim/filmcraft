//! JPEG XS Main 422.10 and SMPTE ST 2124:2020 progressive wrapping in MXF OP1a.

#[cfg(any(unix, windows))]
mod svt {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{BufReader, BufWriter, Read, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, atomic::Ordering};

    use filmcraft_codecs::{CodecError, codec_tool};
    use filmcraft_project::{ItemId, Project};
    use filmcraft_render::SourceProvider;
    use filmcraft_time::TimeRange;

    use crate::audio_out::AudioOut;
    use crate::mxf_out::{MxfMux, MxfSetup};
    use crate::pipeline::Pipeline;
    use crate::{EncodedPacket, ExportError, ExportSettings, Progress, Result, Stage, frame_span, timed};

    const ENCODER_ENV: &str = "FILMCRAFT_JPEG_XS_ENCODER";
    const MAX_PACKET: usize = 128 << 20;
    const MAX_RAW_BATCH_BYTES: usize = 128 << 20;

    fn encoder() -> Option<PathBuf> {
        if std::env::var_os(ENCODER_ENV).is_some() {
            return codec_tool::configured(ENCODER_ENV);
        }
        let exe = std::env::current_exe().ok()?;
        let name = if cfg!(windows) { "SvtJpegxsEncApp.exe" } else { "SvtJpegxsEncApp" };
        let program = exe.parent()?.join("codec-tools").join(name);
        program.is_file().then_some(program)
    }

    pub(crate) fn available() -> bool {
        encoder().is_some()
    }

    fn encode_error(error: impl std::fmt::Display) -> ExportError {
        ExportError::Encode(format!("JPEG XS: {error}"))
    }

    fn tool_error(error: CodecError) -> ExportError {
        match error {
            CodecError::Cancelled => ExportError::Cancelled,
            error => encode_error(error),
        }
    }

    pub(crate) fn export(
        project: &Arc<Project>,
        seq: ItemId,
        settings: &ExportSettings,
        range: TimeRange,
        sources: &dyn SourceProvider,
        progress: &Progress,
    ) -> Result<(u64, u64)> {
        let program = encoder().ok_or_else(|| ExportError::Unsupported(format!("set {ENCODER_ENV} to SVT-JPEG-XS 0.10's encoder executable")))?;
        let pipe = Pipeline::new(project.clone(), seq, settings, false)?;
        let (w, h) = (pipe.w, pipe.h);
        if !(32..=8192).contains(&w) || !(16..=4320).contains(&h) || !w.is_multiple_of(2) {
            return Err(ExportError::Unsupported("JPEG XS MXF requires even width and dimensions from 32×16 through 8192×4320".into()));
        }
        let (first, end) = frame_span(pipe.rate, range);
        if first >= end {
            return Err(encode_error("no frames in the requested range"));
        }
        let count = (end - first) as u64;
        let cancelled = || progress.cancel.load(Ordering::Relaxed);
        let mut audio = settings.has_audio().then(|| AudioOut::new(project.clone(), seq, settings, range)).transpose()?;
        if let Some(a) = &mut audio {
            a.measure(settings, sources, &cancelled)?;
            *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = a.loudness;
        }
        if !settings.part_of_batch {
            progress.total.store(count, Ordering::Relaxed);
            progress.set_status(format!("Exporting {count} frames as JPEG XS MXF"));
        }

        let q = project.sequence(seq).ok_or(ExportError::NoSequence)?;
        let name = project.item(seq).map(|i| i.name.clone()).unwrap_or_default();
        let start_tc = pipe.rate.frame_at(q.settings.frame_rate.tick_of(q.start_timecode)) + first;
        let mut mux = MxfMux::new(MxfSetup {
            settings,
            name,
            width: w,
            height: h,
            rate: pipe.rate,
            audio: audio.as_ref().map(|a| (a.sr, a.channels)),
            timecode: (start_tc, q.settings.drop_frame),
        })?;

        let files = codec_tool::scratch("filmcraft-jpeg-xs-").map_err(tool_error)?;
        let image = files.path().join("pictures.yuv");
        let stream = files.path().join("encoded.jxs");
        let pixels = (w as usize) * (h as usize);
        let raw_bytes = pixels * 4;
        let batch = (MAX_RAW_BATCH_BYTES / raw_bytes).clamp(1, 16) as i64;
        let mut planes = [vec![0; pixels], vec![0; pixels / 2], vec![0; pixels / 2]];
        let mut bytes = Vec::with_capacity(pixels * 2);
        let width = w.to_string();
        let height = h.to_string();
        let levels = (w / 2).ilog2().min(5).to_string();
        let bpp = super::bitrate_per_pixel(settings.quality).to_string();
        let threads = (settings.max_threads.max(1)).to_string();
        let audio_start = audio.as_ref().map_or(0, |a| a.out);
        for start in (first..end).step_by(batch as usize) {
            let stop = (start + batch).min(end);
            let mut raw = BufWriter::new(File::create(&image).map_err(encode_error)?);
            for index in start..stop {
                if cancelled() {
                    return Err(ExportError::Cancelled);
                }
                let (rgba, _) = timed(Stage::Render, || pipe.frame(index, sources));
                let [y, cb, cr] = &mut planes;
                timed(Stage::Convert, || crate::convert::rgba_to_yuv422_10(&rgba, w as usize, h as usize, y, cb, cr));
                for plane in &planes {
                    bytes.clear();
                    bytes.extend(plane.iter().flat_map(|p| p.to_le_bytes()));
                    raw.write_all(&bytes).map_err(encode_error)?;
                }
            }
            raw.flush().map_err(encode_error)?;
            drop(raw);
            let n = (stop - start).to_string();
            let mut args: Vec<&OsStr> = [
                "-i",
                "pictures.yuv",
                "-b",
                "encoded.jxs",
                "-w",
                &width,
                "-h",
                &height,
                "--input-depth",
                "10",
                "--colour-format",
                "yuv422",
                "--decomp_v",
                "1",
                "--decomp_h",
                &levels,
                "--stream-profile",
                "main422",
                "--bpp",
                &bpp,
                "-n",
                &n,
                "--no-progress",
                "1",
                "--lp",
                &threads,
            ]
            .into_iter()
            .map(OsStr::new)
            .collect();
            if settings.max_threads == 0 {
                args.truncate(args.len() - 2);
            }
            timed(Stage::Encode, || codec_tool::run(&program, files.path(), &args, cancelled)).map_err(tool_error)?;
            let mut encoded = BufReader::new(File::open(&stream).map_err(encode_error)?);
            for index in start..stop {
                if cancelled() {
                    return Err(ExportError::Cancelled);
                }
                let data = codestream(&mut encoded)?;
                mux.write_video(vec![EncodedPacket { data, key: true, duration: pipe.rate.den as u32, composition_offset: 0 }])?;
                if let Some(a) = &mut audio {
                    let until = audio_start.saturating_add(pipe.rate.tick_of(index - first + 1).to_units_floor(i64::from(a.sr)));
                    if let Some(planar) = a.pull(until, sources) {
                        mux.write_audio(&planar)?;
                    }
                }
                progress.done.fetch_add(1, Ordering::Relaxed);
            }
            if encoded.read(&mut [0; 1]).map_err(encode_error)? != 0 {
                return Err(encode_error("the encoder returned more pictures than requested"));
            }
        }
        let (size, _) = mux.finish(settings)?;
        Ok((size, count))
    }

    fn codestream(input: &mut impl Read) -> Result<Vec<u8>> {
        // SVT writes one codestream per frame with the total byte count in PIH.Lcod.
        let mut head = [0; 6];
        input.read_exact(&mut head).map_err(encode_error)?;
        let cap = usize::from(u16::from_be_bytes([head[4], head[5]]));
        if head[..4] != [0xff, 0x10, 0xff, 0x50] || !(2..=34).contains(&cap) {
            return Err(encode_error("invalid SOC or CAP marker"));
        }
        let mut data = head.to_vec();
        let pih = cap + 4;
        data.resize(pih + 8, 0);
        input.read_exact(&mut data[6..]).map_err(encode_error)?;
        let n = u32::from_be_bytes(data[pih + 4..pih + 8].try_into().map_err(encode_error)?) as usize;
        if data[pih..pih + 4] != [0xff, 0x12, 0, 26] || !(data.len() + 2..=MAX_PACKET).contains(&n) {
            return Err(encode_error("invalid PIH marker or codestream size"));
        }
        let filled = data.len();
        data.resize(n, 0);
        input.read_exact(&mut data[filled..]).map_err(encode_error)?;
        if !data.ends_with(&[0xff, 0x11]) {
            return Err(encode_error("missing end-of-codestream marker"));
        }
        Ok(data)
    }
}

#[cfg(any(unix, windows))]
pub(crate) use svt::{available, export};

pub(crate) fn bitrate_per_pixel(quality: u8) -> u32 {
    3 + u32::from(quality.clamp(1, 100)) * 6 / 100
}
