//! Windows Media Foundation decoding of the independent pictures in a raw DV25 stream.

use std::mem::ManuallyDrop;
use std::sync::Arc;

use filmcraft_codecs::codec_worker::CodecWorker;
use filmcraft_codecs::dv::{self, Dv25};
use filmcraft_frame::{AudioBuffer, Chroma, PixelData, VideoFrame};
use filmcraft_media::{FrameRequest, MediaError, MediaInfo, MediaSource, Result, SharedReader, SharedSource, VideoStreamInfo};
use filmcraft_time::Tick;
use windows::Win32::Media::MediaFoundation as mf;

use super::gpu::ensure_com;
use super::mft::api;
use super::native_file::sample_bytes;

const TIMESTAMP_RATE: i64 = 10_000_000;

struct Decoder {
    transform: mf::IMFTransform,
    minimum_bytes: u32,
    allocate: Option<u32>,
    previous: Option<usize>,
}

impl Decoder {
    fn open(system: Dv25) -> std::result::Result<Self, String> {
        ensure_com()?;
        let api = api()?;
        let mut errors = Vec::new();
        for activation in api.decoders(mf::MFVideoFormat_DVSD)? {
            // SAFETY: the activation is a live COM registration for a DV decoder.
            let candidate = unsafe { activation.ActivateObject::<mf::IMFTransform>() }.map_err(|e| e.to_string()).and_then(|t| Self::configure(t, system));
            match candidate {
                Ok(decoder) => return Ok(decoder),
                Err(error) => errors.push(error),
            }
        }
        Err(if errors.is_empty() { "Windows DV video decoder is unavailable".into() } else { errors.join("; ") })
    }

    fn configure(transform: mf::IMFTransform, system: Dv25) -> std::result::Result<Self, String> {
        let input = api()?.media_type()?;
        let rate = system.rate();
        let size = (u64::from(dv::WIDTH) << 32) | u64::from(system.height());
        let fps = ((rate.num as u64) << 32) | rate.den as u64;
        // SAFETY: the transform and input media type are live, and these are video attributes.
        unsafe {
            input.SetGUID(&mf::MF_MT_MAJOR_TYPE, &mf::MFMediaType_Video).map_err(mf_error)?;
            input.SetGUID(&mf::MF_MT_SUBTYPE, &mf::MFVideoFormat_DVSD).map_err(mf_error)?;
            input.SetUINT64(&mf::MF_MT_FRAME_SIZE, size).map_err(mf_error)?;
            input.SetUINT64(&mf::MF_MT_FRAME_RATE, fps).map_err(mf_error)?;
            input.SetUINT32(&mf::MF_MT_INTERLACE_MODE, mf::MFVideoInterlace_FieldInterleavedLowerFirst.0 as u32).map_err(mf_error)?;
            transform.SetInputType(0, &input, 0).map_err(mf_error)?;
        };
        let mut decoder = Self { transform, minimum_bytes: dv::WIDTH * system.height() * 2, allocate: None, previous: None };
        decoder.select_output()?;
        // SAFETY: both media types have been negotiated.
        unsafe {
            decoder.transform.ProcessMessage(mf::MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(mf_error)?;
            decoder.transform.ProcessMessage(mf::MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(mf_error)?;
        }
        Ok(decoder)
    }

    fn select_output(&mut self) -> std::result::Result<(), String> {
        for index in 0..64 {
            // SAFETY: it is valid to enumerate and configure output types on this live transform.
            let output = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(t) => t,
                Err(e) if e.code() == mf::MF_E_NO_MORE_TYPES => break,
                Err(e) => return Err(e.to_string()),
            };
            // SAFETY: the returned media type is live.
            if unsafe { output.GetGUID(&mf::MF_MT_SUBTYPE) }.ok() != Some(mf::MFVideoFormat_YUY2) {
                continue;
            }
            // SAFETY: the live type was enumerated by this transform.
            unsafe { self.transform.SetOutputType(0, &output, 0) }.map_err(mf_error)?;
            // SAFETY: the output type was set and stream zero belongs to the live transform.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }.map_err(mf_error)?;
            let provides = info.dwFlags & mf::MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            let bytes = self.minimum_bytes.max(info.cbSize);
            if bytes > self.minimum_bytes * 2 || info.cbAlignment > 512 {
                return Err("invalid DV decoder buffer requirements".into());
            }
            self.allocate = (!provides).then_some(bytes);
            return Ok(());
        }
        Err("Windows DV decoder does not offer YUY2 output".into())
    }

    fn decode(&mut self, index: usize, frame: &[u8], pts: Tick) -> std::result::Result<Vec<u8>, String> {
        if self.previous.is_none_or(|n| index != n + 1) {
            // SAFETY: this decoder is used exclusively by its worker, which has set both types.
            unsafe {
                self.transform.ProcessMessage(mf::MFT_MESSAGE_COMMAND_FLUSH, 0).map_err(mf_error)?;
                self.transform.ProcessMessage(mf::MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(mf_error)?;
            }
        }
        self.previous = None;
        let sample = api()?.sample_of(frame, pts.to_units_floor(TIMESTAMP_RATE))?;
        // SAFETY: the input sample holds a complete DIF picture on this worker thread.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(mf_error)?;
        for _ in 0..4 {
            let sample = self.allocate.map(|bytes| api()?.output_sample(bytes)).transpose()?;
            let mut output = [mf::MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0;
            // SAFETY: the output descriptor and its status pointer remain live, with exactly one stream.
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            // SAFETY: these fields were initialised above and are taken exactly once.
            let (picture, _events) = unsafe { (ManuallyDrop::take(&mut output[0].pSample), ManuallyDrop::take(&mut output[0].pEvents)) };
            match result {
                Ok(()) => {
                    let sample = picture.ok_or("the DV decoder returned no picture")?;
                    let bytes = sample_bytes(&sample, self.minimum_bytes as usize * 2)?;
                    self.previous = Some(index);
                    return Ok(bytes);
                }
                Err(e) if e.code() == mf::MF_E_TRANSFORM_STREAM_CHANGE => self.select_output()?,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Windows DV decoder could not settle on an output format".into())
    }
}

struct Source {
    file: dv::File,
    decoder: CodecWorker<Decoder>,
    info: MediaInfo,
    video: VideoStreamInfo,
}

fn mf_error(error: windows::core::Error) -> String {
    error.to_string()
}

fn decoder_error(error: String) -> MediaError {
    MediaError::Decode(format!("Windows DV25: {error}"))
}

impl Source {
    fn open(name: &str, reader: SharedReader) -> Result<SharedSource> {
        let file = dv::File::open(reader)?;
        let system = file.system();
        let info = file.media_info(name);
        let video = info.video.clone().ok_or_else(|| decoder_error("missing video stream".into()))?;
        let decoder = CodecWorker::start("filmcraft-dv25", move || Decoder::open(system)).map_err(decoder_error)?;
        Ok(Arc::new(Self { file, decoder, info, video }))
    }
}

impl MediaSource for Source {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn video_frame(&self, request: FrameRequest) -> Result<Arc<VideoFrame>> {
        if filmcraft_media::cancel::cancelled() {
            return Err(MediaError::Cancelled);
        }
        let index = self.video.frame_rate.frame_at(request.time).clamp(0, self.file.frames() as i64 - 1) as usize;
        let pts = self.video.frame_rate.tick_of(index as i64);
        let frame = self.file.picture(index)?;
        let bytes = self.decoder.call(move |decoder| decoder.decode(index, &frame, pts)).map_err(decoder_error)?.map_err(decoder_error)?;
        let (width, height) = (self.video.width as usize, self.video.height as usize);
        let stride = bytes.len() / height;
        if stride < width * 2 || bytes.len() % height != 0 {
            return Err(decoder_error("invalid YUY2 output size".into()));
        }
        let mut y = Vec::with_capacity(width * height);
        let mut cb = Vec::with_capacity(width * height / 2);
        let mut cr = Vec::with_capacity(width * height / 2);
        for row in bytes.chunks_exact(stride) {
            for &[y0, u, y1, v] in row[..width * 2].as_chunks::<4>().0 {
                y.extend_from_slice(&[y0, y1]);
                cb.push(u);
                cr.push(v);
            }
        }
        Ok(Arc::new(VideoFrame {
            width: self.video.width,
            height: self.video.height,
            data: PixelData::Yuv8 { planes: [y, cb, cr].map(Arc::new), chroma: Chroma::C422, alpha: None },
            color: self.video.color,
            par: self.video.par,
            pts,
        }))
    }

    fn audio(&self, start: i64, frames: usize, rate: u32) -> Result<AudioBuffer> {
        self.file.audio(start, frames, rate)
    }
}

pub(crate) fn reader_opener(name: &str, head: &[u8], reader: &SharedReader) -> Option<Result<SharedSource>> {
    dv::sniff(head).then(|| Source::open(name, reader.clone()).or_else(|error| dv::open_source(name, reader.clone()).or(Err(error))))
}
