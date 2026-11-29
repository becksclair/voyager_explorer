//! Picture framing checks against the gitignored 48 kHz stereo rip.
//! Run with `cargo test --release --test full_rip_framing_tests -- --ignored`.

use std::ops::Range;
use std::path::Path;

use voyager_explorer::analysis::sync::{interval_summary, track_line_syncs, SyncParams};
use voyager_explorer::analysis::{find_image_bounds, SegmentImagesParams};
use voyager_explorer::audio::WavReader;
use voyager_explorer::batch::process_single_file;
use voyager_explorer::pipeline::DecodingPipeline;
use voyager_explorer::sstv::{normalize_levels, percentile_bounds, DecoderParams, RestorationTrial, SstvDecoder};

const FULL_RIP: &str = "assets/golden_record_stereo_48k.wav";

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn full_rip_keeps_all_156_pictures_inside_their_frame_bounds() {
    let reader = WavReader::from_file(FULL_RIP).expect("load the full rip");
    let pipeline = DecodingPipeline::new();
    let params = DecoderParams::default();

    for (channel, samples) in [
        ("left", reader.left_channel.as_ref()),
        ("right", reader.right_channel.as_ref()),
    ] {
        let bounds = find_image_bounds(samples, reader.sample_rate, &SegmentImagesParams::default());
        assert_eq!(bounds.len(), 78, "{channel} catalog");

        for (slot, bound) in bounds.iter().enumerate() {
            let image = pipeline
                .process(&samples[bound.start_sample..bound.end_sample], &params, reader.sample_rate)
                .unwrap_or_else(|error| panic!("{channel} slot {slot}: {error:#}"));
            let rows = image
                .picture_rows
                .unwrap_or_else(|| panic!("{channel} slot {slot}: no picture"));
            assert!(
                (515..=540).contains(&rows.len()),
                "{channel} slot {slot}: expected a complete picture, got {rows:?}"
            );
        }
    }
}

// Map decoder rows back to sample indices using the public sync tracker and
// the decoder's single-line cadence limits, with no display-height limit.
fn scan_lines(samples: &[f32], sample_rate: u32, sync: &SyncParams) -> Vec<Range<usize>> {
    let syncs = track_line_syncs(samples, sample_rate, sync);
    let median = interval_summary(&syncs, sample_rate).expect("line cadence").median_samples;
    syncs
        .windows(2)
        .filter(|pair| (median * 0.7..=median * 1.3).contains(&((pair[1] - pair[0]) as f64)))
        .map(|pair| pair[0]..pair[1])
        .collect()
}

fn check_batch_png(input: &Path, output: &Path, params: &DecoderParams, levels: &[f32]) {
    process_single_file(input, output, params).expect("export the whole-file batch PNG");
    let export = image::open(output.join(input.file_name().unwrap()).with_extension("png"))
        .unwrap()
        .into_luma8();
    let (lo, hi) = percentile_bounds(levels, 0.01, 0.99);
    let pixels = normalize_levels(levels, lo, hi, params.invert, params.gamma);
    let width = params.effective_width();
    assert_eq!(export.dimensions(), (width as u32, (levels.len() / width) as u32));
    assert!(export.as_raw() == &pixels, "batch PNG differs from the Trails decode");
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn full_rip_batch_applies_trails_through_the_last_picture_on_both_sides() {
    let input = Path::new(FULL_RIP);
    let reader = WavReader::from_file(input).expect("load the full rip");
    let sample_rate = reader.sample_rate;
    let decoder = SstvDecoder::new();
    let brightness = DecoderParams {
        restoration_trial: RestorationTrial::Brightness,
        ..DecoderParams::default()
    };
    let trails = DecoderParams {
        restoration_trial: RestorationTrial::Trails,
        ..brightness
    };
    let width = brightness.effective_width();
    let segment = SegmentImagesParams::default();
    let output = tempfile::tempdir().unwrap();

    for (channel, samples) in [
        ("left", reader.left_channel.as_ref()),
        ("right", reader.right_channel.as_ref()),
    ] {
        let bounds = find_image_bounds(samples, sample_rate, &segment);
        assert_eq!(bounds.len(), 78, "{channel} catalog");
        let brightness_levels = decoder.decode_batch_levels(samples, &brightness, sample_rate).unwrap();
        let trails_levels = decoder.decode_batch_levels(samples, &trails, sample_rate).unwrap();
        assert!(brightness_levels.sync_locked && trails_levels.sync_locked, "{channel}");
        assert_eq!(brightness_levels.levels.len(), trails_levels.levels.len(), "{channel}");

        let lines = scan_lines(samples, sample_rate, &segment.sync);
        let video_cols = width / 10..width * 9 / 10;
        let mut near_picture = vec![false; lines.len()];
        let mut in_frame = vec![false; lines.len()];
        let mut missing = Vec::new();
        let mut ineligible = Vec::new();
        let mut weak = Vec::new();
        let mut unexpected = Vec::new();
        let mut min_changed_share = 1.0_f64;
        for (index, bound) in bounds.into_iter().enumerate() {
            let slot = index + 1;
            // A standalone decode measures its picture independently on the
            // raw signal. It also provides an eligibility check for the
            // calibrated Trails correction on this plane.
            let frame = &samples[bound.start_sample..bound.end_sample];
            let frame_brightness = decoder
                .decode_levels_with_metadata(&[], frame, &brightness, sample_rate)
                .unwrap();
            let frame_trails = decoder.decode_levels(frame, &trails, sample_rate).unwrap();
            let eligible = frame_brightness.levels != frame_trails;
            let picture = frame_brightness
                .picture_rows
                .unwrap_or_else(|| panic!("{channel} slot {slot}: missing segmented picture rows"));
            assert!((515..=540).contains(&picture.len()), "{channel} slot {slot}: {picture:?}");
            let frame_lines = scan_lines(frame, sample_rate, &segment.sync);
            // Trim the edges where the standalone phase may differ slightly.
            let start = bound.start_sample + frame_lines[picture.start + 8].start;
            let end = bound.start_sample + frame_lines[picture.end - 9].end;
            let start_row = lines.partition_point(|line| line.start < start);
            let end_row = lines.partition_point(|line| line.end <= end);
            assert!(
                end_row - start_row >= 490,
                "{channel} slot {slot}: too few tracked picture rows"
            );

            // Exclude a small margin around independently detected picture
            // edges from the inter-picture check. The full track can assign
            // the edge slightly differently from the isolated frame.
            let edge_margin = (bound.median_interval_samples * 16.0).round() as usize;
            let padded_start = (bound.start_sample + frame_lines[picture.start].start).saturating_sub(edge_margin);
            let padded_end = bound.start_sample + frame_lines[picture.end - 1].end + edge_margin;
            let padded_first = lines.partition_point(|line| line.end <= padded_start);
            let padded_after = lines.partition_point(|line| line.start < padded_end);
            near_picture[padded_first..padded_after].fill(true);
            let frame_first = lines.partition_point(|line| line.end <= bound.start_sample);
            let frame_after = lines.partition_point(|line| line.start < bound.end_sample);
            in_frame[frame_first..frame_after].fill(true);

            let rows = start_row * width..end_row * width;
            let Some(baseline) = brightness_levels.levels.get(rows.clone()) else {
                missing.push(slot);
                continue;
            };
            let trial = &trails_levels.levels[rows];
            if !eligible {
                ineligible.push(slot);
                if baseline != trial {
                    unexpected.push(slot);
                }
                continue;
            }
            // Compare raw levels to isolate Trails from contrast stretch,
            // which can change every picture even if Trails ran on one.
            let changed_rows = baseline
                .chunks_exact(width)
                .zip(trial.chunks_exact(width))
                .filter(|(baseline, trial)| {
                    baseline[video_cols.clone()]
                        .iter()
                        .zip(&trial[video_cols.clone()])
                        .any(|(a, b)| (a - b).abs() > 1e-6)
                })
                .count();
            let changed_share = changed_rows as f64 / (end_row - start_row) as f64;
            min_changed_share = min_changed_share.min(changed_share);
            if changed_share < 0.9 {
                weak.push((slot, changed_rows, end_row - start_row));
            }
        }
        // The damaged pulse geometry of left slot 33 fails the existing
        // porch-to-pulse calibration gate even in a standalone decode.
        let expected_ineligible: &[usize] = if channel == "left" { &[33] } else { &[] };
        assert_eq!(ineligible, expected_ineligible, "{channel}: standalone Trails exclusions");
        assert!(
            missing.is_empty() && weak.is_empty() && unexpected.is_empty(),
            "{channel}: missing {missing:?}, weak (slot, changed, rows) {weak:?}, changed despite ineligibility {unexpected:?}"
        );
        assert_eq!(trails_levels.levels.len(), lines.len() * width, "{channel}: full scan height");

        let mut leader_rows = 0;
        let mut gap_rows = 0;
        for (row, line) in lines.iter().enumerate() {
            if !near_picture[row] || !in_frame[row] {
                let pixels = row * width..(row + 1) * width;
                assert!(
                    trails_levels.levels[pixels.clone()] == brightness_levels.levels[pixels],
                    "{channel}: Trails changed a non-picture row at sample {}",
                    line.start
                );
                if in_frame[row] {
                    leader_rows += 1;
                } else {
                    gap_rows += 1;
                }
            }
        }
        assert!(
            leader_rows > 0 && gap_rows > 0,
            "{channel}: missing tracks in leaders or gaps"
        );
        println!(
            "{channel}: 78 planes, {} scan rows, at least {:.1}% of each eligible plane's interior rows changed, excluded slots {ineligible:?}, {leader_rows} leader and {gap_rows} gap rows unchanged",
            lines.len(),
            min_changed_share * 100.0
        );

        // Desktop batch reads the left channel, so present the right side as
        // a lossless temporary mono WAV to exercise the same export entry.
        let right = output.path().join("right.wav");
        let input = if channel == "left" {
            input
        } else {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::create(&right, spec).unwrap();
            for &sample in samples {
                writer.write_sample(sample).unwrap();
            }
            writer.finalize().unwrap();
            &right
        };
        check_batch_png(input, output.path(), &trails, &trails_levels.levels);
    }
}

#[test]
#[ignore = "requires assets/golden_record_stereo_48k.wav"]
fn truncated_cuts_are_rejected_as_incomplete_catalog() {
    let reader = WavReader::from_file("assets/golden_record_stereo_48k.wav").expect("load the full rip");
    // Uncut channels must pass the shared completeness gate.
    for (channel, samples) in [
        ("left", reader.left_channel.as_ref()),
        ("right", reader.right_channel.as_ref()),
    ] {
        let bounds = find_image_bounds(samples, reader.sample_rate, &SegmentImagesParams::default());
        assert!(
            voyager_explorer::catalog_render::has_complete_catalog_channel(samples, reader.sample_rate, &bounds),
            "{channel}: intact full rip must qualify as a complete catalog channel"
        );
    }
    // Cuts inside the final picture (both <500 sync lines at 464s and >=500 sync lines at 465.6s / 465.9s) must be rejected.
    for secs in [464.0f64, 465.6, 465.9] {
        let cut_samples = ((secs * reader.sample_rate as f64) as usize).min(reader.left_channel.len());
        let left = &reader.left_channel[..cut_samples];
        let bounds = find_image_bounds(left, reader.sample_rate, &SegmentImagesParams::default());
        assert!(
            !voyager_explorer::catalog_render::has_complete_catalog_channel(left, reader.sample_rate, &bounds),
            "left at {secs}s: cut truncates the final picture and must not qualify as a complete catalog channel"
        );
    }
    let cut_464 = (464 * reader.sample_rate as usize).min(reader.right_channel.len());
    let right = &reader.right_channel[..cut_464];
    let bounds = find_image_bounds(right, reader.sample_rate, &SegmentImagesParams::default());
    assert!(
        !voyager_explorer::catalog_render::has_complete_catalog_channel(right, reader.sample_rate, &bounds),
        "right at 464s: cut truncates the final picture and must not qualify as a complete catalog channel"
    );
}
