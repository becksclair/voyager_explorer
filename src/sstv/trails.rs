use std::ops::Range;

use super::{percentile_bounds, VOYAGER_SCAN_WIDTH};
use crate::pipeline::display_crop_cols;

const WIDTH: usize = VOYAGER_SCAN_WIDTH as usize;
const FEATURE_PORCH: Range<usize> = 18..23;
const LEADING_PORCH: Range<usize> = 17..30;
const VIDEO: Range<usize> = 40..384;
const TRAILING_PORCH: Range<usize> = 399..406;
const PICTURE_EDGE_ROWS: usize = 8;
const GUARD_END: usize = 411;
const DECAY: f64 = 0.9875778005; // exp(-1 / 80 scan pixels)
const INTEGRAL_NORM: f64 = 344.0;
const EXPONENTIAL_NORM: f64 = 62.64107110;
const GAIN: f64 = 0.25;
const MAX_SPAN_FRACTION: f64 = 0.01;

/// Estimate the signed correction to subtract after the ramp and brightness
/// stages. Input levels precede the ramp, and picture rows are run-local.
pub(super) fn supplement(levels: &[f32], width: usize, picture: Range<usize>, fast_sync_decay: bool, ramp: &[f32]) -> Vec<f32> {
    let mut correction = vec![0.0; levels.len()];
    if width != WIDTH
        || ramp.len() != width
        || !levels.len().is_multiple_of(width)
        || picture.end > levels.len() / width
        || picture.len() < 2 * PICTURE_EDGE_ROWS + 4
    {
        return correction;
    }

    let leading = mean(&ramp[LEADING_PORCH]);
    let ramp_span = mean(&ramp[TRAILING_PORCH]) - leading;
    if !ramp.iter().all(|v| v.is_finite()) || ramp_span <= f64::EPSILON {
        return correction;
    }
    let guard: [f64; WIDTH] = std::array::from_fn(|x| {
        let x = x as f64;
        smoothstep((x - 9.0) / 8.0) * smoothstep((GUARD_END as f64 - x) / 5.0)
    });
    let projected_ramp: [f64; WIDTH] = std::array::from_fn(|x| guard[x] * (f64::from(ramp[x]) - leading) / ramp_span);

    let fit_rows = picture.start + PICTURE_EDGE_ROWS..picture.end - PICTURE_EDGE_ROWS;
    let fitted = levels[fit_rows.start * width..fit_rows.end * width].chunks_exact(width);
    let picture_cols = display_crop_cols(width);
    let video_levels: Vec<_> = fitted
        .clone()
        .flat_map(|line| line[picture_cols.clone()].iter().copied())
        .collect();
    let (lo, hi) = percentile_bounds(&video_levels, 0.005, 0.995);
    let span = f64::from(hi) - f64::from(lo);
    let picture_samples = picture.start * width..picture.end * width;
    let picture_levels = &levels[picture_samples.clone()];
    if span <= f64::EPSILON || !picture_levels.iter().all(|v| v.is_finite()) {
        return correction;
    }

    // Center the porch-relative levels by pulse parity. The fitting cohort
    // excludes the first and last eight picture traces.
    let mut center = [[0.0; WIDTH]; 2];
    let mut counts = [0; 2];
    for (y, line) in fitted.enumerate() {
        let parity = (fit_rows.start + y) % 2;
        let reference = mean(&line[FEATURE_PORCH]);
        for x in VIDEO {
            center[parity][x] += f64::from(line[x]) - reference;
        }
        counts[parity] += 1;
    }
    for (row, count) in center.iter_mut().zip(counts) {
        for value in &mut row[VIDEO] {
            *value /= f64::from(count);
        }
    }

    let (beta_i, beta_e) = if fast_sync_decay {
        (-0.2655131, 0.0758295)
    } else {
        (-0.1542577, 0.0814395)
    };
    let cap = MAX_SPAN_FRACTION * span;
    let output = &mut correction[picture_samples];
    for (y, (line, output)) in picture_levels
        .chunks_exact(width)
        .zip(output.chunks_exact_mut(width))
        .enumerate()
    {
        let reference = mean(&line[FEATURE_PORCH]);
        let background = &center[(picture.start + y) % 2];
        let mut shape = [0.0; WIDTH];
        let (mut integral, mut exponential) = (0.0, 0.0);
        for x in VIDEO.start..GUARD_END {
            let video = if VIDEO.contains(&x) {
                f64::from(line[x]) - reference - background[x]
            } else {
                0.0
            };
            integral += video / INTEGRAL_NORM;
            exponential = DECAY * exponential + video / EXPONENTIAL_NORM;
            shape[x] = guard[x] * (beta_i * integral + beta_e * exponential);
        }

        // Remove the modeled endpoint change. One scalar per trace caps the
        // projected shape without changing either porch mean.
        let endpoint = shape[TRAILING_PORCH].iter().sum::<f64>() / TRAILING_PORCH.len() as f64;
        let mut peak = 0.0_f64;
        for (value, ramp) in shape.iter_mut().zip(&projected_ramp) {
            *value -= endpoint * ramp;
            peak = peak.max(value.abs());
        }
        if peak == 0.0 {
            continue;
        }
        let gain = GAIN.min(cap / peak);
        for (value, shape) in output.iter_mut().zip(&shape) {
            *value = (gain * shape) as f32;
        }
    }
    correction
}

fn mean(values: &[f32]) -> f64 {
    values.iter().map(|&v| f64::from(v)).sum::<f64>() / values.len() as f64
}

fn smoothstep(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp() -> Vec<f32> {
        (0..WIDTH)
            .map(|x| {
                let phase = x as f32 / WIDTH as f32;
                ((phase - 0.055) / (0.933 - 0.055)).clamp(0.0, 1.0) * ((0.95 - phase) / 0.01).clamp(0.0, 1.0)
            })
            .collect()
    }

    #[test]
    fn preserves_each_porch_and_caps_the_full_trace() {
        let picture = 3..67;
        let mut levels = vec![0.0; 70 * WIDTH];
        for line in levels.as_chunks_mut::<WIDTH>().0.iter_mut() {
            line[display_crop_cols(WIDTH)].fill(-0.25);
            line[180..230].fill(-0.5);
        }
        let object = 31;
        levels[object * WIDTH + 106..object * WIDTH + 160].fill(-5.0);
        for fast in [false, true] {
            let correction = supplement(&levels, WIDTH, picture.clone(), fast, &ramp());
            let trace = &correction[object * WIDTH..(object + 1) * WIDTH];
            let peak = trace.iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
            assert!((peak - 0.0025).abs() < 1e-7, "{peak}");
            assert!(mean(&trace[LEADING_PORCH]).abs() < 1e-9);
            assert!(mean(&trace[TRAILING_PORCH]).abs() < 1e-9);
            assert!(trace[..=9].iter().chain(&trace[411..]).all(|&v| v == 0.0));
            assert!(correction[..picture.start * WIDTH]
                .iter()
                .chain(&correction[picture.end * WIDTH..])
                .all(|&v| v == 0.0));
        }
    }

    #[test]
    fn cancels_fixed_parity_profiles_and_per_trace_offsets() {
        let mut levels = vec![0.0; 42 * WIDTH];
        for (y, line) in levels.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
            let offset = (y % 3) as f32 * 0.125;
            let center = if y % 2 == 0 { 90 } else { 175 };
            line.fill(offset);
            line[center..center + 45].fill(offset - 0.5);
        }
        let correction = supplement(&levels, WIDTH, 1..41, true, &ramp());
        assert!(correction.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn matches_the_unclamped_calibration_for_each_side() {
        let mut levels = vec![0.0; 40 * WIDTH];
        for line in levels.as_chunks_mut::<WIDTH>().0.iter_mut() {
            line[240..344].fill(-1.0);
        }
        let object = 20;
        levels[object * WIDTH + 100] = -0.1;
        let ramp = ramp();
        let expected = |beta_i: f64, beta_e: f64| {
            // There are 12 training traces of each parity after trimming.
            let impulse = -f64::from(0.1_f32) * 11.0 / 12.0;
            let response = |x| impulse * (beta_i / INTEGRAL_NORM + beta_e / EXPONENTIAL_NORM * DECAY.powi(x - 100));
            let endpoint = (399..406).map(response).sum::<f64>() / 7.0;
            let ramp_at_130 =
                (f64::from(ramp[130]) - mean(&ramp[LEADING_PORCH])) / (mean(&ramp[TRAILING_PORCH]) - mean(&ramp[LEADING_PORCH]));
            ((response(130) - endpoint * ramp_at_130) * 0.25) as f32
        };
        for (fast, beta_i, beta_e) in [(false, -0.1542577, 0.0814395), (true, -0.2655131, 0.0758295)] {
            let correction = supplement(&levels, WIDTH, 0..40, fast, &ramp);
            let measured = correction[object * WIDTH + 130];
            assert!((measured - expected(beta_i, beta_e)).abs() < 1e-10, "{measured}");
        }
    }

    #[test]
    fn returns_zero_for_missing_short_or_out_of_bounds_picture() {
        let mut levels = vec![0.0; 24 * WIDTH];
        levels[120..200].fill(-1.0);
        for (start, end) in [(0, 0), (4, 9), (1, 25), (15, 3)] {
            let correction = supplement(&levels, WIDTH, start..end, false, &ramp());
            assert_eq!(correction.len(), levels.len());
            assert!(correction.iter().all(|&v| v == 0.0));
        }
        assert!(supplement(&[], 0, 0..0, false, &[]).is_empty());
    }
}
