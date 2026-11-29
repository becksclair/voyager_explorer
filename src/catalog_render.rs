//! Render a published picture from its original scan lines. Both the GUI and
//! catalog export consume these upright, cropped pixels.
use std::ops::Range;

use anyhow::{ensure, Context, Result};
use image::{DynamicImage, GrayImage, RgbImage};

use crate::audio::WaveformChannel;
use crate::catalog::{channel_catalog, color_triplets, FRAMES_PER_CHANNEL};
use crate::pipeline::{display_crop_cols, registration_lags};
use crate::sstv::{normalize_levels, percentile_bounds, DecoderParams, SstvDecoder, DC_RESTORE_PREROLL_SECS};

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
    let decoder = SstvDecoder::new();
    let width = params.effective_width();
    let decode = |range: &Range<usize>| {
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
    let planes = frames.iter().map(decode).collect::<Result<Vec<_>>>()?;
    let mut lags = [0; 3];
    if let [red, green, blue] = planes.as_slice() {
        let channels = [red, green, blue];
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
    let (lo, hi) = percentile_bounds(&levels, 0.005, 0.995);
    let pixels = normalize_levels(&levels, lo, hi, params.invert, params.gamma);
    let image: DynamicImage = match &ranges.members {
        Members::Gray(_) => GrayImage::from_raw(w, h, pixels)
            .context("invalid grayscale geometry")?
            .into(),
        Members::Rgb(_) => RgbImage::from_raw(w, h, pixels).context("invalid RGB geometry")?.into(),
    };
    Ok(published_orientation(image, ranges.ordinal))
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
