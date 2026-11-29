//! Opt-in acceptance of the final, published-orientation pictures. The
//! baseline contains only block averages of visually reviewed local renders.
use std::process::Command;

use image::{DynamicImage, GenericImageView};

const BASELINE: &str = include_str!("fixtures/catalog-baseline.tsv");

fn block_means(image: &DynamicImage) -> Vec<u8> {
    let (w, h) = image.dimensions();
    let channels = usize::from(image.color().channel_count());
    let mut means = Vec::new();
    for row in 0..8 {
        for col in 0..8 {
            let mut sums = [0u32; 3];
            let mut count = 0;
            for y in row * h / 8..(row + 1) * h / 8 {
                for x in col * w / 8..(col + 1) * w / 8 {
                    let pixel = image.get_pixel(x, y);
                    for c in 0..channels {
                        sums[c] += u32::from(pixel[c]);
                    }
                    count += 1;
                }
            }
            means.extend(sums[..channels].iter().map(|sum| (sum / count) as u8));
        }
    }
    means
}

fn check_circle(image: &DynamicImage, centered_timing: bool) {
    let gray = image.to_luma8();
    let (w, h) = gray.dimensions();
    let cx = w / 2;
    let cy = h / 2;
    // Cross each side of the ring away from the faint slide edges. Use the
    // darkest location on a five-pixel-wide strip to suppress tape noise.
    let x_at = |x| (cy - 2..=cy + 2).map(|y| u32::from(gray.get_pixel(x, y)[0])).sum::<u32>();
    let y_at = |y| (cx - 2..=cx + 2).map(|x| u32::from(gray.get_pixel(x, y)[0])).sum::<u32>();
    let left = (w / 8..cx - w / 8).min_by_key(|&x| x_at(x)).unwrap();
    let right = (cx + w / 8..w * 7 / 8).min_by_key(|&x| x_at(x)).unwrap();
    let top = (3..h / 4).min_by_key(|&y| y_at(y)).unwrap();
    let bottom = (h * 3 / 4..h - 3).min_by_key(|&y| y_at(y)).unwrap();
    // Centered timing moves both extrema of the calibration ring down two
    // rows. The common plate fixture alone would also accept a no-op flag.
    let expected = if centered_timing { (24, 328) } else { (22, 326) };
    assert_eq!((top, bottom), expected, "calibration ring position");
    let (dx, dy) = (right - left, bottom - top);
    assert!(
        (298..=310).contains(&dx) && dx.abs_diff(dy) <= 4,
        "calibration ring {dx} × {dy}"
    );
    assert!(
        x_at(cx) > x_at(left) + 400 && y_at(cy) > y_at(top) + 400,
        "expected a dark ring on a light field"
    );
}

/// The recording alternates sync pulse widths on successive traces. Look
/// for a brightness pattern shared by most traces at the same scan phase.
/// Neighbor subtraction cancels a smooth picture gradient, and a median
/// rejects individual picture edges. Measure in the published PNG so this
/// covers the complete decode, registration and display path.
fn check_alternating_lines(image: &DynamicImage, filename: &str) {
    let rgb = image.to_rgb8();
    let scan = if rgb.height() > rgb.width() {
        image::imageops::rotate90(&rgb)
    } else {
        rgb
    };
    let width = scan.width() as usize;
    let mut differences = Vec::with_capacity(width - 2);
    let mut squared = 0.0;
    for row in scan.as_raw().as_chunks::<3>().0.chunks_exact(width) {
        for channel in 0..3 {
            differences.clear();
            differences.extend(row.windows(3).enumerate().map(|(i, p)| {
                let delta = 2 * i32::from(p[1][channel]) - i32::from(p[0][channel]) - i32::from(p[2][channel]);
                if i.is_multiple_of(2) {
                    delta
                } else {
                    -delta
                }
            }));
            let middle = differences.len() / 2;
            let amplitude = f64::from(*differences.select_nth_unstable(middle).1) / 4.0;
            squared += amplitude * amplitude;
        }
    }
    let rms = (squared / (3.0 * f64::from(scan.height()))).sqrt();
    assert!(rms < 3.0, "{filename} has a coherent alternating stripe of {rms:.2}/255");
}

fn check_spectrum(image: &DynamicImage) {
    let (w, h) = image.dimensions();
    for (x_pct, dominant) in [(30, 2), (50, 1), (78, 0)] {
        let x = w * x_pct / 100;
        let y = h / 2;
        let mut sums = [0; 3];
        for yy in y - 4..=y + 4 {
            for xx in x - 4..=x + 4 {
                let pixel = image.get_pixel(xx, yy);
                for c in 0..3 {
                    sums[c] += u32::from(pixel[c]);
                }
            }
        }
        assert!(
            (0..3).all(|c| c == dominant || sums[dominant] > sums[c] + 81 * 15),
            "spectrum at {x_pct}% should favor channel {dominant}: {sums:?}"
        );
        let surround = image.get_pixel(x, h / 4);
        assert!(
            sums[dominant] / 81 > u32::from(surround[dominant]) + 25,
            "spectrum band lost against surround"
        );
    }

    // Small blocks suppress tape grain. These neutral areas are outside
    // both the colored band and the four intervals used for calibration.
    let rgb = image.to_rgb8();
    let mut squared = 0.0;
    let mut blocks = 0;
    for y in (60..112).step_by(4).chain([152]).chain((260..300).step_by(4)) {
        for x in (120..440).step_by(8) {
            let mut sums = [0u32; 3];
            for py in y..y + 4 {
                for px in x..x + 8 {
                    for (sum, value) in sums.iter_mut().zip(rgb.get_pixel(px, py).0) {
                        *sum += u32::from(value);
                    }
                }
            }
            let mean = f64::from(sums.iter().sum::<u32>()) / (3.0 * 32.0);
            squared += sums.map(|sum| (f64::from(sum) / 32.0 - mean).powi(2)).iter().sum::<f64>();
            blocks += 1;
        }
    }
    let rms = (squared / (3.0 * f64::from(blocks))).sqrt();
    assert!(rms < 2.0, "Solar Spectrum neutral field chroma RMS {rms:.2}/255");
}

fn check_fish_shadow(image: &DynamicImage) {
    // Two scans cross from the bright opening into dark water on its left.
    // In the published plate that water stays flat for the next 46 pixels.
    // The old decoder left a 33–36 level red trail at these transitions.
    let rgb = image.to_rgb8();
    for (x, y) in [(225u32, 90u32), (223, 109)] {
        let patch_mean = |center: u32, c: usize| {
            let mut sum = 0;
            for yy in y - 3..=y + 3 {
                for xx in center - 3..=center + 3 {
                    sum += i32::from(rgb.get_pixel(xx, yy)[c]);
                }
            }
            sum / 49
        };
        for c in 0..3 {
            let near = patch_mean(x - 8, c);
            let far = patch_mean(x - 43, c);
            assert!(
                (near - far).abs() < 16,
                "Fish shadow at {x},{y}, channel {c}: {near} to {far}"
            );
        }
        assert!(
            patch_mean(x + 10, 0) - (patch_mean(x - 8, 0) + patch_mean(x - 43, 0)) / 2 > 175,
            "Fish edge contrast at {x},{y}"
        );
    }
}

fn check_earth_color(image: &DynamicImage) {
    let rgb = image.to_rgb8();
    let region = |xs: std::ops::Range<u32>, ys: std::ops::Range<u32>| {
        ys.flat_map(|y| xs.clone().map(move |x| (x, y)))
            .map(|(x, y)| rgb.get_pixel(x, y).0)
            .collect::<Vec<_>>()
    };
    // Held-out lettering beneath the globe. Compare its brightest decile to
    // the local space background. The old yellow cast lost ~45% of blue.
    let mut glyphs = region(151..235, 431..447);
    glyphs.sort_unstable_by_key(|p| p.iter().map(|&v| u16::from(v)).sum::<u16>());
    let space = region(151..235, 413..428);
    let bright = &glyphs[glyphs.len() * 9 / 10..];
    let mean = |pixels: &[[u8; 3]], c: usize| pixels.iter().map(|p| f64::from(p[c])).sum::<f64>() / pixels.len() as f64;
    let contrast = |c| mean(bright, c) - mean(&space, c);
    let blue_green = contrast(2) / contrast(1);
    assert!(
        (0.80..1.20).contains(&blue_green),
        "Earth scale lettering blue/green contrast {blue_green:.3}"
    );

    // These plate landmarks are independent of the scale-bar calibration.
    let median = |pixels: Vec<[u8; 3]>| {
        [0, 1, 2].map(|channel| {
            let mut values: Vec<_> = pixels.iter().map(|pixel| i32::from(pixel[channel])).collect();
            let midpoint = values.len() / 2;
            *values.select_nth_unstable(midpoint).1
        })
    };
    let space = median(region(75..185, 54..80));
    assert!(space.into_iter().all(|value| value < 16), "space {space:?}");
    // A separate black strip between the calibration margin and the globe
    // measures trails without reusing either the margin or the top of frame.
    let flank = region(38..43, 145..365);
    let flank_rms = [0, 1, 2]
        .map(|channel| (flank.iter().map(|pixel| f64::from(pixel[channel]).powi(2)).sum::<f64>() / flank.len() as f64).sqrt());
    assert!(
        flank_rms.into_iter().all(|value| value < 13.0),
        "space beside globe RMS {flank_rms:?}"
    );
    let [r, g, b] = median(region(135..148, 136..147));
    assert!(r > g + 15 && b >= g - 5 && b < r, "clouds {:?}", [r, g, b]);
    let [r, g, b] = median(region(90..98, 331..338));
    assert!(b > g + 8 && b > r + 8, "water {:?}", [r, g, b]);
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn published_catalog_from_full_rip() {
    check_catalog_from_full_rip(false);
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn centered_catalog_from_full_rip() {
    check_catalog_from_full_rip(true);
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn adaptive_destriping_reduces_monument_valley_sky_bands() {
    use voyager_explorer::{
        analysis::find_image_bounds,
        audio::{WavReader, WaveformChannel},
        catalog_render::{catalog_pictures, render_picture_with_options, CatalogRenderOptions},
        sstv::{DecoderParams, RestorationTrial},
    };

    let reader = WavReader::from_file("assets/golden_record_stereo_48k.wav").unwrap();
    let channel = WaveformChannel::Left;
    let samples = reader.get_samples(channel);
    let frames = find_image_bounds(samples, reader.sample_rate, &Default::default())
        .into_iter()
        .map(|frame| frame.start_sample..frame.end_sample)
        .collect::<Vec<_>>();
    let picture = catalog_pictures(channel).into_iter().find(|p| p.ordinal == 45).unwrap();
    let ranges = picture.ranges(&frames).unwrap();
    // Measure the default render as well as the brightness trial.
    for restoration_trial in [RestorationTrial::Off, RestorationTrial::Brightness] {
        let params = DecoderParams {
            restoration_trial,
            ..Default::default()
        };
        let [before, after] = [false, true].map(|destripe| {
            render_picture_with_options(
                samples,
                reader.sample_rate,
                &params,
                &ranges,
                CatalogRenderOptions { destripe },
            )
            .unwrap()
        });
        assert_eq!(after.dimensions(), before.dimensions());
        assert_eq!(after.color(), image::ColorType::Rgb8);

        // Average down each column of clear sky, then isolate narrow changes across
        // adjacent columns. These two regions were selected before fitting the filter.
        for rows in [24..39, 42..57] {
            let stripe_energy = |image: &DynamicImage| {
                let luma = image.to_luma8();
                let profile: Vec<_> = (131..353)
                    .map(|x| {
                        rows.clone().map(|y| f64::from(luma.get_pixel(x, y)[0])).sum::<f64>() / f64::from(rows.end - rows.start)
                    })
                    .collect();
                profile.windows(3).map(|w| (w[1] - (w[0] + w[2]) * 0.5).powi(2)).sum::<f64>()
            };
            let ratio = (stripe_energy(&after) / stripe_energy(&before)).sqrt();
            assert!(
                ratio < 0.8,
                "{restoration_trial:?}: clear sky at {rows:?} retained {:.1}% of its scan-column RMS",
                100.0 * ratio
            );
        }
    }
}

fn check_catalog_from_full_rip(centered_timing: bool) {
    let temp = tempfile::tempdir().unwrap();
    let out = temp.path().join("catalog");
    export_catalog(&out, centered_timing, None);
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 116);
    let mut count = 0;
    let mut rgb = 0;
    for line in BASELINE.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<_> = line.split_whitespace().collect();
        let filename = fields[0];
        assert!(
            filename.starts_with(&format!("{:03}_", count + 1)),
            "catalog order at {filename}"
        );
        let image = image::open(out.join(filename)).unwrap();
        assert_eq!(
            format!("{}x{}", image.width(), image.height()),
            fields[1],
            "{filename} picture bounds"
        );
        let channels = image.color().channel_count();
        assert_eq!(channels, fields[2].parse::<u8>().unwrap(), "{filename} channels");
        rgb += usize::from(channels == 3);
        check_alternating_lines(&image, filename);
        let means = block_means(&image);
        assert_eq!(fields[3].len(), means.len() * 2, "{filename} baseline length");
        let expected: Vec<u8> = fields[3]
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        assert_eq!(means.len(), expected.len());
        let errors: Vec<_> = means.iter().zip(expected).map(|(a, b)| a.abs_diff(b)).collect();
        assert!(
            errors.iter().all(|&d| d <= 12) && errors.iter().map(|&d| u32::from(d)).sum::<u32>() <= 2 * errors.len() as u32,
            "{filename} differs from reviewed picture"
        );
        count += 1;
        match count {
            1 => check_circle(&image, centered_timing),
            5 | 6 => {
                // Both diagrams start on bright paper. Sampling the transition
                // from the porch darkened the first row to 32 and 125 levels.
                let first = (0..image.width()).map(|x| u32::from(image.get_pixel(x, 0)[0])).sum::<u32>() / image.width();
                let reviewed = if count == 5 { 153 } else { 223 };
                assert!(first.abs_diff(reviewed) <= 5, "{filename} leading paper margin: {first}");
            }
            8 => check_spectrum(&image),
            12 => check_earth_color(&image),
            55 => check_fish_shadow(&image),
            _ => {}
        }
    }
    assert_eq!((count, rgb), (116, 20));
}

fn export_catalog(out: &std::path::Path, centered_timing: bool, trial: Option<&str>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_voyager_explorer"));
    command
        .args(["catalog", "--input", "assets/golden_record_stereo_48k.wav", "--output"])
        .arg(out);
    if centered_timing {
        command.arg("--centered-timing");
    }
    if let Some(trial) = trial {
        command.args(["--trial", trial]);
    }
    let result = command.output().expect("run catalog export");
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn restoration_trials_preserve_registered_geometry_and_color() {
    let temp = tempfile::tempdir().unwrap();
    let mut previous_home = None;
    for stage in ["off", "timing", "brightness", "trails"] {
        let out = temp.path().join(stage);
        export_catalog(&out, true, Some(stage));
        for line in BASELINE.lines().filter(|line| !line.starts_with('#')) {
            let fields: Vec<_> = line.split_whitespace().collect();
            let img = image::open(out.join(fields[0])).unwrap();
            assert_eq!(
                format!("{}x{}", img.width(), img.height()),
                fields[1],
                "{stage} {}",
                fields[0]
            );
            assert_eq!(img.color().channel_count(), fields[2].parse::<u8>().unwrap());
            // The brightness and trails stages move whole traces.
            check_alternating_lines(&img, &format!("{stage} {}", fields[0]));
            if fields[0].starts_with("008_") {
                check_spectrum(&img);
            }
            if fields[0].starts_with("055_") {
                check_fish_shadow(&img);
            }
            if fields[0].starts_with("012_") {
                check_earth_color(&img);
                let pixels = img.into_bytes();
                assert_ne!(previous_home.as_ref(), Some(&pixels), "{stage} should change the Home render");
                previous_home = Some(pixels);
            }
        }
    }
}
