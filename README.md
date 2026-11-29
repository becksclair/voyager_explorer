# Voyager Golden Record Explorer

A Rust + egui desktop application that decodes the images encoded in
NASA's Voyager Golden Record audio. Load a WAV of the record's image
section, play it back, and watch the pictures emerge — the calibration
circle, the pulsar map, the M31 galaxy, the mathematical definition
slides — decoded from the real signal.

## What it does

- **Decodes the record's baseband slow-scan video**: per-line sync
  alignment (time-domain spike/falling-edge detection with slant
  correction and phase re-acquisition across image boundaries), inverse
  high-pass DC restoration for AC-coupled recordings, anti-aliased
  resampling to 432 samples per scan line, percentile contrast stretch with polarity
  and gamma controls. Validated against the record's calibration circle
  and published reference decodes.
- **Plays the audio** (rodio, optional `audio_playback` feature, on by
  default) with play/pause/stop, click-to-seek on an interactive
  waveform with sync markers, and skip-to-next-sync navigation. The
  playhead is anchored to the audio device clock, and live decoding
  follows it during playback.
- **Diagnoses the signal** via a CLI harness: decode any time window to
  PNG (`decode`), render spectrograms with frequency markers
  (`spectrogram`), detect scan-line syncs with interval statistics
  (`syncs`), classify regions as silence/tone/image/broadband
  (`classify`), print signal stats (`stats`), and carve WAV excerpts
  (`carve`). Run `voyager_explorer help` for the full surface.
- **Processes in batch**, writing decoded images to PNG, via CLI
  (`voyager_explorer batch --input "*.wav" --output out/`) or a UI
  queue with progress and cancellation; single-image PNG export from
  the main UI. The CLI tries every matched input and exits with status 1
  if all of them fail. A mixed batch keeps its successful PNGs and exits
  with status 0. An empty match also exits with status 0.

## Getting started

Requires a recent stable Rust toolchain. On Linux, audio playback needs
ALSA headers (`alsa-lib-devel` / `libasound2-dev`).

```bash
cargo run                            # run the GUI
cargo run -- --load file.wav         # GUI with a file preloaded
cargo build --release                # optimized build
cargo test                           # full test suite
cargo test --no-default-features     # without audio deps (CI/sandboxes)
```

### Full stereo catalog

Open the complete image-side WAV in the desktop app. Once the selected channel
has been scanned, **Catalog** displays each published picture with its title.
If you press **Skip to Next Sync** while the sync markers are loading, the button
shows **Finding next sync…**. You can keep using the controls. When the markers
are ready, the playhead jumps to the next one. Seeking manually or pressing Stop
cancels the pending jump. The preview opens at the current playhead once the
picture boundaries are ready.
Use Previous, Next, the picture selector, or the waveform. The left channel
contains pictures 001–054 and the right contains 055–116. Seeking to any
member of a color triplet displays the registered RGB composite. **Export
Current Image…** saves the same catalog pixels shown in the preview.

To render all 116 pictures into a new directory and run the local full-rip
regressions:

```bash
cargo run --release -- catalog --input assets/golden_record_stereo_48k.wav --output voyager-pictures
just verify-catalog
```

The numbered PNGs contain 96 monochrome images and 20 recorded in RGB. Some
original photographs reproduced online are in color even though the record
contains only a single monochrome plane. The opt-in test checks every
picture's dimensions, channel count and spatial block averages against the
reviewed 48 kHz render. It also measures the calibration circle, checks for
alternating scan-line stripes, and verifies color against the Solar Spectrum
and Earth's scale lettering, clouds and ocean. Two dark-water measurements
on *School of Fish* check for the longer streaks that follow a bright edge.

Enable **Reduce scan stripes** in Catalog mode to clean up fine bands in
smooth areas such as the sky in picture 045, *Monument Valley*. This optional
post-processor estimates stripe intensity from the decoded picture. It works
on monochrome pictures and registered RGB composites, with any **Trial**
setting. The preview and **Export Current Image…** use the same result.
For a full catalog export, add `--destripe` to the command above. The default
is off. Faint details that run along a stripe can lose contrast, as seen on
the façade of picture 090, *Taj Mahal*.

With **DC restore** enabled, the decoder uses the alternating sync pulses
and blank intervals in the 48 kHz recording to reduce scan-line streaks.
On the Solar Spectrum it measures the dark field above and below the band
to correct the color that bleeds into the background. For picture 012,
*Home*, the two scale bars provide a blue-channel gain
calibration. The renderer measures residual streaks in the black margin
beside the globe and applies the blue gain before the shared contrast
stretch, so the ocean appears blue and the clouds keep their warm cast.

Enable **Centered scan timing** in Decode Controls to apply the calibration
circle’s geometry correction to the 48 kHz rip. It adjusts sampling positions
along each scan line while preserving both picture edges and the average
sampling position. The option starts
off and applies to sync-locked, 432-pixel scans with **DC restore** enabled,
including the three planes of color catalog pictures. Preview and PNG export
use the same setting. With the Batch panel open, you can also set the option
before loading a preview. To export the full catalog with centered timing, run

```bash
cargo run --release -- catalog --input assets/golden_record_stereo_48k.wav --output centered-catalog --centered-timing
```

The **Trial** menu in Decode Controls selects an experimental restoration for the
48 kHz rip. The default is **Off**. **Fractional sync timing** measures the
midpoint of each falling sync pulse and refines line boundaries before sampling
the restored waveform. The mean position of each run is anchored to the detected
picture. Catalog color keeps the established registration across scan lines.
The trial works with either setting of **Centered scan timing**. To export
the same experiment from the CLI, add `--trial timing` to the catalog command.

**Timing + brightness** (`--trial brightness`) also uses two samples of each
line’s leading blank to reduce narrow brightness stripes. Their measurements
must agree. Strong picture borders limit where the correction applies. The
maximum offset is 1.2% of the 1st–99th percentile contrast measured in the
detected picture rows, or across the current sync run when no picture rows
are available there.

**Timing + brightness + trails** (`--trial trails`) adds a waveform-derived
model of how bright regions affect the rest of a scan. It preserves the mean
levels of both blank intervals and limits each trace’s adjustment to 1% of
the picture span. The trail model requires detected picture bounds.

For a whole-file batch, open the desktop Batch panel and select a trial in
the decoder settings or pass `batch --trial trails --input recording.wav --output out`.
On a supported scan, batch trials process the full track. A batch without a
trial stops after 16,384 scan lines. Each detected frame
gets its own timing anchor, brightness thresholds and trail fit. The batch
writes one uncropped grayscale PNG per WAV in scan order, including leader
rows, with one contrast stretch for the file. Stereo batch input uses the
left channel. Use Catalog for the 116 oriented pictures and RGB composites.

The reference WAV's SHA-256 is
`04048a1bd4450c384b22f0e0e6b533dd75d0e3a3099c4a360e86fe75da416515`.

`segment --decode-dir DIR --color` remains available for inspecting the
individual scan planes, borders and registration. For excerpts, the desktop
app can display a single frame or a window at the playhead. Mono side files and stereo files with identical channels
also use this diagnostic view because a single recorded signal does not identify
which half of the published catalog it contains.

Decode a window of real record audio from the command line:

```bash
cargo run -- decode --input assets/sync_image1.wav --start 5 \
    --out circle.png --rotate
cargo run -- spectrogram --input assets/sync_image1.wav --out spec.png
```

With [just](https://github.com/casey/just) installed, `just --list`
shows all recipes; `just ci` runs the full pre-push verification.
Enable the shared pre-commit hook once per clone with
`just install-hooks`.

## Documentation

- [ROADMAP.md](ROADMAP.md) — status, success gates, completed phases,
  and future work
- [CLAUDE.md](CLAUDE.md) — architecture, conventions, and
  agent/contributor guidance

## License

MIT

*"To the makers of music — all worlds, all times."*
