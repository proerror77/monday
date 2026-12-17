//! `monday-mev-searcher`: strictly read-only Shadow-mode Rust BSC (`eip155:56`) CLMM &
//! CEX-DEX MEV searcher binary.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use clap::Parser;
use hft_evm_chain_feed::{ChainFinalityProfile, EvmBlockHeader, CHAIN_ID_BSC};
use hft_mev_searcher::bsc_feed::{
    now_epoch_ms, spawn_binance_book_ticker, BscFeedClient, CexTopOfBook,
};
use hft_mev_searcher::bundle::{load_and_verify_shadow_bundle, VerifiedBundleMetadata};
use hft_mev_searcher::config::{
    bsc_default_pools, PoolConfig, SearchParams, DEFAULT_BINANCE_WS_URL, DEFAULT_BSC_HTTP_URL,
    DEFAULT_BSC_WS_URL,
};
use hft_mev_searcher::journal::{JournalError, SearchJournal};
use hft_mev_searcher::search::{evaluate_block, verify_crossed_tick_candidates, DecayTracker};
use hft_mev_searcher::RESEARCH_ONLY_SHADOW;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, RwLock};
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "monday-mev-searcher",
    about = "Read-only Shadow-mode Rust BSC CLMM & CEX-DEX MEV searcher (zero keys, zero tx broadcast)"
)]
struct Cli {
    /// BSC JSON-RPC HTTP endpoint used for pinned-block batch state calls and QuoterV2 checks.
    #[arg(long, env = "BSC_RPC_HTTP_URL", default_value = DEFAULT_BSC_HTTP_URL)]
    http_url: String,

    /// BSC JSON-RPC WebSocket endpoint used for `eth_subscribe("newHeads")`.
    #[arg(long, env = "BSC_RPC_WS_URL", default_value = DEFAULT_BSC_WS_URL)]
    ws_url: String,

    /// Binance Spot combined `bookTicker` WebSocket endpoint for CEX-DEX spread tracking.
    #[arg(long, env = "BINANCE_WS_URL", default_value = DEFAULT_BINANCE_WS_URL)]
    binance_ws_url: String,

    /// Output directory for atomic `status.json` rollup and append-only `candidates.jsonl`.
    #[arg(long, env = "MEV_SEARCHER_OUT", default_value = "./mev-searcher-out")]
    out: PathBuf,

    /// Simulated principal size in USD for every route evaluation.
    #[arg(long, default_value_t = 2_000.0)]
    principal_usd: f64,

    /// Minimum net profit in basis points required to emit a Shadow candidate.
    #[arg(long, default_value_t = 1.0)]
    min_net_bps: f64,

    /// Conservative CEX taker fee assumption in basis points.
    #[arg(long, default_value_t = 7.5)]
    cex_fee_bps: f64,

    /// Additional CEX slippage buffer in basis points.
    #[arg(long, default_value_t = 1.0)]
    cex_slippage_bps: f64,

    /// Maximum tolerated Binance quote age in milliseconds before fail-closed skip.
    #[arg(long, default_value_t = 5_000)]
    max_cex_age_ms: u64,

    /// HTTP & WebSocket RPC timeout in milliseconds.
    #[arg(long, default_value_t = 8_000)]
    rpc_timeout_ms: u64,

    /// Disable Stage 2 pinned-block `QuoterV2` verification for crossed-tick candidates.
    #[arg(long, default_value_t = false)]
    no_verify_crossed_ticks: bool,

    /// Optional bounded block count (useful for live smoke testing).
    #[arg(long)]
    max_blocks: Option<u64>,

    /// Optional signed MondayV3 shadow bundle JSON (`monday.mev_shadow_bundle.v1`).
    /// Must be paired with `--bundle-trusted-keys`; verified offline on startup and SIGHUP.
    #[arg(long, env = "MEV_SEARCHER_BUNDLE")]
    bundle: Option<PathBuf>,

    /// Path to JSON map of trusted Ed25519 verifying keys (`{ key_id: hex_pubkey }`).
    #[arg(long, env = "MEV_SEARCHER_TRUSTED_KEYS")]
    bundle_trusted_keys: Option<PathBuf>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI runtime boundary wall-clock for signed shadow bundle expiry verification"
)]
fn current_utc_now() -> DateTime<Utc> {
    Utc::now()
}

const MAX_GAS_PRICE_AGE: Duration = Duration::from_secs(60);

struct SearchRunner {
    feed: BscFeedClient,
    pools: Vec<PoolConfig>,
    pools_by_id: HashMap<String, PoolConfig>,
    cex_book: Arc<RwLock<HashMap<String, CexTopOfBook>>>,
    params: SearchParams,
    bundle_source: Option<(PathBuf, PathBuf)>,
    active_bundle_expires_at: Option<DateTime<Utc>>,
    bundle_reload_sequence: u64,
    last_processed_block: u64,
    gas_price_wei: u128,
    gas_price_updated_at: Instant,
    blocks_seen: u64,
    decay_tracker: DecayTracker,
    journal: SearchJournal,
}

impl SearchRunner {
    fn try_reload_signed_bundle(&mut self) -> Result<(), JournalError> {
        let Some((bundle_path, keys_path)) = self.bundle_source.as_ref() else {
            warn!("received SIGHUP reload signal but no --bundle is configured; ignoring");
            return Ok(());
        };
        match load_and_verify_shadow_bundle(bundle_path, keys_path, CHAIN_ID_BSC, current_utc_now())
        {
            Ok(signed) => {
                let next_seq = self.bundle_reload_sequence.saturating_add(1);
                let next_params = signed.apply_to_search_params(&self.params);
                let meta: VerifiedBundleMetadata =
                    signed.to_verified_metadata(now_epoch_ms(), next_seq);
                if let Err(err) = self.journal.record_bundle_activation(
                    self.last_processed_block,
                    meta.clone(),
                    next_params.clone(),
                ) {
                    error!(
                        error = %err,
                        "fatal journal persistence error while recording SIGHUP bundle activation; aborting session fail-closed"
                    );
                    return Err(err);
                }
                let params_changed = next_params != self.params;
                if params_changed {
                    self.decay_tracker.mark_configuration_changed();
                }
                self.bundle_reload_sequence = next_seq;
                self.active_bundle_expires_at = Some(signed.payload.expires_at_utc);
                self.params = next_params;
                info!(
                    mandate_id = %meta.mandate_id,
                    bundle_digest = %meta.bundle_digest,
                    key_id = %meta.key_id,
                    reload_sequence = meta.reload_sequence,
                    effective_after_block = self.last_processed_block,
                    principal_usd = self.params.principal_usd,
                    min_net_bps = self.params.min_net_bps,
                    "reloaded and verified signed MondayV3 shadow bundle on SIGHUP"
                );
            }
            Err(err) => {
                let msg = err.to_string();
                warn!(
                    error = %msg,
                    "SIGHUP bundle verification failed (fail-closed: keeping last verified parameters)"
                );
                self.journal.record_bundle_reload_error(msg);
            }
        }
        Ok(())
    }
    async fn process_block(&mut self, header: &EvmBlockHeader) -> Result<(), JournalError> {
        if let Some(expires_at) = self.active_bundle_expires_at {
            let now = current_utc_now();
            if now >= expires_at {
                let msg = format!(
                    "active signed shadow bundle expired at {}; pausing block evaluation fail-closed until SIGHUP reload",
                    expires_at.to_rfc3339()
                );
                warn!(block = header.number, %msg);
                self.journal.record_bundle_reload_error(msg);
                return Ok(());
            }
        }
        // Refresh live gas price across BOTH WebSocket and HTTP polling paths every 20 blocks
        // or whenever the cached gas quote has aged past MAX_GAS_PRICE_AGE.
        let gas_stale = self.gas_price_updated_at.elapsed() >= MAX_GAS_PRICE_AGE;
        if (self.blocks_seen > 0 && self.blocks_seen.is_multiple_of(20)) || gas_stale {
            match self.feed.fetch_gas_price_wei().await {
                Ok(fresh_gas) => {
                    self.gas_price_wei = fresh_gas;
                    self.gas_price_updated_at = Instant::now();
                }
                Err(err) => {
                    self.journal.record_rpc_error();
                    warn!(
                        block = header.number,
                        gas_age_ms = self.gas_price_updated_at.elapsed().as_millis() as u64,
                        error = %err,
                        "eth_gasPrice refresh error"
                    );
                    if self.gas_price_updated_at.elapsed() >= MAX_GAS_PRICE_AGE {
                        warn!(
                            block = header.number,
                            "skipping block evaluation because cached eth_gasPrice exceeded max age"
                        );
                        return Ok(());
                    }
                }
            }
        }
        self.blocks_seen = self.blocks_seen.saturating_add(1);

        let snapshot = match self
            .feed
            .fetch_block_snapshot(header, &self.pools, self.gas_price_wei)
            .await
        {
            Ok(snap) => snap,
            Err(err) => {
                self.journal.record_rpc_error();
                warn!(block = header.number, error = %err, "failed to fetch BSC block snapshot");
                return Ok(());
            }
        };

        let cex_snapshot = {
            let guard = self.cex_book.read().await;
            guard.clone()
        };
        let cex_symbols_live = cex_snapshot.len();

        let compute_started = Instant::now();
        let pre_eval = evaluate_block(&snapshot, &self.pools, &cex_snapshot, &self.params);
        let compute_us = compute_started
            .elapsed()
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;

        let final_eval = verify_crossed_tick_candidates(
            &self.feed,
            &snapshot,
            &self.pools_by_id,
            &cex_snapshot,
            &self.params,
            pre_eval,
        )
        .await;

        let settled = self.decay_tracker.update(
            &snapshot,
            &final_eval.candidates,
            &final_eval.evaluated_route_keys,
        );
        let active_decay = self.decay_tracker.active_snapshot();

        // Fail closed on any journal persistence error rather than silently advancing
        // status counters past unpersisted candidate/decay evidence.
        let rollup = match self.journal.record_block(
            &snapshot,
            &final_eval,
            &settled,
            active_decay,
            cex_symbols_live,
            compute_us,
        ) {
            Ok(rollup) => rollup,
            Err(err) => {
                error!(
                    block = snapshot.block_number,
                    error = %err,
                    "fatal journal persistence error; aborting session fail-closed"
                );
                return Err(err);
            }
        };
        self.last_processed_block = snapshot.block_number;

        if !final_eval.candidates.is_empty() || rollup.blocks_scanned % 20 == 1 {
            info!(
                block = snapshot.block_number,
                pools_live = snapshot.pools.len(),
                cex_live = cex_symbols_live,
                routes = final_eval.evaluated_routes,
                candidates = final_eval.candidates.len(),
                settled_decay = settled.len(),
                best_dex_bps = ?final_eval.best_dex_dex_net_bps,
                best_cex_bps = ?final_eval.best_cex_dex_net_bps,
                rpc_ms = snapshot.rpc_latency_ms,
                compute_us,
                "BSC block evaluated (shadow read-only)"
            );
        }
        Ok(())
    }
}

fn spawn_shutdown_signals(tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("received SIGINT shutdown signal");
                }
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!("received SIGTERM shutdown signal");
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            info!("received Ctrl-C shutdown signal");
        }
        let _ = tx.send(true);
    });
}

fn spawn_reload_signals(tx: tokio::sync::mpsc::Sender<()>) {
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sighup) = signal(SignalKind::hangup()) {
            while sighup.recv().await.is_some() {
                let _ = tx.try_send(());
            }
        }
    });
    #[cfg(not(unix))]
    let _ = tx;
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let profile = ChainFinalityProfile::bsc();
    profile.validate()?;

    let pools = bsc_default_pools();
    let pools_by_id: HashMap<String, PoolConfig> =
        pools.iter().map(|p| (p.id.clone(), p.clone())).collect();

    let mut params = SearchParams {
        chain_id: CHAIN_ID_BSC,
        principal_usd: cli.principal_usd,
        min_net_bps: cli.min_net_bps,
        cex_fee_bps: cli.cex_fee_bps,
        cex_slippage_bps: cli.cex_slippage_bps,
        max_cex_age_ms: cli.max_cex_age_ms,
        verify_crossed_ticks: !cli.no_verify_crossed_ticks,
        ..SearchParams::default()
    };

    let (bundle_source, initial_verified_bundle, initial_expires_at, initial_reload_seq) =
        match (&cli.bundle, &cli.bundle_trusted_keys) {
            (Some(bundle_path), Some(keys_path)) => {
                let signed = load_and_verify_shadow_bundle(
                    bundle_path,
                    keys_path,
                    CHAIN_ID_BSC,
                    current_utc_now(),
                )?;
                params = signed.apply_to_search_params(&params);
                let expires_at = signed.payload.expires_at_utc;
                let meta = signed.to_verified_metadata(now_epoch_ms(), 1);
                info!(
                    mandate_id = %meta.mandate_id,
                    program_id = %meta.program_id,
                    bundle_digest = %meta.bundle_digest,
                    config_digest = %meta.config_digest,
                    key_id = %meta.key_id,
                    principal_usd = params.principal_usd,
                    min_net_bps = params.min_net_bps,
                    "verified signed MondayV3 shadow bundle at startup"
                );
                (
                    Some((bundle_path.clone(), keys_path.clone())),
                    Some(meta),
                    Some(expires_at),
                    1_u64,
                )
            }
            (None, None) => (None, None, None, 0_u64),
            _ => {
                return Err(
                    "both --bundle and --bundle-trusted-keys must be provided together".into(),
                );
            }
        };

    let feed = BscFeedClient::new(
        cli.http_url.clone(),
        Some(cli.ws_url.clone()),
        cli.rpc_timeout_ms,
    )?;
    let verified_chain_id = feed.verify_chain_id(CHAIN_ID_BSC).await?;
    // Fail closed at startup if live eth_gasPrice cannot be fetched (never substitute a fixture).
    let gas_price_wei = feed.fetch_gas_price_wei().await?;

    let started_at_ms = now_epoch_ms();
    let session_id = format!("bsc-mev-{started_at_ms}");
    let mut journal = SearchJournal::open(
        &cli.out,
        session_id.clone(),
        started_at_ms,
        pools.len(),
        params.clone(),
    )?;
    if let Some(meta) = initial_verified_bundle {
        journal.record_bundle_activation(0, meta, params.clone())?;
    }

    info!(
        session_id = %session_id,
        chain_id = verified_chain_id,
        profile = %profile.name,
        slot_ms = profile.slot_duration_ms,
        pools = pools.len(),
        gas_price_wei,
        principal_usd = params.principal_usd,
        min_net_bps = params.min_net_bps,
        verify_crossed_ticks = params.verify_crossed_ticks,
        research_only = RESEARCH_ONLY_SHADOW,
        executable = false,
        out = %cli.out.display(),
        "starting monday-mev-searcher (BSC Shadow read-only)"
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cex_book: Arc<RwLock<HashMap<String, CexTopOfBook>>> =
        Arc::new(RwLock::new(HashMap::new()));
    let binance_handle = spawn_binance_book_ticker(
        cli.binance_ws_url.clone(),
        Arc::clone(&cex_book),
        shutdown_rx,
    );
    spawn_shutdown_signals(shutdown_tx.clone());
    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel::<()>(4);
    spawn_reload_signals(reload_tx);

    // Brief warm-up so Binance WS delivers initial bookTicker frames before block 1.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let mut runner = SearchRunner {
        feed,
        pools,
        pools_by_id,
        cex_book,
        params,
        bundle_source,
        active_bundle_expires_at: initial_expires_at,
        bundle_reload_sequence: initial_reload_seq,
        last_processed_block: 0,
        gas_price_wei,
        gas_price_updated_at: Instant::now(),
        blocks_seen: 0,
        decay_tracker: DecayTracker::new(),
        journal,
    };

    let mut processed_blocks: u64 = 0;
    let mut last_block: Option<(u64, alloy_primitives::B256)> = None;
    let mut ws_backoff_ms: u64 = 1_000;
    let ws_head_idle_timeout =
        Duration::from_millis(cli.rpc_timeout_ms.saturating_mul(4).max(10_000));
    let mut shutdown_watch = shutdown_tx.subscribe();

    'outer: loop {
        while reload_rx.try_recv().is_ok() {
            if let Err(err) = runner.try_reload_signed_bundle() {
                let _ = shutdown_tx.send(true);
                return Err(err.into());
            }
        }
        if *shutdown_watch.borrow() {
            break;
        }
        if cli.max_blocks.is_some_and(|max| processed_blocks >= max) {
            break;
        }

        match runner.feed.subscribe_new_heads(64).await {
            Ok((mut rx, ws_handle)) => {
                info!(
                    ws_url = %cli.ws_url,
                    idle_timeout_ms = ws_head_idle_timeout.as_millis() as u64,
                    "subscribed to BSC newHeads WebSocket"
                );
                let mut received_any_head = false;
                let should_poll_http_fallback: bool;
                loop {
                    tokio::select! {
                        _ = shutdown_watch.changed() => {
                            if *shutdown_watch.borrow() {
                                ws_handle.abort();
                                break 'outer;
                            }
                        }
                        Some(()) = reload_rx.recv() => {
                            if let Err(err) = runner.try_reload_signed_bundle() {
                                ws_handle.abort();
                                let _ = shutdown_tx.send(true);
                                return Err(err.into());
                            }
                        }
                        recv_res = tokio::time::timeout(ws_head_idle_timeout, rx.recv()) => {
                            let Some(mut header) = (match recv_res {
                                Ok(maybe_head) => maybe_head,
                                Err(_) => {
                                    runner.journal.record_rpc_error();
                                    warn!(
                                        idle_timeout_ms = ws_head_idle_timeout.as_millis() as u64,
                                        "BSC newHeads WS idle timeout elapsed; aborting subscription and falling back to HTTP poll"
                                    );
                                    ws_handle.abort();
                                    should_poll_http_fallback = true;
                                    break;
                                }
                            }) else {
                                warn!("BSC newHeads WS channel closed; falling back to HTTP poll before reconnect");
                                ws_handle.abort();
                                should_poll_http_fallback = !received_any_head;
                                break;
                            };
                            received_any_head = true;
                            ws_backoff_ms = 1_000;
                            while let Ok(newer) = rx.try_recv() {
                                if newer.number >= header.number {
                                    header = newer;
                                }
                            }
                            if let Some((prev_num, prev_hash)) = last_block {
                                if header.number < prev_num
                                    || (header.number == prev_num && header.hash == prev_hash)
                                {
                                    continue;
                                }
                            }
                            last_block = Some((header.number, header.hash));

                            if let Err(err) = runner.process_block(&header).await {
                                ws_handle.abort();
                                let _ = shutdown_tx.send(true);
                                return Err(err.into());
                            }
                            processed_blocks += 1;
                            if cli.max_blocks.is_some_and(|max| processed_blocks >= max) {
                                ws_handle.abort();
                                break 'outer;
                            }
                        }
                    }
                }
                if should_poll_http_fallback {
                    if let Ok(Some(header)) = runner.feed.latest_header().await {
                        let is_stale_or_dup = last_block.is_some_and(|(prev_num, prev_hash)| {
                            header.number < prev_num
                                || (header.number == prev_num && header.hash == prev_hash)
                        });
                        if !is_stale_or_dup {
                            last_block = Some((header.number, header.hash));
                            if let Err(err) = runner.process_block(&header).await {
                                let _ = shutdown_tx.send(true);
                                return Err(err.into());
                            }
                            processed_blocks += 1;
                            if cli.max_blocks.is_some_and(|max| processed_blocks >= max) {
                                break 'outer;
                            }
                        }
                    }
                    tokio::select! {
                        _ = shutdown_watch.changed() => {
                            if *shutdown_watch.borrow() {
                                break 'outer;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(ws_backoff_ms)) => {}
                    }
                    ws_backoff_ms = (ws_backoff_ms.saturating_mul(2)).min(10_000);
                }
            }
            Err(err) => {
                runner.journal.record_rpc_error();
                warn!(
                    error = %err,
                    ws_backoff_ms,
                    "BSC newHeads WS subscribe failed; falling back to single HTTP latest poll"
                );
                if let Ok(Some(header)) = runner.feed.latest_header().await {
                    let is_stale_or_dup = last_block.is_some_and(|(prev_num, prev_hash)| {
                        header.number < prev_num
                            || (header.number == prev_num && header.hash == prev_hash)
                    });
                    if !is_stale_or_dup {
                        last_block = Some((header.number, header.hash));
                        if let Err(err) = runner.process_block(&header).await {
                            let _ = shutdown_tx.send(true);
                            return Err(err.into());
                        }
                        processed_blocks += 1;
                        if cli.max_blocks.is_some_and(|max| processed_blocks >= max) {
                            break 'outer;
                        }
                    }
                }
                tokio::select! {
                    _ = shutdown_watch.changed() => {
                        if *shutdown_watch.borrow() {
                            break 'outer;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(ws_backoff_ms)) => {}
                }
                ws_backoff_ms = (ws_backoff_ms.saturating_mul(2)).min(10_000);
            }
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), binance_handle).await;
    info!(processed_blocks, "monday-mev-searcher stopped cleanly");
    Ok(())
}
