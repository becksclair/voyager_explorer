// Library interface for Voyager Explorer components

pub mod analysis;
pub mod app;
pub mod audio;
pub mod audio_state;
pub mod batch;
pub mod catalog;
pub mod catalog_render;
pub mod cli;
pub mod config;
pub mod destripe;
pub mod error;
pub mod image_output;
pub mod metrics;
pub mod pipeline;
pub mod services;
pub mod sstv;
pub mod ui;
pub mod utils;

// Test fixtures for synthetic audio generation
pub mod test_fixtures;

// Re-export commonly used types
pub use config::AppConfig;
pub use error::{AudioError, DecoderError, Result, VoyagerError};
