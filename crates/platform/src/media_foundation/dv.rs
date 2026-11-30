//! DV25 via the Windows DV Video Encoder filter, in AVI Type 2 or raw DIF.

use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use filmcraft_export::{ExportError, Format, NativeFileConfig, NativeFileWriter};
use oxideav_avi::muxer::{AviKind, AviMuxOptions, AviMuxer, RiffSegmentLimit};
use oxideav_core::{CodecId, CodecParameters, Muxer, Packet, PixelFormat, Rational, SampleFormat, StreamInfo, TimeBase};
use windows::Win32::Foundation::E_ABORT;
use windows::Win32::Media::DirectShow as ds;
use windows::Win32::Media::MediaFoundation::{
    CLSID_AviSplitter, CLSID_CaptureGraphBuilder2, CLSID_DVVideoEnc, CLSID_FilterGraph, MEDIASUBTYPE_Avi, MEDIATYPE_Audio, MEDIATYPE_Video,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{GUID, Interface, PCWSTR, w};

use super::gpu::ensure_com;

fn error(e: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("DV25: {e}"))
}

fn encoder() -> Result<ds::IBaseFilter, ExportError> {
    ensure_com().map_err(error)?;
    // SAFETY: COM is initialised and the CLSID identifies the installed DV encoder filter.
    unsafe { CoCreateInstance(&CLSID_DVVideoEnc, None, CLSCTX_INPROC_SERVER) }.map_err(error)
}

pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| encoder().is_ok())
}

struct DvWriter {
    staging: AviMuxer,
    raw_path: PathBuf,
    output: PathBuf,
    config: NativeFileConfig,
    pcm: Option<TimeBase>,
    video: TimeBase,
    pictures: usize,
}

pub(crate) fn writer(output: &Path, config: NativeFileConfig) -> filmcraft_export::Result<Box<dyn NativeFileWriter>> {
    if !matches!((config.width, config.height), (720, 480) | (720, 576)) {
        return Err(error("invalid DV25 dimensions"));
    }
    let mut video = CodecParameters::video(CodecId::new("rgb24"));
    video.width = Some(config.width);
    video.height = Some(config.height);
    video.pixel_format = Some(PixelFormat::Bgr24);
    video.frame_rate = Some(Rational::new(config.rate.num, config.rate.den));
    let time = TimeBase::new(config.rate.den, config.rate.num);
    let mut streams = vec![StreamInfo { index: 0, time_base: time, duration: None, start_time: Some(0), params: video }];
    let pcm = if let Some((rate, channels)) = config.audio {
        if rate != 48_000 || !(1..=2).contains(&channels) {
            return Err(error("DV25 uses mono or stereo 48 kHz PCM"));
        }
        let mut params = CodecParameters::audio(CodecId::new("pcm_s16le"));
        params.sample_rate = Some(rate);
        params.channels = Some(channels as u16);
        params.sample_format = Some(SampleFormat::S16);
        let time = TimeBase::new(1, i64::from(rate));
        streams.push(StreamInfo { index: 1, time_base: time, duration: None, start_time: Some(0), params });
        Some(time)
    } else {
        None
    };
    let raw_path = output.with_file_name("uncompressed.avi");
    let input = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&raw_path).map_err(error)?;
    let options = AviMuxOptions { synthesise_idx1_from_ix: true, stream_handlers: vec![(0, *b"DIB ")], ..Default::default() };
    let mut staging = oxideav_avi::muxer::open_avi(Box::new(input), &streams, AviKind::OpenDml(RiffSegmentLimit::OneGiB), options).map_err(error)?;
    staging.write_header().map_err(error)?;
    Ok(Box::new(DvWriter { staging, raw_path, output: output.to_owned(), config, pcm, video: time, pictures: 0 }))
}

impl NativeFileWriter for DvWriter {
    fn picture(&mut self, index: i64, rgba: &[u8]) -> filmcraft_export::Result<()> {
        let w = self.config.width as usize;
        let h = self.config.height as usize;
        if rgba.len() != w * h * 4 {
            return Err(error("incomplete image"));
        }
        let mut bgr = Vec::with_capacity(w * h * 3);
        // AVI BI_RGB stores BGR pixels, with the bottom scan line first.
        for row in rgba.chunks_exact(w * 4).rev() {
            for p in row.as_chunks::<4>().0 {
                bgr.extend_from_slice(&[p[2], p[1], p[0]]);
            }
        }
        let mut packet = Packet::new(0, self.video, bgr).with_pts(index);
        packet.flags.keyframe = true;
        packet.duration = Some(1);
        self.staging.write_packet(&packet).map_err(error)?;
        self.pictures += 1;
        Ok(())
    }

    fn sound(&mut self, first: i64, planar: &[Vec<f32>]) -> filmcraft_export::Result<()> {
        let Some(time) = self.pcm else { return Ok(()) };
        let frames = planar.first().map_or(0, Vec::len);
        if planar.len() != self.config.audio.map_or(0, |a| a.1) || planar.iter().any(|p| p.len() != frames) {
            return Err(error("inconsistent PCM shape"));
        }
        let mut data = Vec::with_capacity(frames * planar.len() * 2);
        for index in 0..frames {
            for p in planar {
                let s = (p[index].clamp(-1.0, 1.0) * 32768.0).round() as i16;
                data.extend_from_slice(&s.to_le_bytes());
            }
        }
        let mut packet = Packet::new(1, time, data).with_pts(first);
        packet.duration = Some(frames as i64);
        self.staging.write_packet(&packet).map_err(error)
    }

    fn finish(self: Box<Self>, cancel: &AtomicBool) -> filmcraft_export::Result<()> {
        let DvWriter { mut staging, raw_path, output, config, pictures, .. } = *self;
        staging.write_trailer().map_err(error)?;
        drop(staging);
        if config.format == Format::Dv {
            return transcode(&raw_path, &output, config, cancel);
        }
        let system = filmcraft_codecs::dv::Dv25::from_rate(config.rate).ok_or_else(|| error("unknown DV25 standard"))?;
        let encoded = output.with_file_name("compressed.avi");
        transcode(&raw_path, &encoded, config, cancel)?;
        let reader = filmcraft_media::reader::FileReader::open(&encoded).map_err(error)?;
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&output).map_err(error)?;
        let mut file = std::io::BufWriter::new(file);
        filmcraft_codecs::avi::write_raw_dv25(Arc::new(reader), &mut file, system, pictures, config.audio.is_some(), || cancel.load(Ordering::Relaxed))
            .map_err(|e| match e {
                filmcraft_media::MediaError::Cancelled => ExportError::Cancelled,
                e => error(e),
            })?;
        file.flush().map_err(error)
    }
}

fn wide(path: &Path) -> Result<Vec<u16>, ExportError> {
    let mut buf: Vec<_> = path.as_os_str().encode_wide().collect();
    if buf.contains(&0) {
        return Err(error("invalid AVI path"));
    }
    buf.push(0);
    Ok(buf)
}

fn transcode(raw: &Path, output: &Path, config: NativeFileConfig, cancel: &AtomicBool) -> filmcraft_export::Result<()> {
    let encoder = encoder()?;
    let source_path = wide(raw)?;
    let out_path = wide(output)?;
    // SAFETY: COM is initialised, the GUIDs are the system filter graph and capture builder, and
    // the strings are live NUL-terminated paths in the export's temporary directory.
    let (graph, control, event, sink) = unsafe {
        let graph: ds::IGraphBuilder = CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        let build: ds::ICaptureGraphBuilder2 = CoCreateInstance(&CLSID_CaptureGraphBuilder2, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        build.SetFiltergraph(&graph).map_err(error)?;
        graph.AddFilter(&encoder, w!("FilmCraft DV Encoder")).map_err(error)?;
        let params: ds::IDVEnc = encoder.cast().map_err(error)?;
        let standard = if config.height == 576 { ds::DVENCODERVIDEOFORMAT_PAL } else { ds::DVENCODERVIDEOFORMAT_NTSC };
        params.put_IFormatResolution(standard.0, ds::DVENCODERFORMAT_DVSD.0, ds::DVENCODERRESOLUTION_720x480.0, 0, std::ptr::null()).map_err(error)?;
        let source = graph.AddSourceFilter(PCWSTR(source_path.as_ptr()), w!("FilmCraft input")).map_err(error)?;
        let (mut mux, mut sink) = (None, None);
        build.SetOutputFileName(&MEDIASUBTYPE_Avi, PCWSTR(out_path.as_ptr()), &mut mux, Some(&mut sink)).map_err(error)?;
        let mux = mux.ok_or_else(|| error("AVI muxer was not created"))?;
        let splitter: ds::IBaseFilter = CoCreateInstance(&CLSID_AviSplitter, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        graph.AddFilter(&splitter, w!("FilmCraft AVI splitter")).map_err(error)?;
        link(&graph, &build, &source, &splitter, None, "AVI source to splitter")?;
        link(&graph, &build, &splitter, &encoder, Some(&MEDIATYPE_Video), "BGR video to DV encoder")?;
        link(&graph, &build, &encoder, &mux, Some(&MEDIATYPE_Video), "DV video to AVI mux")?;
        if config.audio.is_some() {
            link(&graph, &build, &splitter, &mux, Some(&MEDIATYPE_Audio), "PCM audio to AVI mux")?;
        }
        let control = graph.cast::<ds::IMediaControl>().map_err(error)?;
        let event = graph.cast::<ds::IMediaEvent>().map_err(error)?;
        (graph, control, event, sink)
    };
    run_graph(&control, &event, cancel)?;
    drop((sink, event, control, graph));
    if !output.is_file() {
        return Err(error("the AVI file writer produced no file"));
    }
    Ok(())
}

fn link(
    graph: &ds::IGraphBuilder,
    build: &ds::ICaptureGraphBuilder2,
    from: &ds::IBaseFilter,
    to: &ds::IBaseFilter,
    media: Option<&GUID>,
    context: &str,
) -> filmcraft_export::Result<()> {
    let failed = |e| error(format!("{context}: {e}"));
    // SAFETY: both filters are in the live graph; the optional media type is a static GUID.
    unsafe {
        let output = build.FindPin(from, ds::PINDIR_OUTPUT, None, media.map(std::ptr::from_ref), true, 0).map_err(failed)?;
        let input = build.FindPin(to, ds::PINDIR_INPUT, None, None, true, 0).map_err(failed)?;
        graph.ConnectDirect(&output, &input, None).map_err(failed)?;
        output.ConnectedTo().map_err(failed)?;
    }
    Ok(())
}

fn run_graph(control: &ds::IMediaControl, event: &ds::IMediaEvent, cancel: &AtomicBool) -> filmcraft_export::Result<()> {
    // SAFETY: the graph is fully connected and the interfaces keep it alive.
    unsafe { control.Run() }.map_err(error)?;
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(ExportError::Cancelled);
        }
        // SAFETY: the event interface belongs to the running graph. Wait is bounded to 100 ms.
        match unsafe { event.WaitForCompletion(100) } {
            Ok(code) if code as u32 == ds::EC_COMPLETE => break Ok(()),
            Ok(code) => break Err(error(format!("encoding ended with event {code}"))),
            Err(e) if e.code() == E_ABORT => continue,
            Err(e) => break Err(error(e)),
        }
    };
    // SAFETY: the graph is still alive and may be stopped after success, failure, or cancellation.
    let stopped = unsafe { control.Stop() }.map_err(error);
    result.and(stopped)
}
