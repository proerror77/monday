//! Pure-Rust NBA Cross-Market Prediction Parity Shadow Scanner & `MondayV3 3.5.9` Stream Pusher.
//!
//! Combines Polymarket Protocol V2 CLOB order books, Kalshi CFTC (`KXNBAGAME`) midpoints,
//! vig-free sportsbook moneyline consensus, and ESPN BPI / injury gates using Logit-Offset L2
//! weak-signal shrinkage. Emits read-only shadow snapshots and pushes 15 typed stream batches
//! plus native TimeSeries points into MDN Foundry `MondayV3 3.5.9` (`executable = false`).

pub mod foundry_v3;
pub mod ledger;
pub mod market_data;
pub mod model;
pub mod spec;

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::foundry_v3::{build_monday_v3_batches, ProjectionBuildInput};
    use super::ledger::{persist_scan_frame_and_ledger, reconcile_shadow_ledger, ShadowLedger};
    use super::market_data::{
        devig_two_way_moneylines, enrich_espn_anchor_from_summary, parse_kalshi_orderbook_mid,
        parse_polymarket_book, BookLevel, EspnGameAnchor, OutcomeOrderBook,
    };
    use super::model::{
        classify_clock_window, evaluate_outcome_weak_signals, verify_rule_alignment,
        OutcomeSignalInput,
    };
    use super::spec::{
        build_kalshi_nba_event_ticker, canonical_jcs_string, normalize_espn_team_abbr,
        polymarket_v2_taker_fee_per_share, ClockSafetyWindow, ExecutionAction, NbaCrossMarketSpec,
        RuleAlignmentVerdict,
    };

    fn passing_rules() -> RuleAlignmentVerdict {
        RuleAlignmentVerdict {
            passed: true,
            poly_includes_overtime: true,
            kalshi_aligned: true,
            postponement_clause_note: "ok".to_owned(),
            block_reason: None,
        }
    }

    #[test]
    fn polymarket_v2_fee_curve_peaks_at_fifty_cents_and_vanishes_at_bounds() {
        let mid_fee = polymarket_v2_taker_fee_per_share(0.50, 0.05, 1.0);
        assert!((mid_fee - 0.0125).abs() < 1e-9);
        let tail_fee = polymarket_v2_taker_fee_per_share(0.90, 0.05, 1.0);
        assert!((tail_fee - 0.0045).abs() < 1e-9);
        assert_eq!(polymarket_v2_taker_fee_per_share(0.0, 0.05, 1.0), 0.0);
        assert_eq!(polymarket_v2_taker_fee_per_share(1.0, 0.05, 1.0), 0.0);
    }

    #[test]
    fn polymarket_and_kalshi_books_sort_to_true_inside_quote() {
        let raw_poly = json!({
            "asset_id": "tok-1",
            "bids": [{"price": "0.01", "size": "500"}, {"price": "0.62", "size": "300"}],
            "asks": [{"price": "0.99", "size": "500"}, {"price": "0.63", "size": "250"}]
        });
        let book = parse_polymarket_book(&raw_poly).expect("valid poly book");
        assert_eq!(book.best_bid(), Some(0.62));
        assert_eq!(book.best_ask(), Some(0.63));
        assert!((book.mid_price().expect("mid") - 0.625).abs() < 1e-9);

        let raw_kalshi = json!({
            "orderbook_fp": {
                "yes_dollars": [["0.1000", "50.0"], ["0.6300", "200.0"]],
                "no_dollars": [["0.0500", "50.0"], ["0.3600", "180.0"]]
            }
        });
        let k_mid = parse_kalshi_orderbook_mid(&raw_kalshi).expect("kalshi mid");
        // yes_bid = 0.63, yes_ask = 1.0 - 0.36 = 0.64 -> mid = 0.635
        assert!((k_mid - 0.635).abs() < 1e-9);
    }

    #[test]
    fn team_normalization_kalshi_ticker_and_devig_math_are_exact() {
        assert_eq!(normalize_espn_team_abbr("gs"), "GSW");
        assert_eq!(normalize_espn_team_abbr("no"), "NOP");
        assert_eq!(normalize_espn_team_abbr("wsh"), "WAS");
        assert_eq!(normalize_espn_team_abbr("utah"), "UTA");
        assert_eq!(
            build_kalshi_nba_event_ticker("2026-12-23", "den", "lal").expect("ticker"),
            "KXNBAGAME-26DEC23DENLAL"
        );

        let (p_away, p_home) = devig_two_way_moneylines(140.0, -165.0).expect("devig");
        assert!((p_away + p_home - 1.0).abs() < 1e-9);
        assert!(p_home > 0.59 && p_home < 0.61);

        let mut anchor = EspnGameAnchor {
            away_team: "DET".to_owned(),
            home_team: "ATL".to_owned(),
            state: "pre".to_owned(),
            tipoff_utc_ms: None,
            away_sportsbook_prob: None,
            home_sportsbook_prob: None,
            away_bpi_prob: None,
            home_bpi_prob: None,
        };
        enrich_espn_anchor_from_summary(
            &mut anchor,
            &json!({
                "pickcenter": [{"awayTeamOdds": {"moneyLine": 102}, "homeTeamOdds": {"moneyLine": -121}}],
                "predictor": {"awayTeam": {"gameProjection": "48.1"}, "homeTeam": {"gameProjection": "51.9"}}
            }),
        );
        assert!(anchor.away_sportsbook_prob.is_some());
        assert!((anchor.home_bpi_prob.expect("bpi") - 0.519).abs() < 1e-6);
    }

    #[test]
    fn injury_gate_mutes_stale_positive_bpi_and_prevents_false_snipe() {
        let spec = NbaCrossMarketSpec::default();
        let book = OutcomeOrderBook::from_unsorted_levels(
            "okc-tok",
            vec![BookLevel {
                price: 0.48,
                size_shares: 5_000.0,
            }],
            vec![BookLevel {
                price: 0.49,
                size_shares: 5_000.0,
            }],
        );
        let rules = passing_rules();
        // OKC has 5 Outs vs NOP 2 Outs; Kalshi & Sportsbook repriced to ~0.485, static BPI stuck at 0.663.
        let rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "OKC",
                book: &book,
                kalshi_mid: Some(0.485),
                sportsbook_prob: Some(0.491),
                bpi_prob: Some(0.663),
                team_out_count: 5,
                opp_out_count: 2,
                volume_24h_usd: 25_000.0,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(rep.action, ExecutionAction::NoTrade);
        assert!(rep.fair_prob_l2.expect("fair") < 0.49);
    }

    #[test]
    fn quiet_one_cent_spread_does_not_trigger_maker_but_real_dislocation_selects_tier() {
        let spec = NbaCrossMarketSpec::default();
        let rules = passing_rules();
        let quiet_book = OutcomeOrderBook::from_unsorted_levels(
            "bos-tok",
            vec![BookLevel {
                price: 0.50,
                size_shares: 5_000.0,
            }],
            vec![BookLevel {
                price: 0.51,
                size_shares: 5_000.0,
            }],
        );
        // Fair ~0.512 -> mid_alpha = 0.7c < 1.2c -> must stay NoTrade!
        let quiet = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "BOS",
                book: &quiet_book,
                kalshi_mid: Some(0.515),
                sportsbook_prob: Some(0.515),
                bpi_prob: Some(0.515),
                team_out_count: 0,
                opp_out_count: 0,
                volume_24h_usd: 30_000.0,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(quiet.action, ExecutionAction::NoTrade);

        // Moderate dislocation (~2.5c above mid): fails 1.25c V2 taker fee + 1.8c hurdle, passes zero-fee Maker!
        let maker_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "LAL",
                book: &OutcomeOrderBook::from_unsorted_levels(
                    "lal-tok",
                    vec![BookLevel {
                        price: 0.62,
                        size_shares: 10_000.0,
                    }],
                    vec![BookLevel {
                        price: 0.63,
                        size_shares: 10_000.0,
                    }],
                ),
                kalshi_mid: Some(0.642),
                sportsbook_prob: Some(0.645),
                bpi_prob: Some(0.660),
                team_out_count: 0,
                opp_out_count: 1,
                volume_24h_usd: 40_000.0,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(maker_rep.action, ExecutionAction::MakerZeroFeeBid);
        assert!(maker_rep.recommended_usd >= 10.0);

        // Large shock dislocation (~9c above ask): passes V2 taker fee + hurdle -> TakerShockSnipe!
        let taker_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "ATL",
                book: &OutcomeOrderBook::from_unsorted_levels(
                    "atl-tok",
                    vec![BookLevel {
                        price: 0.51,
                        size_shares: 8_000.0,
                    }],
                    vec![BookLevel {
                        price: 0.52,
                        size_shares: 8_000.0,
                    }],
                ),
                kalshi_mid: Some(0.62),
                sportsbook_prob: Some(0.63),
                bpi_prob: Some(0.61),
                team_out_count: 0,
                opp_out_count: 3,
                volume_24h_usd: 40_000.0,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(taker_rep.action, ExecutionAction::TakerShockSnipe);
        assert!(taker_rep.recommended_usd > 50.0);
    }

    #[test]
    fn clock_freeze_rule_check_hash_chain_and_monday_v3_projection_preserve_invariants() {
        let now_ms = 1_798_006_800_000_i64; // 2026-12-23T06:20:00Z
        assert_eq!(
            classify_clock_window(Some("pre"), Some(now_ms + 120_000), now_ms, 180),
            ClockSafetyWindow::TipoffFreeze
        );
        let bad_rule = verify_rule_alignment("Market settles on regulation only (excludes overtime).", None);
        assert!(!bad_rule.passed);

        let spec = NbaCrossMarketSpec::default();
        let rules = passing_rules();
        let away_book = OutcomeOrderBook {
            token_id: "det-empty".to_owned(),
            bids: Vec::new(),
            asks: Vec::new(),
        };
        let home_book = OutcomeOrderBook::from_unsorted_levels(
            "atl-tok",
            vec![BookLevel {
                price: 0.51,
                size_shares: 6_000.0,
            }],
            vec![BookLevel {
                price: 0.52,
                size_shares: 6_000.0,
            }],
        );
        let away_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "DET",
                book: &away_book,
                kalshi_mid: Some(0.41),
                sportsbook_prob: Some(0.405),
                bpi_prob: None,
                team_out_count: 3,
                opp_out_count: 0,
                volume_24h_usd: 25_000.0,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        let home_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "ATL",
                book: &home_book,
                kalshi_mid: Some(0.62),
                sportsbook_prob: Some(0.625),
                bpi_prob: Some(0.60),
                team_out_count: 0,
                opp_out_count: 3,
                volume_24h_usd: 25_000.0,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );

        let game = super::model::GameScanReport {
            date_iso: "2026-12-23".to_owned(),
            away_team: "DET".to_owned(),
            home_team: "ATL".to_owned(),
            poly_slug: "nba-det-atl-2026-12-23".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC23DETATL".to_owned()),
            clock_window: ClockSafetyWindow::PreGameSafe,
            rule_verdict: rules,
            volume_24h_usd: 25_000.0,
            away_out_count: 3,
            home_out_count: 0,
            away_report: away_rep,
            home_report: home_rep,
        };

        let dir = tempdir().expect("tempdir");
        let (frame1, ledger1, count1) = persist_scan_frame_and_ledger(
            dir.path(),
            "2026-12-23",
            &spec,
            vec![game.clone()],
            now_ms,
        )
        .expect("persist frame 1");
        assert_eq!(count1, 1);
        assert_eq!(frame1.prev_frame_sha256, "0".repeat(64));
        assert_eq!(ledger1.filled_positions.len(), 1);

        let (frame2, _ledger2, count2) = persist_scan_frame_and_ledger(
            dir.path(),
            "2026-12-23",
            &spec,
            vec![game],
            now_ms + 60_000,
        )
        .expect("persist frame 2");
        assert_eq!(count2, 2);
        assert_eq!(frame2.prev_frame_sha256, frame1.frame_sha256);

        // Verify JCS canonicalization normalizes 0.0 -> "0" for cross-language digest parity
        assert_eq!(canonical_jcs_string(&json!({"b": 0.0, "a": 1})), "{\"a\":1,\"b\":0}");

        // Project into MondayV3 3.5.9 batches and verify strict airgap + missing-book preservation + datasource binding
        let built = build_monday_v3_batches(&ProjectionBuildInput {
            frame: &frame2,
            ledger: &ShadowLedger::default(),
            frame_count: count2,
            code_digest: &"a".repeat(64),
            now_utc_ms: now_ms + 65_000,
            max_stale_ms: 900_000,
        })
        .expect("valid MondayV3 projection");

        assert_eq!(built.ontology_version, "3.5.9");
        assert_eq!(built.program_id, "src:program:nba-cross-market-l2-v1:2026-12");
        assert_eq!(built.mandate_id, "src:mandate:nba-cross-market-shadow:2026-12");
        assert!(built
            .time_series_points
            .iter()
            .all(|pt| pt.datasource.ends_with("Source")));
        assert_eq!(built.relate_plans.len(), 10);

        let opp_batch = built
            .ordered_batches
            .iter()
            .find(|b| b.source == "OpportunitySource")
            .expect("OpportunitySource");
        assert!(opp_batch
            .rows
            .iter()
            .all(|r| r.pointer("/properties/executable") == Some(&json!(false))));

        let reg_batch = built
            .ordered_batches
            .iter()
            .find(|b| b.source == "MarketRegimeSource")
            .expect("MarketRegimeSource");
        let empty_det_reg = reg_batch
            .rows
            .iter()
            .find(|r| r.get("key") == Some(&json!("src:regime:polymarket:nba-det-atl-2026-12-23:DET")))
            .expect("DET regime");
        assert!(empty_det_reg.pointer("/properties/bidPrice").is_none());
        assert!(empty_det_reg.pointer("/properties/askPrice").is_none());
        assert_eq!(
            empty_det_reg.pointer("/properties/regimeState"),
            Some(&json!("illiquid"))
        );

        // Verify ledger tipoff-freeze cancel behavior
        let mut l = ShadowLedger::default();
        l.open_maker_quotes.insert(
            "nba-det-atl-2026-12-23:DET".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-det-atl-2026-12-23:DET".to_owned(),
                poly_slug: "nba-det-atl-2026-12-23".to_owned(),
                team: "DET".to_owned(),
                token_id: "tok".to_owned(),
                bid_price: 0.46,
                notional_usd: 25.0,
                fair_prob_at_quote: 0.48,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let mut frozen_game = frame2.games[0].clone();
        frozen_game.clock_window = ClockSafetyWindow::TipoffFreeze;
        reconcile_shadow_ledger(&mut l, &[frozen_game], now_ms + 70_000);
        assert!(l.open_maker_quotes.is_empty());
        assert_eq!(l.canceled_quotes.len(), 1);
    }
}
