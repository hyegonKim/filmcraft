#![cfg(windows)]

use std::sync::Arc;

use filmcraft_export::{ExportSettings, Format, Progress};
use filmcraft_media::generators::GeneratorSource;
use filmcraft_media::reader::{FileReader, open_reader};
use filmcraft_media::{FrameRequest, Generator, MediaSource};
use filmcraft_project::{ItemKind, Label, MediaClip, MediaRef, Project, SequenceSettings, TrackKind};
use filmcraft_render::SourceMap;
use filmcraft_time::{FrameRate, Tick, TimeRange};

fn input(rate: FrameRate) -> (Arc<Project>, filmcraft_project::ItemId, SourceMap) {
    let mut p = Project::new("Native video file test");
    let r = TimeRange::new(Tick::ZERO, rate.tick_of(16));
    let s = p.new_sequence("clip", SequenceSettings { width: 160, height: 96, frame_rate: rate, ..Default::default() }, 1, 1, None);
    let mut sources = SourceMap::default();
    for (kind, generator) in
        [(TrackKind::Video, Generator::ColorMatte { color: [0.85, 0.2, 0.04, 1.0] }), (TrackKind::Audio, Generator::Tone { hz: 440.0, db: -8.0 })]
    {
        let asset = GeneratorSource::new(generator.clone(), 160, 96, rate, r.duration);
        let info = asset.info().clone();
        let id = p.add_item(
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
        let clip = p.make_track_item(id, kind, Tick::ZERO, r, rate).unwrap();
        let seq = p.sequence_mut(s).unwrap();
        match kind {
            TrackKind::Video => seq.video_tracks[0].items.push(clip),
            TrackKind::Audio => seq.audio_tracks[0].items.push(clip),
        }
        sources.0.insert(id, Arc::new(asset) as Arc<dyn MediaSource>);
    }
    (Arc::new(p), s, sources)
}

fn round_trip(format: Format, extension: &str, rate: FrameRate, dimensions: (u32, u32), codecs: (&str, &str)) {
    filmcraft_platform::register();
    if !filmcraft_export::available(format) {
        assert!(std::env::var_os("FILMCRAFT_REQUIRE_NATIVE_FILE_CODECS").is_none(), "{} encoder is missing", format.label());
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let path = store.path().join(format!("clip.{extension}"));
    let (p, s, source) = input(rate);
    let settings = ExportSettings { format, path: path.to_string_lossy().into_owned(), frame_rate: Some(rate), bitrate_kbps: 1200, ..Default::default() };
    let report = filmcraft_export::export(&p, s, &settings, &source, &Progress::default()).unwrap();
    assert_eq!(report.frames, 16);
    let read = Arc::new(FileReader::open(&path).unwrap());
    let source = open_reader(&settings.path, read, &filmcraft_codecs::reader_openers(), &filmcraft_codecs::openers()).unwrap();
    let info = source.info().video.as_ref().unwrap();
    assert_eq!((info.width, info.height), dimensions);
    if format == Format::DvRaw {
        assert_eq!(info.frame_rate, rate);
        assert_eq!(source.info().container, "Raw DV (DIF)");
        let pcm = source.info().audio().unwrap();
        assert_eq!((pcm.sample_rate, pcm.channels, pcm.bits_per_sample), (48_000, 2, Some(16)));
    }
    for n in [12, 0, 7] {
        let p = source.video_frame(FrameRequest::full(rate.tick_of(n))).unwrap().to_rgba8();
        let sample = &p[(dimensions.0 * dimensions.1 / 2 * 4) as usize..][..4];
        assert!(u16::from(sample[0]) > u16::from(sample[1]) + 12 && sample[1] > sample[2], "wrong decoded colour {sample:?}");
    }
    let audio = source.audio(0, 8192, 48_000).unwrap();
    assert!(audio.channels[0].iter().any(|s| s.abs() > 0.05));
    if let Some(ffprobe) = filmcraft_testkit::ffprobe_or_skip("native codec files") {
        let out = std::process::Command::new(ffprobe)
            .args(["-v", "error", "-count_frames", "-show_entries", "stream=codec_name,nb_read_frames:format_tags=timecode", "-of", "default=nw=1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let result = String::from_utf8_lossy(&out.stdout);
        if format == Format::DvRaw {
            assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
            assert!(result.contains("TAG:timecode=00:00:00:00"), "{result}");
        }
        assert!(
            result.contains(&format!("codec_name={}", codecs.0))
                && result.contains(&format!("codec_name={}", codecs.1))
                && result.contains("nb_read_frames=16"),
            "{result}"
        );
    }
    if format == Format::DvRaw {
        eprintln!("Raw DV25 .{extension} {}x{}: {rate:?}, 16 frames and 48 kHz PCM", dimensions.0, dimensions.1);
    }
}

#[test]
fn wmv9_asf_with_wma_round_trips() {
    round_trip(Format::Wmv, "wmv", FrameRate::new(25, 1), (160, 96), ("wmv3", "wmav2"));
}

#[test]
fn dv25_pal_and_ntsc_avi_with_pcm_round_trip() {
    round_trip(Format::Dv, "avi", FrameRate::new(25, 1), (720, 576), ("dvvideo", "pcm_s16le"));
    round_trip(Format::Dv, "avi", FrameRate::new(30_000, 1001), (720, 480), ("dvvideo", "pcm_s16le"));
}

#[test]
fn raw_dv25_pal_and_ntsc_round_trip_with_pcm() {
    for extension in ["dv", "dif"] {
        round_trip(Format::DvRaw, extension, FrameRate::new(25, 1), (720, 576), ("dvvideo", "pcm_s16le"));
        round_trip(Format::DvRaw, extension, FrameRate::new(30_000, 1001), (720, 480), ("dvvideo", "pcm_s16le"));
    }
}

#[test]
fn independently_encoded_raw_dv25_decodes_after_seeking() {
    filmcraft_platform::register();
    let Some(ffmpeg) = filmcraft_testkit::ffmpeg_or_skip("raw DV25") else { return };
    let store = tempfile::tempdir().unwrap();
    let movie = store.path().join("camera.dif");
    let raw = store.path().join("audio.s16");
    let luma = store.path().join("luma.y");
    for (geometry, fps, pixels, clip_rate, audio_rate) in [
        ("720x576", "25", "yuv420p", FrameRate::new(25, 1), 48_000),
        ("720x480", "30000/1001", "yuv411p", FrameRate::new(30_000, 1001), 48_000),
        ("720x576", "25", "yuv420p", FrameRate::new(25, 1), 44_100),
        ("720x576", "25", "yuv420p", FrameRate::new(25, 1), 32_000),
    ] {
        let result = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=size={geometry}:rate={fps}")])
            .args(["-f", "lavfi", "-i", &format!("aevalsrc=0.31*sin(2*PI*431*t)|0.17*sin(2*PI*619*t):s={audio_rate}")])
            .args(["-t", "0.66", "-threads:v", "2", "-c:v", "dvvideo", "-pix_fmt", pixels, "-c:a", "pcm_s16le", "-f", "dv"])
            .arg(&movie)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let result = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&movie)
            .args(["-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le"])
            .arg(&raw)
            .args(["-map", "0:v:0", "-vf", "extractplanes=y", "-threads:v", "1", "-f", "rawvideo"])
            .arg(&luma)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let path = movie.to_str().unwrap();
        let read = Arc::new(FileReader::open(&movie).unwrap());
        let source = open_reader(path, read, &filmcraft_codecs::reader_openers(), &filmcraft_codecs::openers()).unwrap();
        let info = source.info();
        assert_eq!(info.container, "Raw DV (DIF)");
        assert_eq!(info.video.as_ref().unwrap().frame_rate, clip_rate);
        let sound = info.audio().unwrap();
        assert_eq!((sound.sample_rate, sound.channels, sound.bits_per_sample), (audio_rate, 2, Some(16)));

        let reference = std::fs::read(&raw).unwrap();
        let oracle = reference.as_chunks::<4>().0;
        let size = oracle.len();
        for (first, count) in [(size / 2, 3000), (0, 5300), (size - 320, 320)] {
            let audio = source.audio(first as i64, count, audio_rate).unwrap();
            for (i, &[l0, l1, r0, r1]) in oracle[first..first + count].iter().enumerate() {
                let expected = [i16::from_le_bytes([l0, l1]), i16::from_le_bytes([r0, r1])];
                for (ref_sample, plane) in expected.into_iter().zip(&audio.channels) {
                    assert_eq!(plane[i], f32::from(ref_sample) / 32_768.0, "DV audio at {fps} fps, {audio_rate} Hz, sample {}", first + i);
                }
            }
        }

        let reference = std::fs::read(&luma).unwrap();
        for index in [12, 0, 7] {
            let pts = clip_rate.tick_of(index);
            let frame = source.video_frame(FrameRequest::full(pts)).unwrap();
            assert_eq!(frame.pts, pts);
            let luma = frame.luma8();
            let from = index as usize * luma.len();
            let expected = &reference[from..from + luma.len()];
            let sum: u64 = luma.iter().zip(expected).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
            assert!(sum <= luma.len() as u64, "DV picture at {fps} fps, frame {index}: mean luma error {}", sum as f64 / luma.len() as f64);
        }
    }
}
