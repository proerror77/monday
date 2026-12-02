//! Bounded SPSC market-data ingestion and ring-buffer pipeline.

pub mod ingestion;
pub mod ring_buffer;

pub use ingestion::{
    BackpressurePolicy, BackpressureStatus, EventConsumer, EventIngester, FlipPolicy,
    IngestionConfig, IngestionMetrics,
};
pub use ports::events::TrackedMarketEvent;
