#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // hide console window on Windows in release

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use eframe::egui;
use tracing_subscriber::{fmt, EnvFilter};
use voyager_explorer::app::VoyagerApp;
use voyager_explorer::cli::CliMode;
use voyager_explorer::{batch, cli, sstv, ui};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Load this WAV file on startup (GUI mode)
    #[arg(long, global = false)]
    load: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run batch processing on multiple files
    Batch {
        /// Input glob pattern (e.g. "assets/*.wav")
        #[arg(short, long)]
        input: String,

        /// Output directory
        #[arg(short, long)]
        output: PathBuf,

        /// Decoder mode (Grayscale or PseudoColor)
        #[arg(short, long, value_enum, default_value_t = CliMode::Grayscale)]
        mode: CliMode,

        /// Disable AC-coupling DC restoration (inverse high-pass filter)
        #[arg(long, default_value_t = false)]
        no_dc_restore: bool,

        /// Use centered scan timing for 48 kHz grayscale with DC restore
        #[arg(long)]
        centered_timing: bool,

        /// Cumulative restoration trial for calibrated 48 kHz scans
        #[arg(long, value_enum, default_value_t = sstv::RestorationTrial::Off)]
        trial: sstv::RestorationTrial,
    },

    /// Diagnostics: decode windows, spectrograms, sync detection, stats
    #[command(flatten)]
    Diagnostics(cli::DiagnosticsCommand),
}

fn main() -> eframe::Result {
    // Initialize tracing subscriber
    fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("voyager_explorer=info")))
        .with_target(false)
        .with_thread_ids(false)
        .with_file(false)
        .with_line_number(false)
        .compact()
        .init();

    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Batch {
            input,
            output,
            mode,
            no_dc_restore,
            centered_timing,
            trial,
        }) => {
            let args = batch::BatchArgs {
                input_pattern: input,
                output_dir: output,
                mode: mode.into(),
                dc_restore: !no_dc_restore,
                centered_timing,
            };

            if let Err(e) = batch::run_batch_with_trial(args, trial) {
                tracing::error!("Batch processing failed: {:#}", e);
                std::process::exit(1);
            }
            return Ok(());
        }
        Some(Commands::Diagnostics(command)) => {
            if let Err(e) = cli::run(command) {
                eprintln!("error: {e:#}");
                std::process::exit(1);
            }
            return Ok(());
        }
        None => {}
    }

    tracing::info!("Starting Voyager Golden Record Explorer");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([1100.0, 700.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Voyager Golden Record Explorer",
        options,
        Box::new(move |cc| {
            // This gives us image support:
            egui_extras::install_image_loaders(&cc.egui_ctx);
            // Apply the mission-console dark theme once at startup
            ui::theme::apply_theme(&cc.egui_ctx);
            tracing::info!("UI context initialized");
            let mut app = VoyagerApp::default();
            if let Some(path) = cli.load {
                app.load_wav_from_path(&path);
            }
            Ok(Box::new(app))
        }),
    )
}
