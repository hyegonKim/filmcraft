//! Windows ASF media source and sink. The software reader is separate from DXVA.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use filmcraft_codecs::codec_worker::CodecWorker;
use filmcraft_export::{ExportError, Format, NativeFileConfig, NativeFileWriter};
use filmcraft_frame::{AudioBuffer, Chroma, PixelData, VideoFrame};
use filmcraft_media::reader::SharedReader;
use filmcraft_media::{AudioStreamInfo, FrameRequest, MediaError, MediaInfo, MediaKind, MediaSource, SharedSource, VideoStreamInfo};
use filmcraft_time::{FrameRate, Tick};
use windows::Win32::Media::MediaFoundation as mf;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear, PropVariantToUInt64};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{GUID, HRESULT, Interface, PCSTR, PCWSTR, w};

use super::gpu::ensure_com;
use super::mft::{api as mf_api, made, symbol};

const ASF_MAGIC: [u8; 16] = *b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9\x00\xaa\x00\x62\xce\x6c";
const UNITS: i64 = 10_000_000;
const MAX_PIXELS: u64 = 16_777_216;
const VIDEO: u32 = mf::MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = mf::MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const ALL: u32 = mf::MF_SOURCE_READER_ALL_STREAMS.0 as u32;

type MakeStream = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type MakeReader = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
type MakeSink = unsafe extern "system" fn(PCWSTR, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
type MakeAttributes = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type AudioTypes = unsafe extern "system" fn(*const GUID, u32, *mut c_void, *mut *mut c_void) -> HRESULT;

struct NativeApi {
    bytestream: MakeStream,
    source: MakeReader,
    sink: MakeSink,
    attrs: MakeAttributes,
    audio_types: AudioTypes,
}

fn api() -> Result<&'static NativeApi, String> {
    static API: OnceLock<Result<NativeApi, String>> = OnceLock::new();
    ensure_com()?;
    mf_api()?;
    API.get_or_init(|| {
        // SAFETY: these are system DLL names, resolved only in the Windows system directory.
        let (plat, rw, mf) = unsafe {
            (
                LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(message)?,
                LoadLibraryExW(w!("mfreadwrite.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(message)?,
                LoadLibraryExW(w!("mf.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(message)?,
            )
        };
        // SAFETY: the function pointer types give the documented ABI. The modules stay loaded.
        unsafe {
            Ok(NativeApi {
                bytestream: symbol(plat, PCSTR(c"MFCreateMFByteStreamOnStream".as_ptr().cast()))?,
                source: symbol(rw, PCSTR(c"MFCreateSourceReaderFromByteStream".as_ptr().cast()))?,
                sink: symbol(rw, PCSTR(c"MFCreateSinkWriterFromURL".as_ptr().cast()))?,
                attrs: symbol(plat, PCSTR(c"MFCreateAttributes".as_ptr().cast()))?,
                audio_types: symbol(mf, PCSTR(c"MFTranscodeGetAudioOutputAvailableTypes".as_ptr().cast()))?,
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn attributes() -> Result<mf::IMFAttributes, String> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: the out-pointer references a valid local and the API's signature was checked.
    let hr = unsafe { (api()?.attrs)(&mut raw, 4) };
    made(hr, raw, "MFCreateAttributes")
}

pub(crate) fn wmv_available() -> bool {
    api().is_ok()
}

fn source_reader(source: SharedReader, mime: PCWSTR) -> Result<mf::IMFSourceReader, String> {
    let stream = super::reader_stream::stream(source);
    let mut raw = std::ptr::null_mut();
    // SAFETY: stream is a live IStream and raw is the IMFByteStream out-pointer.
    let hr = unsafe { (api()?.bytestream)(stream.as_raw(), &mut raw) };
    let bytes: mf::IMFByteStream = made(hr, raw, "MFCreateMFByteStreamOnStream")?;
    if let Ok(attrs) = bytes.cast::<mf::IMFAttributes>() {
        // SAFETY: a live attributes interface and static NUL-terminated MIME literal.
        unsafe { attrs.SetString(&mf::MF_BYTESTREAM_CONTENT_TYPE, mime) }.map_err(message)?;
    }
    let attrs = attributes()?;
    // SAFETY: the attributes interface is live and this is a documented Source Reader option.
    unsafe { attrs.SetUINT32(&mf::MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1) }.map_err(message)?;
    let mut raw = std::ptr::null_mut();
    // SAFETY: bytes and attrs are valid interfaces. raw is the Source Reader out-pointer.
    let hr = unsafe { (api()?.source)(bytes.as_raw(), attrs.as_raw(), &mut raw) };
    made(hr, raw, "MFCreateSourceReaderFromByteStream")
}

fn media_type(major: GUID, subtype: GUID) -> Result<mf::IMFMediaType, String> {
    let t = mf_api()?.media_type()?;
    // SAFETY: COM interface and GUID references remain live across the setter calls.
    unsafe {
        t.SetGUID(&mf::MF_MT_MAJOR_TYPE, &major).map_err(message)?;
        t.SetGUID(&mf::MF_MT_SUBTYPE, &subtype).map_err(message)?;
    }
    Ok(t)
}

fn select(reader: &mf::IMFSourceReader, stream: u32, media: &mf::IMFMediaType) -> Result<(), String> {
    // SAFETY: both interfaces are live, and the reserved pointer is null.
    unsafe {
        reader.SetStreamSelection(ALL, false).map_err(message)?;
        reader.SetStreamSelection(stream, true).map_err(message)?;
        reader.SetCurrentMediaType(stream, None, media).map_err(message)
    }
}

fn read_duration(reader: &mf::IMFSourceReader) -> Result<Tick, String> {
    // SAFETY: the attribute query returns an owned PROPVARIANT, cleared after reading it.
    let duration = unsafe {
        let mut value = reader.GetPresentationAttribute(mf::MF_SOURCE_READER_MEDIASOURCE.0 as u32, &mf::MF_PD_DURATION).map_err(message)?;
        let result = PropVariantToUInt64(&value);
        let _ = PropVariantClear(&mut value);
        result.map_err(message)?
    };
    Ok(Tick::from_units(i64::try_from(duration).map_err(message)?, UNITS))
}

fn seek(reader: &mf::IMFSourceReader, time: i64) -> Result<(), String> {
    let position = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 { vt: VT_I8, Anonymous: PROPVARIANT_0_0_0 { hVal: time.max(0) }, ..Default::default() }),
        },
    };
    // SAFETY: GUID::zeroed selects the 100 ns timebase. The scalar variant is live.
    unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &position) }.map_err(message)
}

type ReaderSample = Option<(i64, mf::IMFSample)>;

fn sample(reader: &mf::IMFSourceReader, stream: u32) -> Result<ReaderSample, String> {
    for _ in 0..1024 {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        // SAFETY: the Source Reader is live and all out-pointers reference locals.
        unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample)) }.map_err(message)?;
        if flags & (mf::MF_SOURCE_READERF_ERROR.0 | mf::MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0) as u32 != 0 {
            return Err("the Windows decoder changed media type or reported a read error".into());
        }
        if let Some(picture) = sample {
            return Ok(Some((time, picture)));
        }
        if flags & mf::MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(None);
        }
    }
    Err("the Windows decoder returned no media samples".into())
}

pub(super) fn sample_bytes(sample: &mf::IMFSample, limit: usize) -> Result<Vec<u8>, String> {
    // SAFETY: the buffer belongs to this live sample. Lock makes its bytes readable until Unlock.
    unsafe {
        let b = sample.ConvertToContiguousBuffer().map_err(message)?;
        let (mut ptr, mut len) = (std::ptr::null_mut(), 0);
        b.Lock(&mut ptr, None, Some(&mut len)).map_err(message)?;
        let result = if ptr.is_null() || len as usize > limit {
            Err("invalid decoded sample length".to_string())
        } else {
            Ok(std::slice::from_raw_parts(ptr, len as usize).to_vec())
        };
        b.Unlock().map_err(message)?;
        result
    }
}

struct Video {
    reader: mf::IMFSourceReader,
    info: VideoStreamInfo,
}

fn video_label(guid: GUID) -> &'static str {
    match guid {
        mf::MFVideoFormat_WMV1 => "WMV 7",
        mf::MFVideoFormat_WMV2 => "WMV 8",
        mf::MFVideoFormat_WMV3 => "WMV 9",
        mf::MFVideoFormat_WVC1 => "VC-1",
        mf::MFVideoFormat_DVSD => "DV25",
        _ => "Windows Media Video",
    }
}

impl Video {
    fn open(reader: mf::IMFSourceReader, native: mf::IMFMediaType) -> Result<Self, String> {
        // SAFETY: all queries read documented attributes of a live video media type.
        let (size, rate, subtype, par) = unsafe {
            (
                native.GetUINT64(&mf::MF_MT_FRAME_SIZE).map_err(message)?,
                native.GetUINT64(&mf::MF_MT_FRAME_RATE).map_err(message)?,
                native.GetGUID(&mf::MF_MT_SUBTYPE).map_err(message)?,
                native.GetUINT64(&mf::MF_MT_PIXEL_ASPECT_RATIO).ok(),
            )
        };
        let width = (size >> 32) as u32;
        let height = size as u32;
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err("the Windows NV12 reader requires bounded even dimensions".into());
        }
        select(&reader, VIDEO, &media_type(mf::MFMediaType_Video, mf::MFVideoFormat_NV12)?)?;
        let par = par.map(|p| ((p >> 32) as u32, p as u32)).filter(|&(a, b)| a > 0 && b > 0).unwrap_or((1, 1));
        let info = VideoStreamInfo {
            width,
            height,
            frame_rate: FrameRate::new((rate >> 32) as i64, i64::from(rate as u32)),
            par,
            codec: video_label(subtype).into(),
            pixel_format: "NV12 8-bit".into(),
            color: filmcraft_color::ColorInfo { matrix: filmcraft_frame::default_matrix(width, height), ..filmcraft_color::ColorInfo::REC709 },
            has_alpha: false,
            bitrate: None,
            hdr: None,
            color_assumed: None,
        };
        Ok(Self { reader, info })
    }

    fn frame(&self, time: Tick) -> Result<Arc<VideoFrame>, String> {
        let at = time.to_units_floor(UNITS).max(0);
        seek(&self.reader, at)?;
        let mut previous = None;
        for _ in 0..4096 {
            let Some((pts, frame)) = sample(&self.reader, VIDEO)? else { break };
            if pts > at.saturating_add(5_000) {
                if previous.is_none() {
                    previous = Some((pts, frame));
                }
                break;
            }
            previous = Some((pts, frame));
        }
        let (pts, frame) = previous.ok_or("no picture at requested position")?;
        self.picture(&frame, pts)
    }

    fn picture(&self, frame: &mf::IMFSample, pts: i64) -> Result<Arc<VideoFrame>, String> {
        let w = self.info.width as usize;
        let h = self.info.height as usize;
        let raw = sample_bytes(frame, MAX_PIXELS as usize * 3)?;
        let rows = h + h / 2;
        let stride = raw.len() / rows;
        if stride < w || raw.len() % rows != 0 {
            return Err("invalid NV12 plane length".into());
        }
        let (y, uv) = raw.split_at(stride * h);
        let mut luma = Vec::with_capacity(w * h);
        let mut cb = Vec::with_capacity(w * h / 4);
        let mut cr = Vec::with_capacity(w * h / 4);
        for row in y.chunks_exact(stride) {
            luma.extend_from_slice(&row[..w]);
        }
        for row in uv.chunks_exact(stride) {
            for pixel in row[..w].as_chunks::<2>().0 {
                cb.push(pixel[0]);
                cr.push(pixel[1]);
            }
        }
        Ok(Arc::new(VideoFrame {
            width: self.info.width,
            height: self.info.height,
            color: self.info.color,
            data: PixelData::Yuv8 { planes: [luma, cb, cr].map(Arc::new), chroma: Chroma::C420, alpha: None },
            par: self.info.par,
            pts: Tick::from_units(pts, UNITS),
        }))
    }
}

struct Audio {
    reader: mf::IMFSourceReader,
    rate: u32,
    channels: usize,
}

impl Audio {
    fn open(reader: mf::IMFSourceReader) -> Result<Option<Self>, String> {
        // SAFETY: the media type is returned by the live reader, or no audio exists.
        if unsafe { reader.GetNativeMediaType(AUDIO, 0) }.is_err() {
            return Ok(None);
        }
        let media = media_type(mf::MFMediaType_Audio, mf::MFAudioFormat_PCM)?;
        // SAFETY: valid media type and fixed PCM field.
        unsafe { media.SetUINT32(&mf::MF_MT_AUDIO_BITS_PER_SAMPLE, 16) }.map_err(message)?;
        select(&reader, AUDIO, &media)?;
        // SAFETY: negotiated PCM media type supplies its sample rate and channel count.
        let (rate, channels) = unsafe {
            let ty = reader.GetCurrentMediaType(AUDIO).map_err(message)?;
            (ty.GetUINT32(&mf::MF_MT_AUDIO_SAMPLES_PER_SECOND).map_err(message)?, ty.GetUINT32(&mf::MF_MT_AUDIO_NUM_CHANNELS).map_err(message)?)
        };
        let (rate, channels) = filmcraft_media::bounded_audio_dimensions(rate, channels).map_err(message)?;
        Ok(Some(Self { reader, rate, channels: channels as usize }))
    }

    fn audio(&self, start: i64, frames: usize, out_rate: u32) -> Result<AudioBuffer, String> {
        let r = i64::from(self.rate);
        let out_start = Tick::from_units(start, i64::from(out_rate));
        let source_start = out_start.to_units_floor(r);
        let need = if out_rate == self.rate {
            frames
        } else {
            filmcraft_media::resample_source_frames(frames, self.rate, out_rate).map_err(message)?.saturating_add(2)
        };
        filmcraft_media::validate_audio_buffer_shape(self.channels, need).map_err(message)?;
        let end = source_start.saturating_add(need as i64);
        let mut window = vec![vec![0.0f32; need]; self.channels];
        seek(&self.reader, out_start.to_units_floor(UNITS))?;
        for _ in 0..16_384 {
            let Some((pts, audio)) = sample(&self.reader, AUDIO)? else { break };
            let position = Tick::from_units(pts, UNITS).to_units_floor(r);
            if position >= end {
                break;
            }
            let raw = sample_bytes(&audio, 16 * 1024 * 1024)?;
            let stride = self.channels * 2;
            for (i, frame) in raw.chunks_exact(stride).enumerate() {
                let pos = position.saturating_add(i as i64);
                if pos < source_start || pos >= end {
                    continue;
                }
                for (ch, bytes) in frame.as_chunks::<2>().0.iter().enumerate() {
                    window[ch][(pos - source_start) as usize] = f32::from(i16::from_le_bytes(*bytes)) / 32768.0;
                }
            }
            if position.saturating_add((raw.len() / stride) as i64) >= end {
                break;
            }
        }
        if self.rate == out_rate {
            return Ok(AudioBuffer { channels: window, sample_rate: out_rate });
        }
        filmcraft_media::validate_audio_buffer_shape(self.channels, frames).map_err(message)?;
        let mut out = AudioBuffer::silence(out_rate, self.channels, frames);
        filmcraft_media::resample_window_into(&window, source_start, self.rate, start, out_rate, &mut out.channels);
        Ok(out)
    }
}

struct State {
    video: Option<Video>,
    audio: Option<Audio>,
    info: MediaInfo,
}

impl State {
    fn open(name: String, reader: SharedReader, mime: PCWSTR, container: &str) -> Result<Self, String> {
        let size = reader.len();
        let primary = source_reader(reader.clone(), mime)?;
        let duration = read_duration(&primary)?;
        // SAFETY: the native type array belongs to this Source Reader.
        let native = unsafe { primary.GetNativeMediaType(VIDEO, 0) }.ok();
        let (video, audio) = if let Some(native) = native {
            (Some(Video::open(primary, native)?), Audio::open(source_reader(reader, mime)?)?)
        } else {
            (None, Audio::open(primary)?)
        };
        if video.is_none() && audio.is_none() {
            return Err("no playable media in the file".into());
        }
        let info = MediaInfo {
            name,
            kind: if video.is_some() { MediaKind::Movie } else { MediaKind::AudioOnly },
            duration,
            video: video.as_ref().map(|v| v.info.clone()),
            audio_streams: audio
                .iter()
                .map(|a| AudioStreamInfo {
                    sample_rate: a.rate,
                    channels: a.channels as u32,
                    codec: if container == "ASF" { "WMA" } else { "PCM" }.into(),
                    bits_per_sample: None,
                })
                .collect(),
            container: container.into(),
            start_timecode: None,
            file_size: Some(size),
        };
        Ok(Self { video, audio, info })
    }
}

struct WindowsSource {
    worker: CodecWorker<State>,
    info: MediaInfo,
}

fn media_error(e: String) -> MediaError {
    MediaError::Decode(format!("Windows media: {e}"))
}

fn open(name: &str, reader: SharedReader, asf: bool) -> Result<SharedSource, MediaError> {
    let name = name.to_string();
    let worker = CodecWorker::start("filmcraft-windows-media", move || {
        let (mime, container) = if asf { (w!("video/x-ms-asf"), "ASF") } else { (w!("video/avi"), "AVI") };
        State::open(name, reader, mime, container)
    })
    .map_err(media_error)?;
    let info = worker.call(|s| s.info.clone()).map_err(media_error)?;
    Ok(Arc::new(WindowsSource { worker, info }))
}

pub(crate) fn reader_opener(name: &str, head: &[u8], reader: &SharedReader) -> Option<filmcraft_media::Result<SharedSource>> {
    if head.starts_with(&ASF_MAGIC) {
        return Some(open(name, reader.clone(), true));
    }
    let dv_avi = head.starts_with(b"RIFF")
        && head.get(8..12) == Some(b"AVI ")
        && head.windows(16).any(|w| &w[..4] == b"strh" && matches!(&w[8..12], b"vids" | b"iavs") && w[12..16].eq_ignore_ascii_case(b"dvsd"));
    dv_avi.then(|| open(name, reader.clone(), false))
}

impl MediaSource for WindowsSource {
    fn info(&self) -> &MediaInfo {
        &self.info
    }
    fn video_frame(&self, req: FrameRequest) -> Result<Arc<VideoFrame>, MediaError> {
        if self.info.video.is_none() {
            return Err(MediaError::NoStream("video"));
        }
        let time = req.time.clamp(Tick::ZERO, (self.info.duration - Tick(1)).max(Tick::ZERO));
        self.worker.call(move |s| s.video.as_ref().ok_or_else(|| "no video".to_string())?.frame(time)).map_err(media_error)?.map_err(media_error)
    }
    fn audio(&self, start: i64, frames: usize, sample_rate: u32) -> Result<AudioBuffer, MediaError> {
        if self.info.audio_streams.is_empty() {
            return Err(MediaError::NoStream("audio"));
        }
        if sample_rate == 0 {
            return Err(MediaError::Decode("invalid PCM sample rate".into()));
        }
        self.worker
            .call(move |s| s.audio.as_ref().ok_or_else(|| "no audio".to_string())?.audio(start, frames, sample_rate))
            .map_err(media_error)?
            .map_err(media_error)
    }
}

pub(crate) fn encode_error(e: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("Windows Media: {e}"))
}

fn video_type(subtype: GUID, c: NativeFileConfig) -> Result<mf::IMFMediaType, String> {
    let ty = media_type(mf::MFMediaType_Video, subtype)?;
    let size = (u64::from(c.width) << 32) | u64::from(c.height);
    let rate = ((c.rate.num as u64) << 32) | c.rate.den as u64;
    // SAFETY: the type is live, and the MF packed attributes hold dimensions and frame rate.
    unsafe {
        ty.SetUINT64(&mf::MF_MT_FRAME_SIZE, size).map_err(message)?;
        ty.SetUINT64(&mf::MF_MT_FRAME_RATE, rate).map_err(message)?;
        ty.SetUINT64(&mf::MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1).map_err(message)?;
        ty.SetUINT32(&mf::MF_MT_INTERLACE_MODE, mf::MFVideoInterlace_Progressive.0 as u32).map_err(message)?;
        if subtype == mf::MFVideoFormat_WMV3 {
            ty.SetUINT32(&mf::MF_MT_AVG_BITRATE, c.video_kbps.saturating_mul(1000)).map_err(message)?;
        }
    }
    Ok(ty)
}

fn pcm_type(rate: u32, channels: usize) -> Result<mf::IMFMediaType, String> {
    let ty = media_type(mf::MFMediaType_Audio, mf::MFAudioFormat_PCM)?;
    // SAFETY: the fields describe the interleaved 16-bit PCM we send to the writer.
    unsafe {
        ty.SetUINT32(&mf::MF_MT_AUDIO_SAMPLES_PER_SECOND, rate).map_err(message)?;
        ty.SetUINT32(&mf::MF_MT_AUDIO_NUM_CHANNELS, channels as u32).map_err(message)?;
        ty.SetUINT32(&mf::MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(message)?;
        ty.SetUINT32(&mf::MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * channels as u32).map_err(message)?;
        ty.SetUINT32(&mf::MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 2 * channels as u32 * rate).map_err(message)?;
    }
    Ok(ty)
}

fn wma_type(rate: u32, channels: usize) -> Result<mf::IMFMediaType, String> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: the arguments are the documented WMA subtype, enumeration flags and out-pointer.
    let hr = unsafe { (api()?.audio_types)(&mf::MFAudioFormat_WMAudioV8, mf::MFT_ENUM_FLAG_ALL.0 as u32, std::ptr::null_mut(), &mut raw) };
    let types: mf::IMFCollection = made(hr, raw, "MFTranscodeGetAudioOutputAvailableTypes")?;
    let mut nearest = None;
    // SAFETY: the collection and each retained media type are live objects returned by the system.
    unsafe {
        let count = types.GetElementCount().map_err(message)?.min(2048);
        for i in 0..count {
            let candidate: mf::IMFMediaType = types.GetElement(i).map_err(message)?.cast().map_err(message)?;
            if candidate.GetUINT32(&mf::MF_MT_AUDIO_SAMPLES_PER_SECOND).ok() != Some(rate)
                || candidate.GetUINT32(&mf::MF_MT_AUDIO_NUM_CHANNELS).ok() != Some(channels as u32)
            {
                continue;
            }
            let bitrate = candidate.GetUINT32(&mf::MF_MT_AUDIO_AVG_BYTES_PER_SECOND).unwrap_or(0);
            let distance = bitrate.abs_diff(20_000);
            if nearest.as_ref().is_none_or(|(d, _)| distance < *d) {
                nearest = Some((distance, candidate));
            }
        }
    }
    nearest.map(|(_, t)| t).ok_or_else(|| format!("no WMA output type for {rate} Hz and {channels} channels"))
}

struct WmvWriter {
    writer: mf::IMFSinkWriter,
    video: u32,
    audio: Option<(u32, u32, usize)>,
    config: NativeFileConfig,
    y: Vec<u8>,
    cb: Vec<u8>,
    cr: Vec<u8>,
    data: Vec<u8>,
}

impl WmvWriter {
    fn open(path: &Path, c: NativeFileConfig) -> Result<Self, String> {
        if !c.width.is_multiple_of(2) || !c.height.is_multiple_of(2) || u64::from(c.width) * u64::from(c.height) > MAX_PIXELS || c.width == 0 || c.height == 0 {
            return Err("WMV 9 requires bounded even dimensions".into());
        }
        let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
        if path.contains(&0) {
            return Err("invalid output path".into());
        }
        path.push(0);
        let attrs = attributes()?;
        let mut raw = std::ptr::null_mut();
        // SAFETY: path is NUL-terminated, attributes are live and the out-pointer refers to a local.
        let hr = unsafe {
            attrs.SetUINT32(&mf::MF_SINK_WRITER_DISABLE_THROTTLING, 1).map_err(message)?;
            (api()?.sink)(PCWSTR(path.as_ptr()), std::ptr::null_mut(), attrs.as_raw(), &mut raw)
        };
        let writer: mf::IMFSinkWriter = made(hr, raw, "MFCreateSinkWriterFromURL")?;
        let output = video_type(mf::MFVideoFormat_WMV3, c)?;
        let input = video_type(mf::MFVideoFormat_NV12, c)?;
        // SAFETY: both types describe tightly packed, progressive video and remain live.
        let video = unsafe {
            let index = writer.AddStream(&output).map_err(message)?;
            writer.SetInputMediaType(index, &input, None::<&mf::IMFAttributes>).map_err(message)?;
            index
        };
        let audio = if let Some((rate, channels)) = c.audio {
            if !(1..=2).contains(&channels) || !matches!(rate, 44_100 | 48_000) {
                return Err("WMA export uses mono or stereo at 44.1 or 48 kHz".into());
            }
            let output = wma_type(rate, channels)?;
            let input = pcm_type(rate, channels)?;
            // SAFETY: both audio types are valid for the live writer.
            let index = unsafe {
                let index = writer.AddStream(&output).map_err(message)?;
                writer.SetInputMediaType(index, &input, None::<&mf::IMFAttributes>).map_err(message)?;
                index
            };
            Some((index, rate, channels))
        } else {
            None
        };
        // SAFETY: all stream types are negotiated.
        unsafe { writer.BeginWriting() }.map_err(message)?;
        Ok(Self { writer, video, audio, config: c, y: Vec::new(), cb: Vec::new(), cr: Vec::new(), data: Vec::new() })
    }

    fn submit(&self, stream: u32, start: i64, end: i64) -> Result<(), ExportError> {
        let sample = mf_api().and_then(|api| api.sample_of(&self.data, start)).map_err(encode_error)?;
        // SAFETY: sample and sink writer are live, with data matching the input media type.
        unsafe {
            sample.SetSampleDuration(end - start).map_err(encode_error)?;
            self.writer.WriteSample(stream, &sample).map_err(encode_error)
        }
    }
}

impl NativeFileWriter for WmvWriter {
    fn picture(&mut self, index: i64, rgba: &[u8]) -> filmcraft_export::Result<()> {
        filmcraft_export::rgba_to_yuv420_8(rgba, self.config.width as usize, self.config.height as usize, &mut self.y, &mut self.cb, &mut self.cr);
        self.data.clear();
        self.data.extend_from_slice(&self.y);
        for (&u, &v) in self.cb.iter().zip(&self.cr) {
            self.data.extend_from_slice(&[u, v]);
        }
        let at = |f| self.config.rate.tick_of(f).to_units_floor(UNITS);
        self.submit(self.video, at(index), at(index + 1))
    }

    fn sound(&mut self, first: i64, planar: &[Vec<f32>]) -> filmcraft_export::Result<()> {
        let Some((track, rate, channels)) = self.audio else { return Ok(()) };
        let frames = planar.first().map_or(0, Vec::len);
        if planar.len() != channels || planar.iter().any(|p| p.len() != frames) {
            return Err(encode_error("inconsistent PCM shape"));
        }
        self.data.clear();
        for i in 0..frames {
            for p in planar {
                let s = (p[i].clamp(-1.0, 1.0) * 32768.0).round() as i16;
                self.data.extend_from_slice(&s.to_le_bytes());
            }
        }
        let at = |f| Tick::from_units(f, i64::from(rate)).to_units_floor(UNITS);
        self.submit(track, at(first), at(first + frames as i64))
    }

    fn finish(self: Box<Self>, cancel: &AtomicBool) -> filmcraft_export::Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        // SAFETY: the writer has completed input for all streams.
        unsafe { self.writer.Finalize() }.map_err(encode_error)
    }
}

pub(crate) fn writer(path: &Path, c: NativeFileConfig) -> filmcraft_export::Result<Box<dyn NativeFileWriter>> {
    match c.format {
        Format::Wmv => WmvWriter::open(path, c).map(|w| Box::new(w) as Box<dyn NativeFileWriter>).map_err(encode_error),
        Format::Dv | Format::DvRaw => super::dv::writer(path, c),
        _ => Err(ExportError::Unsupported("Windows file encoder is unavailable".into())),
    }
}
