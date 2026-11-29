#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use filmcraft_codecs::dv::{self, Dv25};
use filmcraft_export::{ExportSettings, Format, Progress};
use filmcraft_media::generators::GeneratorSource;
use filmcraft_media::reader::{FileReader, open_reader};
use filmcraft_media::{FrameRequest, Generator, MediaSource};
use filmcraft_project::{ItemKind, Label, MediaClip, MediaRef, Project, SequenceSettings, TrackKind};
use filmcraft_render::SourceMap;
use filmcraft_time::{Tick, TimeRange};

#[test]
fn raw_dv_uses_the_builtin_route_without_a_platform_factory() {
    let dir = tempfile::tempdir().unwrap();
    assert!(filmcraft_export::available(Format::DvRaw));
    let ffmpeg = filmcraft_testkit::ffmpeg_or_skip("raw DV25 export");
    for (system, standard) in [(Dv25::Pal, "PAL"), (Dv25::Ntsc, "NTSC")] {
        let rate = system.rate();
        let duration = rate.tick_of(6);
        let mut project = Project::new("Raw DV25 export test");
        let id = project.new_sequence("source", SequenceSettings { width: 144, height: 108, frame_rate: rate, ..Default::default() }, 1, 1, None);
        let mut sources = SourceMap::default();
        for (kind, generator) in
            [(TrackKind::Video, Generator::ColorMatte { color: [0.7, 0.25, 0.1, 1.0] }), (TrackKind::Audio, Generator::Tone { hz: 440.0, db: -8.0 })]
        {
            let source = Arc::new(GeneratorSource::new(generator.clone(), 144, 108, rate, duration));
            let info = source.info().clone();
            let asset = project.add_item(
                &info.name.clone(),
                Label::Iris,
                ItemKind::Media(Box::new(MediaClip {
                    info,
                    media: MediaRef::Generator(generator),
                    interpret: Default::default(),
                    mark_in: None,
                    mark_out: None,
                    markers: vec![],
                    offline: false,
                    proxy: None,
                    identity: None,
                })),
                None,
            );
            let clip = project.make_track_item(asset, kind, Tick::ZERO, TimeRange::new(Tick::ZERO, duration), rate).unwrap();
            let seq = project.sequence_mut(id).unwrap();
            match kind {
                TrackKind::Video => &mut seq.video_tracks[0].items,
                TrackKind::Audio => &mut seq.audio_tracks[0].items,
            }
            .push(clip);
            sources.0.insert(asset, source);
        }

        let project = Arc::new(project);
        for ext in ["dv", "dif"] {
            let name = format!("{standard}.{ext}");
            let dest = dir.path().join(&name);
            let options = ExportSettings { format: Format::DvRaw, path: dest.to_string_lossy().into_owned(), frame_rate: Some(rate), ..Default::default() };
            let report = filmcraft_export::export(&project, id, &options, &sources, &Progress::default()).unwrap();
            assert_eq!(report.frames, 6);
            assert_eq!(std::fs::metadata(&dest).unwrap().len(), (system.frame_bytes() * 6) as u64);
            let source =
                open_reader(&name, Arc::new(FileReader::open(&dest).unwrap()), &filmcraft_codecs::reader_openers(), &filmcraft_codecs::openers()).unwrap();
            assert_eq!(source.info().duration, duration);
            assert_eq!(source.info().audio_streams[0].sample_rate, dv::EXPORT_AUDIO_RATE);
            let frame = source.video_frame(FrameRequest::full(rate.tick_of(5))).unwrap();
            assert_eq!((frame.width, frame.height), (dv::WIDTH, system.height()));
            let rgba = frame.to_rgba8();
            let centre = (frame.width as usize * (frame.height as usize / 2) + frame.width as usize / 2) * 4;
            assert!(rgba[centre] > rgba[centre + 1] && rgba[centre + 1] > rgba[centre + 2]);
            let end = (0..6).map(|n| system.export_samples(n)).sum::<usize>();
            let tail = source.audio((end - 240) as i64, 480, dv::EXPORT_AUDIO_RATE).unwrap();
            assert!(tail.channels[0][..240].iter().any(|&v| v.abs() > 0.05));
            assert!(tail.channels[0][240..].iter().all(|&v| v == 0.0));
            if let Some(ffmpeg) = &ffmpeg {
                let decoded = std::process::Command::new(ffmpeg)
                    .args(["-hide_banner", "-v", "error", "-xerror", "-i"])
                    .arg(&dest)
                    .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
                    .output()
                    .unwrap();
                assert!(decoded.status.success(), "{name}: {}", String::from_utf8_lossy(&decoded.stderr));
            }
            eprintln!("{name}: 6 DV25 frames, {}x{}, 48 kHz PCM, FilmCraft round-trip", dv::WIDTH, system.height());
        }
    }
}
