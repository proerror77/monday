//! Canonical live Polymarket public market-data tape recorder.
//!
//! Collects Binance Spot ticks/L2, Chainlink 60s TWAP, optional Pyth reference
//! prices, Gamma crypto-expiry market discovery, and Polymarket CLOB quotes into
//! rotating NDJSON tapes with completeness seals and broadcast-lag gap markers.

pub mod binance;
pub mod config;
pub mod reference_prices;
pub mod rtds;
pub mod scanner;
pub mod tape;
pub mod types;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use hft_fs_safety::{write_json_atomic, WritePolicy};
use serde::Serialize;
use tokio::sync::broadcast;
use tracing::{info, warn};

pub use config::{MarketDataSource, RecorderConfig};
pub use tape::{
    LagPolicy, LiveFeed, RecordedFeed, RecordedFeedError, RecordedGap, RecordedMarketUpdate,
    RecordedTapeRecord, RecordingFeed, RecordingKind, RecordingLimits, RecordingPolicy,
};
pub use types::{BookLevel, Feed, MarketUpdate};

const DEFAULT_BINANCE_DEPTH_LEVELS: usize = 20;

/// Summary metrics emitted on recorder shutdown or written to `--output-json`.
#[derive(Debug, Clone, Serialize)]
pub struct RecorderSummary {
    pub producer: &'static str,
    pub deployment_id: Option<String>,
    pub config_path: PathBuf,
    pub tape_path: PathBuf,
    pub updates_processed: u64,
    pub quote_updates_observed: u64,
    pub depth_quote_updates_observed: u64,
    pub elapsed_secs: f64,
}

/// Options supplied by the `polymarket-market-recorder` CLI.
#[derive(Debug, Clone)]
pub struct RecorderRunOptions {
    pub config_path: PathBuf,
    pub deployment_id: Option<String>,
    pub output_json: Option<PathBuf>,
    pub force_dry_run: bool,
}

/// Install the process-level Rustls crypto provider (idempotent).
pub fn install_tls_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_some(),
        "failed to install a process-level Rustls CryptoProvider"
    );
}

/// Run the live Polymarket public market-tape recorder until shutdown or `max_updates`.
pub async fn run_live_recorder(
    config: &RecorderConfig,
    options: &RecorderRunOptions,
) -> Result<RecorderSummary> {
    config.validate(options.force_dry_run)?;
    install_tls_crypto_provider();

    let feed_capacity = config.validated_feed_broadcast_capacity()?;
    let symbols = config.normalized_symbols();
    let record_path = config
        .record_market_updates_path()
        .context("runtime.record_market_updates_to is required")?
        .to_path_buf();

    let (tx, rx) = broadcast::channel(feed_capacity);
    let tx = Arc::new(tx);
    let reference_prices = reference_prices::new_reference_price_registry();

    let feed_handles = vec![
        binance::spawn_binance_tick_feed(
            Arc::clone(&tx),
            Arc::clone(&reference_prices),
            symbols.clone(),
            DEFAULT_BINANCE_DEPTH_LEVELS,
        ),
        rtds::spawn_chainlink_feed(
            Arc::clone(&tx),
            Arc::clone(&reference_prices),
            symbols.clone(),
        ),
        rtds::spawn_pyth_reference_feed(
            Arc::clone(&tx),
            Arc::clone(&reference_prices),
            config.reference_data.pyth_symbols.clone(),
        ),
        scanner::spawn_market_scanner(Arc::clone(&tx), Arc::clone(&reference_prices), symbols),
    ];

    let mut feed = RecordingFeed::with_policy(
        LiveFeed::with_lag_policy(rx, config.feed_lag_policy()),
        &record_path,
        config.recording_policy(),
    )
    .with_context(|| format!("open market-update log {}", record_path.display()))?;

    let summary = drain_recorder_with_shutdown(
        &mut feed,
        config.runtime.max_updates,
        &options.config_path,
        &record_path,
        options.deployment_id.clone(),
    )
    .await;

    if let Err(error) = feed.finish_graceful_shutdown() {
        warn!(error = %error, "Could not flush recorder state during graceful shutdown");
    }
    drop(feed);

    for handle in feed_handles {
        handle.abort();
    }

    if let Some(output_path) = options.output_json.as_deref() {
        write_summary_json(output_path, &summary)?;
    }

    Ok(summary)
}

async fn drain_recorder_with_shutdown<F: Feed>(
    feed: &mut RecordingFeed<F>,
    max_updates: Option<u64>,
    config_path: &Path,
    tape_path: &Path,
    deployment_id: Option<String>,
) -> RecorderSummary {
    let start = Instant::now();
    let mut updates_processed = 0_u64;
    let mut quote_updates_observed = 0_u64;
    let mut depth_quote_updates_observed = 0_u64;

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        let next_update = tokio::select! {
            biased;
            _ = &mut shutdown => {
                info!("Shutdown signal received; flushing Polymarket market-tape recorder");
                break;
            }
            update = feed.next() => update,
        };
        let Some(update) = next_update else {
            break;
        };
        updates_processed += 1;
        if let MarketUpdate::Quote {
            bid_levels,
            ask_levels,
            ..
        } = update
        {
            quote_updates_observed += 1;
            if !bid_levels.is_empty() || !ask_levels.is_empty() {
                depth_quote_updates_observed += 1;
            }
        }
        if max_updates.is_some_and(|max| updates_processed >= max) {
            break;
        }
    }

    let summary = RecorderSummary {
        producer: "polymarket-market-recorder",
        deployment_id,
        config_path: config_path.to_path_buf(),
        tape_path: tape_path.to_path_buf(),
        updates_processed,
        quote_updates_observed,
        depth_quote_updates_observed,
        elapsed_secs: start.elapsed().as_secs_f64(),
    };
    info!(
        updates = summary.updates_processed,
        quotes = summary.quote_updates_observed,
        depth_quotes = summary.depth_quote_updates_observed,
        "Polymarket market-tape recorder stopped",
    );
    summary
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = signal(SignalKind::terminate()).ok();
    match sigterm.as_mut() {
        Some(term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        None => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn write_summary_json(path: &Path, summary: &RecorderSummary) -> Result<()> {
    let policy = WritePolicy::default()
        .with_mode(0o640)
        .with_create_parent(true)
        .with_sync_parent(true)
        .with_reject_symlink(true);
    write_json_atomic(path, summary, policy)
        .with_context(|| format!("write recorder summary {}", path.display()))?;
    Ok(())
}
