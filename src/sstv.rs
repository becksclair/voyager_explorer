mod brightness;
mod fractional;
mod trails;

use std::f32::consts::PI;
use std::ops::Range;
use std::sync::LazyLock;

use realfft::{RealFftPlanner, RealToComplex};

use crate::analysis::picture::find_picture_rows_resampled;
use crate::analysis::sync::{interval_summary, track_line_syncs, SyncParams};
use crate::analysis::{find_image_bounds, SegmentImagesParams};
use crate::error::{DecoderError, Result, VoyagerError};

/// Calibration tone frequency in Hz. Long ~1200 Hz tone regions precede image
/// sections on the record; this drives navigation, not per-line decoding.
const TARGET_FREQ_HZ: f32 = 1200.0;
/// FFT chunk size for frequency analysis
const CHUNK_SIZE: usize = 2048;
/// Output pixels per scan line, calibrated against the circle on the 48 kHz rip.
pub const VOYAGER_SCAN_WIDTH: u32 = 432;
/// Effective high-pass corner (Hz) for restoring the Golden Record's
/// AC-coupled picture signal. Chosen from the droop and overshoot on diagram
/// scan lines in the 48 kHz remaster and 384 kHz masters.
const DC_RESTORE_CUTOFF_HZ: f64 = 100.0;
/// Stabilization corner (Hz) bounding the inverse filter's DC gain to 25x
/// when there is no blanking reference.
const DC_RESTORE_LEAK_HZ: f64 = 20.0;
/// With a blanking reference to remove residual DC, a lower stabilization
/// corner preserves more of the flat fields in the Golden Record pictures.
const BLANKING_LEAK_HZ: f64 = 10.0;
const MIN_SCAN_PROFILE_LINES: usize = 64;
const PREVIEW_MAX_LINES: usize = 16_384; // GPU texture limit
/// Pre-roll duration (seconds) fed into [`restore_dc_with_preroll`] before a
/// windowed slice so the 10 Hz leak transient settles before the first line.
pub const DC_RESTORE_PREROLL_SECS: f64 = 0.2;
/// Shortest pre-roll (seconds) the decoder warms the filter on: about three
/// time constants of the leak pole. With less preceding audio the decoder
/// uses the first two contiguous lines as its warm-up signal.
const DC_RESTORE_MIN_PREROLL_SECS: f64 = 0.06;

/// Pixels from one decode, with what the display crop needs to know about it.
pub(crate) struct DecodedFrame {
    pub pixels: Vec<u8>,
    /// Line segmentation used detected syncs, not the fixed-period fallback.
    pub sync_locked: bool,
    /// Rows holding the picture, when the detector could tell (see
    /// [`crate::analysis::find_picture_rows`]).
    pub picture_rows: Option<Range<usize>>,
}

/// Raw decoded luminance levels plus sync and picture-row metadata.
#[derive(Debug, Clone)]
pub struct DecodedLevels {
    pub levels: Vec<f32>,
    pub sync_locked: bool,
    pub picture_rows: Option<Range<usize>>,
}

impl DecodedLevels {
    pub(crate) fn into_frame(self, params: &DecoderParams) -> DecodedFrame {
        let DecodedLevels {
            levels,
            sync_locked,
            picture_rows,
        } = self;
        let width = params.effective_width();
        let lines_decoded = levels.len() / width;

        // --- Normalization ---
        // Percentile contrast stretch is robust to sync-spike outliers.
        let (lo, hi) = percentile_bounds(&levels, 0.01, 0.99);
        let mut image = normalize_levels(&levels, lo, hi, params.invert, params.gamma);

        // Post-process for PseudoColor mode
        if params.mode == DecoderMode::PseudoColor {
            // Group 3 lines (R, G, B) into one color line
            // Current image buffer contains grayscale pixels (0 or 255)
            // We need to transform this into RGB pixels
            // Format: [R, G, B, R, G, B, ...]

            let num_pixels = image.len();
            let num_lines = num_pixels / width;
            let num_color_lines = num_lines / 3;

            // Warn if we're discarding incomplete color lines (not divisible by 3)
            if !num_lines.is_multiple_of(3) {
                tracing::warn!(
                    num_lines,
                    discarded_lines = num_lines % 3,
                    "PseudoColor: incomplete color lines detected, truncating to {} complete color lines",
                    num_color_lines
                );
            }

            let mut color_image = Vec::with_capacity(num_color_lines * width * 3);

            for line_idx in 0..num_color_lines {
                let r_start = (line_idx * 3) * width;
                let g_start = (line_idx * 3 + 1) * width;
                let b_start = (line_idx * 3 + 2) * width;

                for x in 0..width {
                    let r = image[r_start + x];
                    let g = image[g_start + x];
                    let b = image[b_start + x];

                    color_image.push(r);
                    color_image.push(g);
                    color_image.push(b);
                }
            }

            // Replace image with color image
            image = color_image;
        }

        tracing::debug!(lines_decoded, pixels = image.len(), "Decode operation completed");

        DecodedFrame {
            pixels: image,
            sync_locked,
            picture_rows,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderMode {
    Grayscale,
    PseudoColor,
}

/// Cumulative restoration experiments for the calibrated 48 kHz scan.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RestorationTrial {
    #[default]
    Off,
    Timing,
    Brightness,
    Trails,
}

impl RestorationTrial {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Timing => "Fractional sync timing",
            Self::Brightness => "Timing + brightness",
            Self::Trails => "Timing + brightness + trails",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecoderParams {
    /// Nominal scan-line duration in ms. With `sync_lock` this seeds the sync
    /// search and serves as the fallback slicing period; the actual per-line
    /// timing comes from the detected sync positions.
    pub line_duration_ms: f32,
    /// Invert brightness polarity. The record rips differ in sign relative to
    /// the cover instructions, so this is empirical per source.
    pub invert: bool,
    /// Gamma applied after normalization (1.0 = linear).
    pub gamma: f32,
    /// Align lines to detected sync edges instead of fixed-period slicing.
    pub sync_lock: bool,
    /// Compensate the recording chain's AC-coupling droop and use the
    /// blanking level as a reference on sync-locked grayscale decodes.
    pub dc_restore: bool,
    /// Apply the centered calibration-circle timing correction to restored levels.
    pub centered_timing: bool,
    pub restoration_trial: RestorationTrial,
    /// Live-decode window length in seconds (used by the decode worker to
    /// slice around the playback position, not by `decode` itself).
    pub decode_window_secs: f64,
    pub mode: DecoderMode,
    /// Output pixels per scan line. The default gives the calibration circle
    /// the correct aspect ratio on the 48 kHz rip.
    pub width: u32,
}

impl DecoderParams {
    /// Image width as a usable row size, clamped so it can never be a zero
    /// divisor in row/height math. Both the decoder and the pipeline must
    /// use this same value or their row-size contracts diverge.
    pub fn effective_width(&self) -> usize {
        (self.width as usize).max(1)
    }

    /// Whether the decoder settings and sample rate permit centered timing.
    /// The correction also requires a detected sync lock in the input.
    pub fn supports_centered_timing(&self, sample_rate: u32) -> bool {
        sample_rate == 48_000
            && self.effective_width() == VOYAGER_SCAN_WIDTH as usize
            && self.mode == DecoderMode::Grayscale
            && self.sync_lock
            && self.dc_restore
    }

    /// Say so when centered timing or a restoration trial was requested but
    /// these settings or the sample rate rule it out, since the decoder then
    /// leaves it off.
    pub fn warn_if_centered_timing_unsupported(&self, sample_rate: u32) {
        let trial = self.restoration_trial != RestorationTrial::Off;
        if (self.centered_timing || trial) && !self.supports_centered_timing(sample_rate) {
            let ignored = match (self.centered_timing, trial) {
                (true, true) => "Centered timing and restoration trial",
                (true, false) => "Centered timing",
                _ => "Restoration trial",
            };
            tracing::warn!(
                sample_rate,
                width = self.width,
                "{ignored} ignored: needs 48 kHz audio, width 432, sync lock, DC restore and grayscale mode"
            );
        }
    }
}

impl Default for DecoderParams {
    fn default() -> Self {
        Self {
            line_duration_ms: 8.32,
            invert: true,
            gamma: 1.0,
            sync_lock: true,
            dc_restore: true,
            centered_timing: false,
            restoration_trial: RestorationTrial::Off,
            decode_window_secs: 2.0,
            mode: DecoderMode::Grayscale,
            width: VOYAGER_SCAN_WIDTH,
        }
    }
}

#[derive(Default)]
pub struct SstvDecoder;

#[derive(PartialEq, Eq)]
enum DecodeRequest {
    Levels,
    Frame,
    Batch,
}

impl SstvDecoder {
    pub fn new() -> Self {
        Self
    }

    fn hann_window(size: usize) -> Vec<f32> {
        // The (size - 1) denominator underflows for size == 0 and divides by
        // zero for size == 1; both degenerate windows are all-ones.
        if size <= 1 {
            return vec![1.0; size];
        }
        (0..size)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / ((size - 1) as f32)).cos()))
            .collect()
    }

    /// Detect the 1200 Hz calibration tone in a single FFT-sized chunk.
    ///
    /// This is navigation only: the ~1200 Hz tone marks image-section
    /// boundaries on the record. Per-line decode sync is a different mechanism
    /// entirely — see [`crate::analysis::sync::detect_line_syncs`].
    pub fn detect_tone_chunk(
        samples: &[f32],
        fft: &dyn RealToComplex<f32>,
        window: &[f32],
        sample_rate: f32,
        input_buffer: &mut [f32],
        spectrum_buffer: &mut [num_complex::Complex<f32>],
    ) -> bool {
        // Use reusable input buffer
        for ((s, w), dest) in samples.iter().zip(window.iter()).zip(input_buffer.iter_mut()) {
            *dest = s * w;
        }

        // Process FFT using reusable buffers. A size mismatch is the only
        // failure mode and it's unreachable by construction; degrade to "no
        // tone" rather than panicking the background worker thread.
        if fft.process(input_buffer, spectrum_buffer).is_err() {
            return false;
        }

        let bin_size = sample_rate / CHUNK_SIZE as f32;
        let target_bin = (TARGET_FREQ_HZ / bin_size).round() as usize;

        if target_bin >= spectrum_buffer.len() {
            return false;
        }

        let peak = spectrum_buffer[target_bin].norm();
        let avg = spectrum_buffer.iter().map(|c| c.norm()).sum::<f32>() / spectrum_buffer.len() as f32;

        peak > (avg * 10.0) // Simple threshold, tweak as needed
    }

    /// Detect presence of the 1200 Hz calibration tone in audio samples.
    ///
    /// This method performs a simple detection pass through the samples,
    /// stopping at the first detected tone region. For more comprehensive
    /// analysis, use `find_tone_regions()` or `find_next_tone_region()`. This
    /// is navigation only — not per-line decode sync (see
    /// [`crate::analysis::sync::detect_line_syncs`]).
    ///
    /// # Performance Note
    /// This method processes chunks sequentially until a tone is found.
    /// Consider using `find_tone_regions()` for batch analysis.
    pub fn detect_tone(&self, samples: &[f32], sample_rate: u32) -> bool {
        tracing::debug!(samples_len = samples.len(), "Starting tone detection");
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(CHUNK_SIZE);
        let window = Self::hann_window(CHUNK_SIZE);

        // Reusable buffers
        let mut input_buffer = fft.make_input_vec();
        let mut spectrum_buffer = fft.make_output_vec();

        for chunk in samples.chunks(CHUNK_SIZE) {
            if chunk.len() < CHUNK_SIZE {
                break;
            }
            let sync_detected = Self::detect_tone_chunk(
                chunk,
                &*fft,
                &window,
                sample_rate as f32,
                &mut input_buffer,
                &mut spectrum_buffer,
            );
            if sync_detected {
                tracing::debug!("Calibration tone detected");
                return true;
            }
        }
        tracing::debug!("No calibration tone detected");
        false
    }

    /// Find all 1200 Hz calibration-tone positions in the audio samples
    /// (navigation markers, not per-line decode sync).
    pub fn find_tone_regions(&self, samples: &[f32], sample_rate: u32) -> Vec<usize> {
        let mut positions = Vec::new();
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(CHUNK_SIZE);
        let window = Self::hann_window(CHUNK_SIZE);

        // Reusable buffers
        let mut input_buffer = fft.make_input_vec();
        let mut spectrum_buffer = fft.make_output_vec();

        let mut i = 0;
        while i + CHUNK_SIZE <= samples.len() {
            let chunk = &samples[i..i + CHUNK_SIZE];
            let sync_detected = Self::detect_tone_chunk(
                chunk,
                &*fft,
                &window,
                sample_rate as f32,
                &mut input_buffer,
                &mut spectrum_buffer,
            );

            if sync_detected {
                positions.push(i);
                // Asymmetric stepping: Skip ahead 2x CHUNK_SIZE after finding sync to avoid
                // re-detecting the same tone in the following chunks. After sync is found,
                // the next line data follows, so we skip more aggressively.
                i += CHUNK_SIZE * 2;
            } else {
                // Overlap for better detection: step forward by 1/4 CHUNK_SIZE
                // to ensure we don't miss sync signals between chunk boundaries
                i += CHUNK_SIZE / 4;
            }
        }

        positions
    }

    /// Find the next sync position after the given sample position
    pub fn find_next_tone_region(&self, samples: &[f32], start_position: usize, sample_rate: u32) -> Option<usize> {
        if start_position >= samples.len() {
            return None;
        }

        let remaining_samples = &samples[start_position..];
        let sync_positions = self.find_tone_regions(remaining_samples, sample_rate);

        sync_positions.first().map(|&pos| start_position + pos)
    }

    /// Decode audio samples into image pixels.
    ///
    /// The record encodes images as baseband slow-scan video: the
    /// instantaneous signal level is the luminance trace, one scan line per
    /// ~8.32 ms, each line preceded by a sync spike with a falling edge.
    /// Decoding: segment into lines (sync-locked when possible), resample
    /// each line to `params.width` pixels (bin-averaging when downsampling),
    /// then normalize levels to 0-255 with a percentile contrast stretch,
    /// optional inversion, and gamma.
    ///
    /// # Arguments
    ///
    /// * `samples` - Audio samples normalized to [-1.0, 1.0]
    /// * `params` - Decoder parameters
    /// * `sample_rate` - Audio sample rate in Hz
    ///
    /// # Returns
    ///
    /// Grayscale pixels (0-255) in row-major order, `params.width` pixels
    /// wide. In PseudoColor mode, returns RGB pixels (3 bytes per pixel).
    ///
    /// # Errors
    ///
    /// Returns [`DecoderError::InvalidLineDuration`] if line duration is out of range 1-100ms.
    /// Returns [`DecoderError::InvalidParams`] if gamma is out of range 0.1-10.
    /// Returns [`DecoderError::InsufficientSamples`] if buffer is too short.
    pub fn decode(&self, samples: &[f32], params: &DecoderParams, sample_rate: u32) -> Result<Vec<u8>> {
        self.decode_frame(samples, params, sample_rate).map(|frame| frame.pixels)
    }

    /// Decode to pixels, keeping what the display crop needs to know about
    /// the decode.
    pub(crate) fn decode_frame(&self, samples: &[f32], params: &DecoderParams, sample_rate: u32) -> Result<DecodedFrame> {
        self.decode_frame_with_preroll(&[], samples, params, sample_rate)
    }

    /// [`Self::decode_frame`] with preceding audio samples used to warm up the
    /// DC-restoration filter before `samples[0]` so mid-picture windows open
    /// without a start-up transient.
    pub(crate) fn decode_frame_with_preroll(
        &self,
        preroll: &[f32],
        samples: &[f32],
        params: &DecoderParams,
        sample_rate: u32,
    ) -> Result<DecodedFrame> {
        Ok(self
            .decode_levels_with_metadata(preroll, samples, params, sample_rate)?
            .into_frame(params))
    }

    /// Decode to raw per-pixel luminance levels (row-major, `width` per
    /// line), before any normalization, inversion, or gamma. This is the
    /// input for joint normalization across the frames of a color triplet,
    /// where stretching each frame by its own bounds would skew the color
    /// balance.
    pub fn decode_levels(&self, samples: &[f32], params: &DecoderParams, sample_rate: u32) -> Result<Vec<f32>> {
        self.decode_levels_inner(&[], samples, params, sample_rate, DecodeRequest::Levels)
            .map(|decoded| decoded.levels)
    }

    /// [`Self::decode_levels`], plus preceding audio samples to warm up DC
    /// restoration before `samples[0]`.
    pub fn decode_levels_with_preroll(
        &self,
        preroll: &[f32],
        samples: &[f32],
        params: &DecoderParams,
        sample_rate: u32,
    ) -> Result<Vec<f32>> {
        self.decode_levels_inner(preroll, samples, params, sample_rate, DecodeRequest::Levels)
            .map(|decoded| decoded.levels)
    }

    /// [`Self::decode_levels`], plus sync-lock status and detected picture rows
    /// (measured on the un-restored signal so DC restoration cannot shift the
    /// leader noise-floor calibration).
    pub fn decode_levels_with_metadata(
        &self,
        preroll: &[f32],
        samples: &[f32],
        params: &DecoderParams,
        sample_rate: u32,
    ) -> Result<DecodedLevels> {
        self.decode_levels_inner(preroll, samples, params, sample_rate, DecodeRequest::Frame)
    }

    /// Raw levels for a whole-file batch. Eligible restoration trials use the full
    /// scan track and fit each detected frame separately. A multi-frame raster
    /// has no single display crop.
    pub fn decode_batch_levels(&self, samples: &[f32], params: &DecoderParams, sample_rate: u32) -> Result<DecodedLevels> {
        self.decode_levels_inner(&[], samples, params, sample_rate, DecodeRequest::Batch)
    }

    fn decode_levels_inner(
        &self,
        preroll: &[f32],
        samples: &[f32],
        params: &DecoderParams,
        sample_rate: u32,
        request: DecodeRequest,
    ) -> Result<DecodedLevels> {
        // Validate parameters
        if !(1.0..=100.0).contains(&params.line_duration_ms) {
            return Err(VoyagerError::Decoder(DecoderError::InvalidLineDuration {
                duration_ms: params.line_duration_ms,
            }));
        }

        if !(0.1..=10.0).contains(&params.gamma) {
            return Err(VoyagerError::Decoder(DecoderError::InvalidParams {
                reason: format!("gamma {} out of range 0.1-10.0", params.gamma),
            }));
        }

        // Validate samples
        if samples.is_empty() {
            return Err(VoyagerError::Decoder(DecoderError::InsufficientSamples {
                needed: 1,
                actual: 0,
            }));
        }

        let samples_per_line = (params.line_duration_ms / 1000.0 * sample_rate as f32).round() as usize;
        if samples_per_line == 0 {
            return Err(VoyagerError::Decoder(DecoderError::InvalidParams {
                reason: format!(
                    "Calculated samples_per_line is 0 (line_duration={}, sample_rate={})",
                    params.line_duration_ms, sample_rate
                ),
            }));
        }

        if samples.len() < samples_per_line {
            return Err(VoyagerError::Decoder(DecoderError::InsufficientSamples {
                needed: samples_per_line,
                actual: samples.len(),
            }));
        }

        let batch_trial = request == DecodeRequest::Batch
            && params.restoration_trial != RestorationTrial::Off
            && params.supports_centered_timing(sample_rate);
        let max_lines = if batch_trial { usize::MAX } else { PREVIEW_MAX_LINES };

        // --- Line segmentation ---
        // Sync-locked when the detector finds a consistent line cadence;
        // otherwise fixed-period slicing at the nominal duration. Re-anchoring
        // at every detected sync keeps timing error from accumulating (slant).
        // Sync detection always runs on the raw signal so DC restoration cannot
        // perturb spike/dip thresholds.
        let (mut line_ranges, sync_locked) = self.segment_lines(samples, params, sample_rate, samples_per_line, max_lines);

        let scan = Scan {
            params,
            sample_rate,
            samples_per_line,
            sync_locked,
        };
        let measure = sync_locked
            && params.mode == DecoderMode::Grayscale
            && (request == DecodeRequest::Frame
                || (params.restoration_trial != RestorationTrial::Off && params.supports_centered_timing(sample_rate)));
        if batch_trial && sync_locked {
            let settings = SegmentImagesParams {
                sync: SyncParams {
                    expected_line_ms: params.line_duration_ms,
                    ..Default::default()
                },
                ..Default::default()
            };
            let frames = find_image_bounds(samples, sample_rate, &settings);
            let has_alternating_frame = frames.iter().any(|frame| {
                let start = line_ranges.partition_point(|line| line.start < frame.start_sample);
                let end = line_ranges.partition_point(|line| line.start < frame.end_sample);
                let frame_lines = &line_ranges[start..end];
                contiguous_scan_runs(frame_lines)
                    .any(|run| run.len() >= MIN_SCAN_PROFILE_LINES && alternating_sync_present(samples, &frame_lines[run]))
            });
            // A lone frame is fitted on its own bounds too. A picture range
            // measured over the whole file can land on a lead-in tone or be
            // rejected beside long leaders. Keep the capped path when no
            // detected frame has alternating sync pulses for the trial to restore.
            if has_alternating_frame {
                if line_ranges.len() > u32::MAX as usize / params.effective_width() {
                    return Err(VoyagerError::Decoder(DecoderError::InvalidParams {
                        reason: "Batch scan exceeds the supported PNG pixel count".to_string(),
                    }));
                }
                return Ok(scan.decode_batch(samples, &line_ranges, &frames));
            }
            line_ranges.truncate(PREVIEW_MAX_LINES);
        }
        Ok(scan.decode(preroll, samples, &line_ranges, measure))
    }

    /// Segment samples into per-line ranges. Prefers sync-locked boundaries;
    /// falls back to fixed-period slicing when sync structure is absent or
    /// inconsistent with the nominal line duration.
    fn segment_lines(
        &self,
        samples: &[f32],
        params: &DecoderParams,
        sample_rate: u32,
        samples_per_line: usize,
        max_lines: usize,
    ) -> (Vec<std::ops::Range<usize>>, bool) {
        if params.sync_lock {
            let sync_params = SyncParams {
                expected_line_ms: params.line_duration_ms,
                ..SyncParams::default()
            };
            let positions = track_line_syncs(samples, sample_rate, &sync_params);
            if let Some(summary) = interval_summary(&positions, sample_rate) {
                let median = summary.median_samples;
                let nominal = samples_per_line as f64;
                // Trust sync lock only when the detected cadence is plausibly
                // the line cadence the caller asked about.
                if positions.len() >= 4 && (median - nominal).abs() / nominal < 0.3 {
                    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
                    let mut skipped = 0usize;
                    for w in positions.windows(2) {
                        // Sync positions are normally strictly increasing, but a
                        // degenerate cadence could leave a non-increasing pair;
                        // skip it rather than underflow the subtraction.
                        let Some(interval) = w[1].checked_sub(w[0]) else {
                            skipped += 1;
                            continue;
                        };
                        let interval = interval as f64;
                        // Skip gaps that are not a single line (dropouts, the
                        // inter-image boundary, double-triggers).
                        if interval >= median * 0.7 && interval <= median * 1.3 {
                            ranges.push(w[0]..w[1]);
                            if ranges.len() >= max_lines {
                                break;
                            }
                        } else {
                            skipped += 1;
                        }
                    }
                    if skipped > 0 && params.mode == DecoderMode::PseudoColor {
                        // Dropped lines shift the positional R/G/B grouping for
                        // everything after the gap; the mode has no way to
                        // recover phase, so at least say so.
                        tracing::warn!(
                            skipped,
                            "PseudoColor: sync gaps broke line continuity; RGB channel grouping may be shifted"
                        );
                    }
                    if !ranges.is_empty() {
                        tracing::debug!(
                            lines = ranges.len(),
                            median_interval = median,
                            "Sync-locked line segmentation"
                        );
                        return (ranges, true);
                    }
                }
            }
            tracing::debug!("Sync lock requested but no consistent line cadence found; using fixed-period slicing");
        }

        let mut ranges = Vec::new();
        let mut i = 0;
        while i + samples_per_line <= samples.len() && ranges.len() < max_lines.min(PREVIEW_MAX_LINES) {
            ranges.push(i..i + samples_per_line);
            i += samples_per_line;
        }
        (ranges, false)
    }
}

struct Scan<'a> {
    params: &'a DecoderParams,
    sample_rate: u32,
    samples_per_line: usize,
    sync_locked: bool,
}

impl Scan<'_> {
    fn decode_batch(&self, samples: &[f32], lines: &[Range<usize>], frames: &[crate::analysis::ImageBounds]) -> DecodedLevels {
        let width = self.params.effective_width();
        let mut levels = Vec::with_capacity(lines.len() * width);
        // Keep the whole-file track (including leaders) and the subsequent
        // whole-image contrast stretch. Each frame and gap decodes separately
        // with a DC-restore preroll; gaps have no picture from which to fit a
        // trail.
        let mut next = 0;
        let mut append = |end: usize, picture: bool| {
            if next >= end {
                return;
            }
            let group = &lines[next..end];
            let start = if next == 0 { 0 } else { group[0].start };
            let stop = group[group.len() - 1].end;
            let local: Vec<_> = group.iter().map(|r| r.start - start..r.end - start).collect();
            let warmup = (DC_RESTORE_PREROLL_SECS * f64::from(self.sample_rate)) as usize;
            let preroll = &samples[start.saturating_sub(warmup)..start];
            let decoded = self.decode(preroll, &samples[start..stop], &local, picture);
            levels.extend(decoded.levels);
            next = end;
        };
        for frame in frames {
            append(lines.partition_point(|line| line.start < frame.start_sample), false);
            append(lines.partition_point(|line| line.start < frame.end_sample), true);
        }
        append(lines.len(), false);
        DecodedLevels {
            levels,
            sync_locked: true,
            picture_rows: None,
        }
    }

    fn decode(&self, preroll: &[f32], samples: &[f32], line_ranges: &[Range<usize>], want_picture_rows: bool) -> DecodedLevels {
        let Self {
            params,
            sample_rate,
            samples_per_line,
            sync_locked,
        } = *self;
        let width = params.effective_width();
        let resample_ranges = |src: &[f32], base: usize, positions: Option<&[f32]>| {
            let mut out = Vec::with_capacity(width * line_ranges.len());
            for range in line_ranges {
                resample_line(&src[range.start - base..range.end - base], width, positions, &mut out);
            }
            out
        };

        // --- DC restoration & per-line level extraction ---
        // Compensate AC-coupling droop on the continuous waveform before line
        // slicing so filter state carries smoothly across scan-line boundaries.
        // Picture-row detection measures the raw (un-restored) levels so the
        // inverse filter's low-frequency boost cannot raise leader activity
        // above the noise floor.
        let trial = if sync_locked && params.supports_centered_timing(sample_rate) {
            params.restoration_trial
        } else {
            RestorationTrial::Off
        };
        let (levels, picture_rows) = if params.dc_restore {
            // The trials anchor on the picture, so the caller also asks for it
            // when one is active. A batch gap has no picture to measure.
            let picture_rows = if want_picture_rows {
                let raw_levels = resample_ranges(samples, 0, None);
                find_picture_rows_resampled(&raw_levels, width, samples_per_line)
            } else {
                None
            };
            // Lines are read back only up to the last one decoded, and a capped
            // whole-file decode stops at `max_lines`, well short of the buffer.
            let decoded_end = line_ranges.last().map_or(0, |range| range.end);
            let use_blanking = sync_locked && params.mode == DecoderMode::Grayscale;
            let remaster_scan = use_blanking && sample_rate == 48_000;
            let fast_sync_decay = remaster_scan && has_fast_sync_decay(samples, line_ranges);
            let leak_hz = if use_blanking { BLANKING_LEAK_HZ } else { DC_RESTORE_LEAK_HZ };
            let warmup_scale = BLANKING_LEAK_HZ / leak_hz;
            let min_preroll = (DC_RESTORE_MIN_PREROLL_SECS * warmup_scale * sample_rate as f64) as usize;
            let restore = |warmup, repeats, signal| {
                restore_dc_with_repeated_warmup(warmup, repeats, signal, sample_rate, leak_hz, fast_sync_decay)
            };
            let (mut restored, base) = if preroll.len() >= min_preroll.max(1) {
                (restore(preroll, 1, &samples[..decoded_end]), 0)
            } else if line_ranges.len() >= 2 && line_ranges[1].start == line_ranges[0].end {
                // No usable pre-roll: warm up on two contiguous opening lines
                // (the sync pulse width alternates on successive lines)
                // repeated across `DC_RESTORE_PREROLL_SECS`.
                let base = line_ranges[0].start;
                let pair = &samples[base..line_ranges[1].end];
                let repeats = if pair.is_empty() {
                    0
                } else {
                    ((DC_RESTORE_PREROLL_SECS * warmup_scale * sample_rate as f64) / pair.len() as f64)
                        .ceil()
                        .clamp(1.0, 16.0) as usize
                };
                (restore(pair, repeats, &samples[base..decoded_end]), base)
            } else {
                // No pair to warm up on either: whatever pre-roll there is
                // still beats starting from rest.
                (restore(preroll, usize::from(!preroll.is_empty()), &samples[..decoded_end]), 0)
            };
            if use_blanking {
                reference_to_blanking(&mut restored, line_ranges, base);
            }
            let positions = (params.centered_timing && sync_locked && params.supports_centered_timing(sample_rate))
                .then(|| CENTERED_TIMING_POSITIONS.as_slice());
            let mut levels = if trial != RestorationTrial::Off {
                fractional::resample(samples, &restored, base, line_ranges, width, positions, picture_rows.as_ref())
            } else {
                resample_ranges(&restored, base, positions)
            };
            if remaster_scan {
                suppress_scan_residue(
                    samples,
                    line_ranges,
                    &mut levels,
                    width,
                    trial,
                    picture_rows.as_ref(),
                    fast_sync_decay,
                );
            }
            (levels, picture_rows)
        } else {
            let levels = resample_ranges(samples, 0, None);
            let picture_rows = want_picture_rows
                .then(|| find_picture_rows_resampled(&levels, width, samples_per_line))
                .flatten();
            (levels, picture_rows)
        };

        DecodedLevels {
            levels,
            sync_locked,
            picture_rows,
        }
    }
}

/// A blanking interval follows each falling sync edge before picture content.
/// Referencing that interval removes residual column offsets left by the
/// inverse filter and puts independently recorded color planes on the same
/// baseline. Measure in the waveform so this is independent of output width.
fn reference_to_blanking(samples: &mut [f32], lines: &[Range<usize>], base: usize) {
    const RADIUS: usize = 3;
    let blanking: Vec<f32> = lines
        .iter()
        .map(|line| {
            // The middle of the measured porch, clear of the sync transient
            // and the start of picture, lies at 4–7% of the scan period.
            let start = line.start - base;
            let lo = start + line.len() * 4 / 100;
            let hi = start + line.len() * 7 / 100;
            let porch = &samples[lo..hi];
            porch.iter().sum::<f32>() / porch.len().max(1) as f32
        })
        .collect();

    for (i, line) in lines.iter().enumerate() {
        // Reject an isolated noisy porch before transferring its level to
        // every pixel on the line. Repeat the boundary value at each end.
        let mut nearby = [0.0; 2 * RADIUS + 1];
        for (j, value) in nearby.iter_mut().enumerate() {
            *value = blanking[(i + j).saturating_sub(RADIUS).min(blanking.len() - 1)];
        }
        nearby.sort_unstable_by(f32::total_cmp);
        let offset = nearby[RADIUS];
        for sample in &mut samples[line.start - base..line.end - base] {
            *sample -= offset;
        }
    }
}

/// The two sync pulse widths in the 48 kHz remaster leave opposite filter
/// tails on successive lines. Estimate the common tail from the signed
/// difference of each line and its neighbors. Averaging those neighbors
/// cancels a linear scene gradient across lines. The median rejects edges
/// or dropouts that affect a minority of lines at a given scan phase.
fn suppress_scan_residue(
    raw: &[f32],
    lines: &[Range<usize>],
    levels: &mut [f32],
    width: usize,
    trial: RestorationTrial,
    picture: Option<&Range<usize>>,
    fast_sync_decay: bool,
) {
    if width < 32 {
        return;
    }

    for run in contiguous_scan_runs(lines) {
        if run.len() >= MIN_SCAN_PROFILE_LINES && alternating_sync_present(raw, &lines[run.clone()]) {
            let raw_lines = &lines[run.clone()];
            let run_levels = &mut levels[run.start * width..run.end * width];
            subtract_alternating_profile(run_levels, width);
            let porch = median_phase_difference(raw, raw_lines, 30..43);
            let pulse = median_phase_difference(raw, raw_lines, 960..980);
            // The profile need not know the exact pulse edge. The slope does
            // rely on a trailing blank, so require the usual pulse geometry.
            let picture_in_run = picture
                .map(|rows| {
                    rows.start.saturating_sub(run.start).min(run.len())..rows.end.saturating_sub(run.start).min(run.len())
                })
                .filter(|rows| !rows.is_empty());
            let supplement = if (0.2..0.45).contains(&(porch / pulse)) {
                let trail_model = picture_in_run
                    .clone()
                    .filter(|_| trial == RestorationTrial::Trails)
                    .map(|rows| (rows, fast_sync_decay));
                subtract_blanking_drift(run_levels, width, trail_model)
            } else {
                None
            };
            if matches!(trial, RestorationTrial::Brightness | RestorationTrial::Trails) {
                brightness::correct(run_levels, width, picture_in_run.unwrap_or(0..run.len()));
            }
            if let Some(shape) = supplement {
                for (level, offset) in run_levels.iter_mut().zip(shape) {
                    *level -= offset;
                }
            }
        }
    }
}

fn contiguous_scan_runs(lines: &[Range<usize>]) -> impl Iterator<Item = Range<usize>> + '_ {
    // A gap can also change pulse parity, so each contiguous run has its own
    // estimate. The final boundary flushes the last run.
    (1..lines.len())
        .filter(|&i| lines[i - 1].end != lines[i].start)
        .chain([lines.len()])
        .scan(0, |start, end| Some(std::mem::replace(start, end)..end))
}

/// A short blank follows the video return at about 90% of the scan on the
/// 48 kHz remaster. Measure each trace's excess blank-to-blank slope against
/// the common porch difference. That difference contains a fixed offset,
/// so forcing the two porches to the same voltage would shade the picture.
fn subtract_blanking_drift(levels: &mut [f32], width: usize, trail_model: Option<(Range<usize>, bool)>) -> Option<Vec<f32>> {
    let leading = width * 4 / 100..width * 7 / 100;
    let trailing = width * 925 / 1000..width * 94 / 100;
    if leading.is_empty() || trailing.is_empty() {
        return None;
    }
    let mean = |porch: &[f32]| porch.iter().sum::<f32>() / porch.len() as f32;
    let differences: Vec<_> = levels
        .chunks_exact(width)
        .map(|line| mean(&line[trailing.clone()]) - mean(&line[leading.clone()]))
        .collect();
    let mut sorted = differences.clone();
    let mid = sorted.len() / 2;
    let common = *sorted.select_nth_unstable_by(mid, f32::total_cmp).1;

    let ramp: Vec<_> = (0..width)
        .map(|x| {
            let phase = x as f32 / width as f32;
            ((phase - 0.055) / (0.933 - 0.055)).clamp(0.0, 1.0) * ((0.95 - phase) / 0.01).clamp(0.0, 1.0)
        })
        .collect();
    let supplement = trail_model.map(|(rows, fast)| trails::supplement(levels, width, rows, fast, &ramp));
    let ramp_span = mean(&ramp[trailing]) - mean(&ramp[leading]);
    for (i, line) in levels.chunks_exact_mut(width).enumerate() {
        let mut neighbors: [f32; 5] = std::array::from_fn(|j| differences[(i + j).saturating_sub(2).min(differences.len() - 1)]);
        neighbors.sort_unstable_by(f32::total_cmp);
        let excess = (neighbors[2] - common) / ramp_span;
        for (value, weight) in line.iter_mut().zip(&ramp) {
            *value -= excess * weight;
        }
    }
    supplement
}

fn alternating_sync_present(raw: &[f32], lines: &[Range<usize>]) -> bool {
    // The 96–98% window is high only for the wider sync pulse.
    let pulse_levels: Vec<_> = lines.iter().map(|line| phase_mean(raw, line, 960..980)).collect();
    let pulse_mean = pulse_levels.iter().map(|value| value.abs()).sum::<f32>() / pulse_levels.len() as f32;
    let mut differences: Vec<_> = pulse_levels.as_chunks::<2>().0.iter().map(|[a, b]| a - b).collect();
    let positive = differences.iter().filter(|&&delta| delta > 0.0).count();
    let negative = differences.iter().filter(|&&delta| delta < 0.0).count();
    let agreement = positive.max(negative) * 8 >= differences.len() * 7;
    let mid = differences.len() / 2;
    let separation = differences.select_nth_unstable_by(mid, f32::total_cmp).1.abs();
    // Check parity agreement independently of pulse separation. A damaged
    // plate can have coherent parity even when some of its pulses are weak.
    agreement && separation > pulse_mean * 0.1
}

fn phase_mean(raw: &[f32], line: &Range<usize>, phase: Range<usize>) -> f32 {
    let window = &raw[line.start + line.len() * phase.start / 1000..line.start + line.len() * phase.end / 1000];
    window.iter().sum::<f32>() / window.len().max(1) as f32
}

fn median_phase_difference(raw: &[f32], lines: &[Range<usize>], phase: Range<usize>) -> f32 {
    let mut differences: Vec<_> = lines
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[a, b]| phase_mean(raw, a, phase.clone()) - phase_mean(raw, b, phase.clone()))
        .collect();
    let mid = differences.len() / 2;
    *differences.select_nth_unstable_by(mid, f32::total_cmp).1
}

/// The recording passes have different sync-pulse decay. On the remaster,
/// the later/earlier porch difference is 0.746–0.831 on the faster pass
/// and 0.847–0.919 on the slower one (156 source frames measured). Both
/// porch windows precede the video, so they also identify a window or excerpt.
fn has_fast_sync_decay(raw: &[f32], lines: &[Range<usize>]) -> bool {
    let Some(run) = contiguous_scan_runs(lines)
        .filter(|run| run.len() >= MIN_SCAN_PROFILE_LINES && alternating_sync_present(raw, &lines[run.clone()]))
        .max_by_key(Range::len)
    else {
        return false;
    };
    let run = &lines[run];
    let pulse = median_phase_difference(raw, run, 960..980);
    let early = median_phase_difference(raw, run, 30..43);
    let late = median_phase_difference(raw, run, 57..69);
    (0.73..0.839).contains(&(late / early)) && (0.32..0.37).contains(&(early / pulse))
}

fn subtract_alternating_profile(levels: &mut [f32], width: usize) {
    let height = levels.len() / width;
    let get_profile = |start: usize, end: usize| {
        // Keep representative samples from both parities, including on long
        // previews. An odd stride continues to alternate when subsampling.
        let stride = ((end - start) / 96).max(1) | 1;
        let mut estimates = Vec::with_capacity((end - start).div_ceil(stride));
        (0..width)
            .map(|x| {
                estimates.clear();
                for y in (start + 1..end - 1).step_by(stride) {
                    let center = y * width + x;
                    let delta = (levels[center] - 0.5 * (levels[center - width] + levels[center + width])) * 0.5;
                    estimates.push(if y.is_multiple_of(2) { delta } else { -delta });
                }
                let middle = estimates.len() / 2;
                *estimates.select_nth_unstable_by(middle, f32::total_cmp).1
            })
            .collect::<Vec<_>>()
    };
    let left = get_profile(0, height / 2);
    let right = get_profile(height / 2, height);

    // Validate the profile on independently measured halves of the picture.
    // Measure over the video region so the sync pulse itself cannot satisfy
    // the agreement test. Smooth only the correction, over ~1% of a line.
    let picture = width * 9 / 100..width * 89 / 100;
    let (mut cross, mut a2, mut b2) = (0.0, 0.0, 0.0);
    for (&a, &b) in left[picture.clone()].iter().zip(&right[picture]) {
        cross += a * b;
        a2 += a * a;
        b2 += b * b;
    }
    if !(cross > 0.0 && cross * cross > 0.85 * 0.85 * a2 * b2) {
        return;
    }

    let radius = (width / 200).max(1);
    let correction: Vec<_> = (0..width)
        .map(|x| {
            let lo = x.saturating_sub(radius);
            let hi = (x + radius + 1).min(width);
            let average = left[lo..hi]
                .iter()
                .zip(&right[lo..hi])
                .map(|(a, b)| 0.5 * (a + b))
                .sum::<f32>()
                / (hi - lo) as f32;
            // Keep the correction clear of the falling edge and the next
            // sync pulse. Taper in the blanking intervals outside the video.
            let phase = x as f32 / width as f32;
            let weight = ((phase - 0.02) / 0.02).min((0.95 - phase) / 0.02).clamp(0.0, 1.0);
            average * weight
        })
        .collect();
    for (y, line) in levels.chunks_exact_mut(width).enumerate() {
        let sign = if y.is_multiple_of(2) { 1.0 } else { -1.0 };
        for (value, correction) in line.iter_mut().zip(&correction) {
            *value -= sign * correction;
        }
    }
}

/// Compensate the recording's AC-coupling droop with a stabilized 2nd-order
/// Butterworth inverse high-pass filter (low-shelf):
///
/// `H(s) = (s² + (ω₀/Q)s + ω₀²) / (s² + (ωₗ/Q)s + ωₗ²)`
///
/// with `f₀ = 100 Hz`, `fₗ = 20 Hz`, `Q = 1/√2`, discretized via bilinear
/// transform in `f64` so coefficients remain well-conditioned up to 384 kHz+.
/// Non-finite input samples are treated as zero in the filter recursion so a
/// single corrupt sample cannot poison the remainder of the buffer.
pub fn restore_dc(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    restore_dc_with_preroll(&[], samples, sample_rate)
}

/// [`restore_dc`], warmed up on preceding `preroll` samples (discarded from the
/// output) so a mid-frame window starts in steady state instead of from rest.
pub fn restore_dc_with_preroll(preroll: &[f32], samples: &[f32], sample_rate: u32) -> Vec<f32> {
    restore_dc_with_repeated_warmup(
        preroll,
        usize::from(!preroll.is_empty()),
        samples,
        sample_rate,
        DC_RESTORE_LEAK_HZ,
        false,
    )
}

fn restore_dc_with_repeated_warmup(
    warmup: &[f32],
    repeats: usize,
    samples: &[f32],
    sample_rate: u32,
    leak_hz: f64,
    fast_sync_decay: bool,
) -> Vec<f32> {
    if samples.is_empty() || (sample_rate as f64) <= 2.0 * DC_RESTORE_CUTOFF_HZ {
        return samples.to_vec();
    }
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let k = 2.0 * sample_rate as f64;
    let w0 = std::f64::consts::TAU * DC_RESTORE_CUTOFF_HZ;
    let wl = std::f64::consts::TAU * leak_hz;

    let k2 = k * k;
    // Blend the existing inverse and the one measured in the faster pass's
    // picture-free gaps equally. Factoring the blended numerator shares the
    // existing bounded low-frequency poles and needs only one extra shelf.
    let (linear_term, constant) = if fast_sync_decay {
        (k * (2.03176179 * w0), 1.41055939 * w0 * w0)
    } else {
        (k * w0 / q, w0 * w0)
    };
    let wl_2 = wl * wl;
    let a0 = k2 + k * wl / q + wl_2;
    let b0 = (k2 + linear_term + constant) / a0;
    let b1 = (2.0 * constant - 2.0 * k2) / a0;
    let b2 = (k2 - linear_term + constant) / a0;
    let a1 = (2.0 * wl_2 - 2.0 * k2) / a0;
    let a2 = (k2 - k * wl / q + wl_2) / a0;
    let shelf_zero = 14.84231499 * w0;
    let shelf_pole = 13.3943 * w0;
    let shelf_scale = k + shelf_pole;
    let shelf_b0 = (k + shelf_zero) / shelf_scale;
    let shelf_b1 = (shelf_zero - k) / shelf_scale;
    let shelf_a1 = (shelf_pole - k) / shelf_scale;

    // Remove any buffer-wide DC bias (e.g. ADC offset) before filtering so the
    // low shelf cannot amplify a constant offset into a startup ramp.
    let (mut sum, mut count) = (0.0f64, 0usize);
    for &sample in samples {
        if sample.is_finite() {
            sum += f64::from(sample);
            count += 1;
        }
    }
    let dc_mean = if count > 0 { sum / count as f64 } else { 0.0 };

    let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut shelf_out = 0.0;
    let mut filter = |sample: f32| {
        let x0 = if sample.is_finite() {
            f64::from(sample) - dc_mean
        } else {
            0.0
        };
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        if fast_sync_decay {
            shelf_out = shelf_b0 * y0 + shelf_b1 * y1 - shelf_a1 * shelf_out;
        }
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
        (if fast_sync_decay { shelf_out } else { y0 }) as f32
    };
    for _ in 0..repeats {
        for &sample in warmup {
            filter(sample);
        }
    }
    samples.iter().copied().map(filter).collect()
}

/// Source positions in decoder pixels, increasing in forward scan order.
static CENTERED_TIMING_POSITIONS: LazyLock<[f32; VOYAGER_SCAN_WIDTH as usize]> = LazyLock::new(|| {
    let picture = crate::pipeline::display_crop_cols(VOYAGER_SCAN_WIDTH as usize);
    let last = picture.end - 1;
    let shape = |x: usize| {
        let t = 2.0 * (x - picture.start) as f64 / (last - picture.start) as f64 - 1.0;
        let parabola = 4.0 * (1.0 - t * t);
        // Keep both boundaries of the edge sample bins fixed. Fade over the
        // next 24 columns, inside the picture, to avoid sampling the porch.
        let edge_distance = (x - picture.start).min(last - x);
        let u = (edge_distance.saturating_sub(1) as f64 / 24.0).min(1.0);
        let weight = u * u * (3.0 - 2.0 * u);
        (parabola, weight)
    };
    // Subtract the weighted mean to preserve the picture's average position
    // even after tapering the calibrated parabola at its boundaries.
    let mut weighted_sum = 0.0;
    let mut total_weight = 0.0;
    for x in picture.clone() {
        let (parabola, weight) = shape(x);
        weighted_sum += weight * parabola;
        total_weight += weight;
    }
    let mean = weighted_sum / total_weight;
    std::array::from_fn(|x| {
        if !picture.contains(&x) {
            return x as f32;
        }
        let (parabola, weight) = shape(x);
        (x as f64 + weight * (parabola - mean)) as f32
    })
});

/// Resample one line to `width` levels, appending to `out`. Use the supplied
/// source coordinates in decoder pixels, or an evenly spaced grid. Average
/// each bin when downsampling and interpolate linearly when upsampling.
fn resample_line(slice: &[f32], width: usize, positions: Option<&[f32]>, out: &mut Vec<f32>) {
    let n = slice.len();
    if n == 0 {
        out.extend(std::iter::repeat_n(0.0, width));
        return;
    }
    if n >= width {
        for x in 0..width {
            let a = x * n / width;
            let bin_len = (x + 1) * n / width - a;
            // Translate the stock averaging box, retaining its two partial
            // end samples. Rounding the phase to a bin boundary biases a
            // nominally centered curve by about half a source sample.
            let (start, fraction) = match positions {
                Some(grid) => {
                    let shift = (f64::from(grid[x]) - x as f64) * n as f64 / width as f64;
                    let position = (a as f64 + shift).clamp(0.0, (n - bin_len) as f64);
                    (position as usize, position.fract() as f32)
                }
                None => (a, 0.0),
            };
            let end = start + bin_len;
            let mut sum: f32 = slice[start..end].iter().sum();
            if fraction > 0.0 {
                sum += fraction * (slice[end] - slice[start]);
            }
            out.push(sum / bin_len as f32);
        }
    } else {
        // Upsample: linear interpolation.
        for x in 0..width {
            let position = positions.map_or(x as f32, |grid| grid[x]);
            let exact_idx = (position / (width as f32 - 1.0)) * (n as f32 - 1.0);
            let idx_floor = exact_idx.floor() as usize;
            let idx_ceil = (idx_floor + 1).min(n - 1);
            let fract = exact_idx - idx_floor as f32;
            out.push(slice[idx_floor] * (1.0 - fract) + slice[idx_ceil] * fract);
        }
    }
}

/// Map raw luminance levels to 8-bit pixels: linear stretch over `[lo, hi]`,
/// optional inversion, optional gamma. Shared by per-frame decoding (bounds
/// from the frame itself) and color-triplet compositing (bounds computed
/// jointly over the three planes).
pub fn normalize_levels(levels: &[f32], lo: f32, hi: f32, invert: bool, gamma: f32) -> Vec<u8> {
    let span = (hi - lo).max(1e-6);
    let inv_gamma = 1.0 / gamma;
    levels
        .iter()
        .map(|&level| {
            let mut v = ((level - lo) / span).clamp(0.0, 1.0);
            if invert {
                v = 1.0 - v;
            }
            if gamma != 1.0 {
                v = v.powf(inv_gamma);
            }
            (v * 255.0).round() as u8
        })
        .collect()
}

/// Robust lower/upper bounds of `values` at the given percentiles.
///
/// Non-finite values (NaN/Inf from corrupt float WAVs) are excluded so they
/// cannot poison the normalization span and silently black out the image.
pub fn percentile_bounds(values: &[f32], lo_pct: f64, hi_pct: f64) -> (f32, f32) {
    let mut finite: Vec<f32> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.is_empty() {
        return (0.0, 1.0);
    }
    let lo_idx = ((finite.len() as f64 - 1.0) * lo_pct) as usize;
    let hi_idx = (((finite.len() as f64 - 1.0) * hi_pct) as usize).max(lo_idx);
    // Two selections beat a full sort: select the high percentile first, then
    // the low one within the lower partition.
    let (lower, hi_val, _) = finite.select_nth_unstable_by(hi_idx, |a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let hi = *hi_val;
    let lo = if lo_idx == hi_idx {
        hi
    } else {
        let (_, lo_val, _) = lower.select_nth_unstable_by(lo_idx, |a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        *lo_val
    };
    (lo, hi)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::*;

    fn generate_test_signal(frequency: f32, duration_secs: f32, sample_rate: u32) -> Vec<f32> {
        let num_samples = (duration_secs * sample_rate as f32) as usize;
        (0..num_samples)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                (2.0 * PI * frequency * t).sin() * 0.5 // Half amplitude
            })
            .collect()
    }

    fn generate_noise(duration_secs: f32, sample_rate: u32) -> Vec<f32> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let num_samples = (duration_secs * sample_rate as f32) as usize;
        (0..num_samples)
            .map(|i| {
                // Simple deterministic pseudo-random noise
                let mut hasher = DefaultHasher::new();
                i.hash(&mut hasher);
                let hash = hasher.finish();
                ((hash % 1000) as f32 / 1000.0) * 0.1 - 0.05 // Small amplitude noise
            })
            .collect()
    }

    #[test]
    fn test_decoder_creation() {
        let _decoder = SstvDecoder::new();
        // Test that decoder can be created without panicking
    }

    #[test]
    fn test_default_params() {
        let params = DecoderParams::default();
        assert_eq!(params.line_duration_ms, 8.32);
        assert_eq!(params.gamma, 1.0);
        assert!(params.invert);
        assert_eq!(params.width, VOYAGER_SCAN_WIDTH);
        assert!(params.sync_lock);
        assert!(params.dc_restore);
        assert_eq!(params.mode, DecoderMode::Grayscale);
    }

    #[test]
    fn test_hann_window() {
        let window = SstvDecoder::hann_window(10);
        assert_eq!(window.len(), 10);

        // Standard symmetric Hann window (denominator = N-1)
        // Both endpoints should be exactly 0
        assert!((window[0] - 0.0).abs() < 1e-6, "First sample should be 0");
        assert!((window[9] - 0.0).abs() < 1e-6, "Last sample should be 0");
        // Peak is close to 1.0 (exactly 1.0 only when N is odd)
        let max_val = window.iter().fold(0.0f32, |max, &val| max.max(val));
        assert!(max_val > 0.95, "Peak should be close to 1.0, got {}", max_val);

        // Verify odd-length window has exact 1.0 peak at center
        let window_odd = SstvDecoder::hann_window(11);
        assert!(
            (window_odd[5] - 1.0).abs() < 1e-6,
            "Center of odd window should be exactly 1.0"
        );
    }

    #[test]
    fn test_sync_detection_positive() {
        let _decoder = SstvDecoder::new();
        let sample_rate = 44100;

        // Generate a signal with the target sync frequency
        let mut test_signal = generate_test_signal(TARGET_FREQ_HZ, 0.1, sample_rate);

        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(CHUNK_SIZE);
        let window = SstvDecoder::hann_window(CHUNK_SIZE);

        if test_signal.len() >= CHUNK_SIZE {
            test_signal.truncate(CHUNK_SIZE);

            let mut input_buffer = fft.make_input_vec();
            let mut spectrum_buffer = fft.make_output_vec();

            let detected = SstvDecoder::detect_tone_chunk(
                &test_signal,
                &*fft,
                &window,
                sample_rate as f32,
                &mut input_buffer,
                &mut spectrum_buffer,
            );
            assert!(detected, "Should detect sync tone at target frequency");
        }
    }

    #[test]
    fn test_sync_detection_negative() {
        let _decoder = SstvDecoder::new();
        let sample_rate = 44100;

        // Generate noise that shouldn't trigger sync detection
        let mut test_signal = generate_noise(0.1, sample_rate);

        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(CHUNK_SIZE);
        let window = SstvDecoder::hann_window(CHUNK_SIZE);

        if test_signal.len() >= CHUNK_SIZE {
            test_signal.truncate(CHUNK_SIZE);

            let mut input_buffer = fft.make_input_vec();
            let mut spectrum_buffer = fft.make_output_vec();

            let detected = SstvDecoder::detect_tone_chunk(
                &test_signal,
                &*fft,
                &window,
                sample_rate as f32,
                &mut input_buffer,
                &mut spectrum_buffer,
            );
            assert!(!detected, "Should not detect sync tone in noise");
        }
    }

    #[test]
    fn test_decode_empty_samples() {
        let decoder = SstvDecoder::new();
        let params = DecoderParams::default();
        let empty_samples = Vec::new();

        let result = decoder.decode(&empty_samples, &params, 44100);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            VoyagerError::Decoder(DecoderError::InsufficientSamples { .. })
        ));
    }

    #[test]
    fn test_decode_preserves_grayscale() {
        // A horizontal gradient must decode to a spread of gray levels, not a
        // binary collapse — the defining regression test for the old
        // threshold "decoder".
        let decoder = SstvDecoder::new();
        let params = DecoderParams {
            dc_restore: false, // synthetic encoder is direct-coupled
            invert: false,
            ..DecoderParams::default()
        };
        let sample_rate = 48_000;

        let width = params.effective_width();
        let n_lines = 24usize;
        let mut pixels = Vec::with_capacity(width * n_lines);
        for _ in 0..n_lines {
            for x in 0..width {
                pixels.push((x * 255 / (width - 1)) as u8);
            }
        }
        let audio = crate::test_fixtures::encode_image_to_audio(&pixels, width, sample_rate, params.line_duration_ms);

        let result = decoder.decode(&audio, &params, sample_rate).expect("Decode should succeed");

        assert!(!result.is_empty());
        assert_eq!(result.len() % width, 0);

        let distinct: std::collections::BTreeSet<u8> = result.iter().copied().collect();
        assert!(
            distinct.len() > 32,
            "gradient collapsed to {} distinct levels",
            distinct.len()
        );

        // Rows must be monotonically brighter left-to-right (sampled coarsely,
        // away from the sync-adjacent edges).
        let row = &result[..width];
        let quarter = row[width / 4];
        let mid = row[width / 2];
        let three_quarter = row[3 * width / 4];
        assert!(quarter < mid && mid < three_quarter, "{quarter} {mid} {three_quarter}");
    }

    #[test]
    fn test_decode_invert_flips_polarity() {
        let decoder = SstvDecoder::new();
        let sample_rate = 48_000;
        let width = VOYAGER_SCAN_WIDTH as usize;
        let mut pixels = vec![0u8; width * 8];
        for line in pixels.chunks_exact_mut(width) {
            for (x, p) in line.iter_mut().enumerate() {
                *p = (x * 255 / (width - 1)) as u8;
            }
        }
        let params = DecoderParams {
            dc_restore: false, // synthetic encoder is direct-coupled
            invert: false,
            ..DecoderParams::default()
        };
        let audio = crate::test_fixtures::encode_image_to_audio(&pixels, width, sample_rate, params.line_duration_ms);

        let normal = decoder.decode(&audio, &params, sample_rate).unwrap();
        let inverted = decoder
            .decode(&audio, &DecoderParams { invert: true, ..params }, sample_rate)
            .unwrap();

        assert_eq!(normal.len(), inverted.len());
        // Inversion: bright becomes dark, so the mid-row gradient flips direction
        let w = width;
        assert!(normal[w / 4] < normal[3 * w / 4]);
        assert!(inverted[w / 4] > inverted[3 * w / 4]);
    }

    #[test]
    fn test_decode_honors_non_default_width() {
        let decoder = SstvDecoder::new();
        let params = DecoderParams {
            line_duration_ms: 10.0,
            width: 100,
            ..Default::default()
        };

        let sample_rate = 44100;
        let samples_per_line = (params.line_duration_ms / 1000.0 * sample_rate as f32) as usize;
        let test_samples = vec![0.5; samples_per_line * 3]; // 3 lines worth

        let result = decoder
            .decode(&test_samples, &params, sample_rate)
            .expect("Decode should succeed");

        // 3 lines of exactly params.width pixels each
        assert_eq!(result.len(), 300);
        assert_eq!(result.len() % params.width as usize, 0);
    }

    #[test]
    fn test_decode_pseudo_color_rgb_packing() {
        let decoder = SstvDecoder::new();
        let params = DecoderParams {
            line_duration_ms: 1.0,
            mode: DecoderMode::PseudoColor,
            dc_restore: false, // 3-sample DC-coupled synthetic test
            invert: false,
            ..Default::default()
        };

        let sample_rate = 1000;
        let samples_per_line = (params.line_duration_ms / 1000.0 * sample_rate as f32).round() as usize;
        assert_eq!(samples_per_line, 1);

        // Three lines: R=high, G=low, B=high -> expect (255,0,255) for every pixel.
        let samples = vec![
            1.0, // R line
            0.0, // G line
            1.0, // B line
        ];

        let result = decoder
            .decode(&samples, &params, sample_rate)
            .expect("PseudoColor decode should succeed");

        assert_eq!(result.len(), params.effective_width() * 3);

        // All pixels should match the expected RGB triplet
        for &chunk in result.as_chunks::<3>().0 {
            assert_eq!(chunk, [255, 0, 255]);
        }
    }

    #[test]
    fn test_find_tone_regions() {
        let decoder = SstvDecoder::new();
        let sample_rate = 44100;

        // Create a signal with sync tone at the beginning
        let sync_signal = generate_test_signal(TARGET_FREQ_HZ, 0.2, sample_rate);
        let noise_signal = generate_noise(0.2, sample_rate);

        let mut combined_signal = Vec::new();
        combined_signal.extend(&sync_signal);
        combined_signal.extend(&noise_signal);
        combined_signal.extend(&sync_signal); // Another sync signal

        let positions = decoder.find_tone_regions(&combined_signal, sample_rate);

        // Should find at least one sync position
        assert!(!positions.is_empty());

        // First position should be near the beginning
        assert!(positions[0] < sync_signal.len());
    }

    #[test]
    fn test_find_next_tone_region() {
        let decoder = SstvDecoder::new();
        let sample_rate = 44100;

        // Create signal with sync at position 0 and later
        let sync_signal = generate_test_signal(TARGET_FREQ_HZ, 0.1, sample_rate);
        let noise_signal = generate_noise(0.2, sample_rate);

        let mut test_signal = Vec::new();
        test_signal.extend(&sync_signal);
        test_signal.extend(&noise_signal);
        test_signal.extend(&sync_signal);

        // Search from the middle of noise section
        let start_pos = sync_signal.len() + noise_signal.len() / 2;
        let next_sync = decoder.find_next_tone_region(&test_signal, start_pos, sample_rate);

        if let Some(pos) = next_sync {
            assert!(pos > start_pos);
        }
    }

    #[test]
    fn test_find_next_tone_region_none() {
        let decoder = SstvDecoder::new();
        let sample_rate = 44100;

        // Create signal with only noise (no sync)
        let noise_signal = generate_noise(0.5, sample_rate);

        let next_sync = decoder.find_next_tone_region(&noise_signal, 0, sample_rate);

        // Should return None if no sync found
        assert!(next_sync.is_none());
    }

    // ---- resample_line: append-to-out contract ----

    #[test]
    fn test_resample_line_empty_slice_pushes_zeros() {
        let mut out = Vec::new();
        resample_line(&[], 8, None, &mut out);
        assert_eq!(out, vec![0.0; 8]);
    }

    #[test]
    fn test_resample_line_downsample_constant_is_constant() {
        // n >= width: every output bin averages a constant slice to that constant.
        let slice = vec![0.5f32; 100];
        let mut out = Vec::new();
        resample_line(&slice, 10, None, &mut out);
        assert_eq!(out.len(), 10);
        for v in out {
            assert!((v - 0.5).abs() < 1e-6, "expected 0.5, got {v}");
        }
    }

    #[test]
    fn test_resample_line_downsample_ramp_bin_averages() {
        // 0..10 downsampled to width 5 averages adjacent pairs: (0+1)/2, (2+3)/2, ...
        let slice: Vec<f32> = (0..10).map(|i| i as f32).collect();
        let mut out = Vec::new();
        resample_line(&slice, 5, None, &mut out);
        assert_eq!(out, vec![0.5, 2.5, 4.5, 6.5, 8.5]);
    }

    #[test]
    fn test_resample_line_upsample_linear_interpolation() {
        // [0.0, 1.0] upsampled to width 5 is the evenly-spaced linear ramp.
        let mut out = Vec::new();
        resample_line(&[0.0, 1.0], 5, None, &mut out);
        assert_eq!(out.len(), 5);
        let expected = [0.0, 0.25, 0.5, 0.75, 1.0];
        for (got, want) in out.iter().zip(expected) {
            assert!((got - want).abs() < 1e-6, "got {got}, want {want}");
        }
    }

    #[test]
    fn test_resample_line_width_one_averages_whole_slice() {
        // width == 1 takes the downsample branch with b clamped to n.
        let slice = vec![0.25f32; 7];
        let mut out = Vec::new();
        resample_line(&slice, 1, None, &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn centered_timing_grid_preserves_average_picture_position_and_blanking() {
        let grid = &*CENTERED_TIMING_POSITIONS;
        assert!(grid.windows(2).all(|pair| pair[0] < pair[1]));
        let mean = (38..=383).map(|x| f64::from(grid[x]) - x as f64).sum::<f64>() / 346.0;
        assert!(mean.abs() < 1e-6, "mean picture displacement: {mean}");
        for x in (0..=39).chain(382..grid.len()) {
            assert_eq!(grid[x], x as f32, "edge or blanking column {x}");
        }
        assert!(grid[210] - 210.0 > 1.0);
        assert!(grid[62] - 62.0 < -1.0);
    }

    #[test]
    fn centered_timing_resamples_short_and_long_lines() {
        let grid = CENTERED_TIMING_POSITIONS.as_slice();
        let width = grid.len();
        let mut out = vec![-1.0];
        resample_line(&[], width, Some(grid), &mut out);
        assert_eq!(out.len(), width + 1);
        assert_eq!(out[0], -1.0);
        assert!(out[1..].iter().all(|&v| v == 0.0));

        let short: Vec<_> = (0..400).map(|x| x as f32).collect();
        out.clear();
        resample_line(&short, width, Some(grid), &mut out);
        assert_eq!(out.len(), width);
        assert_eq!((out[0], out[width - 1]), (0.0, 399.0));
        let mut regular = Vec::new();
        resample_line(&short, width, None, &mut regular);
        assert_eq!((out[38], out[383]), (regular[38], regular[383]));
        assert!((out[210] - regular[210]) > 1.0);

        // A linear ramp exposes each box's effective source coordinate,
        // including when the input length does not divide the decoder width.
        for n in [width, width + 1, 500, 812, 864, 865] {
            let long: Vec<_> = (0..n).map(|x| x as f32).collect();
            out.clear();
            regular.clear();
            resample_line(&long, width, Some(grid), &mut out);
            resample_line(&long, width, None, &mut regular);
            assert_eq!(out.len(), width);
            assert_eq!((out[38], out[383]), (regular[38], regular[383]));
            for x in 0..width {
                let shift = (grid[x] - x as f32) * n as f32 / width as f32;
                assert!(((out[x] - regular[x]) - shift).abs() < 0.0001, "line length {n}, column {x}");
            }
        }
    }

    #[test]
    fn centered_timing_changes_only_supported_restored_levels() {
        let decoder = SstvDecoder::new();
        let params = DecoderParams::default();
        let sample_rate = 48_000;
        let pixels: Vec<_> = (0..64)
            .flat_map(|y| (0..64).map(move |x| if (8..48).contains(&y) { (x * 4) as u8 } else { (x / 4) as u8 }))
            .collect();
        let audio = crate::test_fixtures::encode_image_to_audio(&pixels, 64, sample_rate, params.line_duration_ms);
        let decode =
            |audio: &[f32], params: &DecoderParams| decoder.decode_levels_with_metadata(&[], audio, params, sample_rate).unwrap();
        let opt_in = |params| DecoderParams {
            centered_timing: true,
            ..params
        };

        assert!(!params.centered_timing);
        assert!(params.supports_centered_timing(sample_rate));
        assert!(!params.supports_centered_timing(96_000));
        let baseline = decode(&audio, &params);
        let centered = decode(&audio, &opt_in(params));
        assert!(baseline.sync_locked && centered.sync_locked);
        assert!(baseline.picture_rows.is_some());
        assert_eq!(baseline.picture_rows, centered.picture_rows);
        assert_ne!(baseline.levels, centered.levels);

        for unsupported in [
            DecoderParams {
                dc_restore: false,
                ..params
            },
            DecoderParams {
                sync_lock: false,
                ..params
            },
            DecoderParams {
                mode: DecoderMode::PseudoColor,
                ..params
            },
            DecoderParams { width: 400, ..params },
        ] {
            assert!(!unsupported.supports_centered_timing(sample_rate));
            assert_eq!(
                decode(&audio, &unsupported).levels,
                decode(&audio, &opt_in(unsupported)).levels
            );
        }

        let unsynced: Vec<_> = (0..2_000).map(|x| x as f32 / 2_000.0).collect();
        let centered = decode(&unsynced, &opt_in(params));
        assert!(!centered.sync_locked);
        assert_eq!(decode(&unsynced, &params).levels, centered.levels);
    }

    #[test]
    fn restoration_trials_apply_only_to_supported_alternating_scans() {
        const LINES: usize = 128;
        let decoder = SstvDecoder::new();
        let params = DecoderParams::default();
        let sample_rate = 48_000;
        // Quiet leader on both sides of the picture keeps its rows a strict
        // subset of the sync-locked run.
        let pixels: Vec<_> = (0..LINES)
            .flat_map(|y| {
                (0..64).map(move |x| {
                    if (12..92).contains(&y) {
                        ((x * 4 + y * 7) % 256) as u8
                    } else {
                        ((x + y) % 2) as u8
                    }
                })
            })
            .collect();
        let plain = crate::test_fixtures::encode_image_to_audio(&pixels, 64, sample_rate, params.line_duration_ms);
        // The remaster widens every other sync pulse.
        let mut audio = plain.clone();
        let period = f64::from(params.line_duration_ms) / 1000.0 * f64::from(sample_rate);
        for line in (1..LINES).step_by(2) {
            let start = (line as f64 * period).round() as usize;
            audio[start - 12..start].fill(1.0);
        }
        let decode =
            |audio: &[f32], params: &DecoderParams| decoder.decode_levels_with_metadata(&[], audio, params, sample_rate).unwrap();

        let off = decode(&audio, &params);
        let picture = off.picture_rows.clone().expect("picture rows");
        assert!(off.sync_locked && picture.start > 0 && picture.end < off.levels.len() / params.effective_width());
        for trial in [
            RestorationTrial::Timing,
            RestorationTrial::Brightness,
            RestorationTrial::Trails,
        ] {
            let on = DecoderParams {
                restoration_trial: trial,
                ..params
            };
            let decoded = decode(&audio, &on);
            assert_eq!(decoded.picture_rows, off.picture_rows);
            assert_eq!(decoded.levels.len(), off.levels.len());
            assert_ne!(decoded.levels, off.levels, "{trial:?} left the scan unchanged");
            // Callers that skip the metadata decode the same picture.
            assert_eq!(decoder.decode_levels(&audio, &on, sample_rate).unwrap(), decoded.levels);

            // Equal pulses give no parity to calibrate against.
            assert_eq!(decode(&plain, &on).levels, decode(&plain, &params).levels);
            for unsupported in [
                DecoderParams {
                    dc_restore: false,
                    ..params
                },
                DecoderParams {
                    mode: DecoderMode::PseudoColor,
                    ..params
                },
                DecoderParams { width: 400, ..params },
            ] {
                let requested = DecoderParams {
                    restoration_trial: trial,
                    ..unsupported
                };
                assert_eq!(decode(&audio, &requested).levels, decode(&audio, &unsupported).levels);
            }
        }
    }

    // One sync-locked run of calibrated 48 kHz lines, then three silent line
    // periods. Rows in `picture` carry video and the rest are leader.
    fn push_scan_run(audio: &mut Vec<f32>, rows: usize, picture: Range<usize>, seed: usize) {
        const PERIOD: usize = 400;
        for row in 0..rows {
            let parity = (row % 2) as f32;
            let mut line = [0.0; PERIOD];
            line[..8].fill(1.0);
            line[8..12].fill(-0.8);
            // Alternating pulse and porch with the calibrated decay ratio.
            line[8 + 11..8 + 19].fill(0.06 * parity);
            line[8 + 380..8 + 392].fill(0.20 * parity);
            for (x, v) in line[45..355].iter_mut().enumerate() {
                let contrast = if picture.contains(&row) { 0.2 } else { 0.0001 };
                *v = contrast * ((x + 3 * row + seed) % 101) as f32 / 100.0;
            }
            audio.extend(line);
        }
        audio.extend([0.0; 3 * PERIOD]);
    }

    fn decode_batch_trial(audio: &[f32], restoration_trial: RestorationTrial) -> DecodedLevels {
        let params = DecoderParams {
            restoration_trial,
            ..DecoderParams::default()
        };
        SstvDecoder::new().decode_batch_levels(audio, &params, 48_000).unwrap()
    }

    fn video_differs(a: &DecodedLevels, b: &DecodedLevels, row: usize) -> bool {
        let width = VOYAGER_SCAN_WIDTH as usize;
        let video = row * width + 40..row * width + 384;
        a.levels[video.clone()] != b.levels[video]
    }

    #[test]
    fn batch_fits_trails_to_both_pictures_across_a_gap() {
        const ROWS: usize = 256;
        let mut audio = Vec::new();
        for frame in 0..2 {
            push_scan_run(&mut audio, ROWS, 10..ROWS - 10, frame);
        }
        let baseline = decode_batch_trial(&audio, RestorationTrial::Brightness);
        let trails = decode_batch_trial(&audio, RestorationTrial::Trails);
        assert!(trails.sync_locked && trails.picture_rows.is_none());
        assert_eq!(baseline.levels.len(), trails.levels.len());
        for row in [ROWS / 2, ROWS + ROWS / 2] {
            assert!(video_differs(&baseline, &trails, row), "row {row}");
        }
    }

    #[test]
    fn batch_fits_trails_to_a_single_picture_beside_long_leaders() {
        const ROWS: usize = 256;
        let mut audio = Vec::new();
        push_scan_run(&mut audio, ROWS, 10..ROWS - 10, 0);
        // Leader runs too short to be frames. They outnumber the picture's
        // rows 4:1, so one picture range measured over the whole file is rejected.
        for _ in 0..6 {
            push_scan_run(&mut audio, 180, 0..0, 0);
        }
        let baseline = decode_batch_trial(&audio, RestorationTrial::Brightness);
        let trails = decode_batch_trial(&audio, RestorationTrial::Trails);
        assert_eq!(baseline.levels.len(), trails.levels.len());
        assert!(video_differs(&baseline, &trails, ROWS / 2));
    }

    // ---- percentile_bounds: robustness to non-finite values ----

    #[test]
    fn test_percentile_bounds_basic() {
        let values: Vec<f32> = (0..=100).map(|i| i as f32).collect();
        let (lo, hi) = percentile_bounds(&values, 0.01, 0.99);
        // len 101 => lo_idx = 100*0.01 = 1, hi_idx = 100*0.99 = 99.
        assert_eq!(lo, 1.0);
        assert_eq!(hi, 99.0);
    }

    #[test]
    fn test_percentile_bounds_lo_eq_hi_returns_same() {
        let (lo, hi) = percentile_bounds(&[5.0], 0.0, 1.0);
        assert_eq!(lo, 5.0);
        assert_eq!(hi, 5.0);
    }

    #[test]
    fn test_percentile_bounds_excludes_non_finite() {
        let values = [1.0, f32::NAN, 2.0, f32::INFINITY, 3.0, f32::NEG_INFINITY];
        let (lo, hi) = percentile_bounds(&values, 0.0, 1.0);
        // Only {1,2,3} participate; bounds must be drawn from them, never NaN/Inf.
        assert!(lo.is_finite() && hi.is_finite());
        assert_eq!(lo, 1.0);
        assert_eq!(hi, 3.0);
    }

    #[test]
    fn test_percentile_bounds_all_non_finite_fallback() {
        let values = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        assert_eq!(percentile_bounds(&values, 0.01, 0.99), (0.0, 1.0));
    }

    // ---- segment_lines: sync-locked vs fixed-period fallback ----

    #[test]
    fn test_segment_lines_sync_locked() {
        let decoder = SstvDecoder::new();
        let params = DecoderParams::default(); // sync_lock = true, line_duration_ms = 8.32
        let sample_rate = 48_000;
        let width = 64usize;
        let n_lines = 12usize;
        // A simple gradient image, encoded with real per-line sync spikes.
        let mut pixels = Vec::with_capacity(width * n_lines);
        for _ in 0..n_lines {
            for x in 0..width {
                pixels.push((x * 255 / (width - 1)) as u8);
            }
        }
        let audio = crate::test_fixtures::encode_image_to_audio(&pixels, width, sample_rate, params.line_duration_ms);
        let samples_per_line = (params.line_duration_ms / 1000.0 * sample_rate as f32).round() as usize;

        let (ranges, _) = decoder.segment_lines(&audio, &params, sample_rate, samples_per_line, 1000);
        let frame = decoder.decode_frame(&audio, &params, sample_rate).unwrap();
        assert!(frame.sync_locked);

        // The sync-locked path must engage (>= 4 detected line syncs) and yield a
        // line per detected interval, near the nominal cadence.
        assert!(
            ranges.len() >= 4,
            "expected sync-locked segmentation, got {} ranges",
            ranges.len()
        );
        for r in &ranges {
            let len = r.end - r.start;
            let drift = (len as f32 - samples_per_line as f32).abs() / samples_per_line as f32;
            assert!(drift < 0.3, "line length {len} drifts too far from {samples_per_line}");
        }
        // Prove the sync-locked branch actually engaged rather than silently
        // falling through to fixed-period slicing: the fixed-period path emits
        // ranges all exactly `samples_per_line` wide, whereas sync-locked
        // follows the encoded (drifting) cadence, so some ranges differ.
        let all_nominal = ranges.iter().all(|r| r.end - r.start == samples_per_line);
        assert!(
            !all_nominal,
            "segmentation matches fixed-period fallback exactly; sync lock did not engage"
        );
    }

    #[test]
    fn test_segment_lines_falls_back_to_fixed_period() {
        let decoder = SstvDecoder::new();
        let params = DecoderParams::default(); // sync_lock = true
        let sample_rate = 48_000;
        let samples_per_line = 400usize;
        // A flat signal has no sync structure, so sync lock finds no cadence and
        // the decoder falls back to evenly-spaced fixed-period slicing.
        let samples = vec![0.5f32; samples_per_line * 5];

        let (ranges, _) = decoder.segment_lines(&samples, &params, sample_rate, samples_per_line, 1000);
        let frame = decoder.decode_frame(&samples, &params, sample_rate).unwrap();
        assert!(!frame.sync_locked);
        assert_eq!(frame.picture_rows, None);

        assert_eq!(ranges.len(), 5);
        for (i, r) in ranges.iter().enumerate() {
            assert_eq!(r.start, i * samples_per_line);
            assert_eq!(r.end - r.start, samples_per_line);
        }
    }

    #[test]
    fn test_segment_lines_honors_max_lines() {
        let decoder = SstvDecoder::new();
        // Drive the fixed-period path explicitly so the cap is tested
        // independent of sync-detector behavior.
        let params = DecoderParams {
            sync_lock: false,
            ..DecoderParams::default()
        };
        let sample_rate = 48_000;
        let samples_per_line = 400usize;
        let samples = vec![0.5f32; samples_per_line * 10];

        let (ranges, _) = decoder.segment_lines(&samples, &params, sample_rate, samples_per_line, 3);
        assert_eq!(ranges.len(), 3);
    }

    #[test]
    fn test_blanking_reference_removes_offsets_without_erasing_picture_contrast() {
        const LINE: usize = 400;
        let mut samples = Vec::new();
        let offsets = [0.1, 0.1, 0.1, 0.1, 0.3, 0.3, 0.3, 0.3, 0.3];
        for (i, offset) in offsets.into_iter().enumerate() {
            let mut line = [offset; LINE];
            line[40..].fill(offset + 0.25);
            if i == 6 {
                line[16..28].fill(10.0); // One bad porch must not shift its entire scan.
            }
            samples.extend(line);
        }
        let ranges: Vec<_> = (0..offsets.len()).map(|i| i * LINE..(i + 1) * LINE).collect();

        reference_to_blanking(&mut samples, &ranges, 0);

        for line in samples.as_chunks::<LINE>().0 {
            assert!((line[225] - 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn alternating_sync_correction_preserves_picture_detail_across_a_sync_gap() {
        const WIDTH: usize = 100;
        const HEIGHT: usize = 160;
        let mut raw = vec![0.0; (HEIGHT + 1) * WIDTH];
        let mut levels = Vec::with_capacity(WIDTH * HEIGHT);
        let mut lines = Vec::new();
        let mut expected = Vec::new();
        for y in 0..HEIGHT {
            // One missing trace reverses parity in the decoded line order.
            let recorded_y = y + usize::from(y >= HEIGHT / 2);
            let start = recorded_y * WIDTH;
            lines.push(start..start + WIDTH);
            let sign = if recorded_y.is_multiple_of(2) { 1.0 } else { -1.0 };
            if sign > 0.0 {
                raw[start + 96..start + 98].fill(0.1);
                raw[start + 3] = 0.034;
            }
            for x in 0..WIDTH {
                let detail = if x.is_multiple_of(3) { 0.2 } else { 0.0 };
                let picture = if (9..89).contains(&x) {
                    y as f32 * 0.001 + detail
                } else {
                    0.0
                };
                expected.push(picture);
                levels.push(picture + sign * (0.05 - x as f32 * 0.001));
            }
        }

        // Without alternating raw sync pulses, alternate-line content is left alone.
        let mut no_alternating_sync = levels.clone();
        suppress_scan_residue(
            &vec![0.0; raw.len()],
            &lines,
            &mut no_alternating_sync,
            WIDTH,
            RestorationTrial::Off,
            None,
            false,
        );
        assert_eq!(no_alternating_sync, levels);

        suppress_scan_residue(&raw, &lines, &mut levels, WIDTH, RestorationTrial::Off, None, false);
        for (line, expected) in levels.as_chunks::<WIDTH>().0.iter().zip(expected.as_chunks::<WIDTH>().0) {
            for (&actual, &expected) in line[9..89].iter().zip(&expected[9..89]) {
                assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
            }
        }
    }

    #[test]
    fn blanking_drift_removes_excess_slope_and_preserves_common_shading() {
        const WIDTH: usize = 432;
        let mut levels = Vec::new();
        let mut original = Vec::new();
        for slope in [0.02, 0.02, 0.02, 0.0, 0.0, 0.0, -0.02, -0.02, -0.02] {
            for x in 0..WIDTH {
                let position = x as f32 / WIDTH as f32;
                let picture = 0.4 * position + if x.is_multiple_of(2) { 0.05 } else { 0.0 };
                original.push(picture);
                levels.push(picture + slope * ((position - 0.055) / (0.933 - 0.055)).clamp(0.0, 1.0));
            }
        }
        subtract_blanking_drift(&mut levels, WIDTH, None);
        for (actual, expected) in levels.as_chunks::<WIDTH>().0.iter().zip(original.as_chunks::<WIDTH>().0) {
            for (&got, &want) in actual[40..384].iter().zip(&expected[40..384]) {
                assert!((got - want).abs() < 1e-4, "{got} != {want}");
            }
        }
    }

    #[test]
    fn sync_decay_detection_distinguishes_recording_passes() {
        const PERIOD: usize = 400;
        let lines: Vec<_> = (0..80).map(|line| line * PERIOD..(line + 1) * PERIOD).collect();
        let waveform = |decay: f32| {
            let mut out = vec![0.0; lines.len() * PERIOD];
            for line in lines.iter().step_by(2) {
                out[line.start + PERIOD * 960 / 1000..line.start + PERIOD * 980 / 1000].fill(0.1);
                out[line.start + PERIOD * 30 / 1000..line.start + PERIOD * 43 / 1000].fill(0.034);
                out[line.start + PERIOD * 57 / 1000..line.start + PERIOD * 69 / 1000].fill(0.034 * decay);
            }
            out
        };
        assert!(has_fast_sync_decay(&waveform(0.75), &lines));
        assert!(!has_fast_sync_decay(&waveform(0.86), &lines));
        assert!(!has_fast_sync_decay(&waveform(0.75), &lines[..32]));
    }

    #[test]
    fn fast_decay_restoration_lifts_the_lows_and_passes_the_video_band() {
        let sr = 48_000u32;
        // Gain of the inverse on a tone, measured after its start-up settles.
        let gain = |hz: f32, fast_sync_decay: bool| {
            let tone: Vec<f32> = (0..sr).map(|i| (2.0 * PI * hz * i as f32 / sr as f32).sin()).collect();
            let restored = restore_dc_with_repeated_warmup(&[], 0, &tone, sr, BLANKING_LEAK_HZ, fast_sync_decay);
            let rms = |signal: &[f32]| (signal.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / signal.len() as f64).sqrt();
            let settled = tone.len() / 2;
            rms(&restored[settled..]) / rms(&tone[settled..])
        };

        // The faster pass droops further, so its inverse lifts the lows more.
        assert!(gain(60.0, true) > 1.5 * gain(60.0, false));
        // Picture detail well above both corners comes through unchanged.
        for fast_sync_decay in [false, true] {
            let high = gain(8_000.0, fast_sync_decay);
            assert!((high - 1.0).abs() < 0.02, "8 kHz gain {high} (fast decay: {fast_sync_decay})");
        }
    }

    #[test]
    fn test_restore_dc_flattens_ac_coupled_square_wave() {
        // Pass a periodic 120 Hz Voyager-like sync+black waveform through a
        // 2nd-order 100 Hz Butterworth high-pass filter, then verify
        // `restore_dc` flattens the resulting droop inside the black region.
        let sr = 48_000u32;
        let period = 400usize;
        let n_lines = 40usize;
        let mut original = Vec::with_capacity(period * n_lines);
        for _ in 0..n_lines {
            for i in 0..period {
                // 40-sample sync plateau (+0.12), 360-sample constant black (-0.02)
                original.push(if i < 40 { 0.12f32 } else { -0.02f32 });
            }
        }

        // Forward 2nd-order Butterworth HPF at DC_RESTORE_CUTOFF_HZ.
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let k = 2.0 * sr as f64;
        let w0 = std::f64::consts::TAU * DC_RESTORE_CUTOFF_HZ;
        let a0 = k * k + k * w0 / q + w0 * w0;
        let b0 = (k * k) / a0;
        let b1 = (-2.0 * k * k) / a0;
        let b2 = (k * k) / a0;
        let a1 = (2.0 * w0 * w0 - 2.0 * k * k) / a0;
        let a2 = (k * k - k * w0 / q + w0 * w0) / a0;
        let mut ac_coupled = Vec::with_capacity(original.len());
        let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for &s in &original {
            let x0 = f64::from(s);
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            ac_coupled.push(y0 as f32);
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
        }

        let restored = restore_dc(&ac_coupled, sr);
        assert_eq!(restored.len(), ac_coupled.len());

        // Compare flatness across the steady-state black plateau of the last line.
        let base = (n_lines - 1) * period;
        let span = |buf: &[f32]| {
            let slice = &buf[base + 48..base + 380];
            let min = slice.iter().copied().fold(f32::INFINITY, f32::min);
            let max = slice.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            max - min
        };
        let droop_before = span(&ac_coupled);
        let droop_after = span(&restored);
        assert!(droop_before > 0.08, "setup: expected strong AC droop, got {droop_before}");
        // The stabilized inverse leaves a small residual slope on a 120 Hz
        // pulse while cutting most of the peak-to-peak droop.
        assert!(
            droop_after < droop_before * 0.3,
            "DC restoration did not flatten droop: before={droop_before:.4} after={droop_after:.4}"
        );
    }

    #[test]
    fn test_restore_dc_edge_cases() {
        assert!(restore_dc(&[], 48_000).is_empty());
        // Sample rate too low for the 100 Hz filter passes through unchanged.
        let low = vec![0.1, 0.2, 0.3];
        assert_eq!(restore_dc(&low, 150), low);
        // Constant ADC bias is removed without blowing up.
        let biased = vec![0.5f32; 2000];
        let out = restore_dc(&biased, 48_000);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() < 1e-5));
        // Non-finite samples do not poison the filter recursion.
        let mut with_nan = vec![0.0f32; 100];
        with_nan[10] = f32::NAN;
        with_nan[20] = f32::INFINITY;
        let out = restore_dc(&with_nan, 48_000);
        assert!(out.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn test_restore_dc_with_preroll_matches_continuous_steady_state() {
        // A slice taken mid-way through a periodic AC-coupled waveform must
        // match the continuous full-buffer restore from sample 0 when warmed
        // with DC_RESTORE_PREROLL_SECS of preceding audio.
        let sr = 48_000u32;
        let period = 400usize;
        let n_lines = 65usize;
        let mut sig = Vec::with_capacity(period * n_lines);
        for _ in 0..n_lines {
            for i in 0..period {
                sig.push(if i < 40 { 0.10f32 } else { -0.0111f32 });
            }
        }
        let full = restore_dc(&sig, sr);
        let split = 50 * period;
        let preroll_len = (sr as f64 * DC_RESTORE_PREROLL_SECS) as usize;
        let windowed = restore_dc_with_preroll(&sig[split - preroll_len..split], &sig[split..], sr);
        let max_err = windowed
            .iter()
            .zip(&full[split..])
            .take(period * 4)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_err < 1e-3,
            "preroll-warmed window diverged from continuous steady state: max_err={max_err}"
        );
    }

    #[test]
    fn test_short_preroll_decodes_like_a_standalone_slice() {
        // A window that opens a few samples into the buffer has too little
        // pre-roll to settle the filter. Run from it alone, the filter starts
        // almost from rest and the opening lines keep their droop, so such a
        // window must warm up on its first two lines as a standalone slice
        // does.
        let decoder = SstvDecoder::new();
        let params = DecoderParams::default();
        let sample_rate = 48_000;
        let width = 64usize;
        let pixels: Vec<u8> = (0..width * 40).map(|i| ((i * 37) % 256) as u8).collect();
        let audio = crate::test_fixtures::encode_image_to_audio(&pixels, width, sample_rate, params.line_duration_ms);

        let split = 40;
        let standalone = decoder.decode_levels(&audio[split..], &params, sample_rate).unwrap();
        let short = decoder
            .decode_levels_with_preroll(&audio[..split], &audio[split..], &params, sample_rate)
            .unwrap();
        assert!(short == standalone, "a 40-sample pre-roll replaced the two-line warm-up");
    }

    // Property-based tests using proptest
    #[cfg(test)]
    #[test]
    fn subtract_alternating_profile_ignores_nan_correlation() {
        let width = 64;
        let height = 80;
        let mut levels = vec![0.25f32; width * height];
        for y in 0..height {
            let parity = if y % 2 == 0 { 0.1 } else { -0.1 };
            levels[y * width + 11] = 0.25 + parity;
            levels[y * width + 13] = 0.25 + parity;
            // Fill column 12 with NaN so its per-half median is NaN (making `cross` NaN).
            levels[y * width + 12] = f32::NAN;
        }
        let before = levels.clone();
        subtract_alternating_profile(&mut levels, width);
        for (a, b) in levels.iter().zip(&before) {
            if b.is_nan() {
                assert!(a.is_nan());
            } else {
                assert!(a.is_finite(), "NaN correlation must not poison finite neighboring columns");
                assert_eq!(a, b, "NaN correlation must leave finite samples unchanged");
            }
        }
    }

    #[test]
    fn has_fast_sync_decay_ignores_longer_non_alternating_run() {
        let period = 400usize;
        let mut raw = Vec::new();
        let mut lines = Vec::new();

        // First: a long 120-line non-alternating run (identical sync pulses).
        for _ in 0..120 {
            let start = raw.len();
            for x in 0..period {
                raw.push(if x >= 384 { 0.8 } else { 0.0 });
            }
            lines.push(start..raw.len());
        }
        // Gap to break contiguity between runs.
        raw.extend(std::iter::repeat_n(0.0, period * 4));

        // Second: a shorter 70-line alternating fast-decay run (late/early = 0.80, early/pulse = 0.35).
        for row in 0..70 {
            let start = raw.len();
            let sign = if row % 2 == 0 { 1.0f32 } else { -1.0f32 };
            for x in 0..period {
                let val = if (12..18).contains(&x) {
                    sign * 0.35 // early porch (30..43 per mille)
                } else if (22..28).contains(&x) {
                    sign * 0.28 // late porch (57..69 per mille) -> 0.28/0.35 = 0.80
                } else if (384..392).contains(&x) {
                    sign * 1.0 // sync pulse (960..980 per mille) -> 0.35/1.0 = 0.35
                } else {
                    0.0
                };
                raw.push(val);
            }
            lines.push(start..raw.len());
        }

        assert!(
            has_fast_sync_decay(&raw, &lines),
            "longer non-alternating run must not mask a valid fast-decay alternating run"
        );
    }

    #[test]
    fn batch_trial_keeps_line_cap_without_alternating_syncs() {
        let sample_rate = 48_000u32;
        let period = 400usize;
        let line_count = PREVIEW_MAX_LINES + 600;
        let mut one_line = vec![0.0f32; period];
        for sample in &mut one_line[0..12] {
            *sample = 0.9;
        }
        for sample in &mut one_line[12..20] {
            *sample = -0.7;
        }
        let mut samples = Vec::with_capacity(period * line_count);
        for _ in 0..line_count {
            samples.extend_from_slice(&one_line);
        }
        let params = DecoderParams {
            mode: DecoderMode::Grayscale,
            dc_restore: true,
            sync_lock: true,
            restoration_trial: RestorationTrial::Timing,
            ..DecoderParams::default()
        };
        let decoded = SstvDecoder::new()
            .decode_batch_levels(&samples, &params, sample_rate)
            .expect("equal-pulse batch decodes");
        let rows = decoded.levels.len() / params.effective_width();
        assert_eq!(
            rows, PREVIEW_MAX_LINES,
            "recording without alternating sync pulses must keep the 16,384-line cap"
        );
    }

    mod proptests {
        use proptest::prelude::*;

        use super::*;

        /// Generate valid decoder parameters for property testing
        fn valid_decoder_params() -> impl Strategy<Value = DecoderParams> {
            (1.0f32..=100.0, 0.2f32..=3.0, any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
                |(line_duration_ms, gamma, invert, sync_lock, dc_restore)| DecoderParams {
                    line_duration_ms,
                    gamma,
                    invert,
                    sync_lock,
                    dc_restore,
                    mode: DecoderMode::Grayscale,
                    ..Default::default()
                },
            )
        }

        /// Generate valid sample rates for property testing
        fn valid_sample_rate() -> impl Strategy<Value = u32> {
            prop::sample::select(vec![8000, 11025, 16000, 22050, 44100, 48000, 96000])
        }

        /// Generate random audio samples in valid range
        fn random_samples(min_samples: usize, max_samples: usize) -> impl Strategy<Value = Vec<f32>> {
            prop::collection::vec(-1.0f32..=1.0f32, min_samples..=max_samples)
        }

        proptest! {
            /// Property: Decoder never panics with valid inputs
            #[test]
            fn prop_decode_never_panics(
                samples in random_samples(1000, 100_000),
                params in valid_decoder_params(),
                sample_rate in valid_sample_rate()
            ) {
                let decoder = SstvDecoder::new();
                let _ = decoder.decode(&samples, &params, sample_rate);
                // Test passes if no panic occurs
            }

            /// Property: Decoded output contains complete scan lines.
            #[test]
            fn prop_decode_output_has_complete_scan_lines(
                samples in random_samples(1000, 50_000),
                params in valid_decoder_params(),
                sample_rate in valid_sample_rate()
            ) {
                let decoder = SstvDecoder::new();
                if let Ok(pixels) = decoder.decode(&samples, &params, sample_rate) {
                    prop_assert_eq!(pixels.len() % params.effective_width(), 0);
                }
            }

            /// Property: Decoder is deterministic (same input always produces same output)
            #[test]
            fn prop_decode_is_deterministic(
                samples in random_samples(1000, 20_000),
                params in valid_decoder_params(),
                sample_rate in valid_sample_rate()
            ) {
                let decoder = SstvDecoder::new();

                let result1 = decoder.decode(&samples, &params, sample_rate);
                let result2 = decoder.decode(&samples, &params, sample_rate);

                // Both should succeed or both should fail
                prop_assert_eq!(result1.is_ok(), result2.is_ok());

                // If successful, outputs should be identical
                if let (Ok(pixels1), Ok(pixels2)) = (result1, result2) {
                    prop_assert_eq!(pixels1, pixels2);
                }
            }

            /// Property: Invalid line duration returns error
            #[test]
            fn prop_invalid_line_duration_errors(
                samples in random_samples(1000, 10_000),
                invalid_duration in prop::num::f32::ANY.prop_filter(
                    "Not in valid range",
                    |&d| {
                        let valid_range = 1.0f32..=100.0;
                        !valid_range.contains(&d) || d.is_nan()
                    }
                ),
                sample_rate in valid_sample_rate()
            ) {
                let decoder = SstvDecoder::new();
                let params = DecoderParams {
                    line_duration_ms: invalid_duration,
                    mode: DecoderMode::Grayscale,
                    ..Default::default()
                };

                let result = decoder.decode(&samples, &params, sample_rate);
                prop_assert!(result.is_err());
            }

            /// Property: Invalid gamma returns error
            #[test]
            fn prop_invalid_gamma_errors(
                samples in random_samples(1000, 10_000),
                invalid_gamma in prop::num::f32::ANY.prop_filter(
                    "Not in valid range",
                    |&g| {
                        let valid_range = 0.1f32..=10.0;
                        !valid_range.contains(&g) || g.is_nan()
                    }
                ),
                sample_rate in valid_sample_rate()
            ) {
                let decoder = SstvDecoder::new();
                let params = DecoderParams {
                    line_duration_ms: 10.0,
                    gamma: invalid_gamma,
                    mode: DecoderMode::Grayscale,
                    ..Default::default()
                };

                let result = decoder.decode(&samples, &params, sample_rate);
                prop_assert!(result.is_err());
            }

            /// Property: Output size grows with more input samples.
            /// Holds for fixed-period slicing only — under sync lock, appending
            /// silence legitimately changes the detection threshold and thus
            /// which peaks qualify as line syncs.
            #[test]
            fn prop_output_grows_with_input(
                base_samples in random_samples(5000, 10_000),
                params_any in valid_decoder_params(),
                sample_rate in valid_sample_rate()
            ) {
                let params = DecoderParams { sync_lock: false, ..params_any };
                let decoder = SstvDecoder::new();

                // Decode with base samples
                let result1 = decoder.decode(&base_samples, &params, sample_rate);

                // Extend samples and decode again
                let mut extended_samples = base_samples.clone();
                extended_samples.extend(vec![0.0; 10_000]);
                let result2 = decoder.decode(&extended_samples, &params, sample_rate);

                // Both should succeed
                if let (Ok(pixels1), Ok(pixels2)) = (result1, result2) {
                    // Extended should have more or equal pixels
                    prop_assert!(pixels2.len() >= pixels1.len());
                }
            }
        }
    }
}
