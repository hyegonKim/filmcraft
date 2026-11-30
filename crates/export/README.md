# FilmCraft export

The export pipeline renders sequence frames, encodes them and writes the selected container.
See [architecture](../../docs/architecture.md) for formats, settings, presets and queue behavior.


## WMV, DV25, MPEG-4 Visual and JPEG XS

| Export format | Container and essence | Import |
| --- | --- | --- |
| Windows Media Video | ASF (.wmv or .asf), WMV 9 and optional mono/stereo WMA at 44.1 or 48 kHz | Windows Media streams that Media Foundation can decode |
| DV25 (AVI) | AVI Type 2, 720×576 at 25 fps or 720×480 at 30000/1001 fps, optional 16-bit PCM at 48 kHz | DV25 AVI through Windows Media Foundation |
| DV25 (Raw DV) | Raw DIF (`.dv` or `.dif`), the same PAL or NTSC raster, 4:3 display, optional stereo 16-bit PCM at 48 kHz | Raw PAL and NTSC DV25 with 16-bit stereo PCM at 32, 44.1 or 48 kHz |
| MPEG-4 Visual (Part 2) | MP4, progressive 8-bit 4:2:0 I/P pictures and optional AAC | MPEG-4 Visual video in MP4, MOV and AVI |
| JPEG XS | Frame-wrapped MXF OP1a, progressive Main 422.10 and optional integer PCM | Frame-wrapped progressive YCbCr 4:2:2 at 8, 10 or 12 bits |

WMV and DV25 AVI export require the Windows media components. Raw DV25 has a software
encoder and decoder on macOS, Linux and Windows. On Windows, FilmCraft tries the registered
DirectShow encoder and Media Foundation decoder first.
DV defaults to PAL for source rates from 24 through 26 fps and for 50 fps. Other source rates
default to NTSC. In the Raw DV video settings, choose PAL at 25 fps or NTSC at
30000/1001 fps. Match Source selects the standard from the sequence rate.

Choose **DV25 (Raw DV)** or pass `--format dv-raw` in the CLI. The default file extension is
`.dv`. The CLI also recognizes `.dif` and `.dv` when inferring the output format.
Mono mixes are stored in both DV channels. The raw export writes consecutive, non-drop title
timecodes starting at 00:00:00:00. The raw importer reads the AAUX sample counts
for frame-accurate audio seeks. The raw codec and DIF framing follow
[IEC 61834-2:1998](https://webstore.iec.ch/en/publication/5984), and the auxiliary packs follow
[IEC 61834-4:1998](https://webstore.iec.ch/en/publication/5987). The NTSC reader also accepts the
25 Mb/s 525/60 structure in [SMPTE 314M-2005](https://pub.smpte.org/pub/st314/st0314-2005_stable2013.pdf).
PAL DVCPRO, DV50, DV100 and 12-bit nonlinear audio remain open.

JPEG XS export uses [SVT-JPEG-XS 0.10](https://github.com/OpenVisualCloud/SVT-JPEG-XS/releases/tag/v0.10.0).
Place its encoder executable in the codec-tools directory beside the FilmCraft executable, or
set FILMCRAFT_JPEG_XS_ENCODER to an absolute executable path. Import uses the built-in decoder.
The MXF mapping follows [SMPTE ST 2124:2020](https://pub.smpte.org/pub/st2124/st2124-2020.pdf).

## AV1 export

Select AV1 in the desktop export panel to write a fast-start MP4 with optional AAC audio.
The native software encoder is rav1e. It writes AV1 Main, 8-bit 4:2:0, BT.709 SDR with
square pixels and single-pass VBR. HDR sequences use the existing SDR tone mapping for this format.
The web build retains its existing AV1 import support.

The container integration follows [AOMedia AV1-ISOBMFF v1](https://aomediacodec.github.io/av1-isobmff/).
The export round-trip test checks sync samples, AAC muxing and FilmCraft decoding at several
timeline positions. An external ffprobe oracle checks the codec and decoded frame count.

## AV2 video

Choose AV2 on desktop to export a video-only IVF file. The software encoder writes a
single 8-bit 4:2:0 layer with square pixels and SDR input. HDR sequences use SDR tone mapping.
FilmCraft can open AV2 IVF files and seek through them from closed random-access points.
The video importer uses BT.709 when displaying these files.

The bitstream uses [AOMedia AV2 v1.0.0](https://av2.aomedia.org/v1.0.0/index.html) and the
IVF framing used by AVM v1.0.0 with the AV02 FourCC. To test independent decoding, set
FILMCRAFT_AVMDEC to the AVM decoder executable before running the av2_ivf_ export tests.
FILMCRAFT_AVM_IVF_FIXTURE can point to a 96×64, 24 fps, eight-frame 8-bit 4:2:0 IVF sample
made with that release's avmenc. The tests compare all pixels after seeking in that sample.

## H.266 (VVC) video

Choose H.266 (VVC) on desktop to export a fast-start MP4 with optional AAC audio.
The software encoder writes the Main 10 profile with 8-bit 4:2:0 BT.709 SDR samples
and square pixels. HDR sequences use the existing SDR tone mapping.
The software importer accepts 8-bit and 10-bit 4:2:0 pictures in MP4 and Matroska.

The integration uses [ITU-T H.266 (01/26)](https://www.itu.int/rec/T-REC-H.266/en),
[ISO/IEC 14496-15:2024 §11](https://www.iso.org/standard/89118.html) and the
[Matroska VVC mapping in the IETF draft, revision 21](https://www.ietf.org/archive/id/draft-ietf-cellar-codec-21.html#section-3.3.10).

## MPEG-5 EVC video

Choose MPEG-5 EVC on desktop to export a video-only, fast-start MP4. Set
FILMCRAFT_XEVE to the absolute path of the XEVE 0.7.1 executable. The encoder
writes Baseline profile with 10-bit 4:2:0 from BT.709 SDR input. Both output
dimensions must be multiples of eight. FilmCraft uses the quality and keyframe
interval settings and writes the sequence's exact frame rate.

Set FILMCRAFT_XEVD to the absolute path of the XEVD 0.8.0 executable to import
EVC MP4. FilmCraft decodes a group of pictures at a time from a preceding sync
sample. The container follows [ISO/IEC 14496-15:2024 §12](https://www.iso.org/standard/89118.html)
and the bitstream follows [ISO/IEC 23094-1:2020](https://www.iso.org/standard/57797.html).
The executables are available from [XEVE](https://github.com/mpeg5/xeve) and
[XEVD](https://github.com/mpeg5/xevd) and are installed separately.

## MPEG-5 LCEVC video

Choose MPEG-5 LCEVC on desktop to export a video-only MP4. It contains a half-size
H.264 base track and a full-size LCEVC enhancement track. The MP4 links the
tracks via `sbas` and stores the enhancement as `lvc1` with `lvcC` as specified in
[ISO/IEC 14496-15:2024 §13](https://www.iso.org/standard/89118.html). Exports use
8-bit 4:2:0 BT.709 SDR with square pixels. Width and height must be multiples of
four, and the keyframe interval can be at most 120 frames.

Set FILMCRAFT_LCEVC_ENCODER and FILMCRAFT_LCEVC_DECODER to the absolute paths
of ModelEncoder and ModelDecoder. These tools are built separately from the
[ISO/IEC 23094-3:2022 reference software](https://standards.iso.org/iso-iec/23094/-3/ed-1/en/ReferenceSoftwareLTM/).
FilmCraft encodes and decodes the H.264 base itself and supplies its
reconstructed pictures to the tools. The enhancement follows
[ISO/IEC 23094-2:2021](https://www.iso.org/standard/79143.html).

Import pairs the tracks by their sample timestamps and seeks from shared IDR
pictures. It supports this dual-track MP4 layout with a progressive,
non-reordered 8-bit 4:2:0 H.264 base at half width and height.

## VP8 and VP9 video

Choose VP8 or VP9 on desktop to export Matroska (`.mkv`) with optional PCM audio.
The software encoders write square-pixel, 8-bit 4:2:0 SDR. VP8 uses a target bitrate and
VP9 Profile 0 uses the quality setting. Both formats use FilmCraft's existing Matroska importer.
The muxer uses the [RFC 9559](https://www.rfc-editor.org/rfc/rfc9559.html) container and
[Matroska codec mappings](https://www.matroska.org/technical/codec_specs.html) for VP8, VP9 and PCM.

## G.711 WAV

Choose G.711 A-law (PCMA) or G.711 μ-law (PCMU) for mono voice delivery at 8 kHz and
64 kbit/s. The audio mixer resamples to 8 kHz and folds the sequence to mono. WAV files
carry the selected WAVEFORMATEX tag and a sample count in the fact chunk.
The companding follows [ITU-T G.711 (11/1988)](https://www.itu.int/rec/T-REC-G.711/en).

## Ogg Opus audio

Choose Opus (Ogg) to export the sequence mix as an `.opus` file at 48 kHz, in mono or stereo.
The [RFC 7845](https://www.rfc-editor.org/rfc/rfc7845.html) pre-skip and final granule preserve
export range boundaries even when the mix ends partway through a 20 ms packet.

## LC3 audio

LC3 Audio exports a `.lc3` reference bitstream at 48 kHz with 10 ms packets in mono or stereo.
It follows [LC3 v1.0.1](https://www.bluetooth.com/specifications/specs/low-complexity-communication-codec-1-0-1/)
and the [LC3.TS.p5 reference bitstream file layout](https://files.bluetooth.com/wp-content/uploads/dlm_uploads/2025/02/LC3.TS_.p5.pdf) (§3.2.8.2).
The file records the exact source length and can be reimported for editing. This delivery option writes files on disk for offline LC3 workflows.

## LDAC audio

Choose LDAC Audio on desktop to export a file with the eight-byte Sony
simulation-tool header followed by LDAC frames. Mono and stereo are supported
at 44.1, 48, 88.2 and 96 kHz. The encoder uses the Sony HQ mode. LDAC stores
whole transport frames, so a mix ending inside a frame can gain tail padding.

Set FILMCRAFT_LDAC_ENCODER to the absolute path of an LDAC SDK encoder with the
`ldacBT-i -HQ -mono|-stereo INPUT.wav OUTPUT.ldac` interface. Set
FILMCRAFT_LDAC_DECODER to the absolute path of a decoder with the
`ldacBT-o -int16 -nodelay INPUT.ldac OUTPUT.wav` interface. The decoder
must write signed 16-bit PCM WAV at the original rate and channel count, with
the codec delay removed. Both programs are installed separately. The export
and import tests use tools built with
[OpenVela's libldac](https://github.com/open-vela/external_libldac/tree/6e0474c954103ff7aefb7908b97e65522c9208fa).

## MP4 upload compatibility (#3459)

MP4 video exports finalize with the existing ISO BMFF muxer's fast-start layout: `ftyp`, then
`moov` metadata before `mdat` media data. This lets progressive players and upload services read
the track metadata before downloading the media. The choice follows the container, so it applies
to H.264, HEVC, VVC, EVC and AV1 MP4 exports. QuickTime MOV and
audio-only export layouts are unchanged.

The muxer shifts media in place with a bounded copy buffer and updates sample offsets; it does
not load the entire disk export into memory. Disk outputs therefore need read and write access.
Callers supplying `ExportSettings::output_file` for MP4 video must reserve a readable, writable
file. Buffered writes are flushed before reads through that same handle. In-memory download
sinks use their existing seekable byte buffer. Read, write and seek failures propagate as export
errors.

## Animated GIF transparency

Animated GIF supports the existing `ExportSettings::alpha` option (#3396). In Export mode,
choose Animated GIF and enable Video ▸ Include Alpha Channel. Engine and MCP exports use
`file.exportMedia` with `"format": "gif", "alpha": true`; queue entries and presets use the
same settings. The default remains off, flattening the picture over black.

GIF has binary transparency, not partial alpha. After rendering and scaling, RGBA8 alpha
0–127 becomes transparent and 128–255 becomes opaque. Visible pixels retain their straight
RGB color before palette quantization; transparent pixels share a cleared color. This avoids
darkening partially transparent edges, but cannot preserve smooth translucent edges or shadows.
The UI displays the threshold alongside the checkbox.

The existing `image` GIF encoder writes the animation; no codec implementation is added.
Format reference: [GIF89a, 31 July 1990, §23 Graphic Control Extension](https://www.w3.org/Graphics/GIF/spec-gif89a.txt).

`settings_tests::gif_alpha_threshold_and_disposal_roundtrip` exports synthetic moving stripes
with alpha 0, 127, 128 and 255, followed by an empty frame. Decoding verifies transparency,
color, frame timing and removal of previous-frame pixels, with alpha both enabled and disabled.
When FFmpeg is installed, its independent decode must agree on every pixel's alpha and opaque color.
`settings_tests::gif_palette_quantization_preserves_isolated_transparency_and_dark_pixels`
checks two frames with more than 256 distinct post-conversion RGBA colors, forcing palette
reduction. A single transparent pixel moves between frames, surrounded by opaque black and
near-black pixels. Decoded alpha must match exactly; opaque RGB channels allow at most 16/255
quantization error. This test uses the Rust decoder and needs no FFmpeg installation.

Run the GIF export tests with `cargo test -p filmcraft-export --lib gif_ -- --nocapture`.
Run all export unit tests with `cargo test -p filmcraft-export --lib`.

`filmcraft-ui-egui`'s `export_ui::gif_export_exposes_binary_alpha_option` uses the control
channel to select GIF, toggle alpha and inspect the explanatory label. Set
`FILMCRAFT_UI_SNAPSHOT_DIR` to render its Export-mode screenshot.


## MPEG-2 and JPEG 2000 video

- **MPEG-2** writes a video-only .m2v elementary stream with progressive 8-bit 4:2:0
  I and P pictures. FilmCraft opens the result with its MPEG-1/2 reader. Choose
  a frame size and rate supported by the encoder. [ITU-T H.262](https://www.itu.int/rec/T-REC-H.262)
- **JPEG 2000** writes reversible 8-bit RGB pictures to Matroska, with optional PCM audio.
  FilmCraft reads 8-bit grayscale and RGB pictures. [ITU-T T.800](https://www.itu.int/rec/T-REC-T.800)
  [Matroska JPEG 2000 mapping](https://www.matroska.org/technical/codec_specs.html#v_jpeg2000)
- **JPEG 2000 (MXF OP1a)** writes progressive BT.709 10-bit YCbCr 4:2:2 using the reversible
  JPEG 2000 transform, with optional integer PCM. Select the format in Export or use
  `--format jpeg2000-mxf` in the CLI. Import reads progressive frame-wrapped 8-bit RGB and
  8–16-bit YCbCr 4:2:0, 4:2:2 and 4:4:4. The encoder and decoder run in FilmCraft.
  [SMPTE ST 422:2022](https://pub.smpte.org/latest/st422/st422-2022.pdf)
  [ITU-T T.800 (07/24)](https://www.itu.int/rec/T-REC-T.800)

## ALAC, Dolby audio, Vorbis and WavPack

- **ALAC** writes mono or stereo lossless integer audio in .m4a at 16, 24, or 32 bits.
  Use the ALAC format explicitly for an .m4a filename in the CLI.
- **AC-3 and E-AC-3** write mono, stereo or 5.1 at 32, 44.1 or 48 kHz.
  .ac3 and .eac3 files carry raw syncframes. Use .m4a or .mp4 with the matching
  export format for an edit list that trims encoder delay and the padded final packet.
- **Vorbis** writes mono or stereo Ogg files on desktop and uses the existing Ogg importer.
  [Vorbis I specification](https://xiph.org/vorbis/doc/Vorbis_I_spec.html)
- **WavPack** reads and writes mono or stereo lossless .wv files with 16-, 24-, or
  32-bit integer PCM, or 32-bit float. Import accepts trailing APEv2 and ID3v1 tags
  ([WavPack 4 & 5 Binary File / Block Format, §4](https://www.wavpack.com/WavPack5FileFormat.pdf)).
  The whole-stream codec holds up to 64 Mi sample values at a time, counting both channels.
