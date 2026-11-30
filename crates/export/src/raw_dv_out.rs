//! Publish raw DV25 using the same staged render and audio pipeline as the Windows exporter.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use filmcraft_codecs::dv::{self, Dv25};
use filmcraft_frame::AudioBuffer;

use crate::native_file_out::{NativeFileConfig, NativeFileWriter};
use crate::{ExportError, Result};

pub(crate) struct Writer {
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
    pub(crate) fn new(path: &Path, config: NativeFileConfig) -> Result<Self> {
        let system = Dv25::from_rate(config.rate)
            .filter(|&system| (config.width, config.height) == (dv::WIDTH, system.height()))
            .ok_or_else(|| ExportError::Unsupported("invalid PAL or NTSC raster for raw DV25".into()))?;
        let channels = match config.audio {
            None => 0,
            Some((dv::EXPORT_AUDIO_RATE, n @ 1..=2)) => n,
            _ => return Err(ExportError::Unsupported("raw DV25 requires 48 kHz mono or stereo PCM".into())),
        };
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
}

impl NativeFileWriter for Writer {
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

    fn finish(mut self: Box<Self>, cancel: &AtomicBool) -> Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        self.write_pending()?;
        self.output.flush().map_err(io)
    }
}
