# Where FilmCraft falls short of Premiere Pro

> **Last reviewed:** 2026-11-14 · **Last updated:** 2026-11-14 · **Change:** major (Premiere Pro 27.0.0.88 & Media Encoder 27.0.0.72 parity: native `.prproj` import/export, 8 FilmImpact FX, Cinematic presets & Color Compound Groups, Gamut Compression, Object Mask, Generative Remove & Extend, 27.0 Audio Suite, Media Intelligence & C2PA, Hybrid Rendering & Texture Limit Downsampling, 3D Subspace Warp, System Info, `ko` localization) · **Target:** Adobe Premiere Pro 2027 (27.0.0.88) & Media Encoder 2027 (27.0.0.72)

> **Naming update (2026-11-08):** First-party feature labels now follow the selected ArtCraft naming scheme in [PR #1880](https://github.com/storytold/filmcraft/pull/1880). Capabilities, estimates and parity scores were not re-measured.

Every known shortfall, one entry each, ranked by what most stops an editor using FilmCraft for real
work. This is the work list: agents should prefer it over adding checklist items. Numbers are in
[target-app-parity.md](target-app-parity.md); estimates are Opus 5.5 agent-hours, calibrated there.
When you close or shrink a gap, update its entry, its parity doc and the revision history.

Summary by kind: **feature gaps** G1, G2, G12, G13, G18, G19; **UI / UX** G8; **file formats**
G2, G10, G13, G15; **codecs** G3, G10; **hardware** G5; **localization** G14; **stability and
platforms** G4, G9, G17; **performance** G16; **ecosystem** G11; **measurement** G1, G6, G7;
**web** G20.

| # | Gap | Kind | Blocks beta | Estimate |
|---|---|---|---|---|
| G1 | Nothing compares our output with Premiere's | measurement | no, but every ready number depends on it | 40–70 h |
| G2 | Premiere's `.prproj` complex third-party effect state | file format | partly | 15–30 h |
| G3 | 10-bit and 4:2:2 camera media needs hardware | codec | yes | 15–25 h |
| G4 | Crashes at start-up, and no test CI on pull requests | stability | yes | 40–80 h |
| G5 | Hardware acceleration is partial | hardware | partly | 120–200 h |
| G6 | No real-world media corpus or workflow acceptance tests | measurement | yes | 40–70 h |
| G7 | No measured parity tool in CI | measurement | no | 10–20 h |
| G8 | UI fidelity: monitor handles, Effect Controls, docking | UI / UX | partly | 120–200 h |
| G9 | Windows and Linux at run time | platforms | partly | 50–90 h |
| G10 | Container and codec gaps on import | file format, codec | partly | 120–200 h |
| G11 | GPU-only / custom-OS-dialog plugin SDKs | ecosystem | no | 80–160 h |
| G12 | AI features | AI | no | 150–300 h |
| G13 | Delivery formats | file format | no | 60–110 h |
| G14 | Localization: 3 of the 12 key languages missing | localization | no | 150–230 h |
| G15 | Interchange never validated in Avid / Pro Tools | file format | partly | 20–40 h |
| G16 | Performance reports on 0.5.0 | performance | partly | 30–60 h |
| G17 | Audio device and playback reliability | stability | partly | 20–40 h |
| G18 | Effects depth: approximations and missing behaviour | feature | no | 60–110 h |
| G19 | Speech to text off in release builds | feature, AI | no | 5–10 h |
| G20 | The web app shell | platforms | no | 40–80 h |

## G1. Nothing compares our output with Premiere's

- **Missing:** a fidelity harness. Every effect, transition, Color Grading control, blend mode, keyframe
  interpolation and audio effect counts once it exists; nothing renders the same project in
  Premiere and FilmCraft and compares frames or samples. Effects described as approximations
  count the same as exact ones.
- **Evidence:** catalogue tests check names and folders only. EffectCraft's live After Effects
  comparison (its gaps.md G1) found real bugs in features marked done on its first run.
- **Impact:** "ready for real work" stays an estimate; colour and effect differences surface only
  when a user notices.
- **Done when:** a corpus of original test projects (our own media), opened in Premiere through
  FCP7 XML / OTIO, rendered by both, with per-effect PSNR / ΔE and audio-sample scores reproducible
  from one command; Premiere output stays local in `plan/premiere/` (gitignored). Owner runs
  Premiere (installed). **40–70 h.** Doc: [target-app-parity.md](target-app-parity.md).

## G2. Premiere's `.prproj` complex third-party effect state

- **Have:** native `.prproj` (gzipped XML) import and export (`crates/interchange/src/prproj.rs`),
  wired into `crates/interchange`, `engine` (`file.import`, `file.exportPrproj`), and the `ui-egui`
  File menu (`Premiere Pro Project…` / `Export Premiere Pro Project…`): bins, sequences, video and
  audio tracks, clips, in/out, speed, transitions, markers, labels, and core intrinsic/color/audio
  parameters (Motion, Opacity, Color Grading basic, Volume) round-trip cleanly.
- **Missing:** third-party binary `ArbVideoComponentParam` blobs, legacy title designer objects, and
  deep multi-cam nested effect graphs in `.prproj` archives. **15–30 h.**
  Doc: [file-format-parity.md](file-format-parity.md).

## G3. 10-bit and 4:2:2 camera media needs hardware

- **Missing:** our H.264 decoder is 8-bit 4:2:0 only (craft-libs `crates/video/src/h264/decode/README.md`: no High 10, High
  4:2:2, 4:4:4, lossless, interlaced field / MBAFF); HEVC has 4:2:2 8/10-bit software decode (`filmcraft-hevc`), while 4:4:4 / lossless RExt remains open. Most mirrorless and
  cinema cameras record 10-bit 4:2:2 (Sony XAVC S-I / XAVC HS 4:2:2 10-bit, Panasonic, Canon
  XF-AVC, Fujifilm).
- **Evidence:** #626 (Panasonic Lumix 4K 10-bit 4:2:2 MOV). On macOS VideoToolbox decodes 10-bit
  4:2:2 H.264 / HEVC on chips that support it; Windows Media Foundation and Linux decline them, and
  there is no software fallback, so the clip fails. Premiere decodes them everywhere (and in
  hardware on Apple silicon, Intel and NVIDIA Blackwell).
- **Impact:** camera originals from most current cameras do not open on Windows or Linux.
- **Estimate:** H.264 High 10 + High 4:2:2 (chroma geometry, deblocking, transforms) 15–25 h
  (HEVC Main 4:2:2 10 is done). Doc: [codec-parity.md](codec-parity.md).

## G4. Crashes at start-up, and no test CI on pull requests

- **Have:** a graphics start-up fallback (#820): after two starts in a row that died within 15 s
  of launch without painting (a driver crash in wgpu instance / device creation; hangs, later
  crashes and concurrent instances don't count), the next launch moves on to DirectX 12 only
  (Windows) or the integrated GPU (Linux, #2553), then a software adapter (WARP, lavapipe,
  llvmpipe) with CPU compositing, and keeps the mode that works; a start-up error wgpu reports
  moves on in the same process, and a wgpu panic before the app exists saves the next mode and
  starts FilmCraft again in it, once. A fallback mode shows a notice with Use Default Graphics;
  `--graphics default|dx12|low-power|software` picks a mode by hand. An explicit `WGPU_BACKEND`
  stays in charge. On Windows, a GPU that Vulkan lists through two
  installed versions of one driver (GPUs on different driver packages) draws with the newer one
  instead of dying inside the stale one (`filmcraft_gpu::adapter`).
- **Missing:** a launch that never fails, and CI that runs the gates.
- **Evidence:** open issues: macOS 12 Monterey aborts on a missing VideoToolbox symbol (#468,
  #661, #655), Intel UHD graphics (`igvk64.dll`, #512), Windows 11 does not run or fails after setup
  (#380, #582, #413, #477), crash on new project + import (#439), "it just keeps crashing" (#687).
  `.github/workflows/` holds release, packaging lint, FreeBSD and Windows ARM64 builds; **none runs
  `cargo test` or `cargo xtask ci` on a pull request**, so 243 PRs merged since 10-05 were gated by
  contributors' local runs (main needed "green again after the batch merges" on 10-10).
- **Impact:** a user who cannot start the app gets zero value; regressions land unnoticed.
- **Done when:** weak-linked or runtime-loaded OS symbols on old macOS, ~~a software / safe-mode
  start when the GPU adapter fails~~ (done, #820), a PR workflow running `cargo xtask ci`
  on macOS, Windows and Linux, and a crash-report triage pass. **40–80 h.**

## G5. Hardware acceleration is partial

- **Have:** hardware decode on macOS (VideoToolbox H.264 / HEVC), Windows (Media Foundation /
  D3D11: H.264, HEVC, VP9, AV1) and Linux (VA-API and NVDEC: H.264, HEVC); hardware encode
  VideoToolbox H.264 / HEVC 8-bit, NVENC H.264 (Windows, Linux) and HEVC incl. Main 10 HDR
  (Windows); GPU compositing, blend modes, 42+ effect ids incl. Color Grading basic / creative / vignette and
  native FilmImpact GPU shaders, Hybrid Rendering (`RENDERER_HYBRID`, wgpu + CPU fallback telemetry),
  GPU Texture Limit Auto-Downsampling (`downsample_layer_to_limit` for oversized 8K/12K plates),
  Help ▸ System Info… (`help.systemInfo`), and GPU export rendering (#421).
- **Missing:** zero-copy decoded frames into wgpu (every frame is read back to the CPU and
  re-uploaded); VideoToolbox B-frames; ProRes hardware decode /
  encode on Apple silicon; Intel Quick Sync and AMD AMF encoders (and their 4:2:2 decode);
  VA-API VP9 / AV1 and VA-API encode; HEVC encode on Linux; AV1 hardware encode; ~48 of Premiere's
  ~82 accelerated effects (keys, masks, Color Grading curves / wheels / HSL, distortions, transitions);
  external video I/O (DeckLink / AJA, Mercury Transmit), control surfaces (EUCON / Mackie);
  a CPU fallback adapter renders everything on the CPU (#632).
- **Estimate:** 120–200 h (hardware we don't own needs a human). Doc:
  [hardware-parity.md](hardware-parity.md).

## G6. No real-world media corpus or workflow acceptance tests

- **Done:** first scripted MCP workflows (#835, `apps/filmcraft-cli/tests/it/workflows.rs`): the
  `filmcraft-cli mcp` binary imports ffmpeg-made phone-like VFR H.264 + AAC MP4 and long-GOP
  H.264 Matroska with two audio tracks (AAC, AC-3), edits (extract, audio gain, title; ripple
  trims, colour matte, cross dissolve), exports H.264 MP4, and saves a project that a new process
  exports as ProRes; ffprobe / ffmpeg check streams, frame count, duration, frame placement, A/V
  sync, title pixels, dissolve mix and audio levels. Skipped without ffmpeg.
- **Missing:** a pinned corpus of phone, camera and screen recordings (variable frame rate,
  damaged files, long GOP, odd containers, multi-track audio), each with an import → edit → export
  round trip checked against an ffprobe / ffmpeg oracle; scripted MCP sessions that do real jobs
  end to end.
- **Evidence:** export stopped producing frames with iPhone HEVC clips on Linux (#480); WebM shows
  black (#432); only the first audio track imported (#397, #416, #601; multi-stream support landed
  in #361, reporters not yet confirmed); bitrate target produced 6.1 Mb/s for 40 (#371).
- **Done when:** corpus fetched pinned and sha256-verified (as PhotoCraft's `cargo xtask corpus`), runs nightly, ≥ 50 files. **40–70 h.**

## G7. No measured parity tool in CI

- **Done:** `cargo xtask parity` measures menus (#781): our shipped menu bar (the tree the app
  builds, `examples/menu_tree.rs`) against a reference list of menu paths, by default the local
  `plan/premiere/menus.json`; presence and placement reported separately (same path, elsewhere,
  missing), app / Help / recent / account / macOS items out of scope, a markdown checklist, and
  `--min` to fail below a presence threshold. Without a reference it prints our inventory only.
  `--area effects` and `--area transitions` (#831) measure the Effects panel the same way: the
  effects and transitions the engine's effect definitions list (`examples/effect_catalog.rs` in
  `filmcraft-project`) against a reference of folder paths or bare names (default the local
  `plan/premiere/effects.json` / `transitions.json`), placement by folder, Presets and the other
  area out of scope.
- **Missing:** the other areas (commands, panels, preferences, formats), fidelity tiers (exact,
  approximate, stub), a CI job, and a committed `docs/parity-checklist.md`.
- **Evidence:** the 92% menu figure in this pass came from an ad hoc label-matching script; it has
  not yet been re-measured with the tool.
- **Estimate:** 8–17 h left (the menu snapshot is local-only, so CI needs a committed, Adobe-free
  list of menu paths for `--reference`, or the check runs only where `plan/` exists).

## G8. UI fidelity: monitor handles, Effect Controls, docking

- **Missing:** on-screen transform handles for Motion / Transform in the Program monitor (#639);
  Effect Controls keyframe zoom bar, draggable divider, row lines (#640–#645); panel docking
  rearrangement (#493); filmstrip thumbnails (#614);
  Freeform bins and middle-mouse pan (#579);
  Program monitor Button Editor (+) (#431); keyframe curves for Position (#448); transition
  editing controls (#577: Effect Controls has the transition's own timeline, drag to slide or resize,
  drag the cut to move it with the transition; the A/B previews with Start / End sliders remain); track renaming (#654); window controls on macOS (#637); UI scale on
  X11 (#457).
- **Estimate:** 120–200 h. Doc: [ui-parity.md](ui-parity.md).

## G9. Windows and Linux at run time

- **Have:** files given at launch (terminal, Open With, file associations) open whatever the case
  of `.fcproj` and are made absolute, and arguments that are not Unicode no longer stop the start;
  `filmcraft-cli import` stores no Windows `\\?\` paths (#850).
- **Missing:** routine runtime testing off macOS. Linux playback stutter (#617), Wayland title
  bar (#433), case-sensitive extensions (#593), "Report an issue" link (#642), Windows bins cannot
  be left (#587), Sequence Settings won't open on Windows (#586, #351), old hardware (#491).
- **Estimate:** 50–90 h (overlaps G4's CI work).

## G10. Container and codec gaps on import

- **Have:** E-AC-3 (Dolby Digital Plus) in MP4, MOV, Matroska and MPEG-TS (#647): independent
  substream, 1–6 blocks per syncframe, spectral extension. MP1 / MP2 (MPEG audio Layer I / II):
  own decoder (#809) in raw files, MP4 and MOV (#800), MPEG-TS / PS and Matroska (`A_MPEG/L1` and `L2`, #1402), including the
  bit rate / mode combinations ISO/IEC 11172-3 disallows but ffmpeg writes (its mono default is
  384 kbit/s). Radiance HDR (`.hdr`) stills and image sequences (#1407): RGBE as linear float, flat
  and run-length scan lines, any axis order. OpenEXR stills and image
  sequences (#828): scan-line, uncompressed / RLE / ZIPS / ZIP, half / float / uint, RGB(A) or
  luminance, decoded to linear float frames and bit-exact against ffmpeg; PXR24 (lossy 24-bit
  float, 16 lines per chunk) decodes too, bit-exact against OpenEXR (via OpenImageIO, #828). PSD stills and
  image sequences as their flattened composite (Premiere's Merge All Layers): Grayscale and RGB,
  8 or 16 bits (kept at 8), uncompressed or PackBits, with the merged transparency unblended
  from white. MPEG-4 Visual (Part 2) in MP4, MOV and AVI, frame-wrapped JPEG XS YCbCr 4:2:2
  in MXF, progressive frame-wrapped JPEG 2000 in MXF (8-bit RGB and 8–16-bit YCbCr),
  and Windows Media/ASF and DV25 AVI through Windows Media Foundation. Raw DV25 supports PAL
  and NTSC with 16-bit embedded PCM at 32, 44.1 or 48 kHz on Windows, macOS and Linux.
- **Missing:** free-format MPEG audio, E-AC-3 adaptive hybrid
  transform, enhanced coupling and the extra channels of 7.1 dependent substreams (played as the
  5.1 core), 12-bit nonlinear DV audio, DVCPRO / DV100, camera RAW (R3D
  incl. R3D NE, ARRIRAW, Sony RAW / X-OCN, Canon RAW, BRAW, ProRes RAW; #345, #383), interlaced and clip-wrapped JPEG 2000 MXF,
  interlaced and clip-wrapped JPEG XS, the rest of CinemaDNG (lossy / JPEG XL DNG, MXF-wrapped, opcode lists, Raw
  settings; DNG frames and folders import since #1065); stills: PSD layers (Merged Layers, Individual Layers, layers as a sequence) and PSB / CMYK / Lab / indexed / 32-bit / ZIP-compressed documents, EXR beyond scan-line RLE / ZIP / PXR24 (PIZ, B44, DWA,
  tiled, multi-part, deep), HEIF / HEIC,
  AI / EPS, and the rarer DPX layout, run-length encoding (Targa and DPX stills and sequences import
  since #821, packed 10/12-bit and Y'CbCr DPX since #841, deeper than 8 bits kept at 8); transparent
  video (#402); Sony start timecode in `rtmd` (#460); stereo 3D flag (#500); MKV multi-audio (#601);
  EXIF Orientation on uncompressed / PackBits YCbCr TIFF and DNG stills and on the export image
  overlay (`load_overlay` in `crates/export/src/pipeline.rs`); JPEG, PNG, WebP and other TIFF stills
  apply it since #1583, except a WebP or PNG whose EXIF chunk starts with an `Exif\0\0` prefix
  (decoded unturned). Projects saved before #1583 keep the stored size of a portrait still: one
  already placed in a sequence shows upright but scaled up by the photo's aspect ratio (4/3 for a
  4:3 shot) and off-centre (turned twice if it was rotated by hand); reset the clip's Motion or
  place it again.
- **Estimate:** 120–200 h (camera RAW alone 60–100 h, and some SDKs have licences we cannot use:
  clean-room from public specs only where specs exist). Docs: [codec-parity.md](codec-parity.md),
  [file-format-parity.md](file-format-parity.md).
- **Have:** Matroska AAC / MP3 / AC-3 / E-AC-3 sample-aligned with the signal the encoder was
  given (the exact `CodecDelay` is trimmed, not the 1 ms-rounded one; #790).
- **Have:** AVI / OpenDML import (#598; Motion JPEG, H.264, HEVC, uncompressed video; PCM, MP3,
  MP2, AC-3 audio) and FLAC audio in MP4 / MOV (#603; the decoder gets its STREAMINFO from `dfLa`).

## G11. Plugin hosting

- **Have (2026-11-29):** Cross-platform `#![forbid(unsafe_code)]`, zero-JIT C++ binary video & audio plug-in host (`crates/render/src/native_adobe.rs` + `crates/render/src/native_vm`: dual-ISA `x86_64` + `AArch64` VM across `PE32+`, `Mach-O` / Universal, and Linux/Android `ELF64` `.so`, multi-DLL companion shared-library dynamic linking via `linker.rs` with `DllMain` attach initialization):
  - **Video C++ plug-ins (`.prm`, `.aex`, OpenFX `.ofx`):** Premiere `.prm` & After Effects `.aex` (`PF_Cmd_GLOBAL_SETUP` / `PF_Cmd_PARAMS_SETUP` live parameter discovery / `checkout_param` / `PF_WorldSuite2` / `PF_Iterate8Suite1` / `PF_IterateFloatSuite1` / `PF_Cmd_RENDER` + classic Premiere `xFilter`, verified against shipped `ThresholdRGB.aex`) and OpenFX 1.4 `.ofx` / `.ofx.bundle` (`OfxHostRuntime` `DescribeInContext` + linear `f32` `OfxBitDepthFloat` RGBA timeline rendering) across iOS, Android, macOS, Linux, Windows, and WebAssembly (`plugins.importNativeBinary`, `"native_adobe_plugin"`), alongside `.drfx` / DCTL and `.ograf` HTML templates.
  - **Audio C++ DLL plug-ins (`.clap`, `.vst3`, Audition `.amio`):** Cross-platform inspection (`inspect_native_audio_dll`) and multi-channel planar `f32` DSP processing (`process_native_audio_dll` wrapping `AudioDllHost`) for CLAP 1.2 (`clap_entry`), Steinberg VST3 COM (`GetPluginFactory` / `IAudioProcessor`), and Adobe Audition `.amio` binaries.
- **Missing:** Audio Units (`.component`), GPU-only `PrGPUFilterModule` / `PF_Cmd_SMART_RENDER` hardware texture SDKs, custom native OS plug-in UI windows, UXP panels (#325).
- **Impact:** many professional editors depend on GPU-only 3D effects and custom-GUI audio plug-ins. **80–160 h.**

## G12. AI features

- **Local variant, 2026-10-16:** reviewed Korean transcript cleanup and optional macOS Yuna
  narration are implemented in this checkout. They do not close the model-based gaps below.
  See [the evidence and priorities](korean-feature-comparison.md).

- **Missing:** large cloud diffusion weights for multi-second generative synthesis beyond optical-flow/patch synthesis, caption translation, neural Enhance Speech model weights, Auto Reframe beyond heuristics, Auto-Tag Audio Types.
- **Have:** local Whisper transcription (off in releases, G19), Kokoro-82M text-to-speech
  narration (#278), scene edit detection, colour match, Premiere 27.0 Object Mask
  (`masks.objectMask` foreground grabcut/contour polygon + bidirectional `Best` / `Fast`
  `TrackerQuality`), Generative Object Removal (`masks.generativeRemove` temporal optical-flow +
  spatial boundary patch inpainting), Generative Extend (`timeline.generativeExtend` optical-flow
  video extrapolation + room-tone/equal-power audio head/tail extension), Auto Exposure & Color
  Balance (`lumetri.autoColor`), Media Intelligence Project Indexing
  (`project.indexMediaIntelligence`, `clip.timecodeToMetadata`), and Content Credentials (C2PA
  JUMBF / JPEG APP11 / PNG `caBX` / XMP provenance scanner + Sequence Index column,
  `media.checkContentCredentials`).
- **Needs:** openly licensed weights where neural upgrades are desired. **90–180 h.**

## G13. Delivery formats

- **Missing:** AV1 export (software or hardware), MPEG-2 / DVD / Blu-ray, DCP,
  AS-10 / AS-11, XDCAM HD MXF, P2, PIZ / B44 / DWA OpenEXR compression, interlaced encoding,
  smart render; B-frames, deblocking and SAO in our pure-Rust HEVC software encoder (`crates/hevcenc`, so its files
  are larger than a hardware encoder's); MP3 beyond CBR long blocks (block switching, VBR, Xing / LAME gapless tag, ID3 metadata).
- **Have:** JPEG 2000 MXF OP1a with 10-bit YCbCr 4:2:2 and optional integer PCM, and PAL /
  NTSC raw DV25 with optional 16-bit 48 kHz PCM on Windows, macOS and Linux.
  Pure-Rust H.265 / HEVC Main & Main 10 software encoder (`crates/hevcenc`, up to 8K UHD/DCI export in MP4 / MOV / MXF, validated in [h265-validation-2026-11-14.md](h265-validation-2026-11-14.md)); PNG, TIFF, BMP, JPEG, Targa and DPX (10-bit) image sequences (#779); OpenEXR
  sequences (half float, linear; uncompressed, RLE, ZIPS or ZIP; #806, #874); AAC Audio
  (audio-only `.m4a`, or ADTS `.aac`; #814); MP3 (`.mp3`, our own Layer III encoder, CBR 32-320 kbit/s, 16-48 kHz, mono /
  joint stereo; #977); ProRes 4444 / 4444 XQ in the export UI (#342); H.264
  High 10 and High 10 Intra from the built-in encoder in MP4, MOV and MXF OP1a (10-bit SDR and HDR,
  #1221; High 4:2:2, High 4:4:4 Predictive and lossless H.264 are still missing).
- **GIF transparency:** Include Alpha Channel preserves binary transparency (#3396), with an
  explicit 128/255 alpha threshold; decoded synthetic animation tests cover moving transparent
  regions and clearing prior frames. Partial transparency remains a GIF limitation. See the
  [export README](../crates/export/README.md). No readiness estimate changes.
- **Estimate:** 60–110 h. Doc: [file-format-parity.md](file-format-parity.md).

## G14. Localization: 3 of the 12 key languages missing (Hindi, Arabic, Vietnamese)

- **Have:** Spanish, Japanese, Simplified Chinese, French (#498, #804), Portuguese (Brazil) (#859,
  #866), Indonesian (#867, #878), Korean (#508), Italian, German (#630), Russian, Czech, Polish,
  Swedish, Turkish and Bosnian catalogs cover the whole interface (about 99–100% of the cataloged
  strings); Ukrainian is menus only (~10%).
- **Missing:** Hindi, Arabic (no RTL interface layout or catalog; the interface has Arabic and Hebrew
  fallback fonts and shows captions in reading order, but other names and fields keep egui's
  left-to-right run order; Arabic titles reported broken, #395),
  Vietnamese (no catalog on main). These three are the languages with no catalog at all, which
  is what the heading counts. Engine errors,
  CLI and MCP stay English. Apart from the German menus (#630), no language has a recorded
  native-speaker review.
- **Done:** Indonesian (#867): `id.tsv` covers 3,562 of 3,610 strings (98.7%), in Edit ▸
  Language, Settings ▸ General and the native macOS menu; System Language picks it for `id-*` (and
  legacy `in-*`) locales. Native-speaker review welcome.
- **Done:** Italian: `it.tsv` has every entry of the Spanish catalog (~100%), in Edit ▸ Language,
  Settings ▸ General and the native macOS menu; System Language picks it for `it-*` locales.
  Native-speaker review welcome.
- **Done:** German: `de.tsv` has every entry of the Spanish catalog (~100%), beyond the menus of
  #630 (panels, dialogs, effects and their parameters, settings, status messages). The menus are
  native-reviewed; review of the rest welcome.
- **Done:** Russian: `ru.tsv` has every entry of the Spanish catalog (100% of the reference
  catalog), translated from the English sources with Premiere-style Russian vocabulary
  (последовательность, корзина, дорожка, визуализация); Edit ▸ Language, Settings ▸ General and
  System Language (`ru-*`) reach it, a font test covers
  the Russian alphabet including «ё». Native-speaker review welcome.
- **Done:** Turkish: `tr.tsv` has every entry of the Spanish catalog (~100%), in Edit ▸ Language,
  Settings ▸ General and the native macOS menu; System Language picks it for `tr-*` locales.
  Native-speaker review welcome.
- **Estimate:** 150–230 h. Doc: [localization-parity.md](localization-parity.md).

## G15. Interchange never validated in Avid / Pro Tools

- **Missing:** AAF and OMF exports have never been opened in Media Composer or Pro Tools; `file.import`
  merges into existing project content in headless round trips unless `replace:true` is passed (#592).
- **Done:** FCP7 XML / OTIO / EDL / AAF import links media through the streaming reader instead of
  reading each file whole into memory (#461).
- **Estimate:** 20–40 h (needs a human with Avid / Pro Tools, both installed on the owner's Mac).

## G16. Performance reports on 0.5.0

- **Missing:** steady UI under load. Constant lag after 0.4 → 0.5 (#525), ~100% CPU (#523). AV1
  software decode of a single-tile stream is bound by its serial tile decode (65–80 % of a
  frame; no row-level frame threading, references are waited for as whole frames); 8K is not
  real time.
- **Done:** Render (Effects) In to Out renders only the frames between In and Out, as partial
  previews named by segment hash and relative frames, instead of every segment In/Out touches
  (#424); Render Audio still renders whole audio segments. AV1 software decode runs deblocking,
  CDEF and loop restoration in parallel 64-row bands, bit-exact (#847; 1080p GOP 1.16–1.30×,
  low delay 1.28×, 2160p 1.14× at 16 threads). VP9 software decode loop-filters a frame as a
  wavefront over superblock rows on the decoder's pool instead of on one thread, bit-identical,
  1.2–1.5× faster with 16 threads (#980).
- **Estimate:** 30–60 h. Doc: [performance.md](performance.md).

## G17. Audio device and playback reliability

- **Evidence:** Asus Xonar DX output broken (#605), no audio (#602), audio cuts out with
  overlapping clips (#336), buggy audio (#410), Linux stutter (#617). No ASIO; cpal only.
- **Have:** a stream the device drops while playing (an ALSA xrun cpal reports as `POLLERR`, an
  unplugged device) is restarted with the same rate, channels, clock and mixer position, so sound
  resumes instead of playback going silent (at most 3 restarts in 10 s); a panicking mixer plays
  silence (#840).
- **Estimate:** 20–40 h.

## G18. Effects depth: approximations and missing behaviour

- **Missing:** Morph Cut has no face tracking (and occlusion edges are soft), some Color Grading
  HDR-aware maths, redesigned 26.0 mask tools (a stored, re-editable corner radius: rounding bakes
  fillets into the path, so a rounded corner cannot be re-rounded later).
- **Have:** 3D Subspace Warp Stabilizer (`3D Subspace Warp` 8-DOF homography perspective + rolling
  shutter subspace solve); all 8 Native FilmImpact FX (`Impact Bevel Alpha`, `Impact Emboss`,
  `Impact Fill`, `Impact Gradient Tint`, `Impact Hue & Saturation`, `Impact Posterize`,
  `Impact Radial Blur`, `Impact Zoom Blur`); 28 Premiere 27.0 Cinematic Color Presets & Style
  Templates (`Cinema Split Tone`, `Cinematic Cool/Vivid/Warm Low/Med/High`, `Film Emulation
  Colorful/Contemporary/High Contrast`, `Boost *`, `Holdout *`, `Mono *`, `Muted`, `Office`,
  `Sunscorched`, `Sunset`, `Vintage Faded`, `Vignette *`), Color Compound Groups
  (`lumetri.createGroup`, `lumetri.addToGroup`, `lumetri.muteColorContrast`), and Gamut Compression
  (`Luminance and Saturation Preserving`); Premiere 27.0 Audio Suite (`Separate Crosstalk` with
  `Audio Handles`, `Audio Leveling` LUFS/RMS rider, `Enhance Audio` 4-stem Dialogue/Music/Ambience/SFX
  split, Clip Speed `Pitch Shift` `-12..+12` semitones, and Audio Transition Fade Curves `Constant
  Gain` / `Constant Power` / `Exponential Fade`); multicam sources with more than 16 angles are paged 4 × 4 in the Multi-Camera view;
  Optical Flow time interpolation synthesises motion-compensated in-between frames (dense
  coarse-to-fine Lucas–Kanade, CPU; #780); Morph Cut morphs the subject along that optical flow
  instead of cross-dissolving (CPU; #805); Transform shutter angle motion blur (#415); Ultra Key
  Setting applied as a parameter preset (#458); rectangle and polygon masks round their corners
  with circular fillets (`masks.add` `cornerRadius`, `masks.roundCorners`, every path keyframe;
  #813), from an on-monitor corner-roundness handle with a live preview (one undo step per drag;
  #844); Shift snaps pen mask segments and dragged-out Bézier handles to 45° steps (#853), and
  Shift constrains vertex and whole-mask drags to 45° steps from the press point (#1408); a
  marquee or Shift-click selects several vertices on the Program monitor, and dragging any of
  them moves them all in one undo step (#3150).
- **Estimate:** 60–110 h.

## G19. Speech to text off in release builds

- **Local variant, 2026-10-16:** this checkout is built with `whisper,macos-voices`, and Korean
  transcription / cleanup is verified. Upstream release defaults are unchanged. Synchronous
  transcription still needs background progress and cancellation (local P1).

- **Missing:** the `whisper` feature is off by default and in releases, so Transcribe Sequence,
  text-based editing and auto captions need a source build.
- **Estimate:** 5–10 h (model download UX, licence check).

## G20. The web app shell

- **Missing:** file access, WebCodecs decode, audio in the browser build beyond what exists.
- **Estimate:** 40–80 h. Doc: [web.md](web.md).

## Revision history

| Date | Change | Summary |
|---|---|---|
| 2026-10-16 | local variant | Recorded Korean reviewed cleanup and macOS narration; distinguished local speech-enabled build from upstream releases. No global parity score changed. |
| 2026-10-30 | minor | G14: three key languages have no catalog (Hindi, Arabic, Vietnamese); Korean, Italian, German and Russian are near-complete; Ukrainian is menus only; G13 GIF transparency retained |
| 2026-10-12 | minor | Removed shipped items: AVI import (#598), FLAC in MP4 (#603), multicam paging, deselect on empty space (#683), Project marquee (#578), image-sequence downloads in Chrome (#378), slow interchange import (#461) |
| 2026-10-10 | major | Created from ROADMAP.md's "Where we are lacking" (2026-10-05); re-ranked against Premiere 26.5.2 and the 188 open issues; added `.prproj`, 10-bit / 4:2:2 camera decode, launch crashes and missing PR CI, localization, delivery formats |
| 2026-10-12 | minor | G10: MP1 (`A_MPEG/L1`) in Matroska imports (#1402) |
| 2026-10-12 | minor | G10: OpenEXR PXR24 import |
| 2026-10-21 | minor | G10: PSD stills import the flattened composite, 8/16-bit grayscale and RGB (#2116) |
| 2026-10-24 | minor | G8: dragging the cut on a transition's timeline in Effect Controls moves the cut, and the transition moves with it (#577) |
| 2026-10-26 | minor | G13: optional GIF binary transparency, threshold and frame-disposal regression coverage (#3396); estimates unchanged |
| 2026-11-08 | minor | G3: HEVC 4:2:2 8/10-bit software decode (15 streams bit-exact), estimate 30–50 → 15–25 h; G5: VideoToolbox HEVC Main 10 HDR encode; G13: software HEVC encoder (H.265 export everywhere), 8K presets and sequence sizes, H.264 Level 6.2 decode |
| 2026-11-14 | major | Premiere Pro 27.0 (27.0.0.88) & Media Encoder 27.0 (27.0.0.72) parity: G2 native `.prproj` import/export; G5 Hybrid Rendering, GPU Texture Limit Auto-Downsampling & System Info; G12 Object Mask (`Best`/`Fast`), Generative Remove & Extend, Auto Exposure & Color Balance, Media Intelligence Indexing & C2PA Content Credentials; G13 pure-Rust `filmcraft-hevcenc` 8K Main/Main 10; G14 official Korean (`ko`) localization; G18 8 FilmImpact FX, 28 Cinematic presets & Color Compound Groups, Gamut Compression, 3D Subspace Warp, and 27.0 Audio Suite (Separate Crosstalk, Audio Leveling, Enhance Audio Stems, Semitone Pitch Shift, Audio Transition Curves) |
