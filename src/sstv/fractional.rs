//! Refine the 48 kHz sync track with the raw pulses, then sample the restored video.

use std::ops::Range;

use super::{alternating_sync_present, contiguous_scan_runs, resample_line};

const MIN_RUN_LINES: usize = 12;
const EDGE_LOOKBACK: usize = 24;
const EDGE_LOOKAHEAD: usize = 12;

pub(super) fn resample(
    samples: &[f32],
    restored: &[f32],
    base: usize,
    lines: &[Range<usize>],
    width: usize,
    positions: Option<&[f32]>,
    picture_rows: Option<&Range<usize>>,
) -> Vec<f32> {
    let mut out = Vec::with_capacity(width * lines.len());
    for run in contiguous_scan_runs(lines) {
        let anchor = picture_rows
            .map(|picture| picture.start.max(run.start) - run.start..picture.end.min(run.end).saturating_sub(run.start))
            .filter(|rows| !rows.is_empty());
        let lines = &lines[run];
        if let Some(shifts) = boundary_shifts(samples, lines, anchor) {
            let start = lines[0].start;
            let end = lines[lines.len() - 1].end;
            // Clamp to this run's waveform. An adjacent sample across an
            // actual gap can belong to a different pulse train or leader.
            let signal = &restored[start - base..end - base];
            for (line, shift) in lines.iter().zip(shifts.windows(2)) {
                let a = (line.start - start) as f64 + shift[0];
                let b = (line.end - start) as f64 + shift[1];
                sample_line(signal, a..b, width, positions, &mut out);
            }
        } else {
            for line in lines {
                resample_line(&restored[line.start - base..line.end - base], width, positions, &mut out);
            }
        }
    }
    out
}

fn boundary_shifts(samples: &[f32], lines: &[Range<usize>], picture_rows: Option<Range<usize>>) -> Option<Vec<f64>> {
    // A periodic sync lock alone is insufficient. The transfer alternates
    // pulse widths, with the difference visible in the pre-sync blank.
    if lines.len() < MIN_RUN_LINES || !alternating_sync_present(samples, lines) {
        return None;
    }
    let rough: Vec<_> = lines.iter().map(|line| line.start).chain([lines.last()?.end]).collect();
    let edges: Vec<_> = rough.iter().map(|&start| falling_midpoint(samples, start)).collect();
    if edges.iter().flatten().count() * 4 < rough.len() * 3 {
        return None;
    }
    let typical_swing = median(edges.iter().flatten().map(|&(_, swing)| swing).collect());

    // Work relative to an affine grid to keep the fits independent of the
    // recording offset. A quadratic captures slow drift of the tape speed.
    let n = rough.len();
    let period = (rough[n - 1] - rough[0]) as f64 / (n - 1) as f64;
    let grid = |i: usize| rough[0] as f64 + i as f64 * period;
    let measured: Vec<_> = edges
        .iter()
        .enumerate()
        .map(|(i, edge)| edge.map_or(rough[i] as f64, |(position, _)| position) - grid(i))
        .collect();
    let trend = quadratic_trend(&measured);
    let residual: Vec<_> = measured.iter().enumerate().map(|(i, value)| value - trend(i)).collect();

    // Estimate the fixed rise/fall bias of each pulse width using the same
    // detrended run. Use only edges with a strong enough pulse for the fit.
    let strong = |i: usize| edges[i].is_some_and(|(_, swing)| swing >= 0.45 * typical_swing);
    let parity_median = |parity: usize| {
        let values: Vec<_> = (parity..n).step_by(2).filter(|&i| strong(i)).map(|i| residual[i]).collect();
        (!values.is_empty()).then(|| median(values))
    };
    let parity_bias = 0.5 * (parity_median(0)? - parity_median(1)?);
    let debiased: Vec<_> = residual
        .iter()
        .enumerate()
        .map(|(i, &r)| {
            if i.is_multiple_of(2) {
                r - parity_bias
            } else {
                r + parity_bias
            }
        })
        .collect();

    // Reject isolated phase glitches relative to an eleven-boundary median.
    // Interpolate missing pulses from the nearest reliable ones in this run.
    let anchors: Vec<_> = (0..n)
        .filter(|&i| {
            let mut nearby: [f64; 11] = std::array::from_fn(|j| debiased[(i + j).saturating_sub(5).min(n - 1)]);
            let local_median = *nearby.select_nth_unstable_by(5, f64::total_cmp).1;
            strong(i) && (debiased[i] - local_median).abs() <= 2.5
        })
        .collect();
    if anchors.len() * 4 < n * 3 {
        return None;
    }
    let first = anchors[0];
    let last = anchors[anchors.len() - 1];
    let mut clean = debiased.clone();
    clean[..first].fill(debiased[first]);
    clean[last + 1..].fill(debiased[last]);
    for pair in anchors.windows(2) {
        let (lo, hi) = (pair[0], pair[1]);
        let step = (debiased[hi] - debiased[lo]) / (hi - lo) as f64;
        for (j, value) in clean[lo + 1..hi].iter_mut().enumerate() {
            *value = debiased[lo] + step * (j + 1) as f64;
        }
    }

    // Refit after rejecting glitches and smooth only the residual. The
    // three-boundary triangle damps measurement noise without smoothing
    // away the tape's local speed changes.
    let clean_trend = quadratic_trend(&clean);
    let local = |i| clean[i] - clean_trend(i);
    let mut shifts: Vec<_> = (0..n)
        .map(|i| {
            let smooth = 0.25 * local(i.saturating_sub(1)) + 0.5 * local(i) + 0.25 * local((i + 1).min(n - 1));
            (grid(i) - rough[i] as f64) + trend(i) + clean_trend(i) + smooth
        })
        .collect();
    // The falling midpoint differs systematically from the existing sync
    // landmark. Retain the average position of that landmark for the crop.
    let anchor = picture_rows.map_or(shifts.as_slice(), |rows| &shifts[rows.start..=rows.end]);
    let mean = anchor.iter().sum::<f64>() / anchor.len() as f64;
    shifts.iter_mut().for_each(|value| *value -= mean);
    Some(shifts)
}

fn falling_midpoint(samples: &[f32], rough: usize) -> Option<(f64, f64)> {
    let start = rough.checked_sub(EDGE_LOOKBACK)?;
    let end = (rough + EDGE_LOOKAHEAD).min(samples.len());
    let window = &samples[start..end];
    let (peak, &top) = window[..window.len() - 6]
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))?;
    let &bottom = window[peak..].iter().min_by(|a, b| a.total_cmp(b))?;
    let swing = f64::from(top) - f64::from(bottom);
    if !swing.is_finite() || swing <= 1e-5 {
        return None;
    }
    let middle = (f64::from(top) + f64::from(bottom)) * 0.5;
    window[peak..].windows(2).enumerate().find_map(|(i, pair)| {
        let (a, b) = (f64::from(pair[0]), f64::from(pair[1]));
        // A genuine sync edge crosses the midpoint sharply. Reject gradual
        // changes, even if their absolute swing happens to be high.
        (a >= middle && b <= middle && a - b >= 0.2 * swing)
            .then(|| (start as f64 + (peak + i) as f64 + (a - middle) / (a - b), swing))
    })
}

fn median(mut values: Vec<f64>) -> f64 {
    let len = values.len();
    let (lower, middle, _) = values.select_nth_unstable_by(len / 2, f64::total_cmp);
    if len.is_multiple_of(2) {
        0.5 * (*middle + lower.iter().copied().fold(f64::NEG_INFINITY, f64::max))
    } else {
        *middle
    }
}

fn quadratic_trend(values: &[f64]) -> impl Fn(usize) -> f64 {
    // The centered linear term and mean-centered quadratic term are
    // orthogonal on equally spaced samples, so each has an independent fit.
    let n = values.len() as f64;
    let center = (n - 1.0) * 0.5;
    let mean_square = (n * n - 1.0) / 12.0;
    let (mut sum, mut linear, mut quad, mut quad_sq) = (0.0, 0.0, 0.0, 0.0);
    for (i, &value) in values.iter().enumerate() {
        let t = i as f64 - center;
        let q = t * t - mean_square;
        sum += value;
        linear += t * value;
        quad += q * value;
        quad_sq += q * q;
    }
    let (a, b, c) = (sum / n, linear / (n * mean_square), quad / quad_sq);
    move |i| {
        let t = i as f64 - center;
        a + b * t + c * (t * t - mean_square)
    }
}

fn sample_line(signal: &[f32], range: Range<f64>, width: usize, positions: Option<&[f32]>, out: &mut Vec<f32>) {
    let len = range.end - range.start;
    let position = |x| positions.map_or(x as f64, |grid| f64::from(grid[x]));
    if len >= width as f64 {
        let bin_width = len / width as f64;
        for x in 0..width {
            let start = (range.start + position(x) * bin_width).clamp(0.0, signal.len() as f64 - bin_width);
            let end = (start + bin_width).min(signal.len() as f64);
            let first = start as usize;
            // Average all covered samples, including fractional weights at
            // the two ends, so longer lines do not alias in the output.
            let sum: f64 = signal[first..end.ceil() as usize]
                .iter()
                .enumerate()
                .map(|(i, &value)| {
                    let sample = (first + i) as f64;
                    f64::from(value) * ((sample + 1.0).min(end) - sample.max(start))
                })
                .sum();
            out.push((sum / (end - start)) as f32);
        }
    } else {
        for x in 0..width {
            let source = range.start + position(x) / (width - 1) as f64 * (len - 1.0);
            let source = source.clamp(0.0, (signal.len() - 1) as f64);
            let lo = source as usize;
            let hi = (lo + 1).min(signal.len() - 1);
            let fraction = source.fract() as f32;
            out.push(signal[lo] * (1.0 - fraction) + signal[hi] * fraction);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sstv::CENTERED_TIMING_POSITIONS;

    const PERIOD: usize = 400;
    const WIDTH: usize = 432;
    const FIRST: usize = 75;
    const LINES: usize = 39;

    fn jitter(i: usize) -> f64 {
        1.65 * (std::f64::consts::TAU * i as f64 / 11.0).sin() + 0.018 * i as f64
    }

    fn record_run(samples: &mut [f32], start: usize, alternating: bool) -> Vec<Range<usize>> {
        for i in 0..=LINES {
            let boundary = start + i * PERIOD;
            let wide = alternating && i.is_multiple_of(2);
            let middle = boundary as f64 - 2.5 + jitter(i) + if wide { 0.6 } else { -0.6 };
            let pulse_len = if wide { 23 } else { 7 };
            for (sample, value) in samples
                .iter_mut()
                .enumerate()
                .take(middle as usize + 4)
                .skip(boundary - pulse_len)
            {
                *value = (middle - sample as f64).clamp(-1.0, 1.0) as f32;
            }
        }
        (0..LINES).map(|i| start + i * PERIOD..start + (i + 1) * PERIOD).collect()
    }

    #[test]
    fn fractional_alignment_preserves_picture_mean_and_uses_restored_samples() {
        let mut raw = vec![0.0; FIRST + LINES * PERIOD + EDGE_LOOKAHEAD];
        let lines = record_run(&mut raw, FIRST, true);
        let restored: Vec<_> = (0..LINES)
            .flat_map(|line| {
                (0..PERIOD).map(move |sample| {
                    let t = sample as f64 / (PERIOD - 1) as f64;
                    let shift = jitter(line) + t * (jitter(line + 1) - jitter(line));
                    (12.0 + (sample as f64 - shift) / 64.0) as f32
                })
            })
            .collect();
        let picture = 4..LINES - 6;
        let positions = Some(CENTERED_TIMING_POSITIONS.as_slice());
        let corrected = resample(&raw, &restored, FIRST, &lines, WIDTH, positions, Some(&picture));
        let mut baseline = Vec::new();
        for line in restored.as_chunks::<PERIOD>().0 {
            resample_line(line, WIDTH, positions, &mut baseline);
        }
        assert_eq!(corrected.len(), baseline.len());
        let measure = |pixels: &[f32], column| {
            let levels: Vec<f64> = picture.clone().map(|i| f64::from(pixels[i * WIDTH + column])).collect();
            let mean = levels.iter().sum::<f64>() / levels.len() as f64;
            let residual_energy = levels.iter().map(|value| (value - mean).powi(2)).sum::<f64>();
            (mean, residual_energy)
        };
        for column in [100, 210, 330] {
            let (before_mean, before_energy) = measure(&baseline, column);
            let (after_mean, after_energy) = measure(&corrected, column);
            assert!((after_mean - before_mean).abs() < 0.002, "picture moved at column {column}");
            assert!(
                after_energy < before_energy * 0.2,
                "column {column}: phase jitter energy {before_energy} -> {after_energy}"
            );
            assert!(after_mean > 12.0);
        }
        let detail = measure(&corrected, 330).0 - measure(&corrected, 100).0;
        let expected = f64::from(CENTERED_TIMING_POSITIONS[330] - CENTERED_TIMING_POSITIONS[100]) * (PERIOD - 1) as f64
            / ((WIDTH - 1) as f64 * 64.0);
        assert!(
            (detail - expected).abs() < 0.003,
            "restored picture detail {detail}, expected {expected}"
        );
    }

    #[test]
    fn actual_gaps_and_non_alternating_sync_preserve_stock_samples() {
        let second = FIRST + LINES * PERIOD + 800;
        let mut raw = vec![0.0; second + LINES * PERIOD + EDGE_LOOKAHEAD];
        let mut lines = record_run(&mut raw, FIRST, true);
        lines.extend(record_run(&mut raw, second, false));
        let mut restored = vec![99.0; raw.len() - FIRST];
        restored[..LINES * PERIOD].fill(2.0);
        let other = &mut restored[second - FIRST..][..LINES * PERIOD];
        for (i, value) in other.iter_mut().enumerate() {
            *value = (i % 37) as f32;
        }
        let mut expected = Vec::new();
        let positions = Some(CENTERED_TIMING_POSITIONS.as_slice());
        for line in other.as_chunks::<PERIOD>().0 {
            resample_line(line, WIDTH, positions, &mut expected);
        }
        let output = resample(&raw, &restored, FIRST, &lines, WIDTH, positions, None);
        let (first, second) = output.split_at(LINES * WIDTH);
        assert!(first.iter().all(|value| (*value - 2.0).abs() < f32::EPSILON));
        assert_eq!(second, expected);
    }

    #[test]
    fn weak_pulse_is_inferred_and_long_lines_average_subsample_bins() {
        let mut raw = vec![0.0; FIRST + LINES * PERIOD + EDGE_LOOKAHEAD];
        let lines = record_run(&mut raw, FIRST, true);
        let before = boundary_shifts(&raw, &lines, None).unwrap();
        let missing = FIRST + 13 * PERIOD;
        raw[missing - EDGE_LOOKBACK..missing + EDGE_LOOKAHEAD].fill(0.0);
        let after = boundary_shifts(&raw, &lines, None).unwrap();
        assert!((after[13] - before[13]).abs() < 0.5);

        let mut out = Vec::new();
        sample_line(&[0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0], 0.5..6.5, 3, None, &mut out);
        assert_eq!(out, [0.5; 3]);
    }
}
