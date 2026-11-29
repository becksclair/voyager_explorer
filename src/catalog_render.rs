//! Render a published picture from its original scan lines. Both the GUI and
//! catalog export consume these upright, cropped pixels.
use std::ops::Range;

use anyhow::{ensure, Context, Result};
use image::{DynamicImage, GrayImage, RgbImage};

use crate::analysis::picture::{find_picture_on_syncs, MIN_WHOLE_PICTURE_ROWS};
use crate::analysis::sync::track_line_syncs;
use crate::analysis::{ImageBounds, SyncParams};
use crate::audio::WaveformChannel;
use crate::catalog::{channel_catalog, color_triplets, FRAMES_PER_CHANNEL};
use crate::pipeline::{display_crop_cols, registration_lags};
use crate::sstv::{normalize_levels, percentile_bounds, DecoderParams, SstvDecoder, DC_RESTORE_PREROLL_SECS};

/// Whether segmented bounds cover a 78-frame catalog channel: every frame has
/// at least `MIN_WHOLE_PICTURE_ROWS` sync lines, and the opening and closing
/// frames each hold a whole picture with start burst and trailing leader so
/// files cut mid-picture at either end are rejected.
pub fn has_complete_catalog_channel(samples: &[f32], sample_rate: u32, bounds: &[ImageBounds]) -> bool {
    if bounds.len() != FRAMES_PER_CHANNEL || bounds.iter().any(|b| b.line_count < MIN_WHOLE_PICTURE_ROWS) {
        return false;
    }
    let sync_params = SyncParams::default();
    let has_whole_edge_picture = |bound: &ImageBounds| {
        let Some(frame) = samples.get(bound.start_sample..bound.end_sample) else {
            return false;
        };
        let syncs = track_line_syncs(frame, sample_rate, &sync_params);
        find_picture_on_syncs(frame, &syncs, true).is_some()
    };
    has_whole_edge_picture(&bounds[0]) && has_whole_edge_picture(&bounds[FRAMES_PER_CHANNEL - 1])
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CatalogRenderOptions {
    pub destripe: bool,
}

#[derive(Clone, Debug)]
pub struct CatalogPicture {
    pub ordinal: usize,
    pub label: &'static str,
    pub first: usize,
    pub last: usize,
    rgb: Option<[usize; 3]>,
}

#[derive(Clone, Debug)]
pub struct PictureRanges {
    members: Members,
    ordinal: usize,
}

#[derive(Clone, Debug)]
enum Members {
    Gray(Range<usize>),
    Rgb([Range<usize>; 3]),
}

impl CatalogPicture {
    pub fn ranges(&self, bounds: &[Range<usize>]) -> Result<PictureRanges> {
        ensure!(
            bounds.len() == FRAMES_PER_CHANNEL,
            "expected 78 catalog frames, found {}",
            bounds.len()
        );
        Ok(PictureRanges {
            ordinal: self.ordinal,
            members: match self.rgb {
                Some(rgb) => Members::Rgb(rgb.map(|i| bounds[i].clone())),
                None => Members::Gray(bounds.get(self.first).context("invalid catalog frame index")?.clone()),
            },
        })
    }
}

pub fn catalog_pictures(channel: WaveformChannel) -> Vec<CatalogPicture> {
    let offset = match channel {
        WaveformChannel::Left => 0,
        WaveformChannel::Right => FRAMES_PER_CHANNEL - 2 * color_triplets(WaveformChannel::Left).len(),
    };
    let entries = channel_catalog(channel);
    let triplets = color_triplets(channel);
    let mut pictures = Vec::new();
    let mut first = 0;
    while first < entries.len() {
        let rgb = triplets.iter().find(|t| t.contains(&first)).copied();
        let last = first + if rgb.is_some() { 2 } else { 0 };
        pictures.push(CatalogPicture {
            ordinal: offset + pictures.len() + 1,
            label: entries[first].label,
            first,
            last,
            rgb,
        });
        first = last + 1;
    }
    pictures
}

pub fn render_picture(samples: &[f32], sample_rate: u32, params: &DecoderParams, ranges: &PictureRanges) -> Result<DynamicImage> {
    render_picture_with_options(samples, sample_rate, params, ranges, CatalogRenderOptions::default())
}

pub fn render_picture_with_options(
    samples: &[f32],
    sample_rate: u32,
    params: &DecoderParams,
    ranges: &PictureRanges,
    options: CatalogRenderOptions,
) -> Result<DynamicImage> {
    let decoder = SstvDecoder::new();
    let width = params.effective_width();
    let decode = |range: &Range<usize>, params: &DecoderParams| {
        let frame = samples.get(range.clone()).context("catalog frame outside audio")?;
        let pre = (sample_rate as f64 * DC_RESTORE_PREROLL_SECS) as usize;
        let decoded = decoder.decode_levels_with_metadata(
            &samples[range.start.saturating_sub(pre)..range.start],
            frame,
            params,
            sample_rate,
        )?;
        ensure!(
            decoded.sync_locked,
            "catalog frame did not sync-lock at sample {}",
            range.start
        );
        let rows = decoded.picture_rows.context("catalog frame has no detected picture")?;
        Ok::<_, anyhow::Error>((decoded.levels, rows))
    };

    let frames: &[Range<usize>] = match &ranges.members {
        Members::Gray(range) => std::slice::from_ref(range),
        Members::Rgb(rgb) => rgb,
    };
    let mut planes = frames.iter().map(|range| decode(range, params)).collect::<Result<Vec<_>>>()?;
    let mut lags = [0; 3];
    if let [red, green, blue] = planes.as_slice() {
        // These trials adjust brightness and timing within a trace. Keep the
        // reviewed registration across traces, including the common crop.
        // Settings the trials do not support already decode without them.
        let registration;
        let trial_off =
            params.restoration_trial == crate::sstv::RestorationTrial::Off || !params.supports_centered_timing(sample_rate);
        let channels = if trial_off {
            [red, green, blue]
        } else {
            let control = DecoderParams {
                restoration_trial: crate::sstv::RestorationTrial::Off,
                ..*params
            };
            registration = frames
                .iter()
                .map(|frame| decode(frame, &control))
                .collect::<Result<Vec<_>>>()?;
            [&registration[0], &registration[1], &registration[2]]
        };
        (lags[1], lags[2]) = registration_lags(channels.map(|p| p.0.as_slice()), &channels.map(|p| Some(p.1.clone())), width);
    }

    // A source plane samples row y + lag. Translate each detected picture
    // interval into the common coordinate system before intersecting it.
    let mut rows = 0..i64::MAX;
    for ((_, picture), lag) in planes.iter().zip(lags) {
        rows.start = rows.start.max(picture.start as i64 - lag);
        rows.end = rows.end.min(picture.end as i64 - lag);
    }
    ensure!(rows.start < rows.end, "registered pictures do not overlap");
    let calibrate_home = ranges.ordinal == 12 && planes.len() == 3 && params.dc_restore && params.invert;
    if calibrate_home {
        reference_home_space(&mut planes, width);
    }
    let cols = display_crop_cols(width);
    let w = (rows.end - rows.start) as u32;
    let h = cols.len() as u32;
    let mut levels = Vec::with_capacity(w as usize * h as usize * planes.len());
    // Each original scan line is vertical. Traversing columns first
    // transposes the output and puts RGB samples in pixel order.
    for col in cols {
        for row in rows.clone() {
            for ((plane, _), lag) in planes.iter().zip(lags) {
                levels.push(plane[(row + lag) as usize * width + col]);
            }
        }
    }
    if calibrate_home {
        // Home's scale bars have blue-to-green contrast of about 0.56
        // against adjacent black in both the 48 and 384 kHz transfers.
        // In the aligned published plate their ratios are 0.90 and 0.97.
        // The mean relative gain of 1.67 retains the warm red/green balance.
        for pixel in levels.as_chunks_mut::<3>().0 {
            pixel[2] *= 1.67;
        }
    }
    let (lo, hi) = percentile_bounds(&levels, 0.005, 0.995);
    if ranges.ordinal == 8 && planes.len() == 3 && params.dc_restore {
        reference_spectrum_field(levels.as_chunks_mut::<3>().0, w as usize, h as usize);
    }
    // Home's backdrop is black at the restored blanking level. A joint
    // percentile instead puts the noise peaks above black and lifts space.
    let hi = if calibrate_home && lo < 0.0 { 0.0 } else { hi };
    let pixels = normalize_levels(&levels, lo, hi, params.invert, params.gamma);
    let mut image: DynamicImage = match &ranges.members {
        Members::Gray(_) => GrayImage::from_raw(w, h, pixels)
            .context("invalid grayscale geometry")?
            .into(),
        Members::Rgb(_) => RgbImage::from_raw(w, h, pixels).context("invalid RGB geometry")?.into(),
    };
    if options.destripe {
        // Each scan is still a column. The published rotation can turn it into a row.
        crate::destripe::destripe(&mut image);
    }
    Ok(published_orientation(image, ranges.ordinal))
}

/// Reference each Solar Spectrum trace to four neutral bands in the cropped
/// scan. Remove the slowly varying channel differences while retaining the
/// original mean level, including the slide mount and the spectrum itself.
fn reference_spectrum_field(levels: &mut [[f32; 3]], traces: usize, height: usize) {
    let windows = [28..43, 133..148, 240..255, 303..318].map(|window| window.start * height / 346..window.end * height / 346);
    if traces < 9 || windows.iter().any(|window| window.len() < 3) {
        return;
    }
    let centers = windows.each_ref().map(|window| (window.start + window.end - 1) as f32 / 2.0);
    let mut samples = Vec::new();
    let anchors = windows.map(|window| {
        let field: Vec<[f32; 3]> = (0..traces)
            .map(|trace| {
                std::array::from_fn(|channel| {
                    samples.clear();
                    samples.extend(
                        window
                            .clone()
                            .map(|y| levels[y * traces + trace][channel])
                            .filter(|level| level.is_finite()),
                    );
                    if samples.is_empty() {
                        return 0.0;
                    }
                    samples.sort_unstable_by(f32::total_cmp);
                    (samples[(samples.len() - 1) / 2] + samples[samples.len() / 2]) / 2.0
                })
            })
            .collect();
        // Smooth along the strip so an isolated dropout or mount edge does
        // not transfer its color to the rest of the trace.
        (0..traces)
            .map(|trace| {
                std::array::from_fn(|channel| {
                    let mut neighbors: [f32; 9] =
                        std::array::from_fn(|i| field[(trace + i).saturating_sub(4).min(traces - 1)][channel]);
                    neighbors.sort_unstable_by(f32::total_cmp);
                    neighbors[4]
                })
            })
            .collect::<Vec<[f32; 3]>>()
    });

    for (y, row) in levels.chunks_exact_mut(traces).enumerate() {
        let y = y as f32;
        // Clamping the interpolation holds the nearest reference outside
        // its center and gives a continuous estimate between centers.
        let upper = centers.partition_point(|&center| center < y).clamp(1, 3);
        let lower = upper - 1;
        let t = ((y - centers[lower]) / (centers[upper] - centers[lower])).clamp(0.0, 1.0);
        for (trace, pixel) in row.iter_mut().enumerate() {
            let a = anchors[lower][trace];
            let b = anchors[upper][trace];
            let field: [f32; 3] = std::array::from_fn(|channel| a[channel] + t * (b[channel] - a[channel]));
            let gray = field.iter().sum::<f32>() / 3.0;
            for (level, field) in pixel.iter_mut().zip(field) {
                *level -= field - gray;
            }
        }
    }
}

/// Estimate residual brightness from Home's black margin at the start of
/// each scan. Apply a rapidly decaying correction to the entire scan, so the
/// median of the black margin has little influence deep into the picture.
fn reference_home_space(planes: &mut [(Vec<f32>, Range<usize>)], width: usize) {
    let space = width * 15 / 100..width * 17 / 100;
    if space.len() < 3 {
        return;
    }
    // The measured margin precedes the globe and its scale marks. The
    // correction falls by 1/e over 12% of a scan, about 1 ms on this rip.
    let center = (space.start + space.end - 1) as f32 / 2.0;
    let decay = width as f32 * 0.12;
    let weights: Vec<_> = (0..width)
        .map(|col| (-(col as f32 - center).max(0.0) / decay).exp())
        .collect();
    let mut margin = Vec::with_capacity(space.len());
    for (levels, rows) in planes {
        if rows.len() < 5 {
            continue;
        }
        let levels = &mut levels[rows.start * width..rows.end * width];
        let offsets: Vec<_> = levels
            .chunks_exact(width)
            .map(|line| {
                margin.clear();
                margin.extend(line[space.clone()].iter().copied().filter(|sample| sample.is_finite()));
                if margin.is_empty() {
                    0.0
                } else {
                    let middle = margin.len() / 2;
                    // Negative-going video: correct only excess brightness.
                    margin.select_nth_unstable_by(middle, f32::total_cmp).1.min(0.0)
                }
            })
            .collect();
        for (row, line) in levels.chunks_exact_mut(width).enumerate() {
            let mut neighbors: [f32; 5] = std::array::from_fn(|i| offsets[(row + i).saturating_sub(2).min(offsets.len() - 1)]);
            neighbors.sort_unstable_by(f32::total_cmp);
            for (level, weight) in line.iter_mut().zip(&weights) {
                *level -= neighbors[2] * weight;
            }
        }
    }
}

// The slides were laid on the record in mixed orientations. These catalog
// metadata are relative to the transposed scan, measured against the
// published plates (https://goldenrecord.org/) including the print and
// scale bars. A global rotation would turn the landscape slides sideways.
fn published_orientation(image: DynamicImage, ordinal: usize) -> DynamicImage {
    match ordinal {
        18..=26
        | 32..=35
        | 39
        | 46
        | 48..=50
        | 52..=55
        | 60
        | 63
        | 64
        | 66
        | 68
        | 69
        | 76
        | 85
        | 93
        | 94
        | 96
        | 98
        | 102
        | 113 => image.rotate90(),
        11 | 12 | 116 => image.rotate270(),
        2 | 47 => image.rotate180(),
        31 => image.flipv(),
        45 | 56 => image.fliph(),
        _ => image,
    }
}

#[cfg(test)]
mod tests {
    use super::{has_complete_catalog_channel, reference_home_space, reference_spectrum_field, ImageBounds, FRAMES_PER_CHANNEL};

    #[test]
    fn home_space_reference_blackens_a_bright_margin_and_fades_into_the_scan() {
        let (width, rows) = (432, 8);
        let margin = width * 15 / 100;
        // Negative-going video: -0.02 is brighter than black, 0.01 darker.
        for (residue, corrected) in [(-0.02, 0.0), (0.01, 0.01)] {
            let mut planes = [(vec![residue; width * (rows + 2)], 1..rows + 1)];
            reference_home_space(&mut planes, width);
            let (levels, picture) = &planes[0];
            for row in picture.clone() {
                let line = &levels[row * width..(row + 1) * width];
                assert!((line[margin] - corrected).abs() < 1e-6, "margin at {}", line[margin]);
                assert!((line[width - 1] - residue).abs() < 1e-3, "scan end at {}", line[width - 1]);
            }
            // Rows outside the detected picture are not touched.
            assert!(levels[..width]
                .iter()
                .chain(&levels[(rows + 1) * width..])
                .all(|&level| level == residue));
        }
    }

    #[test]
    fn home_space_reference_skips_narrow_and_short_scans() {
        for (width, rows) in [(1, 8), (432, 4)] {
            let mut planes = [(vec![-0.01; width * rows], 0..rows)];
            reference_home_space(&mut planes, width);
            assert!(planes[0].0.iter().all(|&level| level == -0.01));
        }
    }

    #[test]
    fn spectrum_reference_preserves_rgb_sum_at_nondefault_height() {
        let (traces, height) = (11, 173);
        let bias = [0.03, -0.01, -0.02];
        let mut expected = vec![[-0.05; 3]; traces * height];
        expected[84 * traces + 5] = [-0.30, -0.13, -0.04];
        let mut levels: Vec<_> = expected
            .iter()
            .map(|pixel| std::array::from_fn(|channel| pixel[channel] + bias[channel]))
            .collect();
        reference_spectrum_field(&mut levels, traces, height);
        for (corrected, original) in levels.iter().zip(expected) {
            assert!((corrected.iter().sum::<f32>() - original.iter().sum::<f32>()).abs() < 1e-6);
            assert!(corrected.iter().zip(original).all(|(a, b)| (a - b).abs() < 1e-6));
        }

        let mut small = vec![bias; traces * 20];
        reference_spectrum_field(&mut small, traces, 20);
        assert_eq!(small, vec![bias; traces * 20]);
    }

    #[test]
    fn catalog_completeness_check_rejects_short_or_unframed_channels() {
        let mut bounds: Vec<_> = (0..FRAMES_PER_CHANNEL)
            .map(|i| ImageBounds {
                start_sample: i * 1000,
                end_sample: (i + 1) * 1000,
                start_secs: 0.0,
                end_secs: 0.0,
                line_count: 520,
                median_interval_samples: 400.0,
                confidence: 1.0,
            })
            .collect();
        let silence = vec![0.0f32; FRAMES_PER_CHANNEL * 1000];
        assert!(
            !has_complete_catalog_channel(&silence, 48_000, &bounds),
            "edge frames without a complete burst+picture+leader must be rejected"
        );
        bounds[FRAMES_PER_CHANNEL - 1].line_count = 450;
        assert!(!has_complete_catalog_channel(&silence, 48_000, &bounds));
        bounds.pop();
        assert!(!has_complete_catalog_channel(&silence, 48_000, &bounds));
    }
}
