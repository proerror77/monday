//! `monday-mev-searcher`: strictly read-only Shadow-mode Rust BSC (`eip155:56`) CLMM &
//! CEX-DEX MEV searcher binary.

#![forbid(unsafe_code)]

use clap::Parser;
use hft_evm_chain_feed::{ChainFinalityProfile, EvmBlockHeader, CHAIN_ID_BSC};
use hft_mev_searcher::bsc_feed::{
    now_epoch_ms, spawn_binance_book_ticker, BscFeedClient, CexTopOfBook,
};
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
}

const MAX_GAS_PRICE_AGE: Duration = Duration::from_secs(60);

struct SearchRunner {
    feed: BscFeedClient,
    pools: Vec<PoolConfig>,
    pools_by_id: HashMap<String, PoolConfig>,
    cex_book: Arc<RwLock<HashMap<String, CexTopOfBook>>>,
    params: SearchParams,
    gas_price_wei: u128,
    gas_price_updated_at: Instant,
    blocks_seen: u64,
    decay_tracker: DecayTracker,
    journal: SearchJournal,
}

impl SearchRunner {
    async fn process_block(&mut self, header: &EvmBlockHeader) -> Result<(), JournalError> {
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

    let params = SearchParams {
        chain_id: CHAIN_ID_BSC,
        principal_usd: cli.principal_usd,
        min_net_bps: cli.min_net_bps,
        cex_fee_bps: cli.cex_fee_bps,
        cex_slippage_bps: cli.cex_slippage_bps,
        max_cex_age_ms: cli.max_cex_age_ms,
        verify_crossed_ticks: !cli.no_verify_crossed_ticks,
        ..SearchParams::default()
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
    let journal = SearchJournal::open(
        &cli.out,
        session_id.clone(),
        started_at_ms,
        pools.len(),
        params.clone(),
    )?;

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

    // Brief warm-up so Binance WS delivers initial bookTicker frames before block 1.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let mut runner = SearchRunner {
        feed,
        pools,
        pools_by_id,
        cex_book,
        params,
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
