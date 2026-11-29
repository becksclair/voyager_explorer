//! Picture framing checks against the gitignored 48 kHz stereo rip.
//! Run with `cargo test --release --test full_rip_framing_tests -- --ignored`.

use voyager_explorer::analysis::{find_image_bounds, SegmentImagesParams};
use voyager_explorer::audio::WavReader;
use voyager_explorer::pipeline::DecodingPipeline;
use voyager_explorer::sstv::DecoderParams;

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
