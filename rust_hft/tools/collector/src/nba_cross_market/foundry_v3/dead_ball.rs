//! The pregame model cannot authorize a Q4 quote. Publish the current book first,
//! then project only bounded maker assessments from that book and validate them.
use super::*;
use crate::nba_cross_market::model::{is_valid_live_anchor_prob, logit, sigmoid};

pub(super) struct Evaluated {
    decision: OntologyAdjudicatedInPlayDecision,
    forecast: Value,
}

impl DeadBallCandidate {
    // MondayV3 3.20.3 can join hour-old regimes by underlying. Recompute only
    // the anchor from the submitted book and the preferred current venue.
    fn frame_anchor(&self, built: &BuiltMondayV3Projection) -> Option<f64> {
        let regimes = &built
            .ordered_batches
            .iter()
            .find(|b| b.source == "MarketRegimeSource")?
            .rows;
        let quote = |id: &str| {
            regimes.iter().map(|r| &r["properties"]).find(|p| {
                p["marketRef"] == id
                    && p["eventAt"] == built.observed_iso
                    && p["knownAt"] == built.observed_iso
                    && p["evidenceDigest"] == built.frame_sha256
                    && p["regimeState"] == "normal"
            })
        };
        let poly = quote(self.markets.first()?)?;
        let bid = poly["bidPrice"].as_str()?.parse::<f64>().ok()?;
        let ask = poly["askPrice"].as_str()?.parse::<f64>().ok()?;
        if !(0.0 < bid && bid < ask && ask < 1.0) {
            return None;
        }
        let poly_logit = logit((bid + ask) / 2.0);
        // The builder orders venues as Poly, then Kalshi, then sportsbook.
        let mixed = if let Some(id) = self.markets.get(1) {
            let mid = quote(id)?["midPrice"].as_str()?.parse::<f64>().ok()?;
            if !is_valid_live_anchor_prob(mid) {
                return None;
            }
            0.60 * logit(mid) + 0.40 * poly_logit
        } else {
            poly_logit
        };
        Some((sigmoid(mixed) * 1_000_000.0).round() / 1_000_000.0)
    }

    fn assess(&self, item: &Value, built: &BuiltMondayV3Projection) -> Option<Evaluated> {
        let forecast = &item["forecastAssessment"];
        let price = item["makerBidQuote"].as_f64()?;
        let amount = item["recommendedUsd"].as_f64()?;
        let edge = item["netMakerEdgeBps"].as_f64()?;
        let posterior = forecast["posteriorProb"].as_f64()?;
        let anchor = forecast["marketAnchorProb"].as_f64()?;
        if item["underlyingId"] != self.underlying
            || item["instrumentId"] != self.instrument
            || item["executionMarketId"] != *self.markets.first()?
            || item["outcomeCode"] != self.team
            || item["riskState"] != "bounded"
            || item["rejectionReason"] != "none"
            || item["executable"] != false
            || forecast["assessedAt"] != built.observed_iso
            || (anchor - self.frame_anchor(built)?).abs() > 1e-9
            || forecast["domainArchetype"] != "sports_inplay"
            || forecast["windowRegime"] != "quiescent_safe"
            || forecast["invalidationShockVeto"] != false
            || forecast["cancelBeforeLiveResume"] != true
            || forecast["recommendedExecutionTier"] != "maker_zero_fee_bid"
            || (item["polyBid"].as_f64()? - self.bid).abs() > 1e-6
            || (item["polyAsk"].as_f64()? - self.ask).abs() > 1e-6
            || price < self.bid - 1e-6
            || price >= self.ask
            || amount <= 0.0
            || amount > self.budget
            || edge <= 0.0
            || posterior <= anchor
            || posterior >= 1.0
            || anchor <= 0.0
        {
            return None;
        }
        Some(Evaluated {
            decision: OntologyAdjudicatedInPlayDecision {
                opportunity_id: self.opportunity.clone(),
                underlying_id: self.underlying.clone(),
                poly_slug: self.slug.clone(),
                outcome_team: self.team.clone(),
                token_id: self.token.clone(),
                maker_bid_quote: price,
                recommended_usd: amount,
                posterior_prob: posterior,
                market_anchor_prob: anchor,
                net_maker_edge_bps: edge,
                recommended_execution_tier: "maker_zero_fee_bid".into(),
                cancel_before_live_resume: true,
                validation_passed: false,
                recommended_disposition: "reject_validation_gate".into(),
                causal_summary: forecast["causalSummary"].as_str()?.to_owned(),
            },
            forecast: forecast.clone(),
        })
    }
}

pub(super) fn maker_leg_key(opportunity: &str) -> String {
    format!("{}:0", opportunity.replacen("src:opp:", "src:oppleg:", 1))
}

fn append_candidate(slate: &mut BuiltMondayV3Projection, evaluated: &Evaluated) -> Result<()> {
    let d = &evaluated.decision;
    let amount = json!({"assetId":"USDC","amount":dec_unsigned(d.recommended_usd)});
    let leg_id = maker_leg_key(&d.opportunity_id);
    let parent = json!({"key": d.opportunity_id, "properties": {
        "title": format!("NBA END_Q3 {} maker", d.outcome_team),
        "programRef":slate.program_id, "paradigm":"prediction_parity",
        "opportunityFamily":"market_making", "horizonKind":"until_resolution",
        "atomicRequired":false, "isBenchmark":false, "executable":false,
        "detectedAt":slate.observed_iso, "knownAt":slate.observed_iso,
        "evidenceDigest":slate.frame_sha256, "sourceSystem":"monday:rust-nba-cross-market",
        "principal":amount, "estimatedEdgeBps":d.net_maker_edge_bps, "estimatedCostBps":0.0,
        "costCoverage":"complete", "costBreakdown":{"totalCostBps":0.0,"coverage":"complete",
            "venueFeeBps":0.0,"slippageBps":0.0},
        "riskProfile":{"netDeltaUsd":d.recommended_usd,"eventJumpMaxLossUsd":d.recommended_usd},
        "riskState":"bounded", "rejectionReason":"none", "forecastAssessment":evaluated.forecast
    }});
    let leg = json!({"key":leg_id, "properties":{
        "title":format!("Leg 0 Polymarket END_Q3 maker {}", d.outcome_team),
        "opportunityRef":d.opportunity_id,"legIndex":0,
        "marketRef":format!("src:market:polymarket:{}:{}", d.poly_slug, d.outcome_team),
        "mechanic":"clob_order","role":"trigger_maker","side":"buy",
        "entryPrice":dec_unsigned(d.maker_bid_quote),"size":amount,
        "verificationMethod":"top_of_book","entryAt":slate.observed_iso
    }});
    for (source, row) in [("OpportunitySource", parent), ("OpportunityLegSource", leg)] {
        let batch = slate
            .ordered_batches
            .iter_mut()
            .find(|b| b.source == source)
            .context("missing NBA candidate source")?;
        batch.rows.push(row);
    }
    Ok(())
}

pub(super) async fn evaluate(
    http: &Client,
    base_url: &str,
    cfg: &FoundryTargetConfig,
    built: &BuiltMondayV3Projection,
    game: &str,
) -> Result<Option<Evaluated>> {
    ensure!(
        built.options.event_checkpoints && built.options.market_quotes,
        "dead-ball projection disabled"
    );
    let response = foundry_post(
        http,
        base_url,
        &cfg.bearer_token,
        "/ontology/functions",
        &json!({
            "function":"EvaluateSportsInPlayReversal",
            "input":{"underlying":{"type":"Underlying","id":game},"asOf":built.observed_iso},
            "organization":cfg.organization,"ontology":cfg.ontology
        }),
    )
    .await?;
    let items = response["assessments"]
        .as_array()
        .context("missing Q4 assessments")?;
    // One maker per game. Do not spend the same remaining budget on both outcomes.
    let best = items
        .iter()
        .filter_map(|item| {
            let candidate = built
                .dead_ball_candidates
                .iter()
                .find(|c| c.underlying == game && item["outcomeCode"] == c.team)?;
            candidate.assess(item, built)
        })
        .max_by(|a, b| {
            a.decision
                .net_maker_edge_bps
                .total_cmp(&b.decision.net_maker_edge_bps)
        });
    Ok(best)
}

pub(super) fn candidate_slate(built: &BuiltMondayV3Projection) -> BuiltMondayV3Projection {
    let mut slate = built.clone();
    slate.time_series_points.clear();
    slate
        .ordered_batches
        .retain(|b| matches!(b.source, "OpportunitySource" | "OpportunityLegSource"));
    slate
        .relate_plans
        .retain(|plan| plan.domain == "Opportunity");
    // Start with deletion-only batches. Never replay pregame rows or links.
    for batch in &mut slate.ordered_batches {
        batch.rows.clear();
    }
    for plan in &mut slate.relate_plans {
        plan.object_ids.clear();
    }
    slate
}

pub(super) fn set_candidates(
    slate: &mut BuiltMondayV3Projection,
    makers: &[Evaluated],
) -> Result<()> {
    for assessment in makers {
        append_candidate(slate, assessment)?;
    }
    for plan in &mut slate.relate_plans {
        let source = format!("{}Source", plan.object_type);
        let batch = slate
            .ordered_batches
            .iter()
            .find(|b| b.source == source)
            .context("missing NBA candidate relation source")?;
        plan.object_ids = row_keys(&batch.rows)?;
    }
    Ok(())
}

// Rebuild the action from the journaled parent, never from a later scan.
pub(super) fn triage_input(row: &Value, observed_at: &str, hash: &str) -> Result<Value> {
    let id = row["key"].as_str().context("missing Q3 maker key")?;
    let props = &row["properties"];
    let forecast = &props["forecastAssessment"];
    ensure!(
        id.starts_with("src:opp:nba:")
            && bounded_candidate(props)
            && props["detectedAt"] == observed_at
            && props["evidenceDigest"] == hash
            && forecast["domainArchetype"] == "sports_inplay"
            && forecast["assessedAt"] == observed_at
            && forecast["windowRegime"] == "quiescent_safe"
            && forecast["recommendedExecutionTier"] == "maker_zero_fee_bid"
            && props["estimatedEdgeBps"]
                .as_f64()
                .is_some_and(|edge| edge > 0.0),
        "invalid Q3 maker checkpoint for {id}"
    );
    Ok(json!({
        "opportunity":{"type":"Opportunity","id":id},
        "riskState":"bounded","rejectionReason":"none",
        "triageNotes":forecast["causalSummary"],"estimatedEdgeBps":props["estimatedEdgeBps"],
        "totalCostBps":0.0,"forecastAssessment":forecast
    }))
}

pub(super) async fn validate(
    http: &Client,
    base_url: &str,
    cfg: &FoundryTargetConfig,
    built: &BuiltMondayV3Projection,
    evaluated: Vec<Evaluated>,
) -> Result<Vec<OntologyAdjudicatedInPlayDecision>> {
    let mut decisions = Vec::new();
    for Evaluated {
        mut decision,
        forecast,
    } in evaluated
    {
        let opportunity = json!({"type":"Opportunity","id":decision.opportunity_id});
        let validation = foundry_post(
            http,
            base_url,
            &cfg.bearer_token,
            "/ontology/functions",
            &json!({
                "function":"ValidatePredictionOpportunityTriage",
                "input":{"opportunity":opportunity,"asOf":built.observed_iso},
                "organization":cfg.organization,"ontology":cfg.ontology
            }),
        )
        .await?;
        if validation["valid"] == true
            && validation["opportunityId"] == decision.opportunity_id
            && validation["recommendedDisposition"] == "shadow_candidate"
            && validation["riskState"] == "bounded"
            && validation["rejectionReason"] == "none"
            && validation["executable"] == false
            && validation["forecastAssessment"] == forecast
        {
            decision.validation_passed = true;
            decision.recommended_disposition = "shadow_candidate".into();
            decisions.push(decision);
        }
    }
    Ok(decisions)
}
