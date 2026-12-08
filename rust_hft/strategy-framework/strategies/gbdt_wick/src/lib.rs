#![forbid(unsafe_code)]

pub mod config;
pub mod engine;
pub mod features;
pub mod quantize;
pub mod ring_buffer;
pub mod rolling_quantile;
pub mod state;
pub mod strategy;

pub use strategy::{GbdtWickStrategy, GbdtWickStrategyConfig};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum GbdtWickError {
    #[error("invalid strategy configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid ring buffer operation: {0}")]
    InvalidRingBuffer(String),
    #[error("invalid rolling quantile operation: {0}")]
    InvalidRollingQuantile(String),
    #[error("invalid persisted state: {0}")]
    InvalidState(String),
    #[error("state I/O error: {0}")]
    StateIo(String),
    #[error("model inference error: {0}")]
    ModelInference(String),
    #[error("invalid execution event: {0}")]
    InvalidExecutionEvent(String),
}
