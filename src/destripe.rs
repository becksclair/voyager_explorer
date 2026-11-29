//! Suppress additive vertical stripes in smooth areas of a decoded image in scan coordinates.

use image::DynamicImage;

const BLUR_RADIUS: usize = 8;
const ROW_STEP: usize = 24;
const ROW_RADIUS: usize = 48;
const FOLD_ROWS: usize = 8;
const PROFILE_RADIUS: usize = 12;
const MIN_SIGNAL: f32 = 0.55;
const MAX_CORRECTION: f32 = 8.0;

/// Reduce coherent column offsets in the catalog renderer's gray or RGB pixels.
pub fn destripe(image: &mut DynamicImage) {
    match image {
        DynamicImage::ImageLuma8(gray) => {
            correct::<1>(gray.width() as usize, gray.height() as usize, gray.as_mut());
        }
        DynamicImage::ImageRgb8(rgb) => {
            correct::<3>(rgb.width() as usize, rgb.height() as usize, rgb.as_mut());
        }
        _ => {}
    }
}

fn correct<const C: usize>(width: usize, height: usize, pixels: &mut [u8]) {
    if width <= 2 * BLUR_RADIUS || height < ROW_STEP {
        return;
    }

    // ImageBuffer can own more storage than the declared picture occupies.
    let pixels = &mut pixels.as_chunks_mut::<C>().0[..width * height];
    let mut residual = horizontal_baseline(width, pixels);
    let smooth = smoothness(width, height, pixels, &residual);
    for (row_baseline, pixel) in residual.iter_mut().zip(pixels.iter()) {
        for (level, &original) in row_baseline.iter_mut().zip(pixel) {
            *level = f32::from(original) - *level;
        }
    }
    let offsets: Vec<_> = (0..height + ROW_STEP)
        .step_by(ROW_STEP)
        .map(|center| fit_offsets(width, height, center, &smooth, &residual))
        .collect();

    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        let band = y / ROW_STEP;
        let blend = (y % ROW_STEP) as f32 / ROW_STEP as f32;
        for (x, pixel) in row.iter_mut().enumerate() {
            let strength = smooth[y * width + x];
            if strength == 0.0 {
                continue;
            }
            for (c, level) in pixel.iter_mut().enumerate() {
                let offset = offsets[band][x][c] * (1.0 - blend) + offsets[band + 1][x][c] * blend;
                *level = (f32::from(*level) - strength * offset).round() as u8;
            }
        }
    }
}

fn horizontal_baseline<const C: usize>(width: usize, pixels: &[[u8; C]]) -> Vec<[f32; C]> {
    let mut kernel: [f32; 2 * BLUR_RADIUS + 1] = std::array::from_fn(|tap| {
        let distance = tap.abs_diff(BLUR_RADIUS) as f32;
        (-0.5 * (distance / 4.0).powi(2)).exp()
    });
    let total: f32 = kernel.iter().sum();
    kernel.iter_mut().for_each(|weight| *weight /= total);

    let mut baseline = Vec::with_capacity(pixels.len());
    for row in pixels.chunks_exact(width) {
        for x in 0..width {
            let mut level = [0.0; C];
            for (tap, weight) in kernel.iter().enumerate() {
                let col = (x + tap).saturating_sub(BLUR_RADIUS).min(width - 1);
                for (channel, value) in level.iter_mut().enumerate() {
                    *value += weight * f32::from(row[col][channel]);
                }
            }
            baseline.push(level);
        }
    }
    baseline
}

fn smoothness<const C: usize>(width: usize, height: usize, pixels: &[[u8; C]], baseline: &[[f32; C]]) -> Vec<f32> {
    // Across rows the column noise cancels. Across columns use the blurred
    // signal, so a stripe itself does not look like an edge.
    let mut gradients = vec![[0.0_f32; 2]; width * height];
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let i = y * width + x;
            for c in 0..C {
                let horizontal = (baseline[i + 1][c] - baseline[i - 1][c]).abs() * 0.5;
                let level = pixels[i][c];
                let above = level.abs_diff(pixels[i - width][c]);
                let below = level.abs_diff(pixels[i + width][c]);
                gradients[i][0] = gradients[i][0].max(horizontal);
                gradients[i][1] = gradients[i][1].max(f32::from(above.max(below)));
            }
        }
    }

    let mut smooth = vec![0.0; width * height];
    for y in 3..height - 3 {
        for x in BLUR_RADIUS..width - BLUR_RADIUS {
            let i = y * width + x;
            if pixels[i].iter().any(|value| !(8..=247).contains(value)) {
                continue;
            }
            // Leave a margin around structure in either direction.
            let mut horizontal = 0.0_f32;
            let mut vertical = 0.0_f32;
            for row in y - 1..=y + 1 {
                for &[dx, dy] in &gradients[row * width + x - 2..=row * width + x + 2] {
                    horizontal = horizontal.max(dx);
                    vertical = vertical.max(dy);
                }
            }
            smooth[i] = ((3.75 - horizontal) / 2.5).clamp(0.0, 1.0) * ((15.0 - vertical) / 10.0).clamp(0.0, 1.0);
        }
    }
    smooth
}

fn fit_offsets<const C: usize>(
    width: usize,
    height: usize,
    center: usize,
    smooth: &[f32],
    residual: &[[f32; C]],
) -> Vec<[f32; C]> {
    let rows = center.saturating_sub(ROW_RADIUS)..(center + ROW_RADIUS).min(height);
    let mut estimates = vec![[[0.0; 2]; C]; width];
    let mut samples: [[Vec<f32>; C]; 2] = std::array::from_fn(|_| std::array::from_fn(|_| Vec::with_capacity(ROW_RADIUS)));

    // Separate alternating strips into two disjoint estimates so fine scene
    // detail has to repeat down the columns before it can be corrected.
    for (x, estimate) in estimates.iter_mut().enumerate() {
        for y in rows.clone() {
            let i = y * width + x;
            if smooth[i] > 0.5 {
                let fold = (y / FOLD_ROWS) % 2;
                for (channel, values) in samples[fold].iter_mut().enumerate() {
                    values.push(residual[i][channel]);
                }
            }
        }
        for (channel, [first, second]) in estimate.iter_mut().enumerate() {
            if samples.iter().all(|fold| fold[channel].len() >= FOLD_ROWS) {
                *first = median(&mut samples[0][channel]);
                *second = median(&mut samples[1][channel]);
            }
            for fold in &mut samples {
                fold[channel].clear();
            }
        }
    }

    // Columns inside the blur margin never carry an estimate. Leave them out
    // so they do not dilute the evidence beside the left and right edges.
    let fitted = BLUR_RADIUS..width - BLUR_RADIUS;
    estimates
        .iter()
        .enumerate()
        .map(|(x, estimate)| {
            if !fitted.contains(&x) {
                return [0.0; C];
            }
            let neighbors =
                &estimates[x.saturating_sub(PROFILE_RADIUS).max(fitted.start)..(x + PROFILE_RADIUS + 1).min(fitted.end)];
            std::array::from_fn(|c| {
                let [a, b] = estimate[c];
                if a * b <= 0.0 {
                    return 0.0;
                }
                let agreement = profile_agreement(neighbors, c);
                // A large estimate in either fold cannot dominate the result.
                let magnitude = ((a + b) * 0.5).abs().min(1.5 * a.abs().min(b.abs()));
                a.signum() * magnitude.min(MAX_CORRECTION) * agreement
            })
        })
        .collect()
}

fn profile_agreement<const C: usize>(neighbors: &[[[f32; 2]; C]], channel: usize) -> f32 {
    let mut dot = 0.0;
    let mut energy = 0.0;
    let mut evidence = 0;
    let mut changes = 0;
    let mut previous_sign = 0.0;
    for estimate in neighbors {
        let [a, b] = estimate[channel];
        if a * b > 0.0 && a.abs().min(b.abs()) > MIN_SIGNAL {
            evidence += 1;
            let sign = a.signum();
            if previous_sign != 0.0 && sign != previous_sign {
                changes += 1;
            }
            previous_sign = sign;
        }
        let a = a.clamp(-4.0, 4.0);
        let b = b.clamp(-4.0, 4.0);
        dot += a * b;
        energy += (a * a + b * b) * 0.5;
    }
    // An isolated vertical step or bar does not have repeated polarity changes.
    if changes < 3 {
        return 0.0;
    }
    let correlation = dot / energy.max(f32::EPSILON);
    let density = evidence as f32 / neighbors.len() as f32;
    ((correlation - 0.45) / 0.25).clamp(0.0, 1.0) * ((density - 0.15) / 0.18).clamp(0.0, 1.0)
}

fn median(values: &mut [f32]) -> f32 {
    let midpoint = values.len() / 2;
    let even = values.len().is_multiple_of(2);
    let (lower, middle, _) = values.select_nth_unstable_by(midpoint, f32::total_cmp);
    if even {
        (*middle + lower.iter().copied().fold(f32::NEG_INFINITY, f32::max)) * 0.5
    } else {
        *middle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma, Rgb, RgbImage};

    const WIDTH: u32 = 120;
    const HEIGHT: u32 = 168;
    const STRIPE: [i16; 6] = [-6, 0, 4, 6, -3, -1];

    fn stripe(x: u32) -> i16 {
        STRIPE[x as usize % STRIPE.len()]
    }

    #[test]
    fn respects_image_dimensions_with_an_oversized_backing_buffer() {
        let mut raw = GrayImage::from_fn(WIDTH, HEIGHT, |x, _| Luma([(120 + stripe(x)) as u8])).into_raw();
        let mut expected = DynamicImage::ImageLuma8(GrayImage::from_raw(WIDTH, HEIGHT, raw.clone()).unwrap());
        destripe(&mut expected);
        let padding = vec![197; WIDTH as usize];
        raw.extend_from_slice(&padding);
        let mut padded = DynamicImage::ImageLuma8(GrayImage::from_raw(WIDTH, HEIGHT, raw).unwrap());
        destripe(&mut padded);
        let (picture, tail) = padded.as_luma8().unwrap().as_raw().split_at((WIDTH * HEIGHT) as usize);
        assert_eq!(picture, expected.as_luma8().unwrap().as_raw());
        assert_eq!(tail, padding);
    }

    #[test]
    fn corrects_stripes_in_smooth_rows_and_preserves_texture() {
        let original = GrayImage::from_fn(WIDTH, HEIGHT, |x, y| {
            let gray = if y < 92 {
                95 + (x / 11 + y / 6) as i16 + stripe(x)
            } else {
                46 + ((13 * x + 23 * y) % 86) as i16
            };
            Luma([gray as u8])
        });
        let mut image = DynamicImage::ImageLuma8(original.clone());
        destripe(&mut image);
        let actual = image.as_luma8().unwrap();

        for y in 12..75 {
            for x in 16..WIDTH - 16 {
                let clean = 95 + (x / 11 + y / 6) as u8;
                assert!(actual[(x, y)][0].abs_diff(clean) <= 1, "at {x},{y}");
            }
        }
        for y in 92..HEIGHT {
            for x in 0..WIDTH {
                assert_eq!(actual[(x, y)], original[(x, y)], "at {x},{y}");
            }
        }
    }

    #[test]
    fn preserves_flat_fields_and_isolated_vertical_features() {
        for gray in [
            GrayImage::from_pixel(WIDTH, HEIGHT, Luma([112])),
            GrayImage::from_fn(WIDTH, HEIGHT, |x, _| {
                Luma([match x {
                    25..=27 => 108,
                    61.. => 115,
                    _ => 112,
                }])
            }),
            GrayImage::from_fn(WIDTH, HEIGHT, |x, y| {
                let offset = if (y as usize / FOLD_ROWS).is_multiple_of(2) {
                    stripe(x)
                } else {
                    -stripe(x)
                };
                Luma([(110 + offset) as u8])
            }),
        ] {
            let original = DynamicImage::ImageLuma8(gray);
            let mut image = original.clone();
            destripe(&mut image);
            assert_eq!(image.as_bytes(), original.as_bytes());
        }
    }

    #[test]
    fn corrects_sparse_stripes_up_to_the_side_margins() {
        let original = GrayImage::from_fn(WIDTH, HEIGHT, |x, _| {
            Luma([match x % 6 {
                0 => 124,
                3 => 116,
                _ => 120,
            }])
        });
        let mut image = DynamicImage::ImageLuma8(original);
        destripe(&mut image);
        let actual = image.as_luma8().unwrap();

        for y in 12..HEIGHT - 12 {
            for x in BLUR_RADIUS as u32..WIDTH - BLUR_RADIUS as u32 {
                assert_eq!(actual[(x, y)][0], 120, "at {x},{y}");
            }
        }
    }

    #[test]
    fn protects_lettering_inside_a_striped_field() {
        fn letter(x: u32, y: u32) -> bool {
            ((42..=57).contains(&x) && (50..=52).contains(&y)) || ((48..=51).contains(&x) && (50..=80).contains(&y))
        }
        let original = GrayImage::from_fn(WIDTH, HEIGHT, |x, y| {
            let base = if letter(x, y) { 35 } else { 136 };
            Luma([(base + stripe(x)) as u8])
        });
        let mut image = DynamicImage::ImageLuma8(original.clone());
        destripe(&mut image);
        let actual = image.as_luma8().unwrap();

        for (x, y, pixel) in actual.enumerate_pixels() {
            if letter(x, y) {
                assert_eq!(pixel, original.get_pixel(x, y), "at {x},{y}");
            }
        }
        assert_eq!(actual[(30, 60)][0], 136);
    }

    #[test]
    fn estimates_each_rgb_channel_and_region_independently() {
        let original = RgbImage::from_fn(WIDTH, HEIGHT, |x, y| {
            let sign = if y < HEIGHT / 2 { 1 } else { -1 };
            Rgb([(122 + sign * stripe(x)) as u8, (95 - sign * stripe(x + 1)) as u8, 157])
        });
        let mut image = DynamicImage::ImageRgb8(original);
        destripe(&mut image);
        let actual = image.as_rgb8().unwrap();

        for y in (12..44).chain(128..HEIGHT - 12) {
            for x in 16..WIDTH - 16 {
                let [red, green, blue] = actual[(x, y)].0;
                assert!(red.abs_diff(122) <= 1, "at {x},{y}");
                assert!(green.abs_diff(95) <= 1, "at {x},{y}");
                assert_eq!(blue, 157, "at {x},{y}");
            }
        }
    }

    #[test]
    fn caps_correction_for_strong_stripes() {
        let original = GrayImage::from_fn(WIDTH, HEIGHT, |x, _| Luma([if x.is_multiple_of(2) { 110 } else { 140 }]));
        let mut image = DynamicImage::ImageLuma8(original.clone());
        destripe(&mut image);
        let actual = image.as_luma8().unwrap();

        assert_eq!(actual[(40, 60)][0], 118);
        assert_eq!(actual[(41, 60)][0], 132);
        for (before, after) in original.as_raw().iter().zip(actual.as_raw()) {
            assert!(before.abs_diff(*after) <= 8);
        }
    }
}
