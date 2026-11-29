use super::*;
use filmcraft_media::reader::{MemReader, open_reader};

fn synthetic_rgba(system: Dv25) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(WIDTH as usize * system.height() as usize * 4);
    for y in 0..system.height() {
        for x in 0..WIDTH {
            let r = (x * 131 / WIDTH + (y / 97) * 21) as u8;
            let g = (y * 110 / system.height() + (x / 131) * 23) as u8;
            let b = (x * 67 / WIDTH + y * 37 / system.height() + (x / 137) * 30) as u8;
            pixels.extend_from_slice(&[r, g, b, 255]);
        }
    }
    pixels
}

#[test]
fn software_reader_seeks_and_preserves_pcm() {
    for system in [Dv25::Ntsc, Dv25::Pal] {
        let rate = system.rate();
        let size = (WIDTH, system.height());
        let pixels = synthetic_rgba(system);
        let pcm = AudioBuffer { channels: vec![vec![0.125; system.export_samples(0)], vec![-0.25; system.export_samples(0)]], sample_rate: 48_000 };
        let picture = encode_rgba(system, &pixels, 0, Some(&pcm)).unwrap();
        let silent = encode_rgba(system, &vec![0; pixels.len()], 1, None).unwrap();
        let reader = Arc::new(MemReader([picture, silent].concat().into()));
        let source = open_reader("capture.dif", reader, &crate::reader_openers(), &crate::openers()).unwrap();
        assert_eq!(source.info().duration, rate.tick_of(2));
        assert_eq!(source.audio(0, pcm.frames(), 48_000).unwrap(), pcm);
        let black = source.video_frame(FrameRequest::full(rate.tick_of(1))).unwrap();
        let first = source.video_frame(FrameRequest::full(rate.tick_of(0))).unwrap();
        assert_eq!((first.width, first.height), size);
        assert_eq!(first.par, system.pixel_aspect(false));
        assert_eq!(black.pts, rate.tick_of(1));
        let (PixelData::Yuv8 { planes: black, .. }, PixelData::Yuv8 { planes, .. }) = (&black.data, &first.data) else {
            panic!("expected a YUV picture");
        };
        assert!(black[0].iter().all(|&p| p == 16));
        for (pixel, rgba) in planes[0].iter().zip(pixels.as_chunks::<4>().0).step_by(53) {
            let target = 16 + ((66 * i32::from(rgba[0]) + 129 * i32::from(rgba[1]) + 25 * i32::from(rgba[2]) + 128) >> 8);
            assert!((i32::from(*pixel) - target).abs() <= 15, "decoded luma {pixel}, original {target}");
        }
    }
}

#[test]
fn malformed_video_dif_is_bounded() {
    let system = Dv25::Ntsc;
    let pixels = vec![0; WIDTH as usize * system.height() as usize * 4];
    let frame = encode_rgba(system, &pixels, 0, None).unwrap();
    let cut = frame.len() - 1;
    assert!(video::decode(system, &frame[..cut]).is_err());
    let mut invalid_block = frame.clone();
    invalid_block[7 * BLOCK + 2] ^= 1;
    assert!(video::decode(system, &invalid_block).is_err());
    for offset in [7 * BLOCK + 4, 7 * BLOCK + 5, 10 * BLOCK + 79, SEQUENCE * 9 + 149 * BLOCK + 40] {
        let mut broken = frame.clone();
        broken[offset] ^= 0xff;
        assert!(std::panic::catch_unwind(|| video::decode(system, &broken)).is_ok());
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn pal_and_ntsc_interoperate_with_dvvideo() {
    use std::{path::Path, process::Command};

    fn read_oracle(ffmpeg: &Path, source: &Path, pix_fmt: &str) -> Vec<u8> {
        let result = Command::new(ffmpeg)
            .args(["-hide_banner", "-v", "error", "-xerror", "-i"])
            .arg(source)
            .args(["-map", "0:v:0", "-frames:v", "2", "-threads:v", "1", "-pix_fmt", pix_fmt, "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        result.stdout
    }

    fn compare(our_planes: &[Vec<u8>; 3], reference: &[u8], label: &str) {
        let mut offset = 0;
        for (i, plane) in our_planes.iter().enumerate() {
            let expected = &reference[offset..offset + plane.len()];
            let sum: u64 = plane.iter().zip(expected).map(|(&a, &b)| u64::from(a.abs_diff(b))).sum();
            let mae = sum as f64 / plane.len() as f64;
            assert!(mae < 1.5, "{label}: plane {i} mean error {mae:.3}");
            offset += plane.len();
        }
        assert_eq!(offset, reference.len());
    }

    let Some(ffmpeg) = filmcraft_testkit::ffmpeg_or_skip("portable DV25") else { return };
    let temp = tempfile::tempdir().unwrap();
    for (system, name, filter, pix_fmt) in
        [(Dv25::Pal, "PAL", "testsrc2=size=720x576:rate=50", "yuv420p"), (Dv25::Ntsc, "NTSC", "testsrc2=size=720x480:rate=60000/1001", "yuv411p")]
    {
        let independent = temp.path().join(format!("{name}-oracle.dv"));
        let result = Command::new(&ffmpeg)
            .args(["-hide_banner", "-v", "error", "-f", "lavfi", "-i", filter, "-vf", "tinterlace=interleave_bottom"])
            .args(["-frames:v", "2", "-threads:v", "1", "-c:v", "dvvideo", "-flags:v", "+ildct", "-pix_fmt", pix_fmt, "-f", "dv"])
            .arg(&independent)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let captured = std::fs::read(&independent).unwrap();
        let reference = read_oracle(ffmpeg.as_ref(), &independent, pix_fmt);
        let picture_size = WIDTH as usize * system.height() as usize * 3 / 2;
        assert_eq!(captured.len(), 2 * system.frame_bytes());
        assert_eq!(reference.len(), 2 * picture_size);
        for (input, want) in captured.chunks_exact(system.frame_bytes()).zip(reference.chunks_exact(picture_size)) {
            compare(&video::decode(system, input).unwrap(), want, name);
        }

        let encoded = encode_rgba(system, &synthetic_rgba(system), 0, None).unwrap();
        let from_filmcraft = temp.path().join(format!("{name}-filmcraft.dif"));
        std::fs::write(&from_filmcraft, &encoded).unwrap();
        compare(&video::decode(system, &encoded).unwrap(), &read_oracle(ffmpeg.as_ref(), &from_filmcraft, pix_fmt), name);
    }
}
