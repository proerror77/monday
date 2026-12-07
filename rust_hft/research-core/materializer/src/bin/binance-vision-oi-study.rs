use anyhow::{Context, Result};
use chrono::NaiveDate;
use clap::{Parser, Subcommand};
use hft_research_materializer::binance_vision_oi_study::{
    collect_cross_sectional_dataset, evaluate_cross_sectional_study,
    evaluate_refined_substrategies, warn_if_empty_arms, CollectConfig, CollectionManifest,
    RefinementStudyReport, StudyEvaluationReport,
};
use hft_research_materializer::oi_vol_sequence_study::{
    export_causal_sequence_shards, verify_frozen_bundle_on_sealed_holdout, SealedVerificationReport,
};
use std::fs;
use std::path::PathBuf;
use tracing::info;

#[derive(Debug, Parser)]
#[command(
    name = "binance-vision-oi-study",
    about = "Collect SHA-256 verified Binance Vision 5m OI/Spot/Perp archives and evaluate fast-trend EV"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Discover point-in-time liquid altcoins and download SHA-256 verified archives
    Collect {
        #[arg(long)]
        cache_dir: PathBuf,
        #[arg(long, default_value = "2026-09-23")]
        warmup_start: String,
        #[arg(long, default_value = "2026-10-01")]
        eval_start: String,
        #[arg(long, default_value = "2026-11-30")]
        eval_end: String,
        #[arg(long, default_value_t = 14)]
        min_listing_age_days: i64,
        #[arg(long, default_value_t = 25_000_000.0)]
        min_anchor_quote_volume: f64,
        #[arg(long, default_value_t = 40)]
        max_symbols: usize,
        #[arg(long, default_value_t = 24)]
        concurrency: usize,
    },
    /// Run deterministic event-study evaluation on cached verified archives
    Evaluate {
        #[arg(long)]
        cache_dir: PathBuf,
        #[arg(long)]
        report_out: PathBuf,
    },
    /// Run strict Dev -> OOS refinement & position-sizing verification on cached archives
    Refine {
        #[arg(long)]
        cache_dir: PathBuf,
        #[arg(long)]
        report_out: PathBuf,
        /// Optional Dev/OOS split date (`YYYY-MM-DD`); defaults to calendar midpoint of manifest window
        #[arg(long)]
        split_date: Option<String>,
    },
    /// Collect and immediately evaluate in one pass
    Run {
        #[arg(long)]
        cache_dir: PathBuf,
        #[arg(long)]
        report_out: PathBuf,
        #[arg(long, default_value = "2026-09-23")]
        warmup_start: String,
        #[arg(long, default_value = "2026-10-01")]
        eval_start: String,
        #[arg(long, default_value = "2026-11-30")]
        eval_end: String,
        #[arg(long, default_value_t = 14)]
        min_listing_age_days: i64,
        #[arg(long, default_value_t = 25_000_000.0)]
        min_anchor_quote_volume: f64,
        #[arg(long, default_value_t = 40)]
        max_symbols: usize,
        #[arg(long, default_value_t = 24)]
        concurrency: usize,
    },
    /// Export causal [64, 22] OI×Volatility sequence shards with strict Sealed Holdout isolation
    ExportSeq {
        #[arg(long)]
        cache_dir: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long, default_value = "2026-11-01")]
        holdout_split_date: String,
    },
    /// Verify frozen sequence model bundle (PyTorch parity + untouched local Sealed Holdout replay)
    VerifySeq {
        #[arg(long)]
        seq_dir: PathBuf,
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        report_out: PathBuf,
    },
}

fn print_summary_tables(report: &StudyEvaluationReport) {
    let mp = &report.measurement_pitfalls;
    println!("\n=== 1. 口径陷阱实证检验 (Measurement Pitfalls) ===");
    println!(
        "评估区间: {} .. {} (中点切分: {}) | 币种数: {} | 对齐 5m 样本数: {}",
        report.eval_start_date,
        report.eval_end_date,
        report.split_midpoint_date,
        report.symbols_evaluated,
        report.total_aligned_eval_bars
    );
    println!(
        "美元 OI 幻觉率: 当 15m 美元名义 OI 涨幅 >= +1% 时 ({} 次), 有 {:.2}% ({} 次) 币本位张数实际未增甚至在减少!",
        mp.usd_oi_up_over_1pct_bars,
        mp.fake_usd_oi_expansion_ratio * 100.0,
        mp.usd_oi_up_1pct_while_coin_oi_nonpositive_bars
    );
    println!(
        "固定阈值 vs 自标准化 Z-Score: 高流动性前10币 |ΔOI_1h|>=3% 触发率 {:.2}% vs 尾部10币 {:.2}% | 改用 |Z_OI_1h|>=2.0 后分别为 {:.2}% vs {:.2}%",
        mp.top10_liquidity_fixed_3pct_1h_oi_rate * 100.0,
        mp.bottom10_liquidity_fixed_3pct_1h_oi_rate * 100.0,
        mp.top10_liquidity_z2_1h_oi_rate * 100.0,
        mp.bottom10_liquidity_z2_1h_oi_rate * 100.0,
    );

    println!("\n=== 2. 波动率筛选检验 (4h/1h/15m/10m 累积 OI 能否找出大波动?) ===");
    println!(
        "{:<26} {:>8} {:>12} {:>12} {:>12} {:>12}",
        "Regime", "Events", "Mean1hRng", "P90_1hRng", "Mean4hRng", "P90_4hRng"
    );
    for v in &report.volatility_regimes {
        println!(
            "{:<26} {:>8} {:>10.1}bp {:>10.1}bp {:>10.1}bp {:>10.1}bp",
            v.regime_name,
            v.events,
            v.mean_1h_range_bps,
            v.p90_1h_range_bps,
            v.mean_4h_range_bps,
            v.p90_4h_range_bps
        );
    }

    println!("\n=== 3. 快速趋势方向期望值 (1h 固定持有期 & 20bps 双边成本基准) ===");
    println!(
        "{:<28} {:>6} {:>7} {:>9} {:>9} {:>8} {:>9} {:>9} {:>9}",
        "Arm", "N", "Win20%", "MFE_1h", "MAE_1h", "MFE/MAE", "EV_20bp", "Oct_EV", "Nov_EV"
    );
    for arm in &report.directional_arms {
        let h1 = &arm.horizons[2];
        println!(
            "{:<28} {:>6} {:>6.1}% {:>7.1}bp {:>7.1}bp {:>8.2} {:>+7.1}bp {:>+7.1}bp {:>+7.1}bp",
            arm.arm_id,
            arm.total_events,
            h1.net_win_rate_20bps * 100.0,
            h1.mean_mfe_bps,
            h1.mean_mae_bps,
            h1.mfe_mae_ratio,
            h1.ev_net_20bps,
            arm.period1_ev_1h_net_20bps,
            arm.period2_ev_1h_net_20bps,
        );
    }

    println!(
        "\n=== 4. 动态风控出场对比 (Triple-Barrier 2h vs +10m OI 衰减锁利, 扣除 20bps 后) ==="
    );
    println!(
        "{:<28} {:<14} {:>6} {:>7} {:>8} {:>8} {:>8} {:>9} {:>7}",
        "Arm", "ExitRule", "N", "Win20%", "AvgWin", "AvgLoss", "R:R", "EV_20bp", "HoldMin"
    );
    for arm in &report.directional_arms {
        for (tag, m) in [
            ("TB_2h_Fixed", &arm.triple_barrier_2h),
            ("TB+10mOIDecay", &arm.triple_barrier_plus_oi_decay),
        ] {
            println!(
                "{:<28} {:<14} {:>6} {:>6.1}% {:>6.1}bp {:>6.1}bp {:>8.2} {:>+7.1}bp {:>6.1}m",
                arm.arm_id,
                tag,
                m.events,
                m.win_rate_20bps * 100.0,
                m.avg_win_bps_20bps,
                m.avg_loss_bps_20bps,
                m.payoff_ratio_20bps,
                m.ev_net_20bps,
                m.mean_hold_minutes,
            );
        }
    }
}

fn print_refinement_tables(report: &RefinementStudyReport) {
    println!(
        "\n=== 子方向 A: 15m/30m 限价挂单快进快出 (开发集 {} -> 样本外 {}) ===",
        report.dev_window, report.oos_window
    );
    println!(
        "开发集最优配置 (11月样本外盲测锁定): {}",
        report.selected_maker_fast_config_id
    );
    println!(
        "{:<50} {:>5} {:>6} {:>6} {:>9} {:>6} {:>6} {:>9} {:>9}",
        "Config", "Cost", "DevF", "Fill%", "Dev_EV", "OosF", "OosW%", "Oos_EV", "Oos+4bp"
    );
    for row in &report.maker_fast_grid {
        let mark = if row.config_id == report.selected_maker_fast_config_id {
            "*"
        } else {
            " "
        };
        println!(
            "{}{:<49} {:>3.0}bp {:>6} {:>5.1}% {:>+7.1}bp {:>6} {:>5.1}% {:>+7.1}bp {:>+7.1}bp",
            mark,
            row.config_id,
            row.assumed_cost_bps,
            row.dev_fills,
            row.dev_fill_rate * 100.0,
            row.dev_ev_net_bps,
            row.oos_fills,
            row.oos_win_rate * 100.0,
            row.oos_ev_net_bps,
            row.oos_ev_conservative_plus4bps,
        );
    }

    println!("\n=== 子方向 B: 向下破位 + OI 骤降空头清算瀑布 (统一扣 20bps 市价成本) ===");
    println!(
        "开发集最优配置 (11月样本外盲测锁定): {}",
        report.selected_short_cascade_config_id
    );
    println!(
        "{:<48} {:>6} {:>6} {:>6} {:>9} {:>6} {:>6} {:>6} {:>9} {:>7}",
        "Config",
        "DevN",
        "DevPF",
        "DevW%",
        "Dev_EV20",
        "OosN",
        "OosPF",
        "OosW%",
        "Oos_EV20",
        "SL_Avg"
    );
    for row in &report.short_cascade_grid {
        let mark = if row.config_id == report.selected_short_cascade_config_id {
            "*"
        } else {
            " "
        };
        println!(
            "{}{:<47} {:>6} {:>6.2} {:>5.1}% {:>+7.1}bp {:>6} {:>6.2} {:>5.1}% {:>+7.1}bp {:>5.0}bp",
            mark,
            row.config_id,
            row.dev_events,
            row.dev_profit_factor_20bps,
            row.dev_win_rate_20bps * 100.0,
            row.dev_ev_net_20bps,
            row.oos_events,
            row.oos_profit_factor_20bps,
            row.oos_win_rate_20bps * 100.0,
            row.oos_ev_net_20bps,
            row.mean_sl_distance_bps,
        );
    }

    println!(
        "\n=== 子方向 B 锁定最优配置的时序组合定仓验证 (无杠杆总敞口 <= 1.0x, 最多 4 币并发) ==="
    );
    println!(
        "{:<26} {:>6} {:>6} {:>9} {:>8} {:>9} {:>8} {:>9} {:>8} {:>7} {:>6}",
        "Sizing",
        "DevEx",
        "OosEx",
        "Oct_Ret",
        "Oct_DD",
        "Nov_Ret",
        "Nov_DD",
        "FullRet",
        "FullDD",
        "Ret/DD",
        "AvgWt"
    );
    for s in &report.short_cascade_portfolio_sizing {
        println!(
            "{:<26} {:>6} {:>6} {:>+8.2}% {:>7.2}% {:>+8.2}% {:>7.2}% {:>+8.2}% {:>7.2}% {:>7.2} {:>5.1}%",
            s.sizing_name,
            s.dev_executed_trades,
            s.oos_executed_trades,
            s.dev_compounded_return_pct,
            s.dev_max_drawdown_pct,
            s.oos_compounded_return_pct,
            s.oos_max_drawdown_pct,
            s.full_compounded_return_pct,
            s.full_max_drawdown_pct,
            s.return_to_max_dd,
            s.mean_notional_weight_pct,
        );
    }
}

fn print_sealed_seq_report(report: &SealedVerificationReport) {
    println!(
        "\n=== 0. PyTorch ↔ Pure-Rust 数值一致性与隔离回读 (Holdout: {} .. {}) ===",
        report.holdout_split_date, report.eval_end_date
    );
    println!(
        "校验向量数: {} | 最大绝对误差: {:.7} | Dev SHA256: {} | Sealed SHA256: {}",
        report.parity_vectors_checked,
        report.max_parity_abs_diff,
        &report.dev_shard_sha256[..16],
        &report.sealed_shard_sha256[..16]
    );

    println!("\n=== 1. 开发期滚动验证 (Purged Walk-Forward: Sep + Oct OOS, 扣 20bps) ===");
    println!(
        "{:<24} {:>5} {:>4} {:<12} {:>6} {:>7} {:>8} {:>9}",
        "Model", "Side", "Hold", "Tier", "WF_N", "WF_Win", "WF_PF", "WF_EV20"
    );
    for w in &report.walk_forward_dev_summaries {
        let s_str = if w.side > 0 { "LONG" } else { "SHORT" };
        println!(
            "{:<24} {:>5} {:>3}h {:<12} {:>6} {:>6.1}% {:>8.2} {:>+7.1}bp",
            w.model_key,
            s_str,
            w.horizon_hours,
            w.selectivity_tier,
            w.wf_trades,
            w.wf_win_rate_20bps * 100.0,
            w.wf_profit_factor_20bps,
            w.wf_ev_net_20bps,
        );
    }

    println!(
        "\n=== 2. 封存盲测集规则基线 vs 序列模型策略 ({} .. {}, 严禁接触训练) ===",
        report.holdout_split_date, report.eval_end_date
    );
    println!(
        "{:<42} {:>5} {:>4} {:>6} {:>7} {:>7} {:>7} {:>6} {:>9} {:>9}",
        "Policy", "Side", "Hold", "N", "Win20%", "AvgWin", "AvgLos", "PF20", "EV_20bp", "EV_30bp"
    );
    for row in report
        .sealed_rule_baselines
        .iter()
        .chain(report.sealed_model_policies.iter())
    {
        let s_str = if row.side > 0 { "LONG" } else { "SHORT" };
        println!(
            "{:<42} {:>5} {:>3}h {:>6} {:>6.1}% {:>5.0}bp {:>5.0}bp {:>6.2} {:>+7.1}bp {:>+7.1}bp",
            row.label,
            s_str,
            row.horizon_hours,
            row.trades,
            row.win_rate_20bps * 100.0,
            row.avg_win_bps,
            row.avg_loss_bps,
            row.profit_factor_20bps,
            row.ev_net_20bps,
            row.ev_net_30bps,
        );
    }

    println!(
        "\n=== 3. 封存盲测集双向时序组合验证 (最多 4 币并发, 无杠杆总敞口 <= 1.0x, 已实现损益回撤, 扣 20bps) ==="
    );
    println!(
        "{:<50} {:>5} {:>5} {:>5} {:>7} {:>9} {:>8} {:>7} {:>6}",
        "Portfolio", "Exec", "Long", "Shrt", "Win%", "NetRet", "RealDD", "Ret/DD", "AvgWt"
    );
    for p in &report.sealed_portfolios {
        println!(
            "{:<50} {:>5} {:>5} {:>5} {:>6.1}% {:>+8.2}% {:>7.2}% {:>7.2} {:>5.1}%",
            p.portfolio_name,
            p.executed_trades,
            p.long_executed,
            p.short_executed,
            p.win_rate * 100.0,
            p.compounded_return_pct,
            p.realized_max_drawdown_pct,
            p.return_to_realized_max_dd,
            p.mean_weight_pct,
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Collect {
            cache_dir,
            warmup_start,
            eval_start,
            eval_end,
            min_listing_age_days,
            min_anchor_quote_volume,
            max_symbols,
            concurrency,
        } => {
            let cfg = CollectConfig {
                cache_dir,
                warmup_start: NaiveDate::parse_from_str(&warmup_start, "%Y-%m-%d")?,
                eval_start: NaiveDate::parse_from_str(&eval_start, "%Y-%m-%d")?,
                eval_end: NaiveDate::parse_from_str(&eval_end, "%Y-%m-%d")?,
                min_listing_age_days,
                min_anchor_quote_volume,
                max_symbols,
                concurrency,
            };
            collect_cross_sectional_dataset(&cfg).await?;
        }
        Command::Evaluate {
            cache_dir,
            report_out,
        } => {
            let manifest_path = cache_dir.join("collection_manifest.json");
            let manifest: CollectionManifest = serde_json::from_slice(
                &fs::read(&manifest_path)
                    .with_context(|| format!("read {}", manifest_path.display()))?,
            )?;
            let report = evaluate_cross_sectional_study(&cache_dir, &manifest)?;
            warn_if_empty_arms(&report);
            if let Some(parent) = report_out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&report_out, serde_json::to_vec_pretty(&report)?)?;
            info!(report = %report_out.display(), "Wrote evaluation report JSON");
            print_summary_tables(&report);
        }
        Command::Refine {
            cache_dir,
            report_out,
            split_date,
        } => {
            let manifest_path = cache_dir.join("collection_manifest.json");
            let manifest: CollectionManifest = serde_json::from_slice(
                &fs::read(&manifest_path)
                    .with_context(|| format!("read {}", manifest_path.display()))?,
            )?;
            let parsed_split = split_date
                .as_deref()
                .map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
                .transpose()
                .context("invalid --split-date (expected YYYY-MM-DD)")?;
            let report = evaluate_refined_substrategies(&cache_dir, &manifest, parsed_split)?;
            if let Some(parent) = report_out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&report_out, serde_json::to_vec_pretty(&report)?)?;
            info!(report = %report_out.display(), "Wrote refinement report JSON");
            print_refinement_tables(&report);
        }
        Command::Run {
            cache_dir,
            report_out,
            warmup_start,
            eval_start,
            eval_end,
            min_listing_age_days,
            min_anchor_quote_volume,
            max_symbols,
            concurrency,
        } => {
            let cfg = CollectConfig {
                cache_dir: cache_dir.clone(),
                warmup_start: NaiveDate::parse_from_str(&warmup_start, "%Y-%m-%d")?,
                eval_start: NaiveDate::parse_from_str(&eval_start, "%Y-%m-%d")?,
                eval_end: NaiveDate::parse_from_str(&eval_end, "%Y-%m-%d")?,
                min_listing_age_days,
                min_anchor_quote_volume,
                max_symbols,
                concurrency,
            };
            let manifest = collect_cross_sectional_dataset(&cfg).await?;
            let report = evaluate_cross_sectional_study(&cache_dir, &manifest)?;
            warn_if_empty_arms(&report);
            if let Some(parent) = report_out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&report_out, serde_json::to_vec_pretty(&report)?)?;
            info!(report = %report_out.display(), "Wrote evaluation report JSON");
            print_summary_tables(&report);
        }
        Command::ExportSeq {
            cache_dir,
            out_dir,
            holdout_split_date,
        } => {
            let manifest_path = cache_dir.join("collection_manifest.json");
            let manifest: CollectionManifest = serde_json::from_slice(
                &fs::read(&manifest_path)
                    .with_context(|| format!("read {}", manifest_path.display()))?,
            )?;
            let split_date = NaiveDate::parse_from_str(&holdout_split_date, "%Y-%m-%d")
                .context("invalid --holdout-split-date (expected YYYY-MM-DD)")?;
            export_causal_sequence_shards(&cache_dir, &manifest, split_date, &out_dir)?;
        }
        Command::VerifySeq {
            seq_dir,
            bundle,
            report_out,
        } => {
            let report = verify_frozen_bundle_on_sealed_holdout(&seq_dir, &bundle)?;
            if let Some(parent) = report_out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&report_out, serde_json::to_vec_pretty(&report)?)?;
            info!(report = %report_out.display(), "Wrote sealed verification report JSON");
            print_sealed_seq_report(&report);
        }
    }
    Ok(())
}
