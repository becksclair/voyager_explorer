use std::f32::consts::PI;
use std::io::Write;

use tempfile::NamedTempFile;
use voyager_explorer::audio::{WavReader, WaveformChannel};
use voyager_explorer::image_output::image_from_pixels;
use voyager_explorer::sstv::{DecoderMode, DecoderParams, SstvDecoder};
use voyager_explorer::utils::format_duration;

/// Create a test WAV file with synthetic SSTV-like data
fn create_test_sstv_wav(sample_rate: u32, duration_secs: f32) -> NamedTempFile {
    let num_samples = (duration_secs * sample_rate as f32) as usize;
    let mut samples = Vec::new();

    // Generate synthetic SSTV signal with sync tones and image data
    for i in 0..num_samples {
        let t = i as f32 / sample_rate as f32;

        // Add sync tone at regular intervals (every 0.5 seconds)
        let sync_interval = 0.5;
        let is_sync_time = (t % sync_interval) < 0.05; // 50ms sync signal

        let sample = if is_sync_time {
            // Sync tone at 1200 Hz
            (2.0 * PI * 1200.0 * t).sin() * 0.8
        } else {
            // Image data: alternating pattern that creates visible lines
            let pattern = ((t * 1000.0) as i32 % 100) as f32 / 100.0;
            if pattern > 0.5 {
                0.4
            } else {
                -0.4
            }
        };

        let sample_i16 = (sample * i16::MAX as f32) as i16;
        samples.push(sample_i16);
    }

    create_wav_file(&samples, sample_rate, 1)
}

fn create_wav_file(samples: &[i16], sample_rate: u32, channels: u16) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();

    let data_size = (samples.len() * 2) as u32;
    let file_size = data_size + 36;

    // RIFF header
    file.write_all(b"RIFF").unwrap();
    file.write_all(&file_size.to_le_bytes()).unwrap();
    file.write_all(b"WAVE").unwrap();

    // fmt chunk
    file.write_all(b"fmt ").unwrap();
    file.write_all(&16u32.to_le_bytes()).unwrap();
    file.write_all(&1u16.to_le_bytes()).unwrap();
    file.write_all(&channels.to_le_bytes()).unwrap();
    file.write_all(&sample_rate.to_le_bytes()).unwrap();
    file.write_all(&(sample_rate * channels as u32 * 2).to_le_bytes()).unwrap();
    file.write_all(&(channels * 2).to_le_bytes()).unwrap();
    file.write_all(&16u16.to_le_bytes()).unwrap();

    // data chunk
    file.write_all(b"data").unwrap();
    file.write_all(&data_size.to_le_bytes()).unwrap();

    for &sample in samples {
        file.write_all(&sample.to_le_bytes()).unwrap();
    }

    file.flush().unwrap();
    file
}

#[test]
fn test_full_workflow_wav_to_image() {
    // Create a test WAV file with synthetic SSTV data
    let temp_wav = create_test_sstv_wav(44100, 2.0); // 2 seconds of audio

    // Load the WAV file
    let wav_reader = WavReader::from_file(temp_wav.path()).expect("Failed to load test WAV");

    // Verify WAV properties
    assert_eq!(wav_reader.sample_rate, 44100);
    assert_eq!(wav_reader.channels, 1);
    assert!(!wav_reader.left_channel.is_empty());

    // Test duration formatting
    let duration_secs = wav_reader.left_channel.len() as f32 / wav_reader.sample_rate as f32;
    let formatted_duration = format_duration(duration_secs);
    assert!(formatted_duration.contains(":"));

    // Create SSTV decoder and test decoding
    let decoder = SstvDecoder::new();
    let params = DecoderParams {
        line_duration_ms: 20.0, // Longer lines for test data
        sync_lock: false,       // synthetic signal has no per-line sync structure
        mode: DecoderMode::Grayscale,
        ..Default::default()
    };

    // Get samples from left channel
    let samples = wav_reader.get_samples(WaveformChannel::Left);
    assert!(!samples.is_empty());

    // Test sync detection
    let sync_positions = decoder.find_tone_regions(samples, wav_reader.sample_rate);
    println!("Found {} sync positions", sync_positions.len());
    // We should find at least one sync signal
    assert!(!sync_positions.is_empty(), "Should detect at least one sync signal");

    // Test decoding
    let decoded_pixels = decoder
        .decode(samples, &params, wav_reader.sample_rate)
        .expect("Decode should succeed");
    assert!(!decoded_pixels.is_empty(), "Should decode some pixels");

    // Width contract: full rows only
    assert_eq!(
        decoded_pixels.len() % params.effective_width(),
        0,
        "Decoded pixels must form complete rows"
    );

    // Test image creation
    let image = image_from_pixels(&decoded_pixels, DecoderMode::Grayscale, params.effective_width());
    assert_eq!(image.size[0], params.effective_width());
    assert!(image.size[1] > 0); // Height should be positive
    assert_eq!(image.pixels.len(), image.size[0] * image.size[1]); // Correct pixel count

    // Test seeking functionality
    if sync_positions.len() > 1 {
        let next_sync = decoder.find_next_tone_region(samples, sync_positions[0] + 1000, wav_reader.sample_rate);
        assert!(next_sync.is_some(), "Should find next sync after first one");
        assert!(next_sync.unwrap() > sync_positions[0], "Next sync should be after first sync");
    }

    println!(
        "Integration test passed: {} pixels decoded from {:.2}s of audio",
        decoded_pixels.len(),
        duration_secs
    );
}

#[test]
fn test_stereo_channel_selection() {
    // Create stereo test data with different content in each channel
    let sample_rate = 44100;
    let duration_secs = 1.0;
    let num_samples = (duration_secs * sample_rate as f32) as usize;

    let mut stereo_samples = Vec::new();
    for i in 0..num_samples {
        let t = i as f32 / sample_rate as f32;

        // Left channel: sync tone
        let left_sample = (2.0 * PI * 1200.0 * t).sin() * 0.5;

        // Right channel: different frequency
        let right_sample = (2.0 * PI * 800.0 * t).sin() * 0.5;

        stereo_samples.push((left_sample * i16::MAX as f32) as i16);
        stereo_samples.push((right_sample * i16::MAX as f32) as i16);
    }

    let temp_wav = create_wav_file(&stereo_samples, sample_rate, 2);
    let wav_reader = WavReader::from_file(temp_wav.path()).unwrap();

    assert_eq!(wav_reader.channels, 2);

    // Get samples from both channels
    let left_samples = wav_reader.get_samples(WaveformChannel::Left);
    let right_samples = wav_reader.get_samples(WaveformChannel::Right);

    assert_eq!(left_samples.len(), right_samples.len());
    assert_ne!(left_samples, right_samples); // Should be different

    // Test sync detection on left channel (should find sync)
    let decoder = SstvDecoder::new();
    let left_sync = decoder.find_tone_regions(left_samples, wav_reader.sample_rate);
    let right_sync = decoder.find_tone_regions(right_samples, wav_reader.sample_rate);

    // Left channel should have more sync detections than right
    assert!(
        left_sync.len() >= right_sync.len(),
        "Left channel should have more sync signals (left: {}, right: {})",
        left_sync.len(),
        right_sync.len()
    );
}

#[test]
fn test_empty_audio_handling() {
    // Test handling of empty or very short audio files
    let empty_samples: Vec<i16> = Vec::new();
    let temp_wav = create_wav_file(&empty_samples, 44100, 1);

    let result = WavReader::from_file(temp_wav.path());
    // Should handle empty file gracefully (might error, which is acceptable)
    match result {
        Ok(reader) => {
            assert!(reader.left_channel.is_empty());

            // Test decoder with empty samples
            let decoder = SstvDecoder::new();
            let params = DecoderParams::default();
            let result = decoder.decode(&reader.left_channel, &params, reader.sample_rate);
            // Should return error for empty samples
            assert!(result.is_err(), "Empty samples should return error");
        }
        Err(_) => {
            // Empty files might legitimately fail to load
            println!("Empty WAV file failed to load (acceptable)");
        }
    }
}

#[test]
fn test_parameter_variations() {
    // Test different decoder parameters
    let temp_wav = create_test_sstv_wav(44100, 1.0);
    let wav_reader = WavReader::from_file(temp_wav.path()).unwrap();
    let samples = wav_reader.get_samples(WaveformChannel::Left);
    let decoder = SstvDecoder::new();

    // Test with different line durations
    let params_fast = DecoderParams {
        line_duration_ms: 8.3,
        sync_lock: false,
        mode: DecoderMode::Grayscale,
        ..Default::default()
    };
    let params_slow = DecoderParams {
        line_duration_ms: 50.0,
        sync_lock: false,
        mode: DecoderMode::Grayscale,
        ..Default::default()
    };

    let pixels_fast = decoder
        .decode(samples, &params_fast, wav_reader.sample_rate)
        .expect("Fast decode should succeed");
    let pixels_slow = decoder
        .decode(samples, &params_slow, wav_reader.sample_rate)
        .expect("Slow decode should succeed");

    // Fast decoding should produce more lines (more pixels)
    assert!(
        pixels_fast.len() > pixels_slow.len(),
        "Fast decoding should produce more pixels than slow decoding"
    );

    // Test polarity inversion: same geometry, flipped brightness
    let params_normal = DecoderParams {
        invert: false,
        line_duration_ms: 10.0,
        sync_lock: false,
        mode: DecoderMode::Grayscale,
        ..Default::default()
    };
    let params_inverted = DecoderParams {
        invert: true,
        ..params_normal
    };

    let pixels_normal = decoder
        .decode(samples, &params_normal, wav_reader.sample_rate)
        .expect("Normal decode should succeed");
    let pixels_inverted = decoder
        .decode(samples, &params_inverted, wav_reader.sample_rate)
        .expect("Inverted decode should succeed");

    assert_eq!(pixels_normal.len(), pixels_inverted.len()); // Same geometry

    // Mean brightness flips around the midpoint under inversion
    let mean_normal = pixels_normal.iter().map(|&p| p as f64).sum::<f64>() / pixels_normal.len() as f64;
    let mean_inverted = pixels_inverted.iter().map(|&p| p as f64).sum::<f64>() / pixels_inverted.len() as f64;
    assert!(
        ((mean_normal + mean_inverted) - 255.0).abs() < 16.0,
        "inversion should mirror brightness: {mean_normal:.1} + {mean_inverted:.1} != ~255"
    );
}

#[test]
fn batch_exit_status_reflects_whether_any_matched_file_succeeded() {
    let dir = tempfile::tempdir().unwrap();
    let output_dir = dir.path().join("out");
    // Escaped so that a temp path holding glob metacharacters still matches.
    let pattern = format!("{}/*.wav", glob::Pattern::escape(dir.path().to_str().unwrap()));
    let run = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_voyager_explorer"))
            .args(["batch", "--input", &pattern, "--output"])
            .arg(&output_dir)
            .output()
            .unwrap()
    };

    assert!(run().status.success(), "an empty match is a successful no-op");
    std::fs::write(dir.path().join("a-bad.wav"), b"invalid WAV").unwrap();
    std::fs::write(dir.path().join("z-bad.wav"), b"invalid WAV").unwrap();
    assert_eq!(run().status.code(), Some(1));
    assert_eq!(std::fs::read_dir(&output_dir).unwrap().count(), 0);

    let good = create_test_sstv_wav(48_000, 0.1);
    std::fs::copy(good.path(), dir.path().join("good.wav")).unwrap();
    assert!(run().status.success(), "a partial success should keep its output");
    assert!(image::open(output_dir.join("good.png")).unwrap().height() > 0);
}
