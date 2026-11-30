//! LDAC transport frames with the Sony simulation tools' codec-information header.

use std::ffi::OsStr;
use std::io::Write;
use std::sync::Arc;

use filmcraft_frame::{AudioBuffer, VideoFrame};
use filmcraft_media::reader::{FileReader, MemReader};
use filmcraft_media::wav::WavSource;
use filmcraft_media::{FrameRequest, MediaError, MediaInfo, MediaSource, SharedReader, SharedSource};

use crate::{CodecError, Result, codec_tool};

pub const ENCODER_ENV: &str = "FILMCRAFT_LDAC_ENCODER";
const DECODER_ENV: &str = "FILMCRAFT_LDAC_DECODER";

/// Decode the sample-rate and channel-mode fields in the eight-byte codec information header.
pub fn file_header(data: &[u8]) -> Option<(u32, u32)> {
    let [0x2d, 0x01, 0, 0, 0xaa, 0, fs, mode, ..] = data else { return None };
    let rate = match fs {
        0x20 => 44_100,
        0x10 => 48_000,
        0x08 => 88_200,
        0x04 => 96_000,
        _ => return None,
    };
    let channels = match mode {
        1 | 2 => 2,
        4 => 1,
        _ => return None,
    };
    Some((rate, channels))
}

struct LdacSource {
    info: MediaInfo,
    pcm: WavSource,
    _files: tempfile::TempDir,
}

fn container(e: impl std::fmt::Display) -> CodecError {
    CodecError::Container(format!("LDAC: {e}"))
}

impl LdacSource {
    fn decode(name: &str, reader: &SharedReader, rate: u32, channels: u32) -> Result<Self> {
        let program =
            codec_tool::configured(DECODER_ENV).ok_or_else(|| CodecError::Unsupported(format!("set {DECODER_ENV} to the LDAC decoder executable")))?;
        let files = codec_tool::scratch("filmcraft-ldac-")?;
        let input = files.path().join("source.ldac");
        let wav = files.path().join("decoded.wav");
        let mut in_file = std::io::BufWriter::new(std::fs::File::create(&input).map_err(container)?);
        let mut chunk = vec![0; 512 << 10];
        let mut pos = 0;
        while pos < reader.len() {
            if filmcraft_media::cancel::cancelled() {
                return Err(CodecError::Cancelled);
            }
            let n = (reader.len() - pos).min(chunk.len() as u64) as usize;
            reader.read_at(pos, &mut chunk[..n]).map_err(container)?;
            in_file.write_all(&chunk[..n]).map_err(container)?;
            pos += n as u64;
        }
        in_file.flush().map_err(container)?;
        drop(in_file);
        codec_tool::run(
            &program,
            files.path(),
            &[OsStr::new("-int16"), OsStr::new("-nodelay"), input.as_os_str(), wav.as_os_str()],
            filmcraft_media::cancel::cancelled,
        )?;
        let pcm = WavSource::open(name, Arc::new(FileReader::open(&wav).map_err(container)?)).map_err(container)?;
        let mut info = pcm.info().clone();
        let audio = info.audio_streams.first_mut().ok_or_else(|| container("no decoded audio"))?;
        if (audio.sample_rate, audio.channels) != (rate, channels) || info.duration.0 <= 0 {
            return Err(container("decoded audio does not match the LDAC header"));
        }
        info.container = "LDAC".into();
        info.file_size = Some(reader.len());
        audio.codec = "LDAC".into();
        audio.bits_per_sample = None;
        Ok(Self { info, pcm, _files: files })
    }
}

impl MediaSource for LdacSource {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn video_frame(&self, _req: FrameRequest) -> std::result::Result<Arc<VideoFrame>, MediaError> {
        Err(MediaError::NoStream("video"))
    }

    fn audio(&self, start: i64, frames: usize, rate: u32) -> std::result::Result<AudioBuffer, MediaError> {
        self.pcm.audio(start, frames, rate)
    }
}

pub(crate) fn opener(name: &str, bytes: Arc<[u8]>) -> Option<std::result::Result<SharedSource, MediaError>> {
    let (rate, channels) = file_header(&bytes)?;
    Some(LdacSource::decode(name, &(Arc::new(MemReader(bytes)) as SharedReader), rate, channels).map(|s| Arc::new(s) as SharedSource).map_err(Into::into))
}

pub(crate) fn reader_opener(name: &str, head: &[u8], reader: &SharedReader) -> Option<std::result::Result<SharedSource, MediaError>> {
    let (rate, channels) = file_header(head)?;
    Some(LdacSource::decode(name, reader, rate, channels).map(|s| Arc::new(s) as SharedSource).map_err(Into::into))
}
