use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Args, Parser, Subcommand};
use hft_collector::nba_cross_market::{
    foundry_v3::{
        build_monday_v3_batches, push_projection_to_foundry, FoundryPushReceipt,
        FoundryTargetConfig, ProjectionBuildInput, DEFAULT_MAX_STALE_MS,
    },
    ledger::{
        load_replayed_shadow_ledger, persist_acquisition_failure_cancel,
        persist_scan_frame_and_ledger,
    },
    market_data::NbaMarketDataClient,
    model::{evaluate_aligned_game, AlignedGameInput, GameScanReport},
    spec::{sha256_hex, NbaCrossMarketSpec},
};
use hft_collector::polymarket_live_recorder::install_tls_crypto_provider;
use hft_fs_safety::{write_json_atomic, WritePolicy};
use serde::Serialize;

const BUILD_SOURCE_REVISION: &str = match option_env!("MONDAY_SOURCE_REVISION") {
    Some(value) => value,
    None => "unbound-source-revision",
};

#[derive(Debug, Parser)]
#[command(
    name = "polymarket-nba-cross-market",
    version = BUILD_SOURCE_REVISION,
    about = "Read-only Polymarket x Kalshi x Vig-Free Sportsbook NBA Weak-Signal L2 Shadow Scanner & MondayV3 3.5.9 Pusher"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a single read-only cross-market NBA scan and optionally push to MondayV3 3.5.9.
    Scan(ScanArgs),
    /// Run periodic read-only cross-market NBA scans until SIGINT/SIGTERM or `--max-cycles`.
    Daemon(DaemonArgs),
}

#[derive(Debug, Clone, Args)]
struct ScanArgs {
    /// Target NBA slate date (`YYYY-MM-DD`); defaults to current UTC date.
    #[arg(long)]
    date: Option<String>,

    /// Directory for append-only `snapshots.jsonl` and atomic `shadow_ledger.json`.
    #[arg(long)]
    state_dir: PathBuf,

    /// Push the projected 15-batch graph and native TimeSeries directly to MDN Foundry `MondayV3 3.5.9`.
    #[arg(long)]
    push_foundry: bool,

    /// MDN Foundry base URL (HTTPS or loopback HTTP).
    #[arg(long, default_value = "http://127.0.0.1:4780")]
    foundry_url: String,

    /// File containing the Foundry operator bearer token (never passed on CLI command line).
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// Foundry RLS organization ID.
    #[arg(long, default_value = "monday")]
    org: String,

    /// Foundry Ontology ID.
    #[arg(long, default_value = "MondayV3")]
    ontology: String,

    /// Optional JSON receipt output path.
    #[arg(long)]
    output_json: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
struct DaemonArgs {
    #[command(flatten)]
    scan: ScanArgs,

    /// Seconds between consecutive cross-market scans.
    #[arg(long, default_value_t = 120)]
    interval_secs: u64,

    /// Optional bounded cycle count (`0` = run until SIGINT/SIGTERM).
    #[arg(long, default_value_t = 0)]
    max_cycles: usize,
}

#[derive(Debug, Serialize)]
struct CliRunSummary {
    producer: &'static str,
    source_revision: &'static str,
    date_iso: String,
    captured_utc_ms: i64,
    frame_sha256: String,
    frame_count: usize,
    game_count: usize,
    actionable_signals: usize,
    open_maker_quotes: usize,
    filled_positions: usize,
    foundry_push: Option<FoundryPushReceipt>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI acquisition boundary injects UTC wall-clock timestamp into pure scanner and Foundry projector"
)]
fn boundary_utc_now() -> (i64, String) {
    let now = Utc::now();
    (now.timestamp_millis(), now.format("%Y-%m-%d").to_string())
}

fn validate_date_iso(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() != 3
        || parts[0].len() != 4
        || parts[1].len() != 2
        || parts[2].len() != 2
        || !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("Invalid --date '{raw}': expected YYYY-MM-DD");
    }
    Ok(trimmed.to_owned())
}

fn is_verified_hex_revision(rev: &str) -> bool {
    let trimmed = rev.trim();
    (trimmed.len() == 40 || trimmed.len() == 64)
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_verified_code_digest(
    source_revision: Option<&str>,
    require_bound_source: bool,
    exe_path: &Path,
) -> Result<String> {
    if let Some(rev) = source_revision.map(str::trim).filter(|r| is_verified_hex_revision(r)) {
        let low = rev.to_ascii_lowercase();
        return if low.len() == 64 {
            Ok(low)
        } else {
            Ok(sha256_hex(format!("git:{low}").as_bytes()))
        };
    }
    if require_bound_source {
        bail!(
            "Refusing --push-foundry from an unbound build (MONDAY_SOURCE_REVISION='{}'); compile with MONDAY_SOURCE_REVISION=<40-char-git-sha>",
            source_revision.unwrap_or("unbound-source-revision")
        );
    }
    let exe_bytes = fs::read(exe_path)
        .with_context(|| format!("failed reading binary artifact {}", exe_path.display()))?;
    Ok(sha256_hex(&exe_bytes))
}

async fn execute_single_scan(
    client: &NbaMarketDataClient,
    spec: &NbaCrossMarketSpec,
    args: &ScanArgs,
) -> Result<CliRunSummary> {
    let exe_path = std::env::current_exe().context("failed resolving current_exe path")?;
    let code_digest = resolve_verified_code_digest(
        option_env!("MONDAY_SOURCE_REVISION"),
        args.push_foundry,
        &exe_path,
    )?;

    let date_iso = match &args.date {
        Some(d) => validate_date_iso(d)?,
        None => boundary_utc_now().1,
    };

    let (poly_games, kalshi_by_pair, espn_ctx) = match client.fetch_all_for_date(&date_iso).await {
        Ok(fetched) => fetched,
        Err(fetch_err) => {
            let (failure_utc_ms, _) = boundary_utc_now();
            persist_acquisition_failure_cancel(
                &args.state_dir,
                &date_iso,
                spec,
                &format!("{fetch_err:#}"),
                failure_utc_ms,
            )
            .with_context(|| {
                format!(
                    "acquisition failed ({fetch_err:#}) and fail-closed quote cancellation persistence also failed"
                )
            })?;
            return Err(fetch_err);
        }
    };
    let (captured_utc_ms, _) = boundary_utc_now();
    let current_ledger = load_replayed_shadow_ledger(&args.state_dir)?;

    let mut reports = Vec::with_capacity(poly_games.len());
    for pg in &poly_games {
        let pair = (pg.away_team.clone(), pg.home_team.clone());
        let kg = kalshi_by_pair.get(&pair);
        let eg = espn_ctx.games_by_pair.get(&pair);
        let away_out = espn_ctx.verified_out_count(&pg.away_team);
        let home_out = espn_ctx.verified_out_count(&pg.home_team);
        let away_key = format!("{}:{}", pg.slug, pg.away_team);
        let home_key = format!("{}:{}", pg.slug, pg.home_team);
        reports.push(evaluate_aligned_game(
            &AlignedGameInput {
                poly: pg,
                kalshi: kg,
                espn: eg,
                away_out_count: away_out,
                home_out_count: home_out,
                existing_filled_game_usd: current_ledger.game_filled_usd(&pg.slug),
                existing_away_filled_usd: current_ledger.quote_filled_usd(&away_key),
                existing_home_filled_usd: current_ledger.quote_filled_usd(&home_key),
                existing_away_open_usd: current_ledger.quote_open_usd(&pg.slug, &pg.away_team),
                existing_home_open_usd: current_ledger.quote_open_usd(&pg.slug, &pg.home_team),
                now_utc_ms: captured_utc_ms,
            },
            spec,
        ));
    }

    print_scan_table(&date_iso, &reports);

    let (frame, ledger, frame_count) = persist_scan_frame_and_ledger(
        &args.state_dir,
        &date_iso,
        spec,
        reports,
        captured_utc_ms,
    )?;

    let (projection_now_ms, _) = boundary_utc_now();
    let built = build_monday_v3_batches(&ProjectionBuildInput {
        frame: &frame,
        ledger: &ledger,
        frame_count,
        code_digest: &code_digest,
        now_utc_ms: projection_now_ms.max(captured_utc_ms),
        max_stale_ms: DEFAULT_MAX_STALE_MS,
    })?;

    println!(
        "Summary: {} aligned Polymarket games | {} cost-matched Shadow signals | frame_sha256={} | open_makers={} | filled={}",
        built.game_count,
        built.actionable_signals,
        &frame.frame_sha256[0..16],
        built.open_makers_count,
        built.filled_count,
    );

    let foundry_push = if args.push_foundry {
        let token_path = args.token_file.as_ref().ok_or_else(|| {
            anyhow::anyhow!("--push-foundry requires --token-file <path>")
        })?;
        let token = fs::read_to_string(token_path)
            .with_context(|| format!("failed reading --token-file {}", token_path.display()))?;
        let target = FoundryTargetConfig {
            foundry_url: args.foundry_url.clone(),
            bearer_token: token.trim().to_owned(),
            organization: args.org.clone(),
            ontology: args.ontology.clone(),
        };
        let receipt = push_projection_to_foundry(&target, &built).await?;
        println!(
            "Foundry MondayV3 push ok: batches={} timeseries={} relate_chunks={}",
            receipt.submitted_batches.len(),
            receipt.time_series_ingested,
            receipt.relate_chunks_applied,
        );
        Some(receipt)
    } else {
        None
    };

    let summary = CliRunSummary {
        producer: "polymarket-nba-cross-market",
        source_revision: BUILD_SOURCE_REVISION,
        date_iso,
        captured_utc_ms,
        frame_sha256: frame.frame_sha256,
        frame_count,
        game_count: built.game_count,
        actionable_signals: built.actionable_signals,
        open_maker_quotes: built.open_makers_count,
        filled_positions: built.filled_count,
        foundry_push,
    };

    if let Some(out_path) = &args.output_json {
        write_json_atomic(out_path, &summary, WritePolicy::default())
            .with_context(|| format!("failed writing --output-json {}", out_path.display()))?;
    }

    Ok(summary)
}

fn print_scan_table(date_iso: &str, games: &[GameScanReport]) {
    println!(
        "Monday Rust NBA Cross-Market Scan | Date={date_iso} | Games={}",
        games.len()
    );
    println!(
        "{:<9} | {:<4} | {:<11} | {:<14} | {:<6} | {:<6} | {:<6} | {:<5} | {:<7} | {:<7} | {:<7} | Action",
        "Matchup",
        "Side",
        "PolyBid/Ask",
        "Depth3($B/$A)",
        "Kalshi",
        "Bookie",
        "BPI",
        "Out",
        "L2Fair",
        "NetTkr",
        "NetMkr"
    );
    for g in games {
        let matchup = format!("{}@{}", g.away_team, g.home_team);
        let fmt_cnt = |c: Option<u32>| c.map_or_else(|| "?".to_owned(), |n| n.to_string());
        let out_pair = format!("{}/{}", fmt_cnt(g.away_out_count), fmt_cnt(g.home_out_count));
        for side in [&g.away_report, &g.home_report] {
            let ba = match (side.poly_best_bid, side.poly_best_ask) {
                (Some(b), Some(a)) => format!("{b:.2}/{a:.2}"),
                _ => "  -/-  ".to_owned(),
            };
            let depth = format!(
                "{:>6.0}/{:<7.0}",
                side.poly_top3_bid_usd, side.poly_top3_ask_usd
            );
            let fmt_opt = |v: Option<f64>| {
                v.map_or_else(|| "  -   ".to_owned(), |x| format!("{x:.4}"))
            };
            let fmt_edge = |v: Option<f64>| {
                v.map_or_else(|| "   -   ".to_owned(), |x| format!("{x:+.4}"))
            };
            let action_str = if side.recommended_usd > 0.0 {
                format!("{} (${:.0})", side.action.as_str(), side.recommended_usd)
            } else {
                side.action.as_str().to_owned()
            };
            println!(
                "{matchup:<9} | {:<4} | {ba:<11} | {depth:<14} | {:<6} | {:<6} | {:<6} | {out_pair:<5} | {:<7} | {:<7} | {:<7} | {action_str}",
                side.team,
                fmt_opt(side.kalshi_mid),
                fmt_opt(side.sportsbook_prob),
                fmt_opt(side.bpi_prob),
                fmt_opt(side.fair_prob_l2),
                fmt_edge(side.net_taker_edge),
                fmt_edge(side.net_maker_edge),
            );
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    install_tls_crypto_provider();

    let spec = NbaCrossMarketSpec::default();
    if let Err(err) = spec.validate() {
        eprintln!("Invalid NbaCrossMarketSpec: {err:#}");
        std::process::exit(1);
    }

    let client = match NbaMarketDataClient::new() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Failed to initialize NbaMarketDataClient: {err:#}");
            std::process::exit(1);
        }
    };

    match cli.command {
        Command::Scan(args) => {
            if let Err(err) = execute_single_scan(&client, &spec, &args).await {
                eprintln!("polymarket-nba-cross-market scan failed: {err:#}");
                std::process::exit(1);
            }
        }
        Command::Daemon(daemon_args) => {
            let interval = Duration::from_secs(daemon_args.interval_secs.max(15));
            let mut cycle = 0usize;
            loop {
                cycle += 1;
                if let Err(err) = execute_single_scan(&client, &spec, &daemon_args.scan).await {
                    eprintln!("daemon cycle {cycle} error: {err:#}");
                }
                if daemon_args.max_cycles > 0 && cycle >= daemon_args.max_cycles {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = tokio::signal::ctrl_c() => {
                        eprintln!("Received shutdown signal; exiting cleanly.");
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_verified_code_digest, validate_date_iso, Cli, Command};
    use clap::Parser;
    use std::path::PathBuf;
    use tempfile::NamedTempFile;

    #[test]
    fn parses_scan_and_daemon_subcommands_and_enforces_bound_code_digest() {
        let cli = Cli::try_parse_from([
            "polymarket-nba-cross-market",
            "scan",
            "--date",
            "2026-12-23",
            "--state-dir",
            "/tmp/nba-rust-shadow",
            "--push-foundry",
            "--token-file",
            "/tmp/operator.tok",
        ])
        .expect("valid scan args");
        match cli.command {
            Command::Scan(args) => {
                assert_eq!(args.date.as_deref(), Some("2026-12-23"));
                assert_eq!(args.state_dir, PathBuf::from("/tmp/nba-rust-shadow"));
                assert!(args.push_foundry);
            }
            Command::Daemon(_) => panic!("expected Scan"),
        }

        assert!(validate_date_iso("2026-12-23").is_ok());
        assert!(validate_date_iso("2026/12/23").is_err());

        let dummy_bin = NamedTempFile::new().expect("temp exe");
        std::fs::write(dummy_bin.path(), b"compiled-binary-bytes").expect("write dummy exe");
        assert!(
            resolve_verified_code_digest(None, true, dummy_bin.path()).is_err(),
            "unbound build must be rejected for --push-foundry"
        );
        assert!(
            resolve_verified_code_digest(Some("unbound-source-revision"), true, dummy_bin.path())
                .is_err()
        );
        let bound = resolve_verified_code_digest(
            Some("3e8184241887a86438264f7b0a10e07674364f2b"),
            true,
            dummy_bin.path(),
        )
        .expect("40-char git SHA allowed");
        assert_eq!(bound.len(), 64);

        let artifact_digest = resolve_verified_code_digest(None, false, dummy_bin.path())
            .expect("local non-publish scan hashes binary artifact");
        assert_eq!(artifact_digest.len(), 64);
        assert_ne!(artifact_digest, bound);
    }
}
