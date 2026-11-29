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

fn check_circle(image: &DynamicImage) {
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
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn published_catalog_from_full_rip() {
    let temp = tempfile::tempdir().unwrap();
    let out = temp.path().join("catalog");
    let result = Command::new(env!("CARGO_BIN_EXE_voyager_explorer"))
        .args(["catalog", "--input", "assets/golden_record_stereo_48k.wav", "--output"])
        .arg(&out)
        .output()
        .expect("run catalog export");
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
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
            1 => check_circle(&image),
            8 => check_spectrum(&image),
            _ => {}
        }
    }
    assert_eq!((count, rgb), (116, 20));
}
