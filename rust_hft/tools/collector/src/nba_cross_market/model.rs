//! Logit-Offset L2 Weak-Signal Shrinkage, Injury-Gated BPI Residual Suppression,
//! and Cost-Matched Polymarket Protocol V2 Maker/Taker Decision Engine.

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::inplay_ontology::EventCheckpointPayload;
use super::market_data::{
    BookLevel, EspnGameAnchor, KalshiNbaGame, OutcomeOrderBook, PolymarketNbaGame,
};
use super::spec::{
    polymarket_v2_taker_fee_per_share, sha256_jcs_value, ClockSafetyWindow, ExecutionAction,
    NbaCrossMarketSpec, RuleAlignmentVerdict,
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
/// Fails closed (`UnknownClock`) whenever tipoff time is missing or ESPN reports an unknown state.
pub fn classify_clock_window(
    espn_state: Option<&str>,
    tipoff_utc_ms: Option<i64>,
    now_utc_ms: i64,
    tipoff_freeze_seconds: i64,
) -> ClockSafetyWindow {
    match espn_state {
        Some("post") => return ClockSafetyWindow::PostGame,
        Some("in") => return ClockSafetyWindow::InPlayLive,
        Some("pre") | None => {}
        Some(_) => return ClockSafetyWindow::UnknownClock,
    }
    let Some(tip_ms) = tipoff_utc_ms else {
        return ClockSafetyWindow::UnknownClock;
    };
    let secs_to_tip = (tip_ms - now_utc_ms) / 1_000;
    if secs_to_tip <= 0 {
        return ClockSafetyWindow::InPlayLive;
    }
    if secs_to_tip <= tipoff_freeze_seconds {
        return ClockSafetyWindow::TipoffFreeze;
    }
    ClockSafetyWindow::PreGameSafe
}

fn contains_explicit_overtime_exclusion(low: &str) -> bool {
    [
        "regulation only",
        "regulation time only",
        "excluding overtime",
        "excluding any overtime",
        "excludes overtime",
        "excludes any overtime",
        "not including overtime",
        "not including any overtime",
        "does not include overtime",
        "do not include overtime",
        "without overtime",
        "no overtime",
        "overtime does not count",
        "overtime do not count",
        "overtime will not count",
        "overtime is not included",
        "overtime not included",
        "overtime is excluded",
    ]
    .iter()
    .any(|pat| low.contains(pat))
}

fn contains_affirmative_overtime_inclusion(low: &str) -> bool {
    if contains_explicit_overtime_exclusion(low) {
        return false;
    }
    [
        "including overtime",
        "including any overtime",
        "includes overtime",
        "includes any overtime",
        "inclusive of overtime",
        "inclusive of any overtime",
        "overtime included",
        "overtime is included",
        "overtime counts",
        "overtime periods count",
    ]
    .iter()
    .any(|pat| low.contains(pat))
}

fn verify_kalshi_outcome_rule(rule_opt: Option<&str>) -> std::result::Result<(), &'static str> {
    let Some(trimmed) = rule_opt.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("missing_kalshi_rules_text");
    };
    let low = trimmed.to_ascii_lowercase();
    if contains_explicit_overtime_exclusion(&low) {
        return Err("kalshi_excludes_overtime");
    }
    let has_positive_settlement_clause = contains_affirmative_overtime_inclusion(&low)
        || low.contains("official final")
        || (low.contains("wins") && low.contains("resolves to yes"));
    if !has_positive_settlement_clause {
        return Err("unverified_kalshi_settlement_rule");
    }
    Ok(())
}

/// Verifies settlement rule parity between Polymarket NBA game winner contracts and Kalshi KXNBAGAME,
/// returning a content-addressed SHA-256 digest of the actual per-outcome rule texts.
pub fn verify_rule_alignment(
    poly_description: &str,
    kalshi_game: Option<&KalshiNbaGame>,
) -> RuleAlignmentVerdict {
    let rules_sha256 = sha256_jcs_value(&json!({
        "kalshi_away_rules": kalshi_game.and_then(|kg| kg.away_rules_text.as_deref()),
        "kalshi_home_rules": kalshi_game.and_then(|kg| kg.home_rules_text.as_deref()),
        "polymarket_description": poly_description,
    }));

    let kalshi_check = match kalshi_game {
        Some(kg) => verify_kalshi_outcome_rule(kg.away_rules_text.as_deref())
            .and_then(|()| verify_kalshi_outcome_rule(kg.home_rules_text.as_deref())),
        None => Ok(()),
    };
    let kalshi_aligned = kalshi_check.is_ok();

    let poly_trimmed = poly_description.trim();
    if poly_trimmed.is_empty() {
        return RuleAlignmentVerdict {
            passed: false,
            poly_includes_overtime: false,
            kalshi_aligned,
            rules_sha256,
            postponement_clause_note:
                "Polymarket rule description is missing or empty; settlement parity unverified"
                    .to_owned(),
            block_reason: Some("missing_polymarket_rules_text".to_owned()),
        };
    }

    let desc_low = poly_trimmed.to_ascii_lowercase();
    if contains_explicit_overtime_exclusion(&desc_low) {
        return RuleAlignmentVerdict {
            passed: false,
            poly_includes_overtime: false,
            kalshi_aligned,
            rules_sha256,
            postponement_clause_note:
                "Polymarket rule text excludes overtime; parity broken vs NBA full-game winner"
                    .to_owned(),
            block_reason: Some("polymarket_excludes_overtime".to_owned()),
        };
    }
    if !contains_affirmative_overtime_inclusion(&desc_low) {
        return RuleAlignmentVerdict {
            passed: false,
            poly_includes_overtime: false,
            kalshi_aligned,
            rules_sha256,
            postponement_clause_note:
                "Polymarket rule text lacks explicit affirmative overtime inclusion; settlement parity unverified"
                    .to_owned(),
            block_reason: Some("unverified_polymarket_overtime_rule".to_owned()),
        };
    }

    if let Err(kalshi_err) = kalshi_check {
        return RuleAlignmentVerdict {
            passed: false,
            poly_includes_overtime: true,
            kalshi_aligned: false,
            rules_sha256,
            postponement_clause_note: format!(
                "Kalshi outcome settlement rules failed verification ({kalshi_err})"
            ),
            block_reason: Some(kalshi_err.to_owned()),
        };
    }

    RuleAlignmentVerdict {
        passed: true,
        poly_includes_overtime: true,
        kalshi_aligned: true,
        rules_sha256,
        postponement_clause_note:
            "Both venues verified for full-game winner parity; single-venue Polymarket execution avoids cross-venue postponement capital lock"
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
    pub volume_24h_usd: Option<f64>,
    pub existing_side_filled_usd: f64,
    pub poly_accepting_orders: bool,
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
    #[serde(default)]
    pub poly_ask_levels: Vec<BookLevel>,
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

fn default_max_per_game_usd() -> f64 {
    NbaCrossMarketSpec::default().max_per_game_usd
}

fn default_poly_accepting_orders() -> bool {
    true
}

/// Full matchup scan report stored in `snapshots.jsonl` and projected to `MondayV3 3.5.9`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameScanReport {
    pub date_iso: String,
    pub away_team: String,
    pub home_team: String,
    pub poly_slug: String,
    pub kalshi_event_ticker: Option<String>,
    #[serde(default)]
    pub poly_rules_text: String,
    #[serde(default)]
    pub kalshi_away_rules_text: Option<String>,
    #[serde(default)]
    pub kalshi_home_rules_text: Option<String>,
    pub clock_window: ClockSafetyWindow,
    #[serde(default)]
    pub poly_venue_settled: bool,
    #[serde(default = "default_poly_accepting_orders")]
    pub poly_accepting_orders: bool,
    pub rule_verdict: RuleAlignmentVerdict,
    pub volume_24h_usd: Option<f64>,
    #[serde(default = "default_max_per_game_usd")]
    pub max_per_game_usd: f64,
    pub injuries_verified: bool,
    pub away_out_count: Option<u32>,
    pub home_out_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_checkpoint: Option<EventCheckpointPayload>,
    pub away_report: OutcomeDecisionReport,
    pub home_report: OutcomeDecisionReport,
}

/// Input context for evaluating both outcomes of a single NBA game under a shared per-game budget.
/// `OutcomeDecisionReport::recommended_usd` emitted by `evaluate_aligned_game` represents the
/// incremental order notional (`delta_usd`) for this cycle after deducting side-level fills.
pub struct AlignedGameInput<'a> {
    pub poly: &'a PolymarketNbaGame,
    pub kalshi: Option<&'a KalshiNbaGame>,
    pub espn: Option<&'a EspnGameAnchor>,
    pub away_out_count: Option<u32>,
    pub home_out_count: Option<u32>,
    pub existing_filled_game_usd: f64,
    pub existing_away_filled_usd: f64,
    pub existing_home_filled_usd: f64,
    pub existing_away_open_usd: f64,
    pub existing_home_open_usd: f64,
    pub now_utc_ms: i64,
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
    let poly_ask_levels: Vec<BookLevel> = input.book.asks.clone();

    if !input.book.has_valid_two_sided_book() {
        return OutcomeDecisionReport {
            team: input.team.to_owned(),
            token_id: input.book.token_id.clone(),
            poly_best_bid,
            poly_best_ask,
            poly_mid,
            poly_top3_bid_usd,
            poly_top3_ask_usd,
            poly_ask_levels,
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

    if let Some(k_mid) = input.kalshi_mid.filter(|p| is_valid_live_anchor_prob(*p)) {
        weighted_residual_sum += spec.w_kalshi_logit * (logit(k_mid) - base_logit);
        active_weight_sum += spec.w_kalshi_logit;
        live_anchor_count += 1;
    }
    if let Some(sb_p) = input
        .sportsbook_prob
        .filter(|p| is_valid_live_anchor_prob(*p))
    {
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
        input.bpi_prob.filter(|p| is_valid_live_anchor_prob(*p)),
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

    let available_ask_usd = round2_floor(input.book.total_ask_usd());
    let default_probe_notional = (spec.max_per_game_usd * 0.5).max(25.0);
    let probe_notional = if available_ask_usd >= 10.0 {
        default_probe_notional.min(available_ask_usd)
    } else {
        default_probe_notional
    };
    let (taker_vwap, v2_fee) = if let Some(probe_exec) = input.book.ask_execution_for_usd(
        probe_notional,
        spec.poly_taker_fee_rate,
        spec.poly_taker_fee_exponent,
    ) {
        (
            round6(probe_exec.vwap_ask),
            round6(probe_exec.fee_per_share),
        )
    } else {
        (
            round6(ask),
            round6(polymarket_v2_taker_fee_per_share(
                ask,
                spec.poly_taker_fee_rate,
                spec.poly_taker_fee_exponent,
            )),
        )
    };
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
    if !input.poly_accepting_orders {
        return build_rejected_from_metrics(
            input,
            rejected_metrics,
            "polymarket_not_accepting_orders",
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
    let Some(vol_24h) = input.volume_24h_usd else {
        return build_rejected_from_metrics(input, rejected_metrics, "missing_24h_volume");
    };
    if vol_24h < spec.min_game_volume_usd {
        return build_rejected_from_metrics(input, rejected_metrics, "insufficient_24h_volume");
    }
    let Some(max_live_anchor) = max_valid_live_anchor(input.kalshi_mid, input.sportsbook_prob)
    else {
        debug_assert_eq!(live_anchor_count, 0);
        return build_rejected_from_metrics(input, rejected_metrics, "no_live_real_money_anchor");
    };

    let prior_side_filled = input.existing_side_filled_usd.max(0.0);

    // Tier 1: Taker Shock Snipe (deducts prior side fills from unconstrained Kelly target BEFORE capping to visible ask depth)
    if let Some(verified_taker) = resolve_verified_taker_with_budget(
        input.book,
        TakerBudgetTarget {
            fair_prob,
            prior_side_filled_usd: prior_side_filled,
            budget_cap_usd: spec.max_per_game_usd,
            max_live_anchor,
        },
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
            poly_ask_levels,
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

    // Tier 2: Zero-Fee Passive Maker Bid (requires BOTH net maker edge AND true midpoint alpha)
    if net_maker_edge >= spec.min_net_maker_edge_prob && mid_alpha >= spec.min_maker_mid_alpha_prob
    {
        let target_total_usd = compute_fractional_kelly_usd(fair_prob, maker_quote, spec);
        let usd = round2_floor((target_total_usd - prior_side_filled).max(0.0));
        if usd >= 10.0 {
            return OutcomeDecisionReport {
                team: input.team.to_owned(),
                token_id: input.book.token_id.clone(),
                poly_best_bid,
                poly_best_ask,
                poly_mid: Some(round4(mid)),
                poly_top3_bid_usd,
                poly_top3_ask_usd,
                poly_ask_levels,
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

/// Evaluates both outcomes of an aligned Polymarket NBA game against Kalshi and ESPN anchors,
/// enforcing a shared `spec.max_per_game_usd` budget across both sides and existing game exposure.
pub fn evaluate_aligned_game(
    input: &AlignedGameInput<'_>,
    spec: &NbaCrossMarketSpec,
) -> GameScanReport {
    let poly = input.poly;
    let kalshi = input.kalshi;
    let espn = input.espn;
    let tipoff_ms = espn
        .and_then(|e| e.tipoff_utc_ms)
        .or(poly.start_time_utc_ms);
    let clock_window = classify_clock_window(
        espn.map(|e| e.state.as_str()),
        tipoff_ms,
        input.now_utc_ms,
        spec.tipoff_freeze_seconds,
    );
    let rule_verdict = verify_rule_alignment(&poly.description, kalshi);
    let injuries_verified = input.away_out_count.is_some() && input.home_out_count.is_some();

    let away_kalshi = kalshi
        .filter(|_| rule_verdict.kalshi_aligned)
        .and_then(|k| k.away_mid);
    let away_sb = espn.and_then(|e| e.away_sportsbook_prob);
    let home_kalshi = kalshi
        .filter(|_| rule_verdict.kalshi_aligned)
        .and_then(|k| k.home_mid);
    let home_sb = espn.and_then(|e| e.home_sportsbook_prob);

    let away_prior_filled = input.existing_away_filled_usd.max(0.0);
    let home_prior_filled = input.existing_home_filled_usd.max(0.0);

    let away_input = OutcomeSignalInput {
        team: &poly.away_team,
        book: &poly.away_book,
        kalshi_mid: away_kalshi,
        sportsbook_prob: away_sb,
        bpi_prob: espn.and_then(|e| e.away_bpi_prob),
        team_out_count: input.away_out_count,
        opp_out_count: input.home_out_count,
        volume_24h_usd: poly.volume_24h_usd,
        existing_side_filled_usd: away_prior_filled,
        poly_accepting_orders: !poly.poly_venue_settled && poly.poly_accepting_orders,
        clock_window,
        rule_verdict: &rule_verdict,
    };
    let home_input = OutcomeSignalInput {
        team: &poly.home_team,
        book: &poly.home_book,
        kalshi_mid: home_kalshi,
        sportsbook_prob: home_sb,
        bpi_prob: espn.and_then(|e| e.home_bpi_prob),
        team_out_count: input.home_out_count,
        opp_out_count: input.away_out_count,
        volume_24h_usd: poly.volume_24h_usd,
        existing_side_filled_usd: home_prior_filled,
        poly_accepting_orders: !poly.poly_venue_settled && poly.poly_accepting_orders,
        clock_window,
        rule_verdict: &rule_verdict,
    };

    let mut away_report = evaluate_outcome_weak_signals(&away_input, spec);
    let mut home_report = evaluate_outcome_weak_signals(&home_input, spec);

    let away_max_anchor = max_valid_live_anchor(away_kalshi, away_sb).unwrap_or(0.0);
    let home_max_anchor = max_valid_live_anchor(home_kalshi, home_sb).unwrap_or(0.0);

    let total_existing_filled = input
        .existing_filled_game_usd
        .max(away_prior_filled + home_prior_filled);
    let available_after_fills =
        round2_floor((spec.max_per_game_usd - total_existing_filled).max(0.0));

    match (
        away_report.action != ExecutionAction::NoTrade,
        home_report.action != ExecutionAction::NoTrade,
    ) {
        (true, true) => {
            if active_net_edge(&away_report) >= active_net_edge(&home_report) {
                cap_outcome_report_to_budget(
                    &mut away_report,
                    &poly.away_book,
                    away_prior_filled,
                    away_max_anchor,
                    available_after_fills,
                    spec,
                    "game_budget_exhausted",
                );
                let rem =
                    round2_floor((available_after_fills - away_report.recommended_usd).max(0.0));
                cap_outcome_report_to_budget(
                    &mut home_report,
                    &poly.home_book,
                    home_prior_filled,
                    home_max_anchor,
                    rem,
                    spec,
                    "game_budget_exhausted",
                );
            } else {
                cap_outcome_report_to_budget(
                    &mut home_report,
                    &poly.home_book,
                    home_prior_filled,
                    home_max_anchor,
                    available_after_fills,
                    spec,
                    "game_budget_exhausted",
                );
                let rem =
                    round2_floor((available_after_fills - home_report.recommended_usd).max(0.0));
                cap_outcome_report_to_budget(
                    &mut away_report,
                    &poly.away_book,
                    away_prior_filled,
                    away_max_anchor,
                    rem,
                    spec,
                    "game_budget_exhausted",
                );
            }
        }
        (true, false) => {
            cap_outcome_report_to_budget(
                &mut away_report,
                &poly.away_book,
                away_prior_filled,
                away_max_anchor,
                available_after_fills,
                spec,
                "game_budget_exhausted",
            );
        }
        (false, true) => {
            cap_outcome_report_to_budget(
                &mut home_report,
                &poly.home_book,
                home_prior_filled,
                home_max_anchor,
                available_after_fills,
                spec,
                "game_budget_exhausted",
            );
        }
        (false, false) => {}
    }

    GameScanReport {
        date_iso: poly.date_iso.clone(),
        away_team: poly.away_team.clone(),
        home_team: poly.home_team.clone(),
        poly_slug: poly.slug.clone(),
        kalshi_event_ticker: kalshi.map(|k| k.event_ticker.clone()),
        poly_rules_text: poly.description.clone(),
        kalshi_away_rules_text: kalshi.and_then(|k| k.away_rules_text.clone()),
        kalshi_home_rules_text: kalshi.and_then(|k| k.home_rules_text.clone()),
        clock_window,
        poly_venue_settled: poly.poly_venue_settled,
        poly_accepting_orders: poly.poly_accepting_orders,
        rule_verdict,
        volume_24h_usd: poly.volume_24h_usd.map(round2),
        max_per_game_usd: spec.max_per_game_usd,
        injuries_verified,
        away_out_count: input.away_out_count,
        home_out_count: input.home_out_count,
        event_checkpoint: None,
        away_report,
        home_report,
    }
}

pub(crate) fn is_valid_live_anchor_prob(p: f64) -> bool {
    p.is_finite() && p > 0.01 && p < 0.99
}

pub(crate) fn max_valid_live_anchor(
    kalshi_mid: Option<f64>,
    sportsbook_prob: Option<f64>,
) -> Option<f64> {
    kalshi_mid
        .filter(|p| is_valid_live_anchor_prob(*p))
        .into_iter()
        .chain(sportsbook_prob.filter(|p| is_valid_live_anchor_prob(*p)))
        .reduce(f64::max)
}

pub(crate) fn active_net_edge(rep: &OutcomeDecisionReport) -> f64 {
    match rep.action {
        ExecutionAction::TakerShockSnipe => rep.net_taker_edge.unwrap_or(0.0),
        ExecutionAction::MakerZeroFeeBid => rep.net_maker_edge.unwrap_or(0.0),
        ExecutionAction::NoTrade => 0.0,
    }
}

fn cap_outcome_report_to_budget(
    rep: &mut OutcomeDecisionReport,
    book: &OutcomeOrderBook,
    prior_side_filled_usd: f64,
    max_live_anchor: f64,
    budget_usd: f64,
    spec: &NbaCrossMarketSpec,
    exhausted_reason: &str,
) {
    if rep.recommended_usd <= budget_usd {
        return;
    }
    if budget_usd < 10.0 {
        rep.action = ExecutionAction::NoTrade;
        rep.recommended_usd = 0.0;
        rep.reason = exhausted_reason.to_owned();
        return;
    }
    match rep.action {
        ExecutionAction::MakerZeroFeeBid => {
            rep.recommended_usd = round2_floor(budget_usd);
        }
        ExecutionAction::TakerShockSnipe => {
            let fair_prob = rep.fair_prob_l2.unwrap_or(0.0);
            if let Some(verified) = resolve_verified_taker_with_budget(
                book,
                TakerBudgetTarget {
                    fair_prob,
                    prior_side_filled_usd,
                    budget_cap_usd: budget_usd,
                    max_live_anchor,
                },
                spec,
            ) {
                rep.recommended_usd = verified.notional_usd;
                rep.taker_vwap_ask = Some(verified.vwap_ask);
                rep.taker_v2_fee = Some(verified.v2_fee);
                rep.net_taker_edge = Some(verified.net_edge);
            } else {
                rep.action = ExecutionAction::NoTrade;
                rep.recommended_usd = 0.0;
                rep.reason = exhausted_reason.to_owned();
            }
        }
        ExecutionAction::NoTrade => {}
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VerifiedTakerExecution {
    pub notional_usd: f64,
    pub vwap_ask: f64,
    pub v2_fee: f64,
    pub net_edge: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct TakerBudgetTarget {
    pub fair_prob: f64,
    pub prior_side_filled_usd: f64,
    pub budget_cap_usd: f64,
    pub max_live_anchor: f64,
}

pub fn verify_taker_at_notional(
    book: &OutcomeOrderBook,
    fair_prob: f64,
    prior_side_filled_usd: f64,
    candidate_usd: f64,
    max_live_anchor: f64,
    spec: &NbaCrossMarketSpec,
) -> Option<VerifiedTakerExecution> {
    resolve_verified_taker_with_budget(
        book,
        TakerBudgetTarget {
            fair_prob,
            prior_side_filled_usd,
            budget_cap_usd: candidate_usd,
            max_live_anchor,
        },
        spec,
    )
}

fn feasible_taker_at_cents(
    book: &OutcomeOrderBook,
    target: TakerBudgetTarget,
    cents: u64,
    spec: &NbaCrossMarketSpec,
) -> Option<VerifiedTakerExecution> {
    if cents < 1000 {
        return None;
    }
    let notional_usd = (cents as f64) / 100.0;
    let exec = book.ask_execution_for_usd(
        notional_usd,
        spec.poly_taker_fee_rate,
        spec.poly_taker_fee_exponent,
    )?;
    let raw_eff_cost = exec.vwap_ask + exec.fee_per_share;
    let target_total_usd = compute_fractional_kelly_usd(target.fair_prob, raw_eff_cost, spec);
    let incremental_kelly_usd =
        round2_floor((target_total_usd - target.prior_side_filled_usd.max(0.0)).max(0.0));
    let incremental_kelly_cents = ((incremental_kelly_usd * 100.0) + 1e-9).floor() as u64;
    if cents > incremental_kelly_cents {
        return None;
    }
    let raw_net_edge = target.fair_prob - raw_eff_cost;
    if raw_net_edge + 1e-12 >= spec.min_net_taker_edge_prob
        && target.max_live_anchor + 1e-12 >= raw_eff_cost + 0.005
    {
        Some(VerifiedTakerExecution {
            notional_usd,
            vwap_ask: round6(exec.vwap_ask),
            v2_fee: round6(exec.fee_per_share),
            net_edge: round6(raw_net_edge),
        })
    } else {
        None
    }
}

pub fn resolve_verified_taker_with_budget(
    book: &OutcomeOrderBook,
    target: TakerBudgetTarget,
    spec: &NbaCrossMarketSpec,
) -> Option<VerifiedTakerExecution> {
    // Marketable limit Taker execution never sweeps ask rungs whose marginal all-in cost
    // meets or exceeds `fair_prob` (zero or negative marginal expected value).
    let mut positive_ev_ask_usd = 0.0;
    for lvl in &book.asks {
        let lvl_fee = polymarket_v2_taker_fee_per_share(
            lvl.price,
            spec.poly_taker_fee_rate,
            spec.poly_taker_fee_exponent,
        );
        if lvl.price + lvl_fee >= target.fair_prob {
            break;
        }
        positive_ev_ask_usd += lvl.price * lvl.size_shares;
    }

    let max_executable_usd = round2_floor(positive_ev_ask_usd)
        .min(round2_floor(book.total_ask_usd()))
        .min(round2_floor(target.budget_cap_usd.max(0.0)))
        .min(round2_floor(spec.max_per_game_usd.max(0.0)));
    if max_executable_usd < 10.0 {
        return None;
    }
    let max_cents = ((max_executable_usd * 100.0) + 1e-9).floor() as u64;
    let mut best = feasible_taker_at_cents(book, target, 1000, spec)?;
    if max_cents == 1000 {
        return Some(best);
    }
    if let Some(at_max) = feasible_taker_at_cents(book, target, max_cents, spec) {
        return Some(at_max);
    }
    let mut lo = 1000u64;
    let mut hi = max_cents;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if let Some(v) = feasible_taker_at_cents(book, target, mid, spec) {
            lo = mid;
            best = v;
        } else {
            hi = mid;
        }
    }
    Some(best)
}

pub(crate) fn compute_fractional_kelly_usd(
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
        poly_ask_levels: input.book.asks.clone(),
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
