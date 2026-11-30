//! Render a staged WMV or DV file and publish only a finalised movie.

use std::path::Path;
use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use filmcraft_codecs::dv::{self, Dv25};
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::{FrameRate, TimeRange};

use crate::audio_out::AudioOut;
use crate::{ExportError, ExportSettings, Format, Out, Progress, Result, frame_span, pipeline::Pipeline};

/// The image and audio layout selected by the normal export pipeline.
#[derive(Clone, Copy)]
pub struct NativeFileConfig {
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub rate: FrameRate,
    #[cfg(target_os = "windows")]
    pub video_kbps: u32,
    pub audio: Option<(u32, usize)>,
}

/// A file codec that owns the muxer and closes its output on finish.
pub trait NativeFileWriter {
    fn picture(&mut self, index: i64, rgba: &[u8]) -> Result<()>;
    fn sound(&mut self, first: i64, planar: &[Vec<f32>]) -> Result<()>;
    fn finish(self: Box<Self>, cancel: &AtomicBool) -> Result<()>;
}

#[cfg(target_os = "windows")]
pub type NativeFileFactory = fn(&Path, NativeFileConfig) -> Result<Box<dyn NativeFileWriter>>;
#[cfg(target_os = "windows")]
static FACTORY: OnceLock<NativeFileFactory> = OnceLock::new();

#[cfg(target_os = "windows")]
pub fn register_native_file_writer(factory: NativeFileFactory) {
    let _ = FACTORY.set(factory);
}

fn create_writer(path: &Path, config: NativeFileConfig) -> Result<Box<dyn NativeFileWriter>> {
    #[cfg(target_os = "windows")]
    if let Some(factory) = FACTORY.get() {
        let writer = factory(path, config);
        if config.format != Format::DvRaw || writer.is_ok() {
            return writer;
        }
    }
    if config.format == Format::DvRaw {
        return Ok(Box::new(crate::raw_dv_out::Writer::new(path, config)?));
    }
    Err(ExportError::Unsupported("Windows file codecs are unavailable".into()))
}

fn io(error: std::io::Error) -> ExportError {
    ExportError::Io(error.to_string())
}

fn dv_settings(project: &Project, seq: ItemId, settings: &ExportSettings) -> Result<ExportSettings> {
    let q = project.sequence(seq).ok_or(ExportError::NoSequence)?;
    let system = match settings.frame_rate {
        Some(rate) => Dv25::from_rate(rate).ok_or_else(|| ExportError::Unsupported("DV25 uses 25 or 30000/1001 frames per second".into()))?,
        None => Dv25::default_for(q.settings.frame_rate),
    };
    let rate = system.rate();
    let size = (dv::WIDTH, system.height());
    if settings.frame_size.is_some_and(|frame_size| frame_size != size) {
        return Err(ExportError::Unsupported(format!("DV25 at {rate:?} requires {}×{}", size.0, size.1)));
    }
    let mut result = settings.clone();
    result.frame_rate = Some(rate);
    result.frame_size = Some(size);
    result.audio.sample_rate = Some(dv::EXPORT_AUDIO_RATE);
    if result.format == Format::DvRaw {
        let aspect = system.pixel_aspect(false);
        if result.pixel_aspect.is_some_and(|par| par != aspect && par != (1, 1)) {
            return Err(ExportError::Unsupported("raw DV25 export uses the standard 4:3 display aspect ratio".into()));
        }
        result.pixel_aspect = Some(aspect);
    }
    Ok(result)
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let settings = if settings.format.is_dv() { &dv_settings(project, seq, settings)? } else { settings };
    let pipe = Pipeline::new(project.clone(), seq, settings, false)?;
    let (first, end) = frame_span(pipe.rate, range);
    let frames = (end - first) as u64;
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let mut audio = settings.has_audio().then(|| AudioOut::new(project.clone(), seq, settings, range)).transpose()?;
    if let Some(a) = &mut audio {
        a.measure(settings, sources, &cancelled)?;
        *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = a.loudness;
    }
    if !settings.part_of_batch {
        progress.total.store(frames, Ordering::Relaxed);
        progress.set_status(format!("Exporting {}", settings.format.label()));
    }
    let dest = Path::new(&settings.path);
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let scratch = tempfile::Builder::new().prefix(".filmcraft-video-").tempdir_in(parent).map_err(io)?;
    let movie = scratch.path().join(format!("movie.{}", settings.format.extension()));
    let config = NativeFileConfig {
        format: settings.format,
        width: pipe.w,
        height: pipe.h,
        rate: pipe.rate,
        #[cfg(target_os = "windows")]
        video_kbps: settings.bitrate_kbps,
        audio: audio.as_ref().map(|a| (a.sr, a.channels)),
    };
    let mut writer = create_writer(&movie, config)?;
    let audio_start = audio.as_ref().map_or(0, |a| a.out);
    for frame_index in first..end {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let index = frame_index - first;
        writer.picture(index, &pipe.frame(frame_index, sources).0)?;
        if let Some(a) = &mut audio {
            let until = audio_start.saturating_add(pipe.rate.tick_of(index + 1).to_units_floor(i64::from(a.sr)));
            let from = a.out;
            if let Some(planes) = a.pull(until, sources) {
                writer.sound(from - audio_start, &planes)?;
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    writer.finish(&progress.cancel)?;
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    if settings.sink.is_none() && settings.output_file.is_none() {
        let size = std::fs::metadata(&movie).map_err(io)?.len();
        std::fs::rename(&movie, dest).map_err(io)?;
        return Ok((size, frames));
    }
    let mut input = std::fs::File::open(movie).map_err(io)?;
    let mut output = Out::create(settings)?;
    std::io::copy(&mut input, &mut output).map_err(io)?;
    Ok((output.finish(settings)?, frames))
}
