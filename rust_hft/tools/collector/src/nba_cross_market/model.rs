//! Logit-Offset L2 Weak-Signal Shrinkage, Injury-Gated BPI Residual Suppression,
//! and Cost-Matched Polymarket Protocol V2 Maker/Taker Decision Engine.

use serde::{Deserialize, Serialize};

use super::market_data::{EspnGameAnchor, KalshiNbaGame, OutcomeOrderBook, PolymarketNbaGame};
use super::spec::{
    polymarket_v2_taker_fee_per_share, ClockSafetyWindow, ExecutionAction, NbaCrossMarketSpec,
    RuleAlignmentVerdict,
};

const EPS_PROB: f64 = 1e-4;

pub fn logit(p: f64) -> f64 {
    let clamped = p.clamp(EPS_PROB, 1.0 - EPS_PROB);
    (clamped / (1.0 - clamped)).ln()
}

pub fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        let z = (-x).exp();
        1.0 / (1.0 + z)
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

/// Classifies the NBA game clock window to enforce pre-tipoff resting-quote cancellation.
pub fn classify_clock_window(
    espn_state: Option<&str>,
    tipoff_utc_ms: Option<i64>,
    now_utc_ms: i64,
    tipoff_freeze_seconds: i64,
) -> ClockSafetyWindow {
    match espn_state.unwrap_or("pre") {
        "post" => return ClockSafetyWindow::PostGame,
        "in" => return ClockSafetyWindow::InPlayLive,
        _ => {}
    }
    if let Some(tip_ms) = tipoff_utc_ms {
        let secs_to_tip = (tip_ms - now_utc_ms) / 1_000;
        if secs_to_tip <= 0 {
            return ClockSafetyWindow::InPlayLive;
        }
        if secs_to_tip <= tipoff_freeze_seconds {
            return ClockSafetyWindow::TipoffFreeze;
        }
    }
    ClockSafetyWindow::PreGameSafe
}

/// Verifies settlement rule parity between Polymarket NBA game winner contracts and Kalshi KXNBAGAME.
pub fn verify_rule_alignment(
    poly_description: &str,
    kalshi_game: Option<&KalshiNbaGame>,
) -> RuleAlignmentVerdict {
    let desc_low = poly_description.to_ascii_lowercase();
    let explicitly_excludes_ot = desc_low.contains("regulation only")
        || desc_low.contains("excluding overtime")
        || desc_low.contains("excludes overtime");
    let poly_includes_overtime = !explicitly_excludes_ot;

    let kalshi_aligned = kalshi_game.is_some_and(|kg| {
        let k_low = kg.rules_primary.to_ascii_lowercase();
        !k_low.contains("regulation only") && !k_low.contains("excluding overtime")
    });

    if !poly_includes_overtime {
        return RuleAlignmentVerdict {
            passed: false,
            poly_includes_overtime: false,
            kalshi_aligned,
            postponement_clause_note:
                "Polymarket rule text excludes overtime; parity broken vs NBA full-game winner"
                    .to_owned(),
            block_reason: Some("polymarket_excludes_overtime".to_owned()),
        };
    }

    RuleAlignmentVerdict {
        passed: true,
        poly_includes_overtime: true,
        kalshi_aligned: kalshi_game.is_none() || kalshi_aligned,
        postponement_clause_note:
            "Both venues include overtime; single-venue Polymarket execution avoids cross-venue postponement capital lock"
                .to_owned(),
        block_reason: None,
    }
}

/// Input bundle for evaluating one team outcome on Polymarket against cross-market anchors.
/// `team_out_count` / `opp_out_count` are `None` when the ESPN injury feed is unavailable.
pub struct OutcomeSignalInput<'a> {
    pub team: &'a str,
    pub book: &'a OutcomeOrderBook,
    pub kalshi_mid: Option<f64>,
    pub sportsbook_prob: Option<f64>,
    pub bpi_prob: Option<f64>,
    pub team_out_count: Option<u32>,
    pub opp_out_count: Option<u32>,
    pub volume_24h_usd: f64,
    pub clock_window: ClockSafetyWindow,
    pub rule_verdict: &'a RuleAlignmentVerdict,
}

/// Per-outcome Weak-Signal L2 pricing and cost-matched execution report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutcomeDecisionReport {
    pub team: String,
    pub token_id: String,
    pub poly_best_bid: Option<f64>,
    pub poly_best_ask: Option<f64>,
    pub poly_mid: Option<f64>,
    pub poly_top3_bid_usd: f64,
    pub poly_top3_ask_usd: f64,
    pub kalshi_mid: Option<f64>,
    pub sportsbook_prob: Option<f64>,
    pub bpi_prob: Option<f64>,
    pub fair_prob_l2: Option<f64>,
    pub taker_vwap_ask: Option<f64>,
    pub taker_v2_fee: Option<f64>,
    pub net_taker_edge: Option<f64>,
    pub maker_bid_quote: Option<f64>,
    pub net_maker_edge: Option<f64>,
    pub action: ExecutionAction,
    pub recommended_usd: f64,
    pub reason: String,
}

/// Full matchup scan report stored in `snapshots.jsonl` and projected to `MondayV3 3.5.9`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameScanReport {
    pub date_iso: String,
    pub away_team: String,
    pub home_team: String,
    pub poly_slug: String,
    pub kalshi_event_ticker: Option<String>,
    pub clock_window: ClockSafetyWindow,
    pub rule_verdict: RuleAlignmentVerdict,
    pub volume_24h_usd: f64,
    pub injuries_verified: bool,
    pub away_out_count: Option<u32>,
    pub home_out_count: Option<u32>,
    pub away_report: OutcomeDecisionReport,
    pub home_report: OutcomeDecisionReport,
}

/// Evaluates one binary team outcome using Logit-Offset L2 shrinkage around Polymarket midpoint.
pub fn evaluate_outcome_weak_signals(
    input: &OutcomeSignalInput<'_>,
    spec: &NbaCrossMarketSpec,
) -> OutcomeDecisionReport {
    let poly_best_bid = input.book.best_bid();
    let poly_best_ask = input.book.best_ask();
    let poly_mid = input.book.mid_price();
    let poly_top3_bid_usd = round2(input.book.top_n_bid_usd(3));
    let poly_top3_ask_usd = round2(input.book.top_n_ask_usd(3));

    if !input.book.has_valid_two_sided_book() {
        return OutcomeDecisionReport {
            team: input.team.to_owned(),
            token_id: input.book.token_id.clone(),
            poly_best_bid,
            poly_best_ask,
            poly_mid,
            poly_top3_bid_usd,
            poly_top3_ask_usd,
            kalshi_mid: input.kalshi_mid,
            sportsbook_prob: input.sportsbook_prob,
            bpi_prob: input.bpi_prob,
            fair_prob_l2: poly_mid,
            taker_vwap_ask: None,
            taker_v2_fee: None,
            net_taker_edge: None,
            maker_bid_quote: None,
            net_maker_edge: None,
            action: ExecutionAction::NoTrade,
            recommended_usd: 0.0,
            reason: "missing_or_crossed_polymarket_book".to_owned(),
        };
    }

    let bid = poly_best_bid.expect("checked two-sided book");
    let ask = poly_best_ask.expect("checked two-sided book");
    let mid = 0.5 * (bid + ask);
    let base_logit = logit(mid);

    let mut weighted_residual_sum = 0.0;
    let mut active_weight_sum = 0.0;
    let mut live_anchor_count = 0usize;

    if let Some(k_mid) = input.kalshi_mid.filter(|p| *p > 0.01 && *p < 0.99) {
        weighted_residual_sum += spec.w_kalshi_logit * (logit(k_mid) - base_logit);
        active_weight_sum += spec.w_kalshi_logit;
        live_anchor_count += 1;
    }
    if let Some(sb_p) = input.sportsbook_prob.filter(|p| *p > 0.01 && *p < 0.99) {
        weighted_residual_sum += spec.w_sportsbook_logit * (logit(sb_p) - base_logit);
        active_weight_sum += spec.w_sportsbook_logit;
        live_anchor_count += 1;
    }

    let verified_out_diff = match (input.team_out_count, input.opp_out_count) {
        (Some(team_out), Some(opp_out)) => Some((team_out as i64) - (opp_out as i64)),
        _ => None,
    };

    if let (Some(out_diff), Some(bpi_p)) = (
        verified_out_diff,
        input.bpi_prob.filter(|p| *p > 0.01 && *p < 0.99),
    ) {
        let raw_bpi_res = logit(bpi_p) - base_logit;
        // Static ESPN BPI lags late star scratches: mute positive BPI residual when team has more Outs.
        let injury_gated_bpi_res = if out_diff > 0 && raw_bpi_res > 0.0 {
            0.0
        } else {
            raw_bpi_res
        };
        weighted_residual_sum += spec.w_bpi_logit * injury_gated_bpi_res;
        active_weight_sum += spec.w_bpi_logit;
    }

    if let Some(out_diff) = verified_out_diff.filter(|d| *d != 0) {
        let injury_shift = -(out_diff as f64) * spec.injury_out_logit_penalty * 0.25;
        weighted_residual_sum += injury_shift;
    }

    let shrunk_offset = weighted_residual_sum / (active_weight_sum + spec.l2_ridge_lambda);
    let fair_prob = round6(sigmoid(base_logit + shrunk_offset));

    let probe_notional = (spec.max_per_game_usd * 0.5).max(25.0);
    let probe_vwap_opt = input.book.ask_vwap_for_usd(probe_notional);
    let taker_vwap = round6(probe_vwap_opt.unwrap_or(ask));
    let v2_fee = round6(polymarket_v2_taker_fee_per_share(
        taker_vwap,
        spec.poly_taker_fee_rate,
        spec.poly_taker_fee_exponent,
    ));
    let eff_taker_cost = taker_vwap + v2_fee;
    let net_taker_edge = round6(fair_prob - eff_taker_cost);

    let maker_quote = round4(bid);
    let net_maker_edge = round6(fair_prob - maker_quote);
    let mid_alpha = fair_prob - mid;

    let rejected_metrics = RejectedSnapshotMetrics {
        fair_prob,
        taker_vwap,
        v2_fee,
        net_taker_edge,
        maker_quote,
        net_maker_edge,
    };

    if !input.rule_verdict.passed {
        return build_rejected_from_metrics(
            input,
            rejected_metrics,
            input
                .rule_verdict
                .block_reason
                .as_deref()
                .unwrap_or("rule_alignment_blocked"),
        );
    }
    if input.clock_window != ClockSafetyWindow::PreGameSafe {
        return build_rejected_from_metrics(
            input,
            rejected_metrics,
            &format!("clock_window_blocked:{}", input.clock_window.as_str()),
        );
    }
    if verified_out_diff.is_none() {
        return build_rejected_from_metrics(input, rejected_metrics, "unverified_injury_feed");
    }
    if input.volume_24h_usd < spec.min_game_volume_usd {
        return build_rejected_from_metrics(input, rejected_metrics, "insufficient_24h_volume");
    }
    if live_anchor_count == 0 {
        return build_rejected_from_metrics(
            input,
            rejected_metrics,
            "no_live_real_money_anchor",
        );
    }

    let max_live_anchor = input
        .kalshi_mid
        .into_iter()
        .chain(input.sportsbook_prob)
        .fold(0.0_f64, f64::max);

    // Tier 1: Taker Shock Snipe (re-verifies visible ask depth, VWAP, V2 fee, and anchor confirmation at final notional)
    if probe_vwap_opt.is_some() && net_taker_edge >= spec.min_net_taker_edge_prob {
        if let Some(verified_taker) = resolve_verified_taker_execution(
            input.book,
            fair_prob,
            eff_taker_cost,
            probe_notional,
            max_live_anchor,
            spec,
        ) {
            return OutcomeDecisionReport {
                team: input.team.to_owned(),
                token_id: input.book.token_id.clone(),
                poly_best_bid,
                poly_best_ask,
                poly_mid: Some(round4(mid)),
                poly_top3_bid_usd,
                poly_top3_ask_usd,
                kalshi_mid: input.kalshi_mid.map(round6),
                sportsbook_prob: input.sportsbook_prob.map(round6),
                bpi_prob: input.bpi_prob.map(round6),
                fair_prob_l2: Some(fair_prob),
                taker_vwap_ask: Some(verified_taker.vwap_ask),
                taker_v2_fee: Some(verified_taker.v2_fee),
                net_taker_edge: Some(verified_taker.net_edge),
                maker_bid_quote: Some(maker_quote),
                net_maker_edge: Some(net_maker_edge),
                action: ExecutionAction::TakerShockSnipe,
                recommended_usd: verified_taker.notional_usd,
                reason: format!(
                    "net_taker_edge={:+.4}>={:.4}",
                    verified_taker.net_edge, spec.min_net_taker_edge_prob
                ),
            };
        }
    }

    // Tier 2: Zero-Fee Passive Maker Bid (requires BOTH net maker edge AND true midpoint alpha)
    if net_maker_edge >= spec.min_net_maker_edge_prob && mid_alpha >= spec.min_maker_mid_alpha_prob {
        let usd = compute_fractional_kelly_usd(fair_prob, maker_quote, spec);
        if usd >= 10.0 {
            return OutcomeDecisionReport {
                team: input.team.to_owned(),
                token_id: input.book.token_id.clone(),
                poly_best_bid,
                poly_best_ask,
                poly_mid: Some(round4(mid)),
                poly_top3_bid_usd,
                poly_top3_ask_usd,
                kalshi_mid: input.kalshi_mid.map(round6),
                sportsbook_prob: input.sportsbook_prob.map(round6),
                bpi_prob: input.bpi_prob.map(round6),
                fair_prob_l2: Some(fair_prob),
                taker_vwap_ask: Some(taker_vwap),
                taker_v2_fee: Some(v2_fee),
                net_taker_edge: Some(net_taker_edge),
                maker_bid_quote: Some(maker_quote),
                net_maker_edge: Some(net_maker_edge),
                action: ExecutionAction::MakerZeroFeeBid,
                recommended_usd: usd,
                reason: format!(
                    "net_maker_edge={net_maker_edge:+.4}>={:.4},mid_alpha={mid_alpha:+.4}",
                    spec.min_net_maker_edge_prob
                ),
            };
        }
    }

    build_rejected_from_metrics(input, rejected_metrics, "below_cost_matched_hurdle")
}

/// Evaluates both outcomes of an aligned Polymarket NBA game against Kalshi and ESPN anchors.
pub fn evaluate_aligned_game(
    poly: &PolymarketNbaGame,
    kalshi: Option<&KalshiNbaGame>,
    espn: Option<&EspnGameAnchor>,
    away_out_count: Option<u32>,
    home_out_count: Option<u32>,
    now_utc_ms: i64,
    spec: &NbaCrossMarketSpec,
) -> GameScanReport {
    let tipoff_ms = espn
        .and_then(|e| e.tipoff_utc_ms)
        .or(poly.start_time_utc_ms);
    let clock_window = classify_clock_window(
        espn.map(|e| e.state.as_str()),
        tipoff_ms,
        now_utc_ms,
        spec.tipoff_freeze_seconds,
    );
    let rule_verdict = verify_rule_alignment(&poly.description, kalshi);
    let injuries_verified = away_out_count.is_some() && home_out_count.is_some();

    let away_input = OutcomeSignalInput {
        team: &poly.away_team,
        book: &poly.away_book,
        kalshi_mid: kalshi.and_then(|k| k.away_mid),
        sportsbook_prob: espn.and_then(|e| e.away_sportsbook_prob),
        bpi_prob: espn.and_then(|e| e.away_bpi_prob),
        team_out_count: away_out_count,
        opp_out_count: home_out_count,
        volume_24h_usd: poly.volume_24h_usd,
        clock_window,
        rule_verdict: &rule_verdict,
    };
    let home_input = OutcomeSignalInput {
        team: &poly.home_team,
        book: &poly.home_book,
        kalshi_mid: kalshi.and_then(|k| k.home_mid),
        sportsbook_prob: espn.and_then(|e| e.home_sportsbook_prob),
        bpi_prob: espn.and_then(|e| e.home_bpi_prob),
        team_out_count: home_out_count,
        opp_out_count: away_out_count,
        volume_24h_usd: poly.volume_24h_usd,
        clock_window,
        rule_verdict: &rule_verdict,
    };

    let away_report = evaluate_outcome_weak_signals(&away_input, spec);
    let home_report = evaluate_outcome_weak_signals(&home_input, spec);

    GameScanReport {
        date_iso: poly.date_iso.clone(),
        away_team: poly.away_team.clone(),
        home_team: poly.home_team.clone(),
        poly_slug: poly.slug.clone(),
        kalshi_event_ticker: kalshi.map(|k| k.event_ticker.clone()),
        clock_window,
        rule_verdict,
        volume_24h_usd: round2(poly.volume_24h_usd),
        injuries_verified,
        away_out_count,
        home_out_count,
        away_report,
        home_report,
    }
}

struct VerifiedTakerExecution {
    notional_usd: f64,
    vwap_ask: f64,
    v2_fee: f64,
    net_edge: f64,
}

fn verify_taker_at_notional(
    book: &OutcomeOrderBook,
    fair_prob: f64,
    candidate_usd: f64,
    max_live_anchor: f64,
    spec: &NbaCrossMarketSpec,
) -> Option<VerifiedTakerExecution> {
    if candidate_usd < 10.0 {
        return None;
    }
    let raw_vwap = book.ask_vwap_for_usd(candidate_usd)?;
    let raw_fee = polymarket_v2_taker_fee_per_share(
        raw_vwap,
        spec.poly_taker_fee_rate,
        spec.poly_taker_fee_exponent,
    );
    let sized_usd = compute_fractional_kelly_usd(fair_prob, raw_vwap + raw_fee, spec)
        .min(round2_floor(candidate_usd));
    if sized_usd < 10.0 {
        return None;
    }
    let vwap_ask = round6(book.ask_vwap_for_usd(sized_usd)?);
    let v2_fee = round6(polymarket_v2_taker_fee_per_share(
        vwap_ask,
        spec.poly_taker_fee_rate,
        spec.poly_taker_fee_exponent,
    ));
    let eff_cost = vwap_ask + v2_fee;
    let net_edge = round6(fair_prob - eff_cost);
    if net_edge >= spec.min_net_taker_edge_prob && max_live_anchor >= eff_cost + 0.005 {
        Some(VerifiedTakerExecution {
            notional_usd: sized_usd,
            vwap_ask,
            v2_fee,
            net_edge,
        })
    } else {
        None
    }
}

fn resolve_verified_taker_execution(
    book: &OutcomeOrderBook,
    fair_prob: f64,
    probe_eff_cost: f64,
    probe_notional: f64,
    max_live_anchor: f64,
    spec: &NbaCrossMarketSpec,
) -> Option<VerifiedTakerExecution> {
    let available_ask_usd = round2_floor(book.total_ask_usd());
    if available_ask_usd < 10.0 {
        return None;
    }
    let desired_usd = compute_fractional_kelly_usd(fair_prob, probe_eff_cost, spec)
        .min(available_ask_usd);
    if let Some(verified) =
        verify_taker_at_notional(book, fair_prob, desired_usd, max_live_anchor, spec)
    {
        return Some(verified);
    }
    if desired_usd > probe_notional {
        return verify_taker_at_notional(
            book,
            fair_prob,
            probe_notional.min(available_ask_usd),
            max_live_anchor,
            spec,
        );
    }
    None
}

fn compute_fractional_kelly_usd(
    fair_prob: f64,
    entry_cost: f64,
    spec: &NbaCrossMarketSpec,
) -> f64 {
    if entry_cost <= 0.01 || entry_cost >= 0.99 || fair_prob <= entry_cost {
        return 0.0;
    }
    let full_kelly = (fair_prob - entry_cost) / (1.0 - entry_cost);
    let raw_usd = spec.reference_capital_usd * spec.kelly_fraction * full_kelly;
    round2(raw_usd.clamp(0.0, spec.max_per_game_usd))
}

#[derive(Clone, Copy)]
struct RejectedSnapshotMetrics {
    fair_prob: f64,
    taker_vwap: f64,
    v2_fee: f64,
    net_taker_edge: f64,
    maker_quote: f64,
    net_maker_edge: f64,
}

fn build_rejected_from_metrics(
    input: &OutcomeSignalInput<'_>,
    m: RejectedSnapshotMetrics,
    reason: &str,
) -> OutcomeDecisionReport {
    OutcomeDecisionReport {
        team: input.team.to_owned(),
        token_id: input.book.token_id.clone(),
        poly_best_bid: input.book.best_bid(),
        poly_best_ask: input.book.best_ask(),
        poly_mid: input.book.mid_price().map(round4),
        poly_top3_bid_usd: round2(input.book.top_n_bid_usd(3)),
        poly_top3_ask_usd: round2(input.book.top_n_ask_usd(3)),
        kalshi_mid: input.kalshi_mid.map(round6),
        sportsbook_prob: input.sportsbook_prob.map(round6),
        bpi_prob: input.bpi_prob.map(round6),
        fair_prob_l2: Some(m.fair_prob),
        taker_vwap_ask: Some(m.taker_vwap),
        taker_v2_fee: Some(m.v2_fee),
        net_taker_edge: Some(m.net_taker_edge),
        maker_bid_quote: Some(m.maker_quote),
        net_maker_edge: Some(m.net_maker_edge),
        action: ExecutionAction::NoTrade,
        recommended_usd: 0.0,
        reason: reason.to_owned(),
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round2_floor(v: f64) -> f64 {
    ((v * 100.0) + 1e-9).floor() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}
