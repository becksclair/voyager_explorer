//! Image-boundary segmentation: split a continuous record region into
//! per-image sample ranges using breaks in the scan-line sync cadence.
//!
//! Within an image the sync intervals are rock-steady at the line period
//! (~8.32 ms). Between images the cadence breaks: syncs disappear for a few
//! line periods or land at irregular spacing. A break is declared wherever an
//! inter-sync interval exceeds `gap_factor` times the median interval; runs
//! of consecutive in-cadence lines between breaks become image candidates,
//! and runs shorter than `min_lines` (boundary junk, leaders) are dropped.
//! Cleanup can restore a discarded fragment or move an estimated division
//! between fused images when the wider audio confirms a complete picture.

use super::classify::{classify_segments, ClassifyParams, SegmentLabel};
use super::picture::{find_picture_on_syncs, MIN_WHOLE_PICTURE_ROWS, TRAILING_LEADER_ROWS};
use super::sync::{detect_line_syncs, interval_summary, track_line_syncs, SyncParams};
use std::ops::Range;

#[derive(Debug, Clone)]
pub struct SegmentImagesParams {
    pub sync: SyncParams,
    /// An interval larger than this multiple of the median interval marks a
    /// cadence break. Must clear within-image detector glitches (mistimed
    /// peaks stay under ~1.25x) while catching real inter-image gaps (2-4
    /// line periods).
    pub gap_factor: f32,
    /// Minimum scan lines for a run to count as an image candidate.
    pub min_lines: usize,
    /// Nominal lines per image; used only for the reported confidence.
    /// The 48 kHz remaster runs ~550-750 lines per catalog slot.
    pub expected_lines: usize,
    /// Drop runs whose audio classifies mostly as steady tone. The record's
    /// lead-in calibration tone is line-periodic enough to sync-lock, so
    /// cadence alone cannot reject it.
    pub filter_tones: bool,
    /// Repair false splits and fused runs against the median run length
    /// (needs at least [`MIN_RUNS_FOR_CLEANUP`] runs to establish it): two
    /// adjacent short runs whose combined span fits one slot are merged; a
    /// run spanning k slots is split at its weakest cadence points. A cut
    /// through a picture can be moved when nearby audio completes it.
    pub cleanup: bool,
    /// Maximum silence between two runs for them to be merge candidates,
    /// in seconds.
    pub merge_gap_secs: f32,
}

/// Minimum number of runs before the median run length is trusted for
/// merge/split cleanup.
pub const MIN_RUNS_FOR_CLEANUP: usize = 5;

impl Default for SegmentImagesParams {
    fn default() -> Self {
        Self {
            sync: SyncParams::default(),
            gap_factor: 1.5,
            min_lines: 200,
            expected_lines: 600,
            filter_tones: true,
            cleanup: true,
            merge_gap_secs: 1.0,
        }
    }
}

/// One detected image region. Sample indices are relative to the analyzed
/// buffer; seconds are derived from them at the analysis sample rate.
#[derive(Debug, Clone)]
pub struct ImageBounds {
    pub start_sample: usize,
    /// Exclusive end: one median line period past the final sync, clamped to
    /// the buffer, so the last scan line is included. A repaired range can
    /// also end at a tracked line boundary in the trailing leader.
    pub end_sample: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub line_count: usize,
    pub median_interval_samples: f64,
    /// How close the run's line count is to `expected_lines`, in [0, 1].
    /// Low values flag truncated images or fused multi-image runs.
    pub confidence: f32,
}

/// Find per-image sample ranges in `samples` from sync-cadence breaks.
///
/// Returns bounds in time order. Cleanup first estimates any fused cuts and
/// then checks adjacent audio for pictures cut short by cadence detection.
pub fn find_image_bounds(samples: &[f32], sample_rate: u32, params: &SegmentImagesParams) -> Vec<ImageBounds> {
    let syncs = detect_line_syncs(samples, sample_rate, &params.sync);
    let Some(summary) = interval_summary(&syncs, sample_rate) else {
        return Vec::new();
    };
    let break_threshold = summary.median_samples * params.gap_factor as f64;

    // Split the sync sequence into runs at cadence breaks.
    let mut runs: Vec<Vec<usize>> = Vec::new();
    let mut run_start = 0usize;
    for i in 1..syncs.len() {
        if (syncs[i] - syncs[i - 1]) as f64 > break_threshold {
            runs.push(syncs[run_start..i].to_vec());
            run_start = i;
        }
    }
    runs.push(syncs[run_start..].to_vec());

    runs.retain(|run| run.len() >= params.min_lines.max(2));
    runs.retain(|run| !params.filter_tones || !is_mostly_tone(samples, sample_rate, run));

    let cleanup = params.cleanup && runs.len() >= MIN_RUNS_FOR_CLEANUP;
    let mut fused_cuts = Vec::new();
    if cleanup {
        let merge_gap = (params.merge_gap_secs as f64 * sample_rate as f64) as usize;
        runs = merge_false_splits(runs, merge_gap);
        runs = split_fused_runs(runs, &mut fused_cuts);
        // Split parts are not re-checked against min_lines by construction;
        // drop anything too short to summarize.
        runs.retain(|run| run.len() >= 2);
    }

    let mut bounds: Vec<_> = runs
        .into_iter()
        .map(|run| {
            // Per-run median is more faithful than the global one when tape
            // speed drifts across the file.
            let run_summary = interval_summary(&run, sample_rate).expect("run has >= 2 syncs");
            let period = run_summary.median_samples;
            let start_sample = run[0];
            let end_sample = (*run.last().unwrap() + period.round() as usize).min(samples.len());
            image_bounds(start_sample..end_sample, run.len(), period, sample_rate, params)
        })
        .collect();
    if cleanup {
        recover_picture_edges(samples, sample_rate, params, &syncs, &fused_cuts, &mut bounds);
    }
    bounds
}

fn image_bounds(
    range: Range<usize>,
    line_count: usize,
    median_interval_samples: f64,
    sample_rate: u32,
    params: &SegmentImagesParams,
) -> ImageBounds {
    let confidence = if params.expected_lines == 0 {
        1.0
    } else {
        let ratio = line_count as f32 / params.expected_lines as f32;
        (1.0 - (ratio - 1.0).abs()).clamp(0.0, 1.0)
    };
    ImageBounds {
        start_sample: range.start,
        end_sample: range.end,
        start_secs: range.start as f64 / sample_rate as f64,
        end_secs: range.end as f64 / sample_rate as f64,
        line_count,
        median_interval_samples,
        confidence,
    }
}

/// Search part of the neighboring leader or discarded sync fragments for
/// video that crosses a tentative edge. Require the expanded picture to
/// contain the original partial picture and fit between a burst and leader.
fn recover_picture_edges(
    samples: &[f32],
    sample_rate: u32,
    params: &SegmentImagesParams,
    detected: &[usize],
    fused_cuts: &[usize],
    bounds: &mut [ImageBounds],
) {
    // Bound the search to less than half a picture on each side. Retain some
    // leader after the last row so the preview can still measure its floor.
    const SEARCH_ROWS: usize = 200;
    const BURST_AND_BLANK_ROWS: usize = 40;
    const EDGE_SLOP_ROWS: usize = 3;

    let probe = |range: Range<usize>, require_whole| {
        let start = range.start;
        let audio = &samples[range];
        let syncs = track_line_syncs(audio, sample_rate, &params.sync);
        let picture = find_picture_on_syncs(audio, &syncs, require_whole)?;
        let sample_range = start + syncs[picture.start]..start + syncs[picture.end];
        Some((picture, sample_range, syncs))
    };
    let update = |bound: &mut ImageBounds, range: Range<usize>| {
        let first = detected.partition_point(|&sync| sync < range.start);
        let end = detected.partition_point(|&sync| sync < range.end);
        let period = interval_summary(&detected[first..end], sample_rate)
            .map_or(bound.median_interval_samples, |summary| summary.median_samples);
        *bound = image_bounds(range, end - first, period, sample_rate, params);
    };

    for i in 0..bounds.len() {
        let bound = &bounds[i];
        let period = bound.median_interval_samples.round() as usize;
        let limit = SEARCH_ROWS * period;
        let slop = EDGE_SLOP_ROWS * period;
        let original = bound.start_sample..bound.end_sample;
        let previous = i.checked_sub(1).and_then(|i| bounds.get(i));
        let next = bounds.get(i + 1);
        let fused_before = previous.is_some() && fused_cuts.binary_search(&original.start).is_ok();
        let fused_after = next.is_some_and(|next| fused_cuts.binary_search(&next.start_sample).is_ok());
        let mut expanded = original.clone();
        let left_limit = previous
            .map_or(0, |b| if fused_before { b.start_sample } else { b.end_sample })
            .min(original.start);
        let right_limit = next
            .map_or(samples.len(), |b| if fused_after { b.end_sample } else { b.start_sample })
            .max(original.end);
        let left = left_limit.max(original.start.saturating_sub(limit));
        let right = right_limit.min(original.end + limit);
        if left + TRAILING_LEADER_ROWS * period > original.start && right < original.end + TRAILING_LEADER_ROWS * period {
            continue;
        }
        let Some((partial, partial_samples, _)) = probe(original.clone(), false) else {
            continue;
        };
        if partial.len() >= MIN_WHOLE_PICTURE_ROWS {
            continue;
        }
        if partial_samples.start <= original.start + slop {
            expanded.start = left.min(original.start);
        }
        if partial_samples.end + slop >= original.end {
            expanded.end = right.max(original.end);
        }
        if expanded == original {
            continue;
        }
        let Some((whole, whole_samples, syncs)) = probe(expanded.clone(), true) else {
            continue;
        };
        if whole_samples.start > partial_samples.start + slop || whole_samples.end + slop < partial_samples.end {
            continue;
        }

        let mut repaired = original.clone();
        if whole_samples.start + slop < original.start {
            repaired.start = if fused_before {
                expanded.start + syncs[whole.start.saturating_sub(BURST_AND_BLANK_ROWS)]
            } else {
                expanded.start
            };
        }
        if whole_samples.end > original.end + slop {
            repaired.end = (expanded.start + syncs[whole.end + TRAILING_LEADER_ROWS] + period).min(right_limit);
        }
        if repaired.start < left_limit || repaired.end > right_limit {
            continue;
        }

        // A moved fused cut must leave the neighboring picture and its
        // framing in the neighbor's range.
        let previous_trim = if let Some(previous) = previous.filter(|b| repaired.start < b.end_sample) {
            let Some((rows, picture, _)) = probe(previous.start_sample..previous.end_sample, false) else {
                continue;
            };
            if rows.len() < MIN_WHOLE_PICTURE_ROWS || picture.end + TRAILING_LEADER_ROWS * period > repaired.start {
                continue;
            }
            Some(previous.start_sample..repaired.start)
        } else {
            None
        };
        let next_trim = if let Some(next) = next.filter(|b| repaired.end > b.start_sample) {
            let Some((rows, picture, _)) = probe(next.start_sample..next.end_sample, false) else {
                continue;
            };
            if rows.len() < MIN_WHOLE_PICTURE_ROWS || repaired.end + BURST_AND_BLANK_ROWS * period > picture.start {
                continue;
            }
            Some(repaired.end..next.end_sample)
        } else {
            None
        };
        if let Some(range) = previous_trim {
            update(&mut bounds[i - 1], range);
        }
        if let Some(range) = next_trim {
            update(&mut bounds[i + 1], range);
        }
        if repaired != original {
            update(&mut bounds[i], repaired);
        }
    }
}

/// Median run length in lines. Caller guarantees `runs` is non-empty.
fn median_run_lines(runs: &[Vec<usize>]) -> f64 {
    let mut lens: Vec<usize> = runs.iter().map(Vec::len).collect();
    lens.sort_unstable();
    super::sync::median_of_sorted(&lens)
}

/// Merge adjacent short runs that together span one image slot: the cadence
/// detector sometimes splits a single image in half at a weak-sync patch,
/// leaving two sub-slot runs separated by a small gap.
fn merge_false_splits(runs: Vec<Vec<usize>>, merge_gap_samples: usize) -> Vec<Vec<usize>> {
    let slot = median_run_lines(&runs);
    let mut merged: Vec<Vec<usize>> = Vec::with_capacity(runs.len());
    for run in runs {
        if let Some(prev) = merged.last_mut() {
            let gap = run[0].saturating_sub(*prev.last().unwrap());
            let both_short = (prev.len() as f64) < 0.75 * slot && (run.len() as f64) < 0.75 * slot;
            let combined_fits = ((prev.len() + run.len()) as f64) < 1.3 * slot;
            if both_short && combined_fits && gap < merge_gap_samples {
                prev.extend(run);
                continue;
            }
        }
        merged.push(run);
    }
    merged
}

/// Split runs spanning multiple image slots (images so close together that
/// no cadence break separates them). Each split lands on the run's weakest
/// cadence point near the expected slot boundary.
fn split_fused_runs(runs: Vec<Vec<usize>>, fused_cuts: &mut Vec<usize>) -> Vec<Vec<usize>> {
    let slot = median_run_lines(&runs);
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(runs.len());
    for run in runs {
        let parts = (run.len() as f64 / slot).round() as usize;
        if parts < 2 || (run.len() as f64) < 1.6 * slot {
            out.push(run);
            continue;
        }
        // Cut before the sync with the largest preceding interval within
        // ±10% of each expected boundary; falls back to a mid-slot cut when
        // the cadence is perfectly steady across the join. Successive
        // search windows can overlap for k >= 3, so cuts are forced strictly
        // forward — otherwise two adjacent cuts could yield an empty part.
        let mut cuts: Vec<usize> = Vec::with_capacity(parts - 1);
        for j in 1..parts {
            let target = j * run.len() / parts;
            let radius = run.len() / 10;
            let lo = target
                .saturating_sub(radius)
                .max(cuts.last().map_or(1, |&c| c + 2))
                .min(run.len() - 1);
            let hi = (target + radius).clamp(lo, run.len() - 1);
            let cut = (lo..=hi)
                .max_by_key(|&i| (run[i] - run[i - 1], std::cmp::Reverse(i.abs_diff(target))))
                .expect("split window is non-empty");
            cuts.push(cut);
        }
        let mut prev = 0usize;
        for cut in cuts {
            out.push(run[prev..cut].to_vec());
            fused_cuts.push(run[cut]);
            prev = cut;
        }
        out.push(run[prev..].to_vec());
    }
    out
}

/// True when more than half of the run's duration classifies as steady tone.
fn is_mostly_tone(samples: &[f32], sample_rate: u32, run: &[usize]) -> bool {
    let start = run[0];
    let end = (*run.last().unwrap()).min(samples.len());
    if end <= start {
        return false;
    }
    let segments = classify_segments(&samples[start..end], sample_rate, &ClassifyParams::default());
    let total: f64 = segments.iter().map(|s| s.end_secs - s.start_secs).sum();
    let tone: f64 = segments
        .iter()
        .filter(|s| s.label == SegmentLabel::Tone)
        .map(|s| s.end_secs - s.start_secs)
        .sum();
    total > 0.0 && tone / total > 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::encode_image_to_audio;

    const RATE: u32 = 48_000;
    const LINE_MS: f32 = 8.32;
    const WIDTH: usize = 64;

    fn test_image(lines: usize, seed: u8) -> Vec<u8> {
        (0..lines * WIDTH)
            .map(|i| ((i as u32 * 31 + seed as u32 * 7) % 200 + 30) as u8)
            .collect()
    }

    fn params(min_lines: usize, expected_lines: usize) -> SegmentImagesParams {
        SegmentImagesParams {
            min_lines,
            expected_lines,
            ..SegmentImagesParams::default()
        }
    }

    #[test]
    fn merges_a_false_split_back_into_one_image() {
        // Four full images plus one split in half by a 30 ms dropout: the
        // dropout breaks the cadence (>1.5x line period) but the halves
        // together span one slot, so cleanup must rejoin them.
        let gap = vec![0.0f32; (0.05 * RATE as f32) as usize];
        let dropout = vec![0.0f32; (0.03 * RATE as f32) as usize];
        let mut audio = Vec::new();
        for seed in 0..2u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
            audio.extend(&gap);
        }
        audio.extend(encode_image_to_audio(&test_image(126, 2), WIDTH, RATE, LINE_MS));
        audio.extend(&dropout);
        audio.extend(encode_image_to_audio(&test_image(126, 3), WIDTH, RATE, LINE_MS));
        audio.extend(&gap);
        for seed in 4..6u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
            audio.extend(&gap);
        }

        let bounds = find_image_bounds(&audio, RATE, &params(100, 256));
        assert_eq!(bounds.len(), 5, "{bounds:?}");
        let rejoined = &bounds[2];
        assert!(
            rejoined.line_count > 230,
            "halves should merge into ~252 lines, got {}",
            rejoined.line_count
        );
    }

    #[derive(Clone, Copy)]
    enum Line {
        Leader,
        Burst,
        Picture,
    }

    const PERIOD: usize = 400;
    const PICTURE: usize = 525;

    /// Deterministic noise in [-1, 1].
    struct Noise(u32);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) as f32 / (1 << 23) as f32 - 1.0
        }
    }

    /// Append lines as they are on the record: a sync spike and its falling
    /// edge, then flat leader, burst tone or picture.
    fn push_lines(audio: &mut Vec<f32>, noise: &mut Noise, kind: Line, count: usize) {
        for row in 0..count {
            for i in 0..PERIOD {
                let t = i as f32 / PERIOD as f32;
                audio.push(match (i, kind) {
                    (0..12, _) => 1.0,
                    (12..24, _) => -0.8,
                    (_, Line::Leader) => 0.1 + 0.0001 * noise.next(),
                    (_, Line::Burst) => 0.1 + 0.05 * (std::f32::consts::TAU * (16.0 * t + 0.13 * row as f32)).sin(),
                    (_, Line::Picture) => 0.1 + 0.05 * (t - 0.5).clamp(-0.2, 0.2) + 0.0006 * noise.next(),
                });
            }
        }
    }

    /// Append one frame and the silence after it. `dropout` loses the syncs
    /// of two picture lines, starting at that line.
    fn push_frame(audio: &mut Vec<f32>, noise: &mut Noise, dropout: Option<usize>) {
        push_lines(audio, noise, Line::Leader, 40);
        push_lines(audio, noise, Line::Burst, 20);
        push_lines(audio, noise, Line::Leader, 10);
        let before = dropout.unwrap_or(PICTURE);
        push_lines(audio, noise, Line::Picture, before);
        if dropout.is_some() {
            audio.extend(std::iter::repeat_n(0.1, 2 * PERIOD));
            push_lines(audio, noise, Line::Picture, PICTURE - 2 - before);
        }
        push_lines(audio, noise, Line::Leader, 60);
        audio.extend(std::iter::repeat_n(0.1, 1000));
    }

    #[test]
    fn restores_the_end_of_a_picture_cut_off_by_a_dropout() {
        // A dropout 430 lines into the third picture breaks the cadence. The
        // 153 lines after it are too few to count as an image and are dropped,
        // which leaves that frame without the end of its picture.
        let mut noise = Noise(1);
        let mut audio = Vec::new();
        for frame in 0..6 {
            push_frame(&mut audio, &mut noise, (frame == 2).then_some(430));
        }
        let lines = |b: &ImageBounds| (b.end_sample - b.start_sample) / PERIOD;
        // Tone classification is not under test and takes most of the time.
        let params = SegmentImagesParams {
            filter_tones: false,
            ..SegmentImagesParams::default()
        };

        let cut = find_image_bounds(
            &audio,
            RATE,
            &SegmentImagesParams {
                cleanup: false,
                ..params.clone()
            },
        );
        assert_eq!(cut.len(), 6, "{cut:?}");
        assert_eq!(lines(&cut[2]), 500);

        // Leader, burst and blank lines, the whole picture, and the trailing
        // leader that confirms it.
        let bounds = find_image_bounds(&audio, RATE, &params);
        assert_eq!(bounds.len(), 6, "{bounds:?}");
        assert_eq!(bounds[2].start_sample, cut[2].start_sample);
        assert!(
            lines(&bounds[2]).abs_diff(70 + PICTURE + 16) <= 1,
            "expected the picture and 16 leader lines, got {} lines",
            lines(&bounds[2])
        );
        for i in [0, 1, 3, 4, 5] {
            assert_eq!(
                (bounds[i].start_sample, bounds[i].end_sample),
                (cut[i].start_sample, cut[i].end_sample)
            );
        }
    }

    #[test]
    fn splits_a_fused_double_image() {
        // Four full images plus one back-to-back pair with no gap: the pair
        // sync-locks as one 512-line run and must be split near its middle.
        let gap = vec![0.0f32; (0.05 * RATE as f32) as usize];
        let mut audio = Vec::new();
        for seed in 0..2u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
            audio.extend(&gap);
        }
        audio.extend(encode_image_to_audio(&test_image(256, 2), WIDTH, RATE, LINE_MS));
        audio.extend(encode_image_to_audio(&test_image(256, 3), WIDTH, RATE, LINE_MS));
        audio.extend(&gap);
        for seed in 4..6u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
            audio.extend(&gap);
        }

        let bounds = find_image_bounds(&audio, RATE, &params(100, 256));
        assert_eq!(bounds.len(), 6, "{bounds:?}");
        for b in &bounds {
            assert!(
                (b.line_count as i64 - 256).abs() <= 30,
                "expected ~256 lines per part, got {} ({b:?})",
                b.line_count
            );
        }
    }

    #[test]
    fn splits_a_five_way_fused_run_without_panicking() {
        // k >= 3 splits have overlapping cut-search windows; this used to be
        // able to produce empty parts and panic downstream. Steady cadence
        // also exercises the proximity tie-break fallback for every cut.
        let gap = vec![0.0f32; (0.05 * RATE as f32) as usize];
        let mut audio = Vec::new();
        for seed in 0..4u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
            audio.extend(&gap);
        }
        for seed in 4..9u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
        }

        let bounds = find_image_bounds(&audio, RATE, &params(100, 256));
        assert_eq!(bounds.len(), 9, "{bounds:?}");
        for pair in bounds.windows(2) {
            assert!(pair[0].end_sample <= pair[1].start_sample, "{pair:?}");
        }
        for b in &bounds {
            assert!((b.line_count as i64 - 256).abs() <= 35, "{b:?}");
        }
    }

    #[test]
    fn line_periodic_tone_is_filtered() {
        // A sine at exactly the line rate sync-locks (one peak per period)
        // but classifies as tone; the filter must drop it.
        let line_rate = 1000.0 / LINE_MS; // ~120.2 Hz
        let audio = crate::test_fixtures::generate_sine_wave(line_rate, 3.0, RATE, 0.8);
        let with_filter = find_image_bounds(&audio, RATE, &params(100, 256));
        assert!(with_filter.is_empty(), "{with_filter:?}");

        let mut p = params(100, 256);
        p.filter_tones = false;
        let without_filter = find_image_bounds(&audio, RATE, &p);
        assert!(!without_filter.is_empty(), "sine should sync-lock without the filter");
    }

    #[test]
    fn finds_three_images_separated_by_silence() {
        let gap = vec![0.0f32; (0.05 * RATE as f32) as usize]; // 50 ms silence
        let mut audio = Vec::new();
        for seed in 0..3u8 {
            audio.extend(encode_image_to_audio(&test_image(256, seed), WIDTH, RATE, LINE_MS));
            audio.extend(&gap);
        }

        let bounds = find_image_bounds(&audio, RATE, &params(100, 256));
        assert_eq!(bounds.len(), 3, "{bounds:?}");
        for b in &bounds {
            assert!(
                (b.line_count as i64 - 256).abs() <= 3,
                "expected ~256 lines, got {} ({b:?})",
                b.line_count
            );
            assert!(b.confidence > 0.9, "confidence {}", b.confidence);
            assert!((b.median_interval_samples - 399.4).abs() < 3.0);
        }
        // Bounds must be ordered and non-overlapping.
        for pair in bounds.windows(2) {
            assert!(pair[0].end_sample <= pair[1].start_sample, "{pair:?}");
        }
    }

    #[test]
    fn silence_yields_no_bounds() {
        let audio = vec![0.0f32; RATE as usize];
        assert!(find_image_bounds(&audio, RATE, &SegmentImagesParams::default()).is_empty());
    }

    #[test]
    fn short_runs_are_dropped() {
        // One real image plus a 20-line stub: the stub must not survive.
        let gap = vec![0.0f32; (0.05 * RATE as f32) as usize];
        let mut audio = encode_image_to_audio(&test_image(256, 0), WIDTH, RATE, LINE_MS);
        audio.extend(&gap);
        audio.extend(encode_image_to_audio(&test_image(20, 1), WIDTH, RATE, LINE_MS));

        let bounds = find_image_bounds(&audio, RATE, &params(100, 256));
        assert_eq!(bounds.len(), 1, "{bounds:?}");
    }

    #[test]
    fn fused_images_report_low_confidence() {
        // Two images back-to-back with no gap: one run, double line count.
        let mut audio = encode_image_to_audio(&test_image(256, 0), WIDTH, RATE, LINE_MS);
        audio.extend(encode_image_to_audio(&test_image(256, 1), WIDTH, RATE, LINE_MS));

        let bounds = find_image_bounds(&audio, RATE, &params(100, 256));
        assert_eq!(bounds.len(), 1, "{bounds:?}");
        assert!(
            bounds[0].line_count > 450,
            "fused run should keep both images' lines, got {}",
            bounds[0].line_count
        );
        assert!(bounds[0].confidence < 0.5, "confidence {}", bounds[0].confidence);
    }
}
