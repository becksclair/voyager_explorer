use super::percentile_bounds;
use crate::pipeline::display_crop_cols;

const GAIN: f32 = 0.35;
const MEDIAN_RADIUS: usize = 3;
const EDGE_RADIUS: usize = 2;
const PICTURE_BANDS: usize = 8;

/// Recover part of the leading blanking variation left after median referencing.
/// A uniform offset preserves contrast along the trace, and both sections of the
/// leading blank have to support it before any picture levels are moved.
pub(super) fn correct(levels: &mut [f32], width: usize, span_rows: std::ops::Range<usize>) {
    let early = width * 4 / 100..width * 55 / 1000;
    let late = early.end..width * 7 / 100;
    if early.is_empty() || late.is_empty() || levels.len() / width <= 2 * MEDIAN_RADIUS {
        return;
    }

    let lines = levels.chunks_exact(width);
    let (early, late): (Vec<_>, Vec<_>) = lines
        .clone()
        .map(|line| (mean(&line[early.clone()]), mean(&line[late.clone()])))
        .unzip();
    if !early.iter().chain(&late).all(|v| v.is_finite()) {
        return;
    }
    let early = innovations(&early);
    let late = innovations(&late);

    // The caller supplies the picture rows when known. Leaders and the start
    // burst can otherwise inflate the cap and mask borders on low-contrast planes.
    let picture = display_crop_cols(width);
    let picture_levels: Vec<_> = lines
        .clone()
        .skip(span_rows.start)
        .take(span_rows.len())
        .flat_map(|line| line[picture.clone()].iter().step_by(8).copied())
        .collect();
    let (lo, hi) = percentile_bounds(&picture_levels, 0.01, 0.99);
    let span = hi - lo;
    if !span.is_finite() || span <= f32::EPSILON {
        return;
    }

    let common: Vec<_> = early.iter().zip(&late).map(|(&a, &b)| (0.5 * (a + b)).abs()).collect();
    let mismatch: Vec<_> = early.iter().zip(&late).map(|(&a, &b)| (a - b).abs()).collect();
    let typical = percentile_bounds(&common, 0.75, 0.75).0;
    let tolerance = percentile_bounds(&mismatch, 0.5, 0.5).0.clamp(0.002 * span, 0.005 * span);
    let cap = (1.5 * typical).clamp(0.001 * span, 0.012 * span);

    // A large same-direction jump in two picture bands can be a real border.
    // Protect nearby traces too, where the edge can disturb the blanking level.
    let mut protected = vec![false; lines.len()];
    let mut bands = lines.map(|line| {
        std::array::from_fn::<_, PICTURE_BANDS, _>(|i| {
            let start = picture.start + i * picture.len() / PICTURE_BANDS;
            let end = picture.start + (i + 1) * picture.len() / PICTURE_BANDS;
            mean(&line[start..end])
        })
    });
    let Some(mut previous) = bands.next() else {
        return;
    };
    let limit = 0.10 * span;
    for (i, current) in bands.enumerate() {
        let mut rises = 0;
        let mut falls = 0;
        for (&after, before) in current.iter().zip(previous) {
            let change = after - before;
            rises += usize::from(change > limit);
            falls += usize::from(change < -limit);
        }
        if rises >= 2 || falls >= 2 {
            let boundary = i + 1;
            let end = (boundary + EDGE_RADIUS + 1).min(protected.len());
            protected[boundary.saturating_sub(EDGE_RADIUS)..end].fill(true);
        }
        previous = current;
    }

    for ((line, (&a, &b)), protected) in levels.chunks_exact_mut(width).zip(early.iter().zip(&late)).zip(protected) {
        let smaller = a.abs().min(b.abs());
        if protected || a * b <= 0.0 || (a - b).abs() > tolerance + 0.5 * smaller {
            continue;
        }
        let offset = (GAIN * 0.5 * (a + b)).clamp(-cap, cap);
        for level in line {
            *level -= offset;
        }
    }
}

fn mean(values: &[f32]) -> f32 {
    values.iter().sum::<f32>() / values.len() as f32
}

fn innovations(blanking: &[f32]) -> Vec<f32> {
    let mut residual: Vec<_> = blanking
        .iter()
        .enumerate()
        .map(|(i, &blank)| {
            let mut neighbors: [_; 2 * MEDIAN_RADIUS + 1] =
                std::array::from_fn(|j| blanking[(i + j).saturating_sub(MEDIAN_RADIUS).min(blanking.len() - 1)]);
            blank - *neighbors.select_nth_unstable_by(MEDIAN_RADIUS, f32::total_cmp).1
        })
        .collect();
    // Center each parity's residual separately so a fixed alternating pulse
    // tail cannot become a stripe throughout the active picture.
    for parity in 0..2 {
        let mut values: Vec<_> = residual.iter().skip(parity).step_by(2).copied().collect();
        let mid = values.len() / 2;
        let averaged_middle = values.len().is_multiple_of(2);
        let (lower, middle, _) = values.select_nth_unstable_by(mid, f32::total_cmp);
        let bias = if averaged_middle {
            let previous = lower.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            0.5 * (previous + *middle)
        } else {
            *middle
        };
        for value in residual.iter_mut().skip(parity).step_by(2) {
            *value -= bias;
        }
    }
    residual
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: usize = 432;
    const TRACES: usize = 80;

    fn picture() -> Vec<f32> {
        let mut levels = vec![0.0; TRACES * WIDTH];
        for line in levels.as_chunks_mut::<WIDTH>().0 {
            line[80..220].fill(0.4);
            line[220..350].fill(1.0);
        }
        levels
    }

    #[test]
    fn partially_corrects_coherent_brightness_without_changing_trace_contrast() {
        let clean = picture();
        let mut noisy = clean.clone();
        for (i, line) in noisy.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
            let parity = if i.is_multiple_of(2) { 0.001 } else { -0.001 };
            let noise = [0.01, 0.0, -0.01, 0.0, 0.0][i % 5];
            for level in line.iter_mut() {
                *level += noise;
            }
            for level in &mut line[17..30] {
                *level += parity;
            }
        }
        let before = noisy.clone();
        correct(&mut noisy, WIDTH, 0..TRACES);

        let sample = 30 * WIDTH + 120;
        for (pixel, sign) in [(sample, 1.0), (32 * WIDTH + 120, -1.0)] {
            let before_error = sign * (before[pixel] - clean[pixel]);
            let after_error = sign * (noisy[pixel] - clean[pixel]);
            assert!((0.0..0.8 * before_error).contains(&after_error));
        }
        assert_eq!(noisy[28 * WIDTH + 120], clean[28 * WIDTH + 120]);
        let contrast = |levels: &[f32]| levels[sample + 120] - levels[sample];
        assert!((contrast(&before) - contrast(&noisy)).abs() < 1e-6);
    }

    #[test]
    fn protects_a_broad_picture_border_even_when_both_porch_windows_agree() {
        let mut levels = picture();
        for line in levels.as_chunks_mut::<WIDTH>().0.iter_mut().skip(40) {
            for level in &mut line[65..275] {
                *level += 0.3;
            }
        }
        levels[40 * WIDTH + 17..40 * WIDTH + 30].fill(0.01);
        let before = levels.clone();
        correct(&mut levels, WIDTH, 0..TRACES);
        assert_eq!(levels, before);
    }

    #[test]
    fn leader_contrast_cannot_raise_the_picture_brightness_cap() {
        let rows = 20..60;
        let mut faint = picture();
        for (i, line) in faint.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
            for v in &mut line[38..384] {
                *v *= 0.1;
            }
            line[17..30].fill([0.02, 0.0, -0.02, 0.0, 0.0][i % 5]);
        }
        let mut loud_leader = faint.clone();
        for (i, line) in loud_leader.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
            if !rows.contains(&i) {
                line[80..220].fill(-1.0);
                line[220..350].fill(1.0);
            }
        }
        correct(&mut faint, WIDTH, rows.clone());
        correct(&mut loud_leader, WIDTH, rows);
        // Both agree on the known 0.1-span picture, even with a 20x larger leader.
        let point = 30 * WIDTH + 200;
        let change = 0.04 - loud_leader[point];
        assert_eq!(loud_leader[point], faint[point]);
        assert!((change - 0.0012).abs() < 1e-6, "correction {change}");
    }

    #[test]
    fn rejects_disagreement_between_the_two_porch_windows() {
        let mut levels = picture();
        levels[40 * WIDTH + 17..40 * WIDTH + 23].fill(0.01);
        levels[40 * WIDTH + 23..40 * WIDTH + 30].fill(-0.01);
        levels[45 * WIDTH + 17..45 * WIDTH + 23].fill(0.03);
        levels[45 * WIDTH + 23..45 * WIDTH + 30].fill(0.01);
        let before = levels.clone();
        correct(&mut levels, WIDTH, 0..TRACES);
        assert_eq!(levels, before);
    }
}
