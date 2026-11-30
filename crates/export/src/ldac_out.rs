//! LDAC audio file export through an explicitly configured Sony-compatible encoder.

use std::ffi::OsStr;
use std::io::Read;
use std::sync::{Arc, atomic::Ordering};

use filmcraft_codecs::{CodecError, codec_tool, ldac_file};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::output::Out;
use crate::{ExportError, ExportSettings, Format, Progress, Result, SampleFormat};

pub(crate) fn available() -> bool {
    codec_tool::configured(ldac_file::ENCODER_ENV).is_some()
}

fn tool_error(error: CodecError) -> ExportError {
    match error {
        CodecError::Cancelled => ExportError::Cancelled,
        error => ExportError::Encode(error.to_string()),
    }
}

fn io_error(error: std::io::Error) -> ExportError {
    ExportError::Io(format!("LDAC: {error}"))
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let program = codec_tool::configured(ldac_file::ENCODER_ENV)
        .ok_or_else(|| ExportError::Unsupported(format!("set {} to the LDAC encoder executable", ldac_file::ENCODER_ENV)))?;
    let files = codec_tool::scratch("filmcraft-ldac-").map_err(tool_error)?;
    let input = files.path().join("mix.wav");
    let output = files.path().join("encoded.ldac");
    let rate = settings.audio.sample_rate.unwrap_or(48_000);
    if !matches!(rate, 44_100 | 48_000 | 88_200 | 96_000) {
        return Err(ExportError::Unsupported("LDAC supports 44.1, 48, 88.2 and 96 kHz".into()));
    }
    let channels = settings.audio.channels.clamp(1, 2);
    let mode = if channels == 1 { "-mono" } else { "-stereo" };

    let mut wav = settings.clone();
    wav.format = Format::Wav;
    wav.path = input.to_string_lossy().into_owned();
    wav.output_file = None;
    wav.sink = None;
    wav.max_threads = 0;
    wav.range = Some(range);
    wav.include_audio = true;
    wav.audio.sample_rate = Some(rate);
    wav.audio.channels = channels;
    wav.audio.set_sample_format(SampleFormat::Int16);
    wav.part_of_batch = true;
    let report = crate::export(project, seq, &wav, sources, progress)?;

    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    progress.set_status("Encoding LDAC");
    codec_tool::run(&program, files.path(), &[OsStr::new("-HQ"), OsStr::new(mode), input.as_os_str(), output.as_os_str()], cancelled).map_err(tool_error)?;
    let mut encoded = std::io::BufReader::new(std::fs::File::open(&output).map_err(io_error)?);
    let mut header = [0; 8];
    encoded.read_exact(&mut header).map_err(io_error)?;
    if ldac_file::file_header(&header) != Some((rate, channels)) || encoded.get_ref().metadata().map_err(io_error)?.len() <= 8 {
        return Err(ExportError::Encode("LDAC encoder did not return a complete file in the requested audio format".into()));
    }
    let mut out = Out::create(settings)?;
    std::io::Write::write_all(&mut out, &header).map_err(io_error)?;
    std::io::copy(&mut encoded, &mut out).map_err(io_error)?;
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    Ok((out.finish(settings)?, report.frames))
}
