//! Render a sequence to staged raw DV25 and publish it after the last complete DIF frame.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use filmcraft_codecs::dv::{self, Dv25};
use filmcraft_frame::AudioBuffer;

use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::audio_out::AudioOut;
use crate::{ExportError, ExportSettings, Out, Progress, Result, frame_span, pipeline::Pipeline};

struct Writer {
    system: Dv25,
    output: BufWriter<File>,
    rgba: Vec<u8>,
    next_frame: usize,
    audio: Vec<VecDeque<f32>>,
    received: i64,
}

fn io(error: std::io::Error) -> ExportError {
    ExportError::Io(error.to_string())
}

impl Writer {
    fn new(path: &Path, system: Dv25, channels: usize) -> Result<Self> {
        Ok(Self {
            system,
            output: BufWriter::new(File::create(path).map_err(io)?),
            rgba: Vec::new(),
            next_frame: 0,
            audio: vec![VecDeque::new(); channels],
            received: 0,
        })
    }

    fn write_pending(&mut self) -> Result<()> {
        if self.rgba.is_empty() {
            return Ok(());
        }
        let index = self.next_frame - 1;
        let pcm = if self.audio.is_empty() {
            None
        } else {
            let needed = self.system.export_samples(index);
            let channels = self
                .audio
                .iter_mut()
                .map(|input| {
                    let mut samples: Vec<_> = input.drain(..needed.min(input.len())).collect();
                    // A work area can end between two video frame boundaries.
                    samples.resize(needed, 0.0);
                    samples
                })
                .collect();
            Some(AudioBuffer { channels, sample_rate: dv::EXPORT_AUDIO_RATE })
        };
        let frame = dv::encode_rgba(self.system, &self.rgba, index, pcm.as_ref()).map_err(|error| ExportError::Encode(error.to_string()))?;
        self.output.write_all(&frame).map_err(io)?;
        self.rgba.clear();
        Ok(())
    }
    fn picture(&mut self, index: i64, rgba: &[u8]) -> Result<()> {
        let bytes = dv::WIDTH as usize * self.system.height() as usize * 4;
        if usize::try_from(index).ok() != Some(self.next_frame) || rgba.len() != bytes {
            return Err(ExportError::Encode("invalid raw DV25 picture order or size".into()));
        }
        self.write_pending()?;
        self.rgba.extend_from_slice(rgba);
        self.next_frame += 1;
        Ok(())
    }

    fn sound(&mut self, first: i64, planar: &[Vec<f32>]) -> Result<()> {
        let count = planar.first().map_or(0, Vec::len);
        if first != self.received || planar.len() != self.audio.len() || planar.iter().any(|plane| plane.len() != count) {
            return Err(ExportError::Encode("invalid raw DV25 audio order or layout".into()));
        }
        // The render pipeline delivers one frame's worth at a time, with at most two
        // extra samples queued across the five-frame NTSC cycle.
        if self.audio.first().is_some_and(|queued| queued.len().saturating_add(count) > 1944) {
            return Err(ExportError::Encode("raw DV25 audio exceeds one frame of buffering".into()));
        }
        for (output, input) in self.audio.iter_mut().zip(planar) {
            output.extend(input.iter().copied());
        }
        self.received += count as i64;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.write_pending()?;
        self.output.flush().map_err(io)
    }
}

fn dv_settings(project: &Project, seq: ItemId, settings: &ExportSettings) -> Result<(Dv25, ExportSettings)> {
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
    let aspect = system.pixel_aspect(false);
    if result.pixel_aspect.is_some_and(|par| par != aspect && par != (1, 1)) {
        return Err(ExportError::Unsupported("raw DV25 export uses the standard 4:3 display aspect ratio".into()));
    }
    result.pixel_aspect = Some(aspect);
    Ok((system, result))
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let (system, settings) = dv_settings(project, seq, settings)?;
    let settings = &settings;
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
    let scratch = tempfile::Builder::new().prefix(".filmcraft-dv-").tempdir_in(parent).map_err(io)?;
    let movie = scratch.path().join(format!("movie.{}", settings.format.extension()));
    let mut writer = Writer::new(&movie, system, audio.as_ref().map_or(0, |a| a.channels))?;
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
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    writer.finish()?;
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
