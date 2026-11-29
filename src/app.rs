use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::TextureHandle;
#[cfg(feature = "audio_playback")]
use rodio::mixer::Mixer;
#[cfg(feature = "audio_playback")]
use rodio::{OutputStream, OutputStreamBuilder, Sink};

use crate::audio::{WavReader, WaveformChannel};
#[cfg(feature = "audio_playback")]
use crate::audio_state::AudioError;
use crate::audio_state::AudioPlaybackState;
use crate::catalog_render::{catalog_pictures, has_complete_catalog_channel, CatalogPicture, CatalogRenderOptions};
use crate::config::AppConfig;
use crate::error::VoyagerError;
use crate::metrics::AppMetrics;
#[cfg(feature = "audio_playback")]
use crate::services::audio::AudioBufferSource;
use crate::services::batch::{BatchProgressMsg, BatchRunner};
use crate::services::decoder::{DecodeOrchestrator, DecodeResult, PreviewImage, PreviewTarget};
use crate::sstv::{DecoderMode, DecoderParams, SstvDecoder};
use crate::ui::batch::BatchPanel;
use crate::ui::controls::{ControlAction, ControlsPanel};
use crate::ui::spectrum::SpectrumPanel;
use crate::ui::theme;
use crate::ui::waveform::WaveformPanel;
use crate::utils::format_duration;

/// Minimum spacing between restart-driven re-requests.
const RESTART_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Re-request policy for a decode that a worker restart dropped.
///
/// A restart discards whatever the worker had queued. The preview would then
/// stay stale whether playing or paused: the per-image playback trigger
/// already counts that image as requested, and a paused seek has no trigger
/// at all. The dropped decode is therefore re-sent at the playhead — once.
/// If the re-sent request takes the worker down as well, the decode itself is
/// failing, and sending it again would only restart the worker in a loop.
/// Re-requests are also spaced by [`RESTART_RETRY_INTERVAL`]; one that falls
/// inside the interval waits for it rather than being lost.
#[derive(Debug, Default)]
struct RestartRetry {
    last_retry: Option<Instant>,
    /// A dropped decode is waiting to be re-sent.
    pending: bool,
    /// The request now with the worker is itself a restart retry.
    retried: bool,
}

impl RestartRetry {
    /// Record a restart. `dropped` is whether it discarded a decode that is
    /// still current.
    fn on_restart(&mut self, dropped: bool) {
        if !dropped {
            return;
        }
        if self.retried {
            tracing::warn!("Decode failed again after a worker restart; not retrying it");
            self.retried = false;
            self.pending = false;
        } else {
            self.pending = true;
        }
    }

    /// A request from the user or from playback replaces whatever was dropped.
    fn on_new_request(&mut self) {
        self.pending = false;
        self.retried = false;
    }

    /// The worker completed a decode, so its next failure is a new one.
    fn on_result(&mut self) {
        self.retried = false;
    }

    fn is_pending(&self) -> bool {
        self.pending
    }

    /// Returns true when the dropped decode should be re-sent now. The caller
    /// sends it and then calls [`Self::mark_retried`].
    fn take_due(&mut self, now: Instant) -> bool {
        let interval_elapsed = self
            .last_retry
            .is_none_or(|last| now.duration_since(last) >= RESTART_RETRY_INTERVAL);
        if !self.pending || !interval_elapsed {
            return false;
        }
        self.pending = false;
        self.last_retry = Some(now);
        true
    }

    fn mark_retried(&mut self) {
        self.retried = true;
    }
}

struct ScannedBounds {
    ranges: Vec<Range<usize>>,
    complete_catalog: bool,
}

/// Which preview path to resume at the current playhead when the scan finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanPreview {
    /// The user pressed Decode.
    Manual,
    /// A seek or playback requested a background decode.
    Worker,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Catalog,
    Grayscale,
    PseudoColor,
}

impl PreviewMode {
    fn label(self) -> &'static str {
        match self {
            Self::Catalog => "Catalog",
            Self::Grayscale => "Grayscale",
            Self::PseudoColor => "PseudoColor",
        }
    }

    fn decoder_mode(self) -> DecoderMode {
        match self {
            Self::Catalog | Self::Grayscale => DecoderMode::Grayscale,
            Self::PseudoColor => DecoderMode::PseudoColor,
        }
    }
}

pub struct VoyagerApp {
    // Configuration
    config: AppConfig,

    // Audio data
    wav_reader: Option<WavReader>,
    image_texture: Option<TextureHandle>,
    params: DecoderParams,
    preview_mode: PreviewMode,
    catalog_options: CatalogRenderOptions,
    last_decoded: Option<PreviewImage>,
    /// Display-only: hide the decoder's per-line sync/retrace and leader
    /// margins in the image view. Toggling re-skins the cached decode
    /// without re-running the decoder.
    crop_sync_margins: bool,
    selected_channel: WaveformChannel,
    /// Sync-tone positions cached at file load / channel switch; rendered as
    /// amber markers in the waveform strip. Never recomputed per frame.
    sync_positions: Vec<usize>,
    /// Receiver for an in-flight background sync scan. The full-file scan can
    /// take seconds on real Golden Record audio, so it must not block the UI;
    /// replacing the receiver cancels delivery from a stale scan.
    sync_scan_rx: Option<std::sync::mpsc::Receiver<Vec<usize>>>,
    /// One outstanding Skip click, fulfilled by the current channel's marker scan.
    pending_sync_skip: bool,
    /// Per-image sample ranges for the selected channel, found in the
    /// background on load/channel-switch. The preview decodes one whole image
    /// at a time from these, so a multi-image file shows a recognizable frame
    /// instead of an arbitrary time window.
    image_bounds: Vec<Range<usize>>,
    image_bounds_rx: Option<std::sync::mpsc::Receiver<ScannedBounds>>,
    catalog_pictures: Vec<CatalogPicture>,
    /// The latest preview requested during the scan. Catalog requests wait for
    /// bounds; diagnostic requests can show a window in the meantime.
    pending_full_frame: Option<ScanPreview>,
    /// Start sample of the last requested picture or diagnostic frame.
    last_requested_image_start: Option<usize>,
    /// Set when a live decode request was dropped because the worker queue was
    /// full. The current image is then re-sent once the queue frees (a poll
    /// drains a slot), rather than re-attempted every frame while the worker is
    /// busy — which would spin `decode_at_position` for nothing.
    pending_image_retry: bool,

    // Audio playback state
    audio_state: AudioPlaybackState,
    #[cfg(feature = "audio_playback")]
    audio_stream: Option<OutputStream>,
    #[cfg(feature = "audio_playback")]
    audio_sink: Option<Sink>,
    current_position_samples: usize,
    last_decode_position: usize,
    waveform_hover_position: Option<f32>,
    /// Sample offset at which the current audio source was appended; the true
    /// playhead is `playback_base_samples + sink.get_pos() · rate`.
    #[cfg(feature = "audio_playback")]
    playback_base_samples: usize,
    /// Visual-only playback simulation clock (no audio device to anchor to).
    #[cfg(not(feature = "audio_playback"))]
    playback_start_time: Option<Instant>,
    #[cfg(not(feature = "audio_playback"))]
    playback_start_position: usize,

    // Background decoding worker
    decode_worker: DecodeOrchestrator,
    restart_retry: RestartRetry,
    /// Identifies the latest preview request and its input state.
    decode_generation: u64,
    /// Last decode error surfaced, to avoid re-raising the identical error
    /// every live-decode interval (which would defeat the dismiss button).
    last_decode_error: Option<String>,

    // Metrics and errors
    metrics: AppMetrics,
    error_message: Option<String>,
    frame_start: Option<Instant>,

    // Signal Analysis
    spectrum_panel: SpectrumPanel,
    waveform_panel: WaveformPanel,

    // Batch Processing
    batch_panel: BatchPanel,
    batch_runner: BatchRunner,
}

impl Default for VoyagerApp {
    fn default() -> Self {
        // Load configuration from file or use defaults
        let mut config = AppConfig::load_or_default(AppConfig::default_path());
        if let Err(e) = config.validate() {
            tracing::warn!("Invalid config, using defaults: {}", e);
            config = AppConfig::default();
        }

        tracing::info!(
            config_path = %AppConfig::default_path().display(),
            "Application configuration loaded"
        );

        // Initialize decoder params from config
        let params = DecoderParams {
            line_duration_ms: config.decoder.default_line_duration_ms,
            invert: config.decoder.default_invert,
            gamma: config.decoder.default_gamma,
            dc_restore: config.decoder.default_dc_restore,
            centered_timing: config.decoder.default_centered_timing,
            decode_window_secs: config.decoder.decode_window_secs as f64,
            mode: DecoderMode::Grayscale,
            ..Default::default()
        };

        Self {
            config: config.clone(),
            wav_reader: None,
            image_texture: None,
            params,
            preview_mode: PreviewMode::Catalog,
            catalog_options: CatalogRenderOptions::default(),
            last_decoded: None,
            crop_sync_margins: true,
            selected_channel: WaveformChannel::Left,
            sync_positions: Vec::new(),
            sync_scan_rx: None,
            pending_sync_skip: false,
            image_bounds: Vec::new(),
            image_bounds_rx: None,
            catalog_pictures: Vec::new(),
            pending_full_frame: None,
            last_requested_image_start: None,
            pending_image_retry: false,
            audio_state: AudioPlaybackState::Uninitialized,
            #[cfg(feature = "audio_playback")]
            audio_stream: None,
            #[cfg(feature = "audio_playback")]
            audio_sink: None,
            current_position_samples: 0,
            last_decode_position: 0,
            waveform_hover_position: None,
            #[cfg(feature = "audio_playback")]
            playback_base_samples: 0,
            #[cfg(not(feature = "audio_playback"))]
            playback_start_time: None,
            #[cfg(not(feature = "audio_playback"))]
            playback_start_position: 0,
            decode_worker: DecodeOrchestrator::new(),
            restart_retry: RestartRetry::default(),
            decode_generation: 0,
            last_decode_error: None,
            metrics: AppMetrics::new(),
            error_message: None,
            frame_start: None,
            spectrum_panel: SpectrumPanel::default(),
            waveform_panel: WaveformPanel::default(),
            batch_panel: BatchPanel::default(),
            batch_runner: BatchRunner::default(),
        }
    }
}

impl VoyagerApp {
    fn handle_load_wav(&mut self) {
        if let Some(path) = rfd::FileDialog::new().add_filter("WAV", &["wav"]).pick_file() {
            self.load_wav_from_path(&path);
        }
    }

    /// Load a WAV file directly by path (shared by the file dialog and the
    /// `--load` startup flag).
    pub fn load_wav_from_path(&mut self, path: &std::path::Path) {
        match WavReader::from_file(path) {
            Ok(reader) => {
                tracing::info!(path = %path.display(), "WAV file loaded successfully");
                self.wav_reader = Some(reader);
                self.clear_preview();
                // Pointer-keyed caches must not survive a buffer swap (ABA)
                self.waveform_panel.invalidate();
                self.spectrum_panel.invalidate();
                self.stop_playback();
                self.error_message = None;
                // Cache sync markers and per-image ranges once per load.
                self.refresh_sync_positions();
                self.refresh_image_bounds();
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %crate::error::error_chain(&e), "Failed to load WAV file");
                // Keep any previously loaded file fully usable — only the new
                // load failed. Reset state only when nothing was loaded.
                if self.wav_reader.is_none() {
                    self.audio_state = AudioPlaybackState::Uninitialized;
                    self.sync_positions.clear();
                    self.sync_scan_rx = None;
                }

                // Extract user-friendly error message
                self.error_message = Some(match e {
                    VoyagerError::Audio(audio_err) => audio_err.user_message(),
                    _ => format!("Failed to load audio file: {}", crate::error::error_chain(&e)),
                });
            }
        }
    }

    /// Apply one batch-progress message to panel state.
    fn apply_batch_message(&mut self, msg: BatchProgressMsg, ctx: &egui::Context) {
        match msg {
            BatchProgressMsg::ItemStatus(index, status) => {
                if let Some(item) = self.batch_panel.queue.get_mut(index) {
                    item.status = status;
                }
                ctx.request_repaint();
            }
            BatchProgressMsg::Progress(progress) => {
                self.batch_panel.progress = progress;
                ctx.request_repaint();
            }
            BatchProgressMsg::Error(error_msg) => {
                tracing::error!("Batch worker error: {}", error_msg);
                self.error_message = Some(format!("Batch error: {}", error_msg));
                self.batch_panel.is_processing = false;
                ctx.request_repaint();
            }
        }
    }

    /// Rebuild the displayed texture from the last decode result without
    /// re-running the decoder — used when a display-only option (the
    /// sync-margin crop) toggles.
    fn refresh_texture_from_last(&mut self, ctx: &egui::Context) {
        if let Some(result) = &self.last_decoded {
            let img = match result {
                PreviewImage::Diagnostic(result) => result.to_egui_image(self.crop_sync_margins),
                PreviewImage::Catalog { image, .. } => egui::ColorImage::from_rgba_unmultiplied(
                    [image.width() as usize, image.height() as usize],
                    image.to_rgba8().as_raw(),
                ),
            };
            self.image_texture = Some(ctx.load_texture("decoded", img, Default::default()));
        }
    }

    fn set_preview(&mut self, ctx: &egui::Context, result: PreviewImage) {
        self.last_decoded = Some(result);
        self.refresh_texture_from_last(ctx);
    }

    fn invalidate_decode_request(&mut self) {
        self.decode_generation += 1;
        self.last_requested_image_start = None;
        self.pending_image_retry = false;
        self.restart_retry.on_new_request();
    }

    fn clear_preview(&mut self) {
        self.invalidate_decode_request();
        self.pending_full_frame = None;
        self.last_decoded = None;
        self.image_texture = None;
        self.last_decode_error = None;
    }

    /// Queue a catalog render or decode a diagnostic frame/window immediately.
    /// During a Catalog scan the request waits for the bounds instead.
    /// An automatic full-frame `refresh` preserves an unread error.
    fn handle_decode(&mut self, ctx: &egui::Context, refresh: bool) {
        if !refresh {
            self.error_message = None;
            self.last_decode_error = None;
        }
        if self.awaiting_catalog_scan() {
            self.pending_full_frame = Some(ScanPreview::Manual);
            return;
        }
        if self.catalog_picture_at(self.current_position_samples).is_some() {
            self.decode_at_position(self.current_position_samples);
            return;
        }

        // Decode the single image at the playhead when boundaries are known,
        // so a multi-image file shows one recognizable frame. When bounds are
        // not yet available (still scanning, or a tone-only file) decode a
        // bounded window at the playhead — never the whole, possibly
        // multi-minute, buffer, which would freeze the UI thread.
        let range = self.image_range_at(self.current_position_samples);
        let Some(reader) = &self.wav_reader else {
            self.error_message = Some("No audio file loaded".to_string());
            return;
        };
        let all = reader.get_samples(self.selected_channel);
        let (slice_start, samples, image_start): (usize, &[f32], Option<usize>) = match &range {
            Some(r) if r.end <= all.len() => (r.start, &all[r.clone()], Some(r.start)),
            _ => {
                let pos = self.current_position_samples.min(all.len().saturating_sub(1));
                let window = (reader.sample_rate as f64 * self.params.decode_window_secs) as usize;
                let end = pos.saturating_add(window.max(1)).min(all.len());
                (pos, &all[pos..end], None)
            }
        };
        let preroll_len = (reader.sample_rate as f64 * crate::sstv::DC_RESTORE_PREROLL_SECS) as usize;
        let preroll = &all[slice_start.saturating_sub(preroll_len)..slice_start];

        // Perform decode with error handling using unified pipeline
        let pipeline = crate::pipeline::DecodingPipeline::new();
        match pipeline.process_with_preroll(preroll, samples, &self.preview_params(), reader.sample_rate) {
            Ok(mut result) => {
                result.segmented_image = image_start.is_some();
                self.pending_full_frame = (range.is_none() && self.image_bounds_rx.is_some()).then_some(ScanPreview::Manual);
                // An older live decode must not overwrite this manual preview,
                // and neither should a re-request of one a restart dropped.
                self.invalidate_decode_request();
                tracing::info!(pixels = result.pixels.len(), "Decode completed successfully");
                self.set_preview(ctx, PreviewImage::Diagnostic(result));
                // Only record the image as decoded when its slice was actually
                // used; otherwise the per-image playback trigger would skip
                // re-decoding it.
                self.last_requested_image_start = image_start;
            }
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "Decode failed");
                self.error_message = Some(format!("Decode failed: {e:#}"));
                // The previous preview stays on screen under the error. It no
                // longer counts as the playhead's image, so playback decodes
                // that image again.
                self.last_requested_image_start = None;
            }
        }
    }

    /// Restart the decode worker after a crash or timeout, recording metrics.
    fn restart_worker(&mut self) {
        // Anything still queued (or finished but not yet polled) is lost. Only
        // work for the current generation is worth re-sending.
        let dropped = self.decode_worker.newest_pending_generation() == Some(self.decode_generation);
        self.decode_worker.restart();
        self.metrics.record_worker_restart();
        self.restart_retry.on_restart(dropped);
    }

    /// Kick off a background scan of the selected channel for sync tones,
    /// caching the positions for the waveform markers. Called on file load
    /// and channel switch only; the full-file FFT scan can take seconds on
    /// real recordings, so it runs off the UI thread and the result is
    /// collected in `update()`.
    fn refresh_sync_positions(&mut self) {
        self.pending_sync_skip = false;
        self.sync_positions.clear();
        self.sync_scan_rx = None;

        let Some(reader) = &self.wav_reader else {
            return;
        };
        let samples: Arc<[f32]> = match self.selected_channel {
            WaveformChannel::Left => Arc::clone(&reader.left_channel),
            WaveformChannel::Right => Arc::clone(&reader.right_channel),
        };
        if samples.is_empty() {
            return;
        }
        let sample_rate = reader.sample_rate;

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = Instant::now();
            let decoder = SstvDecoder::new();
            let positions = decoder.find_tone_regions(&samples, sample_rate);
            tracing::info!(
                count = positions.len(),
                elapsed_ms = start.elapsed().as_millis() as u64,
                "Background sync scan completed"
            );
            // Receiver may have been replaced by a newer scan; ignore failure.
            let _ = tx.send(positions);
        });
        self.sync_scan_rx = Some(rx);
    }

    fn poll_sync_positions(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.sync_scan_rx else { return };
        match rx.try_recv() {
            Ok(positions) => {
                self.sync_positions = positions;
                self.sync_scan_rx = None;
                if std::mem::take(&mut self.pending_sync_skip) {
                    self.seek_to_next_sync();
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                tracing::warn!("Sync scan thread exited without a result");
                self.sync_scan_rx = None;
                self.pending_sync_skip = false;
            }
        }
    }

    /// Find per-image sample ranges for the selected channel on a background
    /// thread (full-file segmentation is too slow to block the UI). The
    /// preview decodes one of these whole ranges at a time.
    fn refresh_image_bounds(&mut self) {
        self.image_bounds.clear();
        self.image_bounds_rx = None;
        self.catalog_pictures.clear();
        self.pending_full_frame = None;

        let Some(reader) = &self.wav_reader else {
            return;
        };
        let samples: Arc<[f32]> = match self.selected_channel {
            WaveformChannel::Left => Arc::clone(&reader.left_channel),
            WaveformChannel::Right => Arc::clone(&reader.right_channel),
        };
        if samples.is_empty() {
            return;
        }
        let sample_rate = reader.sample_rate;

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = Instant::now();
            let params = crate::analysis::SegmentImagesParams::default();
            let bounds = crate::analysis::find_image_bounds(&samples, sample_rate, &params);
            let complete_catalog = has_complete_catalog_channel(&samples, sample_rate, &bounds);
            let ranges: Vec<Range<usize>> = bounds.into_iter().map(|b| b.start_sample..b.end_sample).collect();
            tracing::info!(
                count = ranges.len(),
                complete_catalog,
                elapsed_ms = start.elapsed().as_millis() as u64,
                "Background image-bounds scan completed"
            );
            let _ = tx.send(ScannedBounds {
                ranges,
                complete_catalog,
            });
        });
        self.image_bounds_rx = Some(rx);
    }

    /// The image range to preview for a playhead at `pos`: the image
    /// containing it, else the next image starting after it, else the last.
    /// `None` only while no image bounds are known (still scanning, or a file
    /// with no detected images — e.g. pure tone).
    fn frame_index_at(&self, pos: usize) -> Option<usize> {
        let last = self.image_bounds.len().checked_sub(1)?;
        Some(self.image_bounds.partition_point(|range| range.end <= pos).min(last))
    }

    fn image_range_at(&self, pos: usize) -> Option<Range<usize>> {
        self.frame_index_at(pos).map(|index| self.image_bounds[index].clone())
    }

    fn awaiting_catalog_scan(&self) -> bool {
        self.preview_mode == PreviewMode::Catalog
            && self.image_bounds_rx.is_some()
            && self.wav_reader.as_ref().is_some_and(|reader| reader.channels == 2)
    }

    fn poll_image_bounds(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.image_bounds_rx else {
            return;
        };
        let waiting_for_catalog = self.awaiting_catalog_scan();
        match rx.try_recv() {
            Ok(scanned) => {
                self.image_bounds = scanned.ranges;
                if scanned.complete_catalog && self.wav_reader.as_ref().is_some_and(WavReader::has_distinct_stereo_channels) {
                    self.catalog_pictures = catalog_pictures(self.selected_channel);
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                tracing::warn!("Image-bounds scan thread exited without a result");
            }
        }
        self.image_bounds_rx = None;
        let request = self.pending_full_frame.take();
        if self.catalog_active() {
            self.decode_at_position(self.current_position_samples);
        } else if waiting_for_catalog || !self.image_bounds.is_empty() {
            // A deferred Catalog request still needs the grayscale fallback on
            // an unrecognized file, even if the scan yielded no complete frame.
            match request {
                Some(ScanPreview::Manual) => self.handle_decode(ctx, true),
                Some(ScanPreview::Worker) => self.decode_at_position(self.current_position_samples),
                None => {}
            }
        }
        ctx.request_repaint();
    }

    fn catalog_active(&self) -> bool {
        self.preview_mode == PreviewMode::Catalog && !self.catalog_pictures.is_empty()
    }

    fn catalog_picture_at(&self, pos: usize) -> Option<&CatalogPicture> {
        if !self.catalog_active() {
            return None;
        }
        let index = self.frame_index_at(pos)?;
        self.catalog_pictures
            .iter()
            .find(|picture| (picture.first..=picture.last).contains(&index))
    }

    fn image_key_at(&self, pos: usize) -> Option<usize> {
        let index = self
            .catalog_picture_at(pos)
            .map(|picture| picture.first)
            .or_else(|| self.frame_index_at(pos))?;
        Some(self.image_bounds[index].start)
    }

    fn preview_params(&self) -> DecoderParams {
        DecoderParams {
            mode: self.preview_mode.decoder_mode(),
            ..self.params
        }
    }

    fn draw_catalog_navigation(&mut self, ui: &mut egui::Ui) {
        let Some(current) = self.catalog_picture_at(self.current_position_samples) else {
            return;
        };
        let ordinal = current.ordinal;
        let mut selected = None;
        ui.horizontal(|ui| {
            let index = ordinal - self.catalog_pictures[0].ordinal;
            if ui.add_enabled(index > 0, egui::Button::new("Previous")).clicked() {
                selected = Some(index - 1);
            }
            egui::ComboBox::from_id_salt("catalog_picture")
                .width(75.0)
                .selected_text(format!("Picture {ordinal:03}"))
                .show_ui(ui, |ui| {
                    for (index, picture) in self.catalog_pictures.iter().enumerate() {
                        if ui
                            .selectable_label(
                                picture.ordinal == ordinal,
                                format!("{:03} · {}", picture.ordinal, picture.label),
                            )
                            .clicked()
                        {
                            selected = Some(index);
                        }
                    }
                });
            if ui
                .add_enabled(index + 1 < self.catalog_pictures.len(), egui::Button::new("Next"))
                .clicked()
            {
                selected = Some(index + 1);
            }
        });
        if let Some(index) = selected {
            let start = self.image_bounds[self.catalog_pictures[index].first].start;
            self.seek_to_position(start);
        }
    }

    /// Export the last decoded image as a PNG via a save dialog.
    fn handle_export(&mut self) {
        let Some(result) = &self.last_decoded else {
            self.error_message = Some("No decoded image to export".to_string());
            return;
        };

        let Some(path) = rfd::FileDialog::new()
            .add_filter("PNG", &["png"])
            .set_file_name("voyager_decode.png")
            .save_file()
        else {
            return;
        };

        let exported = (|| -> anyhow::Result<()> {
            let img = match result {
                PreviewImage::Catalog { image, .. } => Cow::Borrowed(image),
                // Diagnostic exports retain the full frame.
                PreviewImage::Diagnostic(result) => Cow::Owned(result.to_dynamic_image()?.rotate90().fliph()),
            };
            img.save(&path)?;
            Ok(())
        })();
        match exported {
            Ok(()) => {
                tracing::info!(path = %path.display(), "Exported decoded image");
                self.error_message = None;
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "Failed to export PNG");
                self.error_message = Some(format!("Export failed: {}", e));
            }
        }
    }

    #[cfg(feature = "audio_playback")]
    fn ensure_audio_stream(&mut self) -> Option<&Mixer> {
        if self.audio_stream.is_none() {
            match OutputStreamBuilder::open_default_stream() {
                Ok(stream) => {
                    self.audio_stream = Some(stream);
                }
                Err(e) => {
                    tracing::error!("Failed to initialize audio stream: {}", e);
                    self.audio_state = AudioPlaybackState::Error(AudioError::StreamInitFailed);
                    return None;
                }
            }
        }

        self.audio_stream.as_ref().map(|stream| stream.mixer())
    }

    fn toggle_playback(&mut self) {
        #[cfg(feature = "audio_playback")]
        {
            match self.audio_state {
                AudioPlaybackState::Playing => {
                    // Pause playback
                    if let Some(sink) = &self.audio_sink {
                        sink.pause();
                        self.audio_state = AudioPlaybackState::Paused;
                        tracing::info!("Pausing playback");
                    } else {
                        tracing::warn!("Cannot pause: no audio sink available");
                        self.audio_state = AudioPlaybackState::Error(AudioError::SinkNotAvailable);
                    }
                }
                AudioPlaybackState::Paused => {
                    // Resume playback
                    if let Some(sink) = &self.audio_sink {
                        // The sink's get_pos persists across pause; the base
                        // offset is still valid, so no clock bookkeeping.
                        sink.play();
                        self.audio_state = AudioPlaybackState::Playing;
                        tracing::info!("Resuming playback");
                    } else {
                        // No sink means the user seeked while paused (the
                        // stale sink was dropped); rebuild from the current
                        // position so audio matches the visuals.
                        self.audio_state = AudioPlaybackState::Playing;
                        self.restart_audio_from_current_position();
                        tracing::info!("Resuming playback after paused seek");
                    }
                }
                AudioPlaybackState::Ready => {
                    // Start fresh playback
                    if self.wav_reader.is_none() {
                        self.error_message = Some("No audio file loaded".to_string());
                        return;
                    }

                    // Ensure audio stream is available
                    let stream = match self.ensure_audio_stream() {
                        Some(s) => s,
                        None => {
                            self.error_message = Some("Failed to initialize audio stream".to_string());
                            return;
                        }
                    };

                    // Create sink with the mixer
                    let sink = Sink::connect_new(stream);
                    if let Some(source) = self.make_buffer_source_from_current_position() {
                        sink.append(source);
                        sink.play();
                        self.audio_sink = Some(sink);
                        self.audio_state = AudioPlaybackState::Playing;
                        self.playback_base_samples = self.current_position_samples;
                        tracing::info!("Starting playback");
                    } else {
                        tracing::error!("No audio samples available to start playback");
                        self.error_message = Some("No audio samples available".to_string());
                    }
                }
                AudioPlaybackState::Uninitialized => {
                    self.error_message = Some("Audio not initialized - load a file first".to_string());
                }
                AudioPlaybackState::Error(_) => {
                    self.error_message = Some(format!("Cannot play: {}", self.audio_state));
                }
            }
        }

        #[cfg(not(feature = "audio_playback"))]
        {
            // Visual-only playback simulation
            match self.audio_state {
                AudioPlaybackState::Ready | AudioPlaybackState::Paused => {
                    self.audio_state = AudioPlaybackState::Playing;
                    self.playback_start_time = Some(Instant::now());
                    self.playback_start_position = self.current_position_samples;
                    tracing::info!("Starting visual playback");
                }
                AudioPlaybackState::Playing => {
                    self.audio_state = AudioPlaybackState::Paused;
                    tracing::info!("Pausing visual playback");
                }
                _ => {}
            }
        }
    }

    fn stop_playback(&mut self) {
        self.pending_sync_skip = false;
        #[cfg(feature = "audio_playback")]
        {
            // Stop and drop the audio sink
            if let Some(sink) = self.audio_sink.take() {
                sink.stop();
            }
        }

        // Reset playback state
        if self.wav_reader.is_some() {
            self.audio_state = AudioPlaybackState::Ready;
        } else {
            self.audio_state = AudioPlaybackState::Uninitialized;
        }
        self.current_position_samples = 0;
        self.last_decode_position = 0;
        #[cfg(feature = "audio_playback")]
        {
            self.playback_base_samples = 0;
        }
        #[cfg(not(feature = "audio_playback"))]
        {
            self.playback_start_time = None;
            self.playback_start_position = 0;
        }
        tracing::info!("Stopping playback");
    }

    fn stop_and_rewind(&mut self) {
        self.stop_playback();
        if self.catalog_active() && self.image_key_at(0) != self.last_requested_image_start {
            self.decode_at_position(0);
        }
    }

    /// Enqueue a non-blocking preview for the current playhead, or defer it
    /// to the end of a Catalog scan.
    fn decode_at_position(&mut self, position: usize) {
        self.pending_image_retry = false;
        self.restart_retry.on_new_request();
        if self.awaiting_catalog_scan() {
            self.pending_full_frame = Some(ScanPreview::Worker);
            return;
        }
        let Some(reader) = &self.wav_reader else {
            return;
        };
        let samples = match self.selected_channel {
            WaveformChannel::Left => Arc::clone(&reader.left_channel),
            WaveformChannel::Right => Arc::clone(&reader.right_channel),
        };
        if position >= samples.len() {
            tracing::warn!(position, samples_len = samples.len(), "Decode position out of bounds");
            return;
        }
        let sample_rate = reader.sample_rate;

        let image_key = self.image_key_at(position);
        let target = if let Some(picture) = self.catalog_picture_at(position).cloned() {
            let ranges = match picture.ranges(&self.image_bounds) {
                Ok(ranges) => ranges,
                Err(error) => {
                    tracing::error!(error = %format!("{error:#}"), "Could not select catalog picture ranges");
                    self.error_message = Some(format!("Decode failed: {error:#}"));
                    return;
                }
            };
            // A different catalog picture cannot be exported while this one is pending.
            if !matches!(&self.last_decoded, Some(PreviewImage::Catalog { picture: shown, .. }) if shown.ordinal == picture.ordinal)
            {
                self.last_decoded = None;
                self.image_texture = None;
            }
            PreviewTarget::Catalog {
                picture,
                ranges,
                options: self.catalog_options,
            }
        } else if let Some(range) = self.image_range_at(position) {
            PreviewTarget::Frame(range)
        } else {
            PreviewTarget::Window(position)
        };
        // Known frames have their own complete ranges even when the playhead is near EOF.
        let decode_span = match &target {
            PreviewTarget::Catalog { .. } => None,
            PreviewTarget::Frame(range) => Some(range.len()),
            PreviewTarget::Window(start) => Some(samples.len() - start),
        };
        let min_window_samples = sample_rate as usize / 10;
        if let Some(span) = decode_span.filter(|&span| span < min_window_samples) {
            tracing::debug!(
                span,
                min_required = min_window_samples,
                "Insufficient samples for a decode window"
            );
            return;
        }

        let windowed_during_scan = matches!(target, PreviewTarget::Window(_)) && self.image_bounds_rx.is_some();
        // A catalog selection must never show another picture's pixels or
        // caption. Diagnostic playback can show successive completed frames
        // while newer ones are queued, including during parameter drags.
        if matches!(target, PreviewTarget::Catalog { .. }) {
            self.decode_generation += 1;
        }
        let accepted = self.decode_worker.request(
            samples,
            target,
            self.preview_params(),
            sample_rate,
            self.config.worker.max_queue_size,
            self.decode_generation,
        );
        if accepted {
            self.pending_full_frame = windowed_during_scan.then_some(ScanPreview::Worker);
        }
        // A full queue arms a retry after polling frees a slot. Remember the
        // key now so playback does not issue the same request every frame.
        self.last_requested_image_start = image_key;
        self.pending_image_retry = !accepted && self.decode_worker.pending() >= self.config.worker.max_queue_size;
    }

    fn seek_to_position(&mut self, position: usize) {
        self.pending_sync_skip = false;
        self.current_position_samples = position;
        #[cfg(feature = "audio_playback")]
        self.restart_audio_from_current_position();
        #[cfg(not(feature = "audio_playback"))]
        if self.audio_state.is_playing() {
            self.playback_start_time = Some(Instant::now());
            self.playback_start_position = position;
        }
        if !self.catalog_active() {
            self.decode_generation += 1;
        }
        if !self.catalog_active() || self.image_key_at(position) != self.last_requested_image_start {
            self.decode_at_position(position);
        }
        self.last_decode_position = position;
    }

    fn seek_to_next_sync(&mut self) {
        let Some(reader) = &self.wav_reader else { return };
        if self.sync_scan_rx.is_some() {
            self.pending_sync_skip = true;
            tracing::info!("Skip requested while finding sync markers");
            return;
        }

        // Keep the existing 10 ms clearance around the current marker.
        let min_jump = self
            .current_position_samples
            .saturating_add(reader.sample_rate as usize / 100);
        let next = self.sync_positions.partition_point(|&p| p <= min_jump);
        if let Some(&sync_position) = self.sync_positions.get(next) {
            tracing::info!(sync_position, "Seeking to next sync");
            self.seek_to_position(sync_position);
        } else {
            tracing::info!("No more sync signals found");
        }
    }

    #[cfg(feature = "audio_playback")]
    /// Create an AudioBufferSource from the current position in the selected channel (zero-copy)
    fn make_buffer_source_from_current_position(&self) -> Option<AudioBufferSource> {
        let reader = self.wav_reader.as_ref()?;

        // Get the Arc buffer for the selected channel
        let buffer = match self.selected_channel {
            WaveformChannel::Left => Arc::clone(&reader.left_channel),
            WaveformChannel::Right => Arc::clone(&reader.right_channel),
        };

        if self.current_position_samples >= buffer.len() {
            return None;
        }

        // Use Arc + offset instead of cloning - zero-copy seek!
        // AudioBufferSource::new validates parameters and returns Result
        AudioBufferSource::new(
            buffer,
            self.current_position_samples,
            reader.sample_rate,
            1, // Mono playback (we've already selected a channel)
        )
        .inspect_err(|e| {
            tracing::error!(
                error = %e,
                offset = self.current_position_samples,
                "Failed to create AudioBufferSource"
            );
        })
        .ok()
    }

    #[cfg(feature = "audio_playback")]
    /// Restart audio playback from the current position (used when seeking)
    fn restart_audio_from_current_position(&mut self) {
        if !self.audio_state.is_playing() {
            // Seek while paused: the existing sink still holds the pre-seek
            // offset. Drop it so resume rebuilds from the new position
            // instead of playing audio that diverges from the visuals.
            if self.audio_state == AudioPlaybackState::Paused {
                if let Some(sink) = self.audio_sink.take() {
                    sink.stop();
                }
            }
            return;
        }

        // Stop existing sink if present
        if let Some(sink) = self.audio_sink.take() {
            sink.stop();
        }

        // Ensure audio stream is available
        let stream = match self.ensure_audio_stream() {
            Some(s) => s,
            None => {
                self.audio_state = AudioPlaybackState::Error(AudioError::StreamInitFailed);
                return;
            }
        };

        // Create new sink with source from current position
        let sink = Sink::connect_new(stream);
        if let Some(source) = self.make_buffer_source_from_current_position() {
            sink.append(source);
            sink.play();
            self.audio_sink = Some(sink);
            self.playback_base_samples = self.current_position_samples;
        } else {
            tracing::error!("No audio samples available after seek");
        }
    }
}

impl VoyagerApp {
    /// Current playhead in samples, anchored to the audio device clock.
    #[cfg(feature = "audio_playback")]
    fn live_position(&self) -> Option<usize> {
        let sink = self.audio_sink.as_ref()?;
        let reader = self.wav_reader.as_ref()?;
        Some(crate::services::playback::position_samples(
            self.playback_base_samples,
            sink.get_pos(),
            reader.sample_rate,
        ))
    }

    /// Visual-only simulated playhead (no audio device to anchor to).
    #[cfg(not(feature = "audio_playback"))]
    fn live_position(&self) -> Option<usize> {
        let start_time = self.playback_start_time?;
        let reader = self.wav_reader.as_ref()?;
        let samples_elapsed = (start_time.elapsed().as_secs_f32() * reader.sample_rate as f32) as usize;
        Some(self.playback_start_position + samples_elapsed)
    }
    /// Parameters passed to the GUI batch runner, reflecting the effective
    /// `sync_lock` state (Catalog mode always sync-locks and hides the toggle).
    fn batch_params(&self) -> DecoderParams {
        DecoderParams {
            mode: self.batch_panel.selected_mode,
            sync_lock: self.catalog_active() || self.params.sync_lock,
            ..self.params
        }
    }

    /// Whether a parameter change should immediately re-render the current
    /// preview (including paused Grayscale previews when a prerequisite of
    /// centered timing or restoration trials flips).
    fn should_refresh_preview_on_param_change(&self, params_before: &DecoderParams) -> bool {
        let timing_inputs_changed = (self.params.centered_timing
            || self.params.restoration_trial != crate::sstv::RestorationTrial::Off)
            && (self.params.dc_restore != params_before.dc_restore || self.params.sync_lock != params_before.sync_lock);
        self.catalog_active()
            || timing_inputs_changed
            || self.params.centered_timing != params_before.centered_timing
            || self.params.restoration_trial != params_before.restoration_trial
    }

    fn schedule_background_repaints(&self, ctx: &egui::Context) {
        if self.decode_worker.pending() > 0 {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        if self.restart_retry.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.image_bounds_rx.is_some() || self.sync_scan_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

impl eframe::App for VoyagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // --- Batch Processing Logic ---
        // Check if user wants to start processing. A missing output dir only
        // skips the batch start — never the rest of the frame, because
        // returning out of update() would render a blank window.
        if self.batch_panel.is_processing && !self.batch_runner.is_running() {
            match self.batch_panel.output_dir.clone() {
                Some(output_dir) => {
                    let queue = self.batch_panel.queue.clone();
                    let params = self.batch_params();
                    let cancel_flag = self.batch_runner.start(queue, output_dir, params);
                    self.batch_panel.cancel_flag = Some(cancel_flag);
                    ctx.request_repaint();
                }
                None => {
                    self.batch_panel.is_processing = false;
                }
            }
        }

        if self.batch_panel.is_processing {
            for msg in self.batch_runner.poll() {
                self.apply_batch_message(msg, ctx);
            }
        }

        // Reap the batch worker whenever it has finished — deliberately
        // outside the is_processing gate, because the Error branch above
        // clears that flag and a stale running worker would otherwise block
        // the next Start click. The reap returns any final messages that
        // raced the finish check; apply them so the last item doesn't stay
        // stuck at "Processing".
        if let Some(remaining) = self.batch_runner.reap_if_finished() {
            for msg in remaining {
                self.apply_batch_message(msg, ctx);
            }
            self.batch_panel.cancel_flag = None;
            self.batch_panel.is_processing = false;
            ctx.request_repaint();
        }

        // Record frame time for performance metrics
        if let Some(start) = self.frame_start {
            self.metrics.record_frame_time(start.elapsed());
        }
        self.frame_start = Some(Instant::now());

        self.poll_image_bounds(ctx);

        // Poll for decode results from background worker (non-blocking)
        for decode_result in self.decode_worker.poll() {
            let DecodeResult {
                id: _,
                generation,
                result,
                decode_duration,
                error,
            } = decode_result;

            let success = error.is_none();
            let pixel_count = result.as_ref().map_or(0, PreviewImage::pixel_bytes);

            // Log performance metrics and record in metrics system
            if success {
                tracing::debug!(
                    duration_ms = decode_duration.as_millis(),
                    pixels = pixel_count,
                    "Decode completed successfully"
                );
            } else {
                tracing::warn!(
                    duration_ms = decode_duration.as_millis(),
                    error = error.as_deref().unwrap_or("unknown"),
                    "Decode failed"
                );
            }

            // Record metrics (track both success and failure)
            self.metrics.record_decode(decode_duration, pixel_count, success);
            // Keep the displayed image in sync with the latest request.
            if generation != self.decode_generation {
                tracing::debug!(generation, current = self.decode_generation, "Dropping stale decode result");
                continue;
            }
            self.restart_retry.on_result();

            // Handle error or update texture. Identical consecutive errors are
            // not re-raised — live decode retries every interval and would
            // otherwise make the dismiss button useless. The message carries
            // the cause, so a different failure does raise a new banner.
            if let Some(err_msg) = error {
                let msg = format!("Decode failed: {}", err_msg);
                if self.last_decode_error.as_deref() != Some(msg.as_str()) {
                    self.error_message = Some(msg.clone());
                    self.last_decode_error = Some(msg);
                }
            } else if let Some(res) = result {
                self.last_decode_error = None;
                self.set_preview(ctx, res);
            }
        }

        // Check worker health and restart if needed. This runs after the
        // poll above on purpose: the health check only sees results that
        // have been collected, so checking first would restart a healthy
        // worker whenever the UI thread stalled past the timeout with a
        // decode in flight (a blocking file dialog, a hidden window).
        let max_unresponsive = Duration::from_millis(self.config.worker.max_unresponsive_ms);
        if self.config.worker.auto_restart_on_panic && !self.decode_worker.is_healthy(max_unresponsive) {
            self.error_message = Some("Worker thread crashed or timed out, restarting...".to_string());
            self.restart_worker();
        }
        // Re-send a decode the restart dropped, playing or paused.
        if self.restart_retry.take_due(Instant::now()) {
            self.decode_at_position(self.current_position_samples);
            self.restart_retry.mark_retried();
        }

        // Re-send a live decode that was dropped on a full queue, but only now
        // that `poll` above may have freed a slot — not every frame while the
        // worker is busy, and never bypassing a pending restart cooldown.
        if self.pending_image_retry
            && !self.restart_retry.is_pending()
            && self.decode_worker.pending() < self.config.worker.max_queue_size
        {
            self.decode_at_position(self.current_position_samples);
        }

        // Update playback position if playing. The position comes from the
        // audio device clock (sink.get_pos), not a UI-frame timer, so it
        // cannot drift under frame-rate jitter; the live decode window is
        // anchored to the same value.
        if self.audio_state.is_playing() {
            // A drained sink means the source ran out even if rounding in the
            // position math never quite reaches total_samples — without this,
            // playback can stall in Playing forever at end of file.
            #[cfg(feature = "audio_playback")]
            let sink_drained = self.audio_sink.as_ref().map(|s| s.empty()).unwrap_or(false);
            #[cfg(not(feature = "audio_playback"))]
            let sink_drained = false;

            if let (Some(new_position), Some(total_samples), Some(sample_rate)) = (
                self.live_position(),
                self.wav_reader.as_ref().map(|r| r.left_channel.len()),
                self.wav_reader.as_ref().map(|r| r.sample_rate),
            ) {
                if new_position >= total_samples || sink_drained {
                    // Reached end of audio, stop playback
                    self.stop_and_rewind();
                } else {
                    self.current_position_samples = new_position;

                    // Real-time decoding. With image boundaries known, decode
                    // once per image (when the playhead crosses into a new
                    // frame); otherwise fall back to a fixed time interval to
                    // avoid flooding the worker.
                    let trigger = match self.image_key_at(new_position) {
                        Some(key) => Some(key) != self.last_requested_image_start,
                        None => {
                            let threshold =
                                (sample_rate as f32 * (self.config.worker.decode_interval_ms as f32 / 1000.0)) as usize;
                            new_position.abs_diff(self.last_decode_position) >= threshold
                                && self.decode_worker.newest_pending_generation() != Some(self.decode_generation)
                        }
                    };
                    if trigger {
                        self.decode_at_position(new_position);
                        self.last_decode_position = new_position;
                    }
                }
            }
        }

        // Resolve a queued Skip against this frame's up-to-date playhead.
        self.poll_sync_positions(ctx);

        // Request continuous repaints during playback for position updates
        if self.audio_state.is_playing() {
            ctx.request_repaint();
        }

        // Draw Batch Panel (floating window)
        self.batch_panel.draw(ctx);

        // --- Header bar ---
        egui::TopBottomPanel::top("header_bar")
            .frame(theme::strip_frame())
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Voyager Golden Record Explorer")
                            .size(19.0)
                            .strong()
                            .color(theme::TEXT_BRIGHT),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Interactive image recovery from the Golden Record audio")
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                    );
                });
            });

        // --- Transport bar ---
        egui::TopBottomPanel::top("transport_bar")
            .frame(theme::strip_frame())
            .show(ctx, |ui| {
                let (current_secs, total_secs) = match &self.wav_reader {
                    Some(reader) => {
                        let rate = reader.sample_rate.max(1) as f64;
                        (
                            self.current_position_samples as f64 / rate,
                            reader.left_channel.len() as f64 / rate,
                        )
                    }
                    None => (0.0, 0.0),
                };

                if let Some(action) = ControlsPanel::draw(
                    ui,
                    self.audio_state.is_playing(),
                    self.wav_reader.is_some(),
                    self.pending_sync_skip,
                    current_secs,
                    total_secs,
                ) {
                    match action {
                        ControlAction::OpenWav => {
                            self.handle_load_wav();
                            ctx.request_repaint();
                        }
                        ControlAction::TogglePlayback => self.toggle_playback(),
                        ControlAction::StopPlayback => {
                            self.stop_and_rewind();
                            ctx.request_repaint();
                        }
                        ControlAction::SeekToNextSync => {
                            self.seek_to_next_sync();
                            ctx.request_repaint();
                        }
                    }
                }
            });

        // --- Waveform strip ---
        egui::TopBottomPanel::top("waveform_strip")
            .exact_height(200.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| {
                theme::section_label(ui, "Waveform");
                if let Some(new_pos) = self.waveform_panel.draw(
                    ui,
                    &self.wav_reader,
                    self.selected_channel,
                    self.current_position_samples,
                    &mut self.waveform_hover_position,
                    &self.sync_positions,
                ) {
                    self.seek_to_position(new_pos);
                    ctx.request_repaint();
                }
            });

        // --- Status bar ---
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| {
                let mut dismiss_error = false;
                ui.horizontal(|ui| {
                    let status_color = if self.audio_state.is_playing() {
                        theme::ACCENT
                    } else if self.audio_state.is_error() {
                        theme::ERROR
                    } else {
                        theme::TEXT_MUTED
                    };
                    ui.colored_label(
                        status_color,
                        egui::RichText::new(format!(
                            "{} {}",
                            self.audio_state.status_icon(),
                            self.audio_state.status_message()
                        ))
                        .size(12.0),
                    );

                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!("Worker: {} pending", self.decode_worker.pending()))
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                    );

                    if let Some(reader) = &self.wav_reader {
                        ui.separator();
                        let duration_secs = reader.left_channel.len() as f32 / reader.sample_rate as f32;
                        ui.label(
                            egui::RichText::new(format!(
                                "{} Hz · {} · {}",
                                reader.sample_rate,
                                if reader.channels == 1 { "mono" } else { "stereo" },
                                format_duration(duration_secs)
                            ))
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                        );
                    }

                    ui.separator();
                    let summary = self.metrics.summary();
                    ui.label(
                        egui::RichText::new(format!(
                            "frame p99 {:.0} ms · decode p50 {:.0} ms",
                            summary.frame_p99_ms, summary.decode_p50_ms
                        ))
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                    );

                    if let Some(error) = self.error_message.clone() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("✖").clicked() {
                                dismiss_error = true;
                            }
                            ui.colored_label(theme::ERROR, egui::RichText::new(error).size(12.0));
                        });
                    }
                });
                if dismiss_error {
                    self.error_message = None;
                }
            });

        // --- Left column: spectrum analyzer + signal info ---
        egui::SidePanel::left("analysis_panel")
            .exact_width(280.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| {
                let mut peak = None;
                theme::panel_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        theme::section_label(ui, "Spectrum Analyzer");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let toggle_text = if self.spectrum_panel.visible { "Hide" } else { "Show" };
                            if ui.small_button(toggle_text).clicked() {
                                self.spectrum_panel.visible = !self.spectrum_panel.visible;
                            }
                        });
                    });
                    if self.spectrum_panel.visible {
                        peak =
                            self.spectrum_panel
                                .draw(ui, &self.wav_reader, self.current_position_samples, self.selected_channel);
                    }
                });

                ui.add_space(8.0);

                theme::panel_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    theme::section_label(ui, "Signal");
                    ui.add_space(2.0);
                    if let Some(reader) = &self.wav_reader {
                        let duration_secs = reader.left_channel.len() as f32 / reader.sample_rate as f32;
                        theme::key_value(ui, "Sample rate", &format!("{} Hz", reader.sample_rate));
                        theme::key_value(ui, "Channels", if reader.channels == 1 { "mono" } else { "stereo" });
                        theme::key_value(ui, "Duration", &format_duration(duration_secs));
                        let sync_marks = if self.sync_scan_rx.is_some() {
                            "scanning…".to_string()
                        } else {
                            self.sync_positions.len().to_string()
                        };
                        theme::key_value(ui, "Sync marks", &sync_marks);
                        let images = if self.image_bounds_rx.is_some() {
                            "scanning…".to_string()
                        } else {
                            self.image_bounds.len().to_string()
                        };
                        theme::key_value(ui, "Detected images", &images);
                        if let Some((freq, mag)) = peak {
                            theme::key_value(ui, "Dominant", &format!("{:.0} Hz ({:.1})", freq, mag));
                        }
                    } else {
                        ui.label(egui::RichText::new("No audio loaded").size(12.0).color(theme::TEXT_MUTED));
                    }
                });
            });

        // --- Right column: decode controls + export ---
        egui::SidePanel::right("decode_controls_panel")
            .exact_width(280.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| {
                theme::panel_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    theme::section_label(ui, "Decode Controls");
                    ui.add_space(2.0);
                    let params_before = self.params;
                    let previous_mode = self.preview_mode;
                    let previous_channel = self.selected_channel;

                    egui::Grid::new("decode_params_grid")
                        .num_columns(2)
                        .spacing([10.0, 8.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Line (ms)").size(12.0).color(theme::TEXT_MUTED));
                            ui.add(
                                egui::DragValue::new(&mut self.params.line_duration_ms)
                                    .range(1..=100)
                                    .speed(0.01),
                            );
                            ui.end_row();

                            ui.label(egui::RichText::new("Gamma").size(12.0).color(theme::TEXT_MUTED));
                            ui.add(egui::Slider::new(&mut self.params.gamma, 0.2..=3.0));
                            ui.end_row();

                            ui.label(egui::RichText::new("Mode").size(12.0).color(theme::TEXT_MUTED));
                            egui::ComboBox::from_id_salt("decode_mode_combo")
                                .selected_text(self.preview_mode.label())
                                .show_ui(ui, |ui| {
                                    for mode in [PreviewMode::Catalog, PreviewMode::Grayscale, PreviewMode::PseudoColor] {
                                        ui.selectable_value(&mut self.preview_mode, mode, mode.label());
                                    }
                                });
                            ui.end_row();

                            ui.label(egui::RichText::new("Channel").size(12.0).color(theme::TEXT_MUTED));
                            egui::ComboBox::from_id_salt("channel_combo")
                                .selected_text(match self.selected_channel {
                                    WaveformChannel::Left => "Left",
                                    WaveformChannel::Right => "Right",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.selected_channel, WaveformChannel::Left, "Left");
                                    ui.selectable_value(&mut self.selected_channel, WaveformChannel::Right, "Right");
                                });
                            ui.end_row();
                        });

                    let channel_changed = self.selected_channel != previous_channel;
                    if channel_changed {
                        self.refresh_sync_positions();
                        self.refresh_image_bounds();
                        #[cfg(feature = "audio_playback")]
                        self.restart_audio_from_current_position();
                    }
                    let catalog_active = self.catalog_active();
                    ui.checkbox(&mut self.params.invert, "Invert");
                    if !catalog_active {
                        ui.checkbox(&mut self.params.sync_lock, "Sync lock");
                    }
                    ui.checkbox(&mut self.params.dc_restore, "DC restore")
                        .on_hover_text("Compensate the recording's AC-coupling droop with an inverse high-pass filter");
                    // Catalog pictures always use sync lock on their source planes.
                    let timing_params = DecoderParams {
                        sync_lock: catalog_active || self.params.sync_lock,
                        ..self.preview_params()
                    };
                    let timing_available = self.wav_reader.as_ref().is_some_and(|wav| {
                        timing_params.supports_centered_timing(wav.sample_rate)
                    });
                    // A batch can contain eligible files even when the current preview cannot use the correction.
                    ui.add_enabled(timing_available || self.batch_panel.visible, egui::Checkbox::new(&mut self.params.centered_timing, "Centered scan timing"))
                        .on_hover_text("Apply the calibration circle correction to eligible preview and batch images.")
                        .on_disabled_hover_text("Requires the 48 kHz rip, 432 pixels per scan line, sync lock and DC restore in Catalog or Grayscale mode.");
                    if timing_available || self.batch_panel.visible || self.params.restoration_trial != crate::sstv::RestorationTrial::Off {
                        use crate::sstv::RestorationTrial;
                        egui::ComboBox::from_label("Trial")
                            .selected_text(self.params.restoration_trial.label())
                            .show_ui(ui, |ui| {
                                for stage in [RestorationTrial::Off, RestorationTrial::Timing, RestorationTrial::Brightness, RestorationTrial::Trails] {
                                    ui.selectable_value(&mut self.params.restoration_trial, stage, stage.label());
                                }
                            }).response.on_hover_text("Whole-file batch trials fit each detected frame separately. Catalog also registers the color planes.");
                        if !timing_available && self.params.restoration_trial != RestorationTrial::Off {
                            ui.label(
                                egui::RichText::new("Trial inactive for this preview")
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                            );
                        }
                    }
                    let destripe_changed = catalog_active
                        && ui.checkbox(&mut self.catalog_options.destripe, "Reduce scan stripes")
                            .on_hover_text("Apply adaptive destriping to the Catalog preview and its PNG export.")
                            .changed();
                    if channel_changed || self.preview_mode != previous_mode || destripe_changed {
                        self.clear_preview();
                        if self.wav_reader.is_some() {
                            self.decode_at_position(self.current_position_samples);
                            ctx.request_repaint();
                        }
                    } else if self.params != params_before {
                        if self.should_refresh_preview_on_param_change(&params_before) {
                            // Keep the current picture visible while the new settings render.
                            self.last_decode_error = None;
                            self.decode_at_position(self.current_position_samples);
                            ctx.request_repaint();
                        } else {
                            self.last_requested_image_start = None;
                        }
                    }
                    if catalog_active {
                        ui.add_space(4.0);
                        self.draw_catalog_navigation(ui);
                    } else {
                        if ui
                            .checkbox(&mut self.crop_sync_margins, "Crop sync margins")
                            .on_hover_text("Hide the decoder's per-line sync/retrace and leader borders")
                            .changed()
                        {
                            self.refresh_texture_from_last(ctx);
                        }
                        if self.preview_mode == PreviewMode::Catalog
                            && self.wav_reader.is_some()
                            && self.image_bounds_rx.is_none()
                        {
                            ui.label(
                                egui::RichText::new("Catalog unavailable · using grayscale")
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                            );
                        }
                    }
                });

                ui.add_space(8.0);

                theme::panel_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    theme::section_label(ui, "Export");
                    ui.add_space(2.0);
                    let can_export = self.last_decoded.is_some();
                    if ui
                        .add_enabled(can_export, egui::Button::new("Export Current Image…"))
                        .clicked()
                    {
                        self.handle_export();
                    }
                    if ui.button("Batch…").clicked() {
                        self.batch_panel.visible = !self.batch_panel.visible;
                    }
                });
            });

        // --- Center: decoded image ---
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| {
                theme::panel_frame().show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    ui.horizontal(|ui| {
                        theme::section_label(ui, "Image Decode");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Decode").clicked() {
                                self.handle_decode(ctx, false);
                            }
                            if let Some(PreviewImage::Diagnostic(result)) = &self.last_decoded {
                                ui.label(
                                    egui::RichText::new(format!("Lines: {}", result.height))
                                        .size(12.0)
                                        .monospace()
                                        .color(theme::TEXT_BRIGHT),
                                );
                            }
                        });
                    });
                    let caption = match &self.last_decoded {
                        Some(PreviewImage::Catalog { picture, .. }) => Some(picture),
                        _ => self.catalog_picture_at(self.current_position_samples),
                    };
                    if let Some(picture) = caption {
                        ui.label(egui::RichText::new(picture.label).color(theme::TEXT_BRIGHT));
                    }
                    ui.add_space(4.0);

                    // Fit the decoded image to the remaining panel rectangle,
                    // preserving aspect ratio (scaling up or down). The size is
                    // captured here, before any scroll area, because inside a
                    // vertical scroll area `available_height` is unbounded.
                    let avail = ui.available_size();
                    ui.centered_and_justified(|ui| {
                        if let Some(texture) = &self.image_texture {
                            ui.add(egui::Image::new(texture).fit_to_exact_size(avail).maintain_aspect_ratio(true));
                        } else if self.awaiting_catalog_scan() {
                            ui.label(
                                egui::RichText::new("Finding picture boundaries… You can still seek.").color(theme::TEXT_MUTED),
                            );
                        } else if self.catalog_active() {
                            let pending = self.pending_image_retry
                                || self.restart_retry.is_pending()
                                || self.decode_worker.newest_pending_generation() == Some(self.decode_generation);
                            let hint = if pending {
                                "Decoding catalog picture…"
                            } else {
                                "Press Decode to preview this picture"
                            };
                            ui.label(egui::RichText::new(hint).color(theme::TEXT_MUTED));
                        } else {
                            ui.label(
                                egui::RichText::new("No image decoded yet — load a WAV and press Decode, or play to decode live")
                                    .color(theme::TEXT_MUTED),
                            );
                        }
                    });
                });
            });

        // Schedule polling after all UI panels run so background scans, retries,
        // and decodes started by paused UI interactions still wake the loop.
        self.schedule_background_repaints(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        catalog_pictures, PreviewMode, RestartRetry, ScannedBounds, VoyagerApp, WaveformChannel, RESTART_RETRY_INTERVAL,
    };
    use crate::catalog::FRAMES_PER_CHANNEL;
    use crate::sstv::{DecoderParams, RestorationTrial};
    use std::time::{Duration, Instant};

    fn scanning_stereo() -> (VoyagerApp, std::sync::mpsc::Sender<ScannedBounds>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let app = VoyagerApp {
            wav_reader: Some(crate::audio::WavReader {
                left_channel: vec![0.0; 32_000].into(),
                right_channel: vec![0.1; 32_000].into(),
                sample_rate: 8_000,
                channels: 2,
            }),
            image_bounds_rx: Some(rx),
            sync_positions: vec![1_000, 2_000],
            ..VoyagerApp::default()
        };
        (app, tx)
    }

    #[test]
    fn skip_during_marker_scan_uses_the_latest_playhead_once() {
        let ctx = egui::Context::default();
        let (mut app, _bounds) = scanning_stereo();
        let (markers, rx) = std::sync::mpsc::channel();
        app.sync_scan_rx = Some(rx);
        app.sync_positions.clear();
        app.seek_to_next_sync();
        app.poll_sync_positions(&ctx);
        assert!(app.pending_sync_skip);
        assert_eq!(app.current_position_samples, 0);
        assert!(app.pending_full_frame.is_none());

        // Playback advances while the worker is scanning. Skip the marker
        // already passed and one within the 10 ms clearance at 8 kHz.
        app.current_position_samples = 1_000;
        markers.send(vec![900, 1_080, 2_000, 3_000]).unwrap();
        app.poll_sync_positions(&ctx);
        assert_eq!(app.current_position_samples, 2_000);
        assert!(!app.pending_sync_skip);
        assert!(app.pending_full_frame.is_some());
        app.poll_sync_positions(&ctx);
        assert_eq!(app.current_position_samples, 2_000);
        app.seek_to_next_sync();
        app.seek_to_next_sync();
        assert_eq!(app.current_position_samples, 3_000);
    }

    #[test]
    fn stop_or_manual_seek_cancels_a_pending_sync_skip() {
        for stop in [false, true] {
            let (mut app, _bounds) = scanning_stereo();
            let (markers, rx) = std::sync::mpsc::channel();
            app.sync_scan_rx = Some(rx);
            app.seek_to_next_sync();
            if stop {
                app.stop_and_rewind();
            } else {
                app.seek_to_position(512);
            }
            markers.send(vec![2_000]).unwrap();
            app.poll_sync_positions(&egui::Context::default());
            assert!(!app.pending_sync_skip);
            assert_eq!(app.current_position_samples, if stop { 0 } else { 512 });
        }
    }

    #[test]
    fn empty_or_disconnected_marker_scan_releases_the_skip_button() {
        for disconnected in [false, true] {
            let (mut app, _bounds) = scanning_stereo();
            let (markers, rx) = std::sync::mpsc::channel();
            app.sync_positions.clear();
            app.sync_scan_rx = Some(rx);
            app.seek_to_next_sync();
            if !disconnected {
                markers.send(vec![]).unwrap();
            }
            drop(markers);
            app.poll_sync_positions(&egui::Context::default());
            assert!(!app.pending_sync_skip);
            assert!(app.sync_scan_rx.is_none());
            assert!(app.pending_full_frame.is_none());
            assert_eq!(app.current_position_samples, 0);
        }
    }

    #[test]
    fn catalog_scan_defers_skip_and_decode_until_latest_picture_is_known() {
        let ctx = egui::Context::default();
        let (mut app, tx) = scanning_stereo();
        app.seek_to_next_sync();
        app.handle_decode(&ctx, false);
        app.seek_to_next_sync();
        app.poll_image_bounds(&ctx);
        assert_eq!(app.current_position_samples, 2_000);
        assert!(app.last_decoded.is_none());
        assert_eq!(app.decode_worker.pending(), 0);

        // The two seeks land on different catalog pictures.
        tx.send(ScannedBounds {
            ranges: (0..FRAMES_PER_CHANNEL).map(|i| i * 400..(i + 1) * 400).collect(),
            complete_catalog: true,
        })
        .unwrap();
        app.poll_image_bounds(&ctx);
        assert!(app.catalog_active());
        assert_eq!(app.last_requested_image_start, Some(2_000));
        assert_eq!(app.decode_worker.pending(), 1);
        app.poll_image_bounds(&ctx);
        assert_eq!(app.decode_worker.pending(), 1);
    }

    #[test]
    fn deferred_seek_gets_a_window_if_the_catalog_scan_finds_nothing_or_disconnects() {
        for disconnected in [false, true] {
            let (mut app, tx) = scanning_stereo();
            app.seek_to_next_sync();
            if !disconnected {
                tx.send(ScannedBounds {
                    ranges: vec![],
                    complete_catalog: false,
                })
                .unwrap();
            }
            drop(tx);
            app.poll_image_bounds(&egui::Context::default());
            assert!(!app.catalog_active());
            assert!(!app.awaiting_catalog_scan());
            assert_eq!(app.decode_worker.pending(), 1);
        }
    }

    #[test]
    fn diagnostic_playback_accepts_completed_frames_during_parameter_changes() {
        let samples = std::sync::Arc::<[f32]>::from(vec![0.0; 16_000]);
        let mut app = VoyagerApp {
            wav_reader: Some(crate::audio::WavReader {
                left_channel: samples.clone(),
                right_channel: samples,
                sample_rate: 8_000,
                channels: 1,
            }),
            preview_mode: PreviewMode::Grayscale,
            ..VoyagerApp::default()
        };
        app.decode_at_position(0);
        let pending = app.decode_worker.newest_pending_generation().unwrap();
        app.params.gamma = 1.2;
        app.decode_at_position(2_000);
        app.decode_at_position(15_990); // Too few samples to submit.
        app.decode_at_position(16_000); // Outside the WAV.
        assert_eq!(app.decode_generation, pending);
        assert_eq!(app.decode_worker.pending(), 2);
    }

    #[test]
    fn catalog_triplet_members_share_one_preview_key() {
        let mut app = VoyagerApp {
            image_bounds: (0..FRAMES_PER_CHANNEL).map(|n| n * 20 + 2..n * 20 + 12).collect(),
            ..VoyagerApp::default()
        };
        for channel in [WaveformChannel::Left, WaveformChannel::Right] {
            app.catalog_pictures = catalog_pictures(channel);
            let triplet = app.catalog_pictures.iter().find(|p| p.first != p.last).unwrap().clone();
            let start = app.image_bounds[triplet.first].start;
            app.preview_mode = PreviewMode::Catalog;
            for index in triplet.first..=triplet.last {
                let playhead = app.image_bounds[index].start + 1;
                assert_eq!(app.catalog_picture_at(playhead).unwrap().ordinal, triplet.ordinal);
                assert_eq!(app.image_key_at(playhead), Some(start));
            }
            let green = &app.image_bounds[triplet.first + 1];
            assert_eq!(app.image_key_at(green.start - 1), Some(start));

            app.preview_mode = PreviewMode::Grayscale;
            assert_eq!(app.image_key_at(green.start), Some(green.start));
        }
    }

    #[test]
    fn dropped_decode_is_retried_once() {
        let mut retry = RestartRetry::default();
        let now = Instant::now();

        retry.on_restart(true);
        assert!(retry.take_due(now));
        assert!(!retry.take_due(now), "one restart yields one retry");
        retry.mark_retried();

        // The retry took the worker down too: give up rather than loop.
        retry.on_restart(true);
        assert!(!retry.is_pending());
        assert!(!retry.take_due(now + RESTART_RETRY_INTERVAL));
    }

    #[test]
    fn restart_that_dropped_nothing_is_not_retried() {
        let mut retry = RestartRetry::default();
        retry.on_restart(false);
        assert!(!retry.is_pending());
        assert!(!retry.take_due(Instant::now()));
    }

    #[test]
    fn retry_inside_the_interval_waits_for_it() {
        let mut retry = RestartRetry::default();
        let first = Instant::now();
        retry.on_restart(true);
        assert!(retry.take_due(first));
        retry.mark_retried();
        retry.on_result();

        // A later decode is dropped by a second restart inside the interval.
        retry.on_new_request();
        retry.on_restart(true);
        let expiry = first + RESTART_RETRY_INTERVAL;
        assert!(!retry.take_due(expiry - Duration::from_millis(1)));
        assert!(retry.is_pending());
        assert!(retry.take_due(expiry));
        assert!(!retry.take_due(expiry + Duration::from_millis(1)));
    }

    #[test]
    fn completed_decode_makes_the_next_failure_retryable() {
        let mut retry = RestartRetry::default();
        let now = Instant::now();
        retry.on_restart(true);
        assert!(retry.take_due(now));
        retry.mark_retried();

        retry.on_result();
        retry.on_restart(true);
        assert!(retry.is_pending());
    }

    #[test]
    fn new_request_supersedes_a_waiting_retry() {
        let mut retry = RestartRetry::default();
        retry.on_restart(true);
        retry.on_new_request();
        assert!(!retry.take_due(Instant::now()));
    }

    #[test]
    fn incomplete_catalog_channel_falls_back_to_diagnostic_preview() {
        let ctx = egui::Context::default();
        let (mut app, tx) = scanning_stereo();
        app.wav_reader = Some(crate::audio::WavReader {
            left_channel: vec![0.0; FRAMES_PER_CHANNEL * 800].into(),
            right_channel: vec![0.1; FRAMES_PER_CHANNEL * 800].into(),
            sample_rate: 8_000,
            channels: 2,
        });
        app.seek_to_next_sync();
        tx.send(ScannedBounds {
            ranges: (0..FRAMES_PER_CHANNEL).map(|i| i * 800..(i + 1) * 800).collect(),
            complete_catalog: false,
        })
        .unwrap();
        app.poll_image_bounds(&ctx);
        assert!(!app.catalog_active(), "truncated final frame must not activate catalog mode");
        assert_eq!(
            app.decode_worker.pending(),
            1,
            "deferred request should fall back to diagnostic decode"
        );
    }

    #[test]
    fn centered_timing_prerequisite_toggles_refresh_paused_grayscale_preview() {
        let mut app = VoyagerApp {
            preview_mode: PreviewMode::Grayscale,
            params: DecoderParams {
                centered_timing: true,
                restoration_trial: RestorationTrial::Off,
                dc_restore: true,
                sync_lock: true,
                ..DecoderParams::default()
            },
            ..VoyagerApp::default()
        };

        for field in ["dc_restore", "sync_lock"] {
            let before_off = app.params;
            if field == "dc_restore" {
                app.params.dc_restore = false;
            } else {
                app.params.sync_lock = false;
            }
            assert!(
                app.should_refresh_preview_on_param_change(&before_off),
                "disabling {field} with centered_timing on should refresh preview"
            );

            let before_on = app.params;
            if field == "dc_restore" {
                app.params.dc_restore = true;
            } else {
                app.params.sync_lock = true;
            }
            assert!(
                app.should_refresh_preview_on_param_change(&before_on),
                "re-enabling {field} with centered_timing on should refresh preview"
            );
        }
    }

    #[test]
    fn catalog_batch_inherits_sync_lock_even_when_unchecked_in_grayscale() {
        let mut app = VoyagerApp {
            preview_mode: PreviewMode::Catalog,
            params: DecoderParams {
                sync_lock: false,
                restoration_trial: RestorationTrial::Trails,
                ..DecoderParams::default()
            },
            ..VoyagerApp::default()
        };
        app.catalog_pictures = catalog_pictures(WaveformChannel::Left);
        assert!(app.catalog_active());
        assert!(app.batch_params().sync_lock);

        app.preview_mode = PreviewMode::Grayscale;
        assert!(!app.batch_params().sync_lock);
    }
}
