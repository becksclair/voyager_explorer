use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::audio::WavReader;
use crate::pipeline::DecodingPipeline;
use crate::sstv::{DecoderMode, DecoderParams, RestorationTrial};

#[derive(Debug)]
pub struct BatchArgs {
    pub input_pattern: String,
    pub output_dir: PathBuf,
    pub mode: DecoderMode,
    pub dc_restore: bool,
    pub centered_timing: bool,
}

pub fn run_batch_processing(args: BatchArgs) -> Result<()> {
    run_batch_with_trial(args, RestorationTrial::Off)
}

pub(crate) fn run_batch_with_trial(args: BatchArgs, trial: RestorationTrial) -> Result<()> {
    tracing::info!("Starting batch processing");
    tracing::info!("Input pattern: {}", args.input_pattern);
    tracing::info!("Output directory: {:?}", args.output_dir);
    tracing::info!("Mode: {:?}", args.mode);
    tracing::info!("DC restore: {}", args.dc_restore);
    tracing::info!("Centered timing requested: {}", args.centered_timing);
    tracing::info!("Restoration trial: {:?}", trial);

    // Capture inputs before creating the output or any missing parent directories.
    let resolved_output_dir = fs::canonicalize(&args.output_dir).ok();

    // Find files matching the pattern. A broad pattern such as `dir/*` also
    // matches `--output dir/out`, which is never an input.
    let mut paths = Vec::new();
    let mut glob_errors = 0usize;
    for entry in glob::glob(&args.input_pattern).context("Failed to read glob pattern")? {
        match entry {
            Ok(path) => {
                if resolved_output_dir.is_none() || fs::canonicalize(&path).ok() != resolved_output_dir {
                    paths.push(path);
                }
            }
            Err(error) => {
                glob_errors += 1;
                tracing::error!("Failed to traverse glob entry: {error}");
            }
        }
    }

    if paths.is_empty() {
        anyhow::ensure!(
            glob_errors == 0,
            "Failed to enumerate files matching pattern {:?} ({glob_errors} traversal error(s))",
            args.input_pattern
        );
        fs::create_dir_all(&args.output_dir).context("Failed to create output directory")?;
        tracing::warn!("No files found matching pattern: {}", args.input_pattern);
        return Ok(());
    }

    fs::create_dir_all(&args.output_dir).context("Failed to create output directory")?;

    let total = paths.len();
    tracing::info!("Found {total} files to process");

    let pipeline = DecodingPipeline::new();
    let params = DecoderParams {
        mode: args.mode,
        dc_restore: args.dc_restore,
        centered_timing: args.centered_timing,
        restoration_trial: trial,
        ..DecoderParams::default()
    };

    let mut failed = 0;
    for path in paths {
        tracing::info!("Processing file: {:?}", path);

        match process_file(&path, &args.output_dir, &pipeline, &params) {
            Ok(()) => tracing::info!("Successfully processed {:?}", path),
            Err(e) => {
                failed += 1;
                tracing::error!("Failed to process {:?}: {:#}", path, e);
            }
        }
    }

    anyhow::ensure!(failed < total, "All {total} matched inputs failed");
    tracing::info!(succeeded = total - failed, failed, "Batch processing complete");
    Ok(())
}

fn process_file(input_path: &Path, output_dir: &Path, pipeline: &DecodingPipeline, params: &DecoderParams) -> Result<()> {
    // No context here: the load error already names the operation and path.
    let reader = WavReader::from_file(input_path)?;
    params.warn_if_centered_timing_unsupported(reader.sample_rate);

    // Use left channel by default for batch processing
    let samples = reader.get_samples(crate::audio::WaveformChannel::Left);

    // Decode
    let result = pipeline
        .process_batch(samples, params, reader.sample_rate)
        .context("Failed to decode audio")?;

    // Convert to image
    let image_buffer = result.to_dynamic_image().context("Failed to convert pixel data to image")?;

    // Save image
    let file_stem = input_path
        .file_stem()
        .ok_or_else(|| anyhow::anyhow!("Invalid filename: {:?} has no stem", input_path))?;

    let output_path = unique_output_path(output_dir, file_stem);

    image_buffer.save(&output_path).context("Failed to save image")?;

    Ok(())
}

/// Pick a non-colliding output path: `<stem>.png`, then `<stem>_1.png`,
/// `<stem>_2.png`, ... so batch runs never silently overwrite earlier
/// outputs (including same-stem inputs from different directories).
fn unique_output_path(output_dir: &Path, file_stem: &std::ffi::OsStr) -> PathBuf {
    let candidate = output_dir.join(PathBuf::from(file_stem).with_extension("png"));
    if !candidate.exists() {
        return candidate;
    }
    let stem = file_stem.to_string_lossy();
    let mut counter = 1u32;
    loop {
        let candidate = output_dir.join(format!("{stem}_{counter}.png"));
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

pub fn process_single_file(path: &Path, output_dir: &Path, params: &DecoderParams) -> Result<()> {
    let pipeline = DecodingPipeline::new();
    process_file(path, output_dir, &pipeline, params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unique_output_path_avoids_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let stem = std::ffi::OsStr::new("frame");

        let first = unique_output_path(dir.path(), stem);
        assert_eq!(first, dir.path().join("frame.png"));

        fs::write(&first, b"x").unwrap();
        let second = unique_output_path(dir.path(), stem);
        assert_eq!(second, dir.path().join("frame_1.png"));

        fs::write(&second, b"x").unwrap();
        let third = unique_output_path(dir.path(), stem);
        assert_eq!(third, dir.path().join("frame_2.png"));
    }

    #[test]
    fn test_output_dir_matched_by_the_pattern_is_not_an_input() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("out");
        fs::create_dir(&output_dir).unwrap();
        run_batch_processing(BatchArgs {
            input_pattern: format!("{}/*", glob::Pattern::escape(&dir.path().to_string_lossy())),
            output_dir,
            mode: DecoderMode::Grayscale,
            dc_restore: true,
            centered_timing: false,
        })
        .expect("an empty match is a successful no-op");
    }

    #[test]
    fn creating_output_parents_does_not_add_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("new/out");
        run_batch_processing(BatchArgs {
            input_pattern: format!("{}/*", glob::Pattern::escape(&dir.path().to_string_lossy())),
            output_dir: output_dir.clone(),
            mode: DecoderMode::Grayscale,
            dc_restore: true,
            centered_timing: false,
        })
        .expect("creating new/out should not introduce a match for the input pattern");
        assert!(output_dir.is_dir());
    }

    #[test]
    fn test_run_batch_processing_honors_dc_restore_flag() {
        let dir = tempfile::tempdir().unwrap();
        let wav_path = dir.path().join("sample.wav");
        // Periodic sync+step waveform whose output differs visibly with vs without DC restore.
        let sr = 48_000u32;
        let period = 400usize;
        let mut samples = Vec::with_capacity(period * 12);
        for _ in 0..12 {
            for i in 0..period {
                samples.push(match i {
                    0..=12 => 0.9f32,
                    13..=20 => -0.7f32,
                    21..=200 => -0.2f32,
                    _ => 0.1f32,
                });
            }
        }
        let tmp = crate::test_fixtures::create_test_wav_file(&samples, sr, 1);
        fs::copy(tmp.path(), &wav_path).unwrap();

        let out_on = dir.path().join("on");
        let out_off = dir.path().join("off");
        run_batch_processing(BatchArgs {
            input_pattern: wav_path.to_string_lossy().into_owned(),
            output_dir: out_on.clone(),
            mode: DecoderMode::Grayscale,
            dc_restore: true,
            centered_timing: false,
        })
        .unwrap();
        run_batch_processing(BatchArgs {
            input_pattern: wav_path.to_string_lossy().into_owned(),
            output_dir: out_off.clone(),
            mode: DecoderMode::Grayscale,
            dc_restore: false,
            centered_timing: false,
        })
        .unwrap();

        let bytes_on = fs::read(out_on.join("sample.png")).unwrap();
        let bytes_off = fs::read(out_off.join("sample.png")).unwrap();
        assert_ne!(bytes_on, bytes_off, "dc_restore flag had no effect on batch output");
    }

    #[cfg(unix)]
    #[test]
    fn test_run_batch_processing_errors_on_unreadable_glob_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let pattern = format!("{}/*.wav", locked.display());
        let res = run_batch_processing(BatchArgs {
            input_pattern: pattern,
            output_dir: dir.path().join("out"),
            mode: DecoderMode::Grayscale,
            dc_restore: true,
            centered_timing: false,
        });

        // Restore permissions before asserting so tempdir cleanup always succeeds.
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));

        // Root ignores chmod 000; only assert failure when the directory was actually unreadable.
        if fs::read_dir(&locked).is_ok() {
            // Re-lock momentarily to check if the current uid bypasses mode 000.
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o000));
            let bypassed = fs::read_dir(&locked).is_ok();
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
            if !bypassed {
                assert!(res.is_err(), "glob traversal error should not exit Ok(())");
            }
        }
    }
}
