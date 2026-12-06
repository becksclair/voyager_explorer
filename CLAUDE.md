# Agent Guidance

Prototype/MVP project: accept reasonable debt, reuse existing code, skip
security/CI infra work, and only add dependencies when they save real time.
Prefer small, incremental changes that keep the app running.

## Build & Test

- `cargo run` — debug run (`audio_playback` feature on by default);
  `RUST_LOG=debug cargo run` for verbose logs.
- `cargo build --no-default-features` / `cargo test --no-default-features`
  — sandboxed environments without audio libraries.
- Single test: `cargo test audio::tests::test_mono_wav_loading`.
- **Before declaring any task complete, run `just ci`** — format check,
  clippy, tests, type checks, and `cargo doc` (`-D warnings`) on both feature
  configurations. `just --list` shows all recipes.
- Test assets (gitignored): `assets/sync_image1.wav` is the
  calibration-circle-only oracle; `assets/golden_record_excerpt_48k.wav`
  is the multi-image fixture (left channel, lead-in tone + 16 frames,
  calibration circle through the "Home"/Earth color triplet, including the
  ill-posed Solar Spectrum triplet). Regenerate it with `just fixtures`
  from the source 48 kHz rip. Ignored integration tests in
  `tests/excerpt_fixture_tests.rs` (segments-into-16, per-frame picture
  rows, burst-open frames not sheared, Earth-triplet composites) run with
  `cargo test --test excerpt_fixture_tests -- --ignored`.

- `just verify-catalog` runs the full stereo asset regressions over 156 source
  planes and 116 final images, including geometry, alternating scan-line
  residue, RGB order and the color landmarks on Home.

## Architecture

- `lib.rs` / `main.rs` — `lib.rs` owns the full module tree (`app`, `services`,
  `ui`, and the core decoder/analysis modules); `main.rs` is the thin eframe
  binary entry point plus clap CLI (`batch`, the diagnostics subcommands
  flattened from `cli.rs`, and `--load <wav>`).
- `catalog_render.rs` maps each published catalog entry to its source ranges
  and renders the oriented picture. The desktop Catalog preview and its PNG
  export share these pixels with the `catalog --input WAV --output NEW_DIR`
  command. Color planes use the intersection of their registered picture
  rows. Partial scans, excerpts, mono files and duplicated stereo channels
  fall back to single-frame decoding.
- `destripe.rs` estimates narrow scan-column offsets from smooth regions of
  a decoded monochrome picture or RGB composite. The catalog renderer runs it
  on request after normalization and before the published rotation or flip,
  so it follows the direction of the original scan.
- `cli.rs` — diagnostics harness: `decode` (time window → PNG with
  rotate/flip/invert/gamma), `spectrogram`, `syncs`, `classify`, `stats`,
  `segment` (auto image-boundary catalog, optional per-image PNG decode
  that also lists each frame's detected picture rows), `catalog` (full 116-
  picture export), `carve`. Thin shims over `analysis/` + `pipeline`; this is the
  agent-facing iteration loop against the real assets in `assets/`.
- `app.rs` (`VoyagerApp`) — composition root: UI layout, playback state,
  and panel wiring. Orchestration lives in `services/`. The preview
  decodes one whole image at the playhead, from per-image ranges
  (`find_image_bounds`) scanned in the background on load/channel switch.
  In Catalog mode on a stereo file, it waits for the scan before rendering
  at the current playhead. If the file has no catalog, a pending request uses
  the diagnostic fallback. Otherwise, with no bounds available, it decodes a
  `decode_window_secs` window.
  A window decode made during a scan (Decode button or seek) refreshes
  once at the current playhead if the scan finds an image and no later
  decode supersedes it. A still-current decode dropped by a worker restart
  is re-sent once (`RestartRetry`), playing or paused.
- `audio.rs` (`WavReader`) — WAV loading/normalization: float32 and
  integer PCM at any rate ≥ 8 kHz (the masters are 384 kHz float32);
  `from_file_range` for windowed reads of huge files; samples live in
  shared `Arc<[f32]>` buffers so seeks are zero-copy.
- `audio_state.rs` — `AudioPlaybackState` state machine and `AudioError`.
  Use `audio_state.is_playing()`, never bare booleans.
- `sstv.rs` (`SstvDecoder`, `DecoderParams`) — baseband slow-scan decoder:
  sync-locked line segmentation (time-domain detector from
  `analysis/sync.rs`, fixed-period fallback), stabilized 2nd-order
  Butterworth inverse high-pass DC restoration (`restore_dc` /
  `restore_dc_with_preroll`, default on, `--no-dc-restore` in CLI
  `decode`/`segment`/`batch`, "DC restore" in GUI; GUI batch inherits
  the active preview `DecoderParams` with the batch panel's mode;
  windowed decodes warm the filter on `DC_RESTORE_PREROLL_SECS` of
  preceding audio. Sync-locked grayscale lines use the median blanking
  level after sync to correct their baseline. Short windows (under 60 ms
  of pre-roll for sync-locked grayscale) warm on their first two contiguous scan lines; sync
  tracking and picture-row detection still measure the raw signal),
  anti-aliased per-line resampling, percentile normalization with
  `invert`/`gamma`.
  The 1200 Hz FFT tone detector remains for navigation only (tone regions,
  not per-line syncs). PseudoColor (3 scanlines as RGB) is a legacy mode;
  catalog mode uses registered RGB frame triplets.
- `sstv/` — the opt-in `RestorationTrial` stages behind
  `DecoderParams::restoration_trial` (`catalog --trial`, GUI Trial menu):
  `timing` (`fractional` module, sub-sample sync boundaries), `brightness`
  (leading-blank offsets) and `trails` (bright-region response). Each stage
  includes the ones before it. Whole-file batch trials (GUI or `batch --trial`)
  use the full scan track, segment it with `find_image_bounds` and fit each
  detected frame separately. The output keeps leader rows and a single
  normalization across the file. The interactive preview and batches without an
  eligible trial keep the 16,384-line limit.
- `analysis/` — `spectrogram` (STFT → labeled PNG), `stats` (RMS/peak/
  ZCR/crest/dominant), `classify` (silence/tone/image-periodic/broadband
  segments), `sync` (spike+falling-edge line detector, predictive
  tracker seeded at the sync edge outside any start burst and walked in
  both directions, re-acquiring phase across inter-image boundaries when
  a coasting walk meets a phase-shifted coherent run, with per-line jitter
  smoothing split into separate runs at re-locks ≥1% of a line off
  prediction and at phase re-acquisitions, interval summary),
  `segment` (per-image boundaries from sync-cadence breaks: split sync
  runs where an interval exceeds `gap_factor`× the median, drop short
  runs and tone-classified runs), `picture` (`find_picture_rows`: the
  rows of one decoded frame that hold the picture, found from raw levels
  by dropping leader lines, which are flat to the noise floor, and the
  start burst; levels resampled from an oversampled source such as the
  384 kHz masters are always measured on block means), plus the one-shot
  `compute_spectrum` (linear magnitude; UI converts to dB).
- `pipeline.rs`, `batch.rs` — decode pipeline (`PipelineResult` →
  egui/PNG images; `to_egui_image(crop_sync)` transposes to the published
  orientation, with optional display-only cropping: a segmented,
  sync-locked image to its detected `picture_rows`, and any sync-locked
  decode to the columns between its sync bands),
  triplet compositing (`composite_triplet_levels`,
  `composite_triplet_levels_with_picture_rows`: joint percentile bounds
  over the content region only, plane registration via 2D normalized
  cross-correlation of per-scan-line-demeaned content blocks computed on
  raw levels before normalization clipping, smallest lag within 0.002 of
  the peak wins; when unclipped `picture_rows` edges are supplied, NCC
  refines locally within ±8 lines of the picture-boundary prior and keeps
  the prior when no interior peak rises above the search boundary, fixing
  spectrally distinct triplets like Solar Spectrum), and batch file
  processing; cancellation via `Arc<AtomicBool>` with Release/Acquire
  ordering.
- `services/` — `decoder.rs` (`DecodeOrchestrator`: background decode
  worker, queue depth, health/restart), `batch.rs` (`BatchRunner`),
  `playback.rs` (device-anchored playhead math: base offset +
  `Sink::get_pos()`; never trust frame timers), `audio.rs`
  (`AudioBufferSource`).
- `image_output.rs` — pixels to `egui::ColorImage` / PNG.
- `ui/` — waveform (with cached sync markers), spectrum, controls
  (transport bar), and batch panels; `ui/theme.rs` holds the dark
  "mission console" palette and egui style (`theme::apply_theme`,
  applied once in `main.rs`).
- `config.rs` (TOML), `error.rs` (thiserror), `metrics.rs`,
  `test_fixtures.rs` (synthetic generators plus the forward-model
  `encode_image_to_audio` with slant/noise injection — deliberately
  independent of decoder internals; no binary fixtures in git).

Rip-specific decoding facts (verified): assets are float32 WAV; the
48 kHz remaster carries negative-going video. Resample each ~8.32 ms line
(≈400 samples at 48 kHz) to 432 output samples. Transpose the scan and apply
the catalog entry's published orientation. Color planes arrive red, green,
then blue. Slots are ~5.8 s apart. The leader, 20-line start burst and
blank lines lie outside the picture. All 156 complete source frames on this
rip contain 520–534 detected picture lines with the calibrated defaults.
Cadence breaks can split off real picture material. The segmenter checks
the adjacent audio for a complete picture bounded by burst and quiet leader.
The recording is AC-coupled. With DC restore on, the 48 kHz decoder measures
the alternating sync pulse and its decay in the blanking interval. It uses
that signal to choose the low-frequency correction, subtracts a consistent
odd/even trace pattern and corrects variation in the slope between the two
blanking intervals. Picture-row detection still uses the raw recording.
The opt-in `--centered-timing` flag (GUI: Centered scan timing) applies the
circle-derived, mean-centered sampling curve to DC-restored, sync-locked
48 kHz grayscale planes at the calibrated scan width of 432. Catalog RGB
uses the same curve for each plane. The curve tapers inside the display
crop, preserving the edge sampling bins and the mean scan position. Both
modes have full-rip regressions.
The catalog restoration trials refine sub-sample sync boundaries in each
contiguous run of credible alternating pulses. They anchor mean picture
position to the stock boundaries and sample the restored waveform on either
the standard or centered grid. Raw segmentation, detected picture rows and
the RGB registration control use the established pipeline. The cumulative
brightness stage removes part of each trace’s agreeing leading-blank residual
after parity/drift correction and protects broad picture edges. Its contrast
thresholds use detected picture rows within each run, falling back to the
run span when no picture rows are available there. The trails
stage fits the measured sync decay to one of two source-calibrated responses.
It combines an integral with an 80-column exponential, centers by pulse parity,
and projects out the blank-to-blank ramp. It measures this shape before the
drift correction and subtracts at most one quarter after brightness correction,
capped to 1% of the picture span.
The Solar Spectrum renderer interpolates color offsets from its measured
black field and preserves the RGB mean and original contrast bounds.
On Home, the renderer samples the black margin beside the globe to remove
residual brightness at that end of each trace. Its two scale bars establish
a 1.67× gain for the blue plane before the joint contrast stretch. Residual
tape noise and edge trails can remain.
Inter-image gaps
show as 1.5–4× interval breaks in the sync cadence; the lead-in
calibration tone sync-locks like an image and must be rejected by
classification, not cadence. "Location of Our Solar System" is one
published image containing both the galaxy picture and the pulsar map.

## Conventions

- Log with `tracing` (`info!`, `warn!`, `error!`), not `eprintln!`.
- On failure: log, leave UI state unchanged, return early. Don't panic in
  user flows; clamp indices when mapping screen coordinates to samples.
- For borrow-checker conflicts in egui code, split immutable drawing from
  mutation with a flag (e.g. `pending_seek`) applied after the closure.
- On external crate errors, check the version in `Cargo.toml` and the
  matching docs.rs pages instead of guessing APIs from memory.
- Keep `cargo fmt`/`cargo clippy` clean. Add a happy-path test for new
  decoding or audio behavior. Update this file and `README.md` when you
  reshape modules or public APIs, and check off / extend `ROADMAP.md` as
  milestones land.

## Setup

Enable the shared pre-commit hook (runs `cargo fmt`) once per clone:
`just install-hooks` or `git config core.hooksPath githooks`.
