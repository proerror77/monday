//! Pure-Rust NBA Cross-Market Prediction Parity Shadow Scanner & `MondayV3` Stream Pusher.
//!
//! Combines Polymarket Protocol V2 CLOB order books, Kalshi CFTC (`KXNBAGAME`) midpoints,
//! vig-free sportsbook moneyline consensus, and ESPN BPI / injury gates using Logit-Offset L2
//! weak-signal shrinkage. Keeps quote frames local and projects changed market facts
//! and non-executable, bounded research candidates into MondayV3.

pub mod breaking_injury_stream;
pub mod foundry_v3;
pub mod inplay_ontology;
pub mod l2_inplay_tape;
pub mod ledger;
pub mod market_data;
pub mod model;
pub mod shock_foundry_v3;
pub mod spec;
pub mod ws_shock_recorder;

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::tempdir;

    use super::foundry_v3::{
        assert_live_ontology_storage_boundary, batch_requires_index_poll, build_monday_v3_batches,
        push_projection_to_foundry, write_shadow_etl_snapshot, FoundryTargetConfig,
        ProjectionBuildInput, SubmittedBatchReceipt, FORBIDDEN_LIVE_SHADOW_SOURCES,
        NBA_ADDRESSED_DIRECTIVES, ONTOLOGY_VERSION, SHADOW_ETL_SCHEMA_VERSION,
    };
    use super::ledger::{
        load_replayed_shadow_ledger, persist_acquisition_failure_cancel,
        persist_scan_frame_and_ledger, reconcile_shadow_ledger, ShadowLedger, StateDirWriterLock,
    };
    use super::market_data::{
        devig_two_way_moneylines, enrich_espn_anchor_from_summary,
        extract_polymarket_moneyline_tokens, nba_team_code_from_label, parse_espn_injuries_payload,
        parse_espn_scoreboard_event, parse_kalshi_orderbook_mid, parse_polymarket_book, BookLevel,
        EspnGameAnchor, EspnNbaContext, KalshiNbaGame, OutcomeOrderBook, PolymarketNbaGame,
    };
    use super::model::{
        classify_clock_window, evaluate_aligned_game, evaluate_outcome_weak_signals,
        verify_rule_alignment, AlignedGameInput, OutcomeSignalInput,
    };
    use super::spec::{
        build_kalshi_nba_event_ticker, canonical_jcs_string, normalize_espn_team_abbr,
        polymarket_v2_taker_fee_per_share, ClockSafetyWindow, ExecutionAction, NbaCrossMarketSpec,
        RuleAlignmentVerdict,
    };

    fn passing_rules() -> RuleAlignmentVerdict {
        verify_rule_alignment(
            "Market resolves on official NBA final score including overtime.",
            None,
        )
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
            live_status: None,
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
                team_out_count: Some(5),
                opp_out_count: Some(2),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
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
                team_out_count: Some(0),
                opp_out_count: Some(0),
                volume_24h_usd: Some(30_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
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
                team_out_count: Some(0),
                opp_out_count: Some(1),
                volume_24h_usd: Some(40_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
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
                team_out_count: Some(0),
                opp_out_count: Some(3),
                volume_24h_usd: Some(40_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(taker_rep.action, ExecutionAction::TakerShockSnipe);
        assert!(taker_rep.recommended_usd > 50.0);
    }

    fn projection_game(clock_window: ClockSafetyWindow) -> super::model::GameScanReport {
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
                team_out_count: Some(3),
                opp_out_count: Some(0),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window,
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
                team_out_count: Some(0),
                opp_out_count: Some(3),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window,
                rule_verdict: &rules,
            },
            &spec,
        );

        super::model::GameScanReport {
            date_iso: "2026-12-23".to_owned(),
            away_team: "DET".to_owned(),
            home_team: "ATL".to_owned(),
            poly_slug: "nba-det-atl-2026-12-23".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC23DETATL".to_owned()),
            poly_rules_text: "Includes overtime.".to_owned(),
            kalshi_away_rules_text: Some("Includes overtime.".to_owned()),
            kalshi_home_rules_text: Some("Includes overtime.".to_owned()),
            clock_window,
            poly_venue_settled: false,
            poly_accepting_orders: true,
            rule_verdict: rules,
            volume_24h_usd: Some(25_000.0),
            max_per_game_usd: spec.max_per_game_usd,
            injuries_verified: true,
            away_out_count: Some(3),
            home_out_count: Some(0),
            event_checkpoint: None,
            away_report: away_rep,
            home_report: home_rep,
        }
    }

    #[test]
    fn routine_clock_windows_keep_quotes_and_rejected_candidates_local() {
        use super::foundry_v3::ProjectionOptions;
        use super::inplay_ontology::EventCheckpointPayload;
        for (clock, quiet) in [
            (ClockSafetyWindow::TipoffFreeze, false),
            (ClockSafetyWindow::InPlayLive, false),
            (ClockSafetyWindow::InPlayLive, true),
        ] {
            let mut game = projection_game(clock);
            game.event_checkpoint = Some(EventCheckpointPayload {
                domain_archetype: "sports_inplay".into(),
                lifecycle_stage: "in_play".into(),
                window_regime: if quiet { "quiescent_safe" } else { "frozen" }.into(),
                checkpoint_code: "END_Q3".into(),
                invalidation_shock: false,
                shock_summary: None,
                domain_context_json: None,
                observed_at: "2026-12-23T06:20:00Z".into(),
                known_at: None,
            });
            let dir = tempdir().unwrap();
            let at = 1_798_006_800_000;
            let (frame, ledger, frame_count) = persist_scan_frame_and_ledger(
                dir.path(),
                "2026-12-23",
                &NbaCrossMarketSpec::default(),
                vec![game],
                at,
            )
            .unwrap();
            let project = |options| {
                build_monday_v3_batches(&ProjectionBuildInput {
                    options,
                    frame: &frame,
                    ledger: &ledger,
                    frame_count,
                    code_digest: &"c".repeat(64),
                    now_utc_ms: at,
                    max_stale_ms: 900_000,
                })
                .unwrap()
            };
            let built = project(ProjectionOptions::default());
            assert_live_ontology_storage_boundary(&built).unwrap();
            for batch in &built.ordered_batches {
                for row in &batch.rows {
                    let props = &row["properties"];
                    match batch.source {
                        "MarketRegimeSource" => {
                            let quoted = !row["key"].as_str().unwrap().ends_with(":DET")
                                || !row["key"].as_str().unwrap().contains(":polymarket:");
                            let expected = if quiet && quoted {
                                "normal"
                            } else {
                                "illiquid"
                            };
                            assert_eq!(props["regimeState"], expected);
                            for field in [
                                "bidPrice",
                                "askPrice",
                                "midPrice",
                                "spreadBps",
                                "pricingSurface",
                            ] {
                                assert!(props.get(field).is_none());
                            }
                        }
                        "UnderlyingSource" => assert!(props.get("eventCheckpoint").is_none()),
                        "OpportunitySource" | "OpportunityLegSource" => {
                            panic!("pregame gate bypassed")
                        }
                        _ => {}
                    }
                }
            }
            let debug = project(ProjectionOptions {
                timeseries: true,
                market_quotes: true,
                event_checkpoints: true,
            });
            assert_live_ontology_storage_boundary(&debug).unwrap();
            assert_eq!(debug.time_series_points.len(), 3);
            assert!(debug
                .time_series_points
                .iter()
                .all(|p| p.datasource == "MarketSource" && p.sync == "market-mid-price"));
            assert!(debug
                .ordered_batches
                .iter()
                .any(|b| b.source == "UnderlyingSource"
                    && b.rows
                        .iter()
                        .any(|r| r["properties"]["eventCheckpoint"].is_object())));
            let raw = debug
                .ordered_batches
                .iter()
                .find(|b| b.source == "MarketRegimeSource")
                .unwrap();
            assert!(raw
                .rows
                .iter()
                .any(|r| r["properties"]["bidPrice"].is_string()));
            assert_eq!(
                raw.rows,
                built
                    .shadow_etl_batches
                    .iter()
                    .find(|b| b.source == "MarketRegimeSource")
                    .unwrap()
                    .rows
            );
        }
    }

    #[test]
    fn clock_freeze_rule_check_hash_chain_and_monday_v3_projection_preserve_invariants() {
        let now_ms = 1_798_006_800_000_i64; // 2026-12-23T06:20:00Z
        assert_eq!(
            classify_clock_window(Some("pre"), Some(now_ms + 120_000), now_ms, 180),
            ClockSafetyWindow::TipoffFreeze
        );
        let bad_rule = verify_rule_alignment(
            "Market settles on regulation only (excludes overtime).",
            None,
        );
        assert!(!bad_rule.passed);

        let spec = NbaCrossMarketSpec::default();
        let game = projection_game(ClockSafetyWindow::PreGameSafe);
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
        assert_eq!(
            canonical_jcs_string(&json!({"b": 0.0, "a": 1})),
            "{\"a\":1,\"b\":0}"
        );

        // Check the live boundary and the local evidence for the missing book.
        let built = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &frame2,
            ledger: &ShadowLedger::default(),
            frame_count: count2,
            code_digest: &"a".repeat(64),
            now_utc_ms: now_ms + 65_000,
            max_stale_ms: 900_000,
        })
        .expect("valid MondayV3 projection");

        let market_rows = &built
            .ordered_batches
            .iter()
            .find(|b| b.source == "MarketSource")
            .unwrap()
            .rows;
        assert_eq!(market_rows.len(), 6);
        for row in market_rows {
            assert!(row["properties"].get("spreadBpsSeries").is_none());
            if row["properties"]["venueRef"] == "src:market:polymarket" {
                assert!(row["properties"].get("feePpm").is_none());
            }
        }
        assert!(built.time_series_points.is_empty());
        assert_eq!(built.ontology_version, ONTOLOGY_VERSION);
        assert_eq!(ONTOLOGY_VERSION, "3.20.3");
        assert_eq!(NBA_ADDRESSED_DIRECTIVES.len(), 7);
        assert_eq!(
            built.program_id,
            "src:program:nba-cross-market-l2-v1:2026-12"
        );
        assert_eq!(
            built.mandate_id,
            "src:mandate:nba-cross-market-shadow:2026-12"
        );
        assert_eq!(built.ordered_batches.len(), 9);
        assert_eq!(built.shadow_etl_batches.len(), 9);
        assert!(built
            .ordered_batches
            .iter()
            .all(|b| !FORBIDDEN_LIVE_SHADOW_SOURCES.contains(&b.source)));
        assert_eq!(built.shadow_time_series_points.len(), 2);
        assert_eq!(built.relate_plans.len(), 8);
        let program_plans: Vec<_> = built
            .relate_plans
            .iter()
            .filter(|p| p.object_type == "PlaybookProgram")
            .map(|p| p.relation_names.clone())
            .collect();
        assert_eq!(
            program_plans,
            vec![
                Some(vec!["targetUnderlyings"]),
                Some(vec!["addressedDirectives"]),
            ]
        );
        assert_live_ontology_storage_boundary(&built).expect("live ontology boundary clean");

        let prog_batch = built
            .ordered_batches
            .iter()
            .find(|b| b.source == "PlaybookProgramSource")
            .expect("PlaybookProgramSource");
        assert_eq!(
            prog_batch.rows[0].pointer("/properties/addressedDirectiveRefs"),
            Some(&json!(NBA_ADDRESSED_DIRECTIVES))
        );

        // Verify Shadow ETL snapshot writer produces valid `monday.shadow_etl_snapshot.v1`
        let etl_dir = tempdir().expect("etl tempdir");
        let etl_receipt =
            write_shadow_etl_snapshot(&built, etl_dir.path()).expect("write shadow etl");
        assert_eq!(etl_receipt.schema_version, SHADOW_ETL_SCHEMA_VERSION);
        assert_eq!(etl_receipt.redirected_source_count, 6);
        assert_eq!(etl_receipt.time_series_point_count, 2);
        assert!(etl_receipt.snapshot_path.exists());
        assert!(etl_receipt.ledger_path.exists());

        // Verify fail-closed boundary guard rejects simulated shadow batches injected into live Ontology
        let mut polluted = built.clone();
        polluted
            .ordered_batches
            .push(built.shadow_etl_batches[0].clone());
        assert!(assert_live_ontology_storage_boundary(&polluted).is_err());

        let opp_batch = built
            .ordered_batches
            .iter()
            .find(|b| b.source == "OpportunitySource")
            .expect("OpportunitySource");
        assert_eq!(opp_batch.rows.len(), 1);
        let eligible = &opp_batch.rows[0];
        assert_eq!(eligible["properties"]["isBenchmark"], false);
        assert_eq!(eligible["properties"]["riskState"], "bounded");
        let legs = &built
            .ordered_batches
            .iter()
            .find(|b| b.source == "OpportunityLegSource")
            .unwrap()
            .rows;
        assert_eq!(legs.len(), 2);
        assert!(legs
            .iter()
            .all(|row| row["properties"]["opportunityRef"] == eligible["key"]));
        let local: serde_json::Value =
            serde_json::from_slice(&fs::read(&etl_receipt.snapshot_path).unwrap()).unwrap();
        let rejected = &local["batches"]["OpportunitySource"][0];
        assert_eq!(rejected["properties"]["isBenchmark"], true);
        assert_eq!(rejected["properties"]["riskState"], "rejected");
        assert_eq!(
            local["batches"]["OpportunityLegSource"][0]["properties"]["opportunityRef"],
            rejected["key"]
        );
        for (field, value) in [
            ("isBenchmark", json!(true)),
            ("riskState", json!("rejected")),
        ] {
            let mut invalid = built.clone();
            let opps = invalid
                .ordered_batches
                .iter_mut()
                .find(|b| b.source == "OpportunitySource")
                .unwrap();
            opps.rows[0]["properties"][field] = value;
            assert!(assert_live_ontology_storage_boundary(&invalid).is_err());
        }
        assert!(opp_batch
            .rows
            .iter()
            .all(
                |r| r.pointer("/properties/executable") == Some(&json!(false))
                    && r.pointer("/properties/mandateRef").is_none()
            ));

        let reg_batch = built
            .ordered_batches
            .iter()
            .find(|b| b.source == "MarketRegimeSource")
            .expect("MarketRegimeSource");
        let empty_det_reg = reg_batch
            .rows
            .iter()
            .find(|r| {
                r.get("key") == Some(&json!("src:regime:polymarket:nba-det-atl-2026-12-23:DET"))
            })
            .expect("DET regime");
        assert!(empty_det_reg.pointer("/properties/bidPrice").is_none());
        assert!(empty_det_reg.pointer("/properties/askPrice").is_none());
        assert!(empty_det_reg.pointer("/properties/midPrice").is_none());
        assert!(empty_det_reg
            .pointer("/properties/pricingSurface/markPrice")
            .is_none());
        assert!(empty_det_reg
            .pointer("/properties/pricingSurface/probabilitySum")
            .is_none());
        assert_eq!(
            empty_det_reg.pointer("/properties/regimeState"),
            Some(&json!("illiquid"))
        );

        // Verify ledger tipoff-freeze cancel and vanished-scan quote sweep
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
        l.open_maker_quotes.insert(
            "nba-stale-closed-2026-12-22:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-stale-closed-2026-12-22:LAL".to_owned(),
                poly_slug: "nba-stale-closed-2026-12-22".to_owned(),
                team: "LAL".to_owned(),
                token_id: "tok-lal".to_owned(),
                bid_price: 0.61,
                notional_usd: 30.0,
                fair_prob_at_quote: 0.63,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let mut frozen_game = frame2.games[0].clone();
        frozen_game.clock_window = ClockSafetyWindow::TipoffFreeze;
        reconcile_shadow_ledger(&mut l, &[frozen_game], &spec, now_ms + 70_000);
        assert!(l.open_maker_quotes.is_empty());
        assert_eq!(l.canceled_quotes.len(), 2);
        assert!(l
            .canceled_quotes
            .iter()
            .any(|c| c.quote_key == "nba-stale-closed-2026-12-22:LAL"
                && c.reason == "missing_from_active_scan"));
    }

    #[test]
    fn word_boundary_team_aliases_prevent_hornets_nets_and_kings_gs_collisions() {
        let all_thirty = [
            ("Atlanta Hawks", "Hawks", "ATL"),
            ("Boston Celtics", "Celtics", "BOS"),
            ("Brooklyn Nets", "Nets", "BKN"),
            ("Charlotte Hornets", "Hornets", "CHA"),
            ("Chicago Bulls", "Bulls", "CHI"),
            ("Cleveland Cavaliers", "Cavs", "CLE"),
            ("Dallas Mavericks", "Mavericks", "DAL"),
            ("Denver Nuggets", "Nuggets", "DEN"),
            ("Detroit Pistons", "Pistons", "DET"),
            ("Golden State Warriors", "GS", "GSW"),
            ("Houston Rockets", "Rockets", "HOU"),
            ("Indiana Pacers", "Pacers", "IND"),
            ("Los Angeles Clippers", "LA Clippers", "LAC"),
            ("Los Angeles Lakers", "LA Lakers", "LAL"),
            ("Memphis Grizzlies", "Grizzlies", "MEM"),
            ("Miami Heat", "Heat", "MIA"),
            ("Milwaukee Bucks", "Bucks", "MIL"),
            ("Minnesota Timberwolves", "Wolves", "MIN"),
            ("New Orleans Pelicans", "NO", "NOP"),
            ("New York Knicks", "NY", "NYK"),
            ("Oklahoma City Thunder", "Thunder", "OKC"),
            ("Orlando Magic", "Magic", "ORL"),
            ("Philadelphia 76ers", "Sixers", "PHI"),
            ("Phoenix Suns", "Suns", "PHX"),
            ("Portland Trail Blazers", "Blazers", "POR"),
            ("Sacramento Kings", "Kings", "SAC"),
            ("San Antonio Spurs", "SA", "SAS"),
            ("Toronto Raptors", "Raptors", "TOR"),
            ("Utah Jazz", "Utah", "UTA"),
            ("Washington Wizards", "WSH", "WAS"),
        ];
        for (full, alias, expected) in all_thirty {
            assert_eq!(
                nba_team_code_from_label(full),
                Some(expected),
                "failed full={full}"
            );
            assert_eq!(
                nba_team_code_from_label(alias),
                Some(expected),
                "failed alias={alias}"
            );
        }
    }

    #[test]
    fn unverified_injury_feed_blocks_execution_and_taker_sizing_respects_book_depth() {
        let spec = NbaCrossMarketSpec::default();
        let rules = passing_rules();

        assert!(parse_espn_injuries_payload(&json!({})).is_none());
        assert!(parse_espn_injuries_payload(&json!({"injuries": []})).is_none());
        assert!(
            parse_espn_injuries_payload(&json!({
                "injuries": [{"displayName": "Los Angeles Lakers"}]
            }))
            .is_none(),
            "missing team injuries array must fail closed"
        );
        assert!(
            parse_espn_injuries_payload(&json!({
                "injuries": [{"displayName": "Los Angeles Lakers", "injuries": null}]
            }))
            .is_none(),
            "null team injuries field must fail closed"
        );
        assert!(
            parse_espn_injuries_payload(&json!({
                "injuries": [{"displayName": "Los Angeles Lakers", "injuries": [{}]}]
            }))
            .is_none(),
            "injury row missing status string must fail closed"
        );
        assert!(
            parse_espn_injuries_payload(&json!({
                "injuries": [{"displayName": "Unknown Expansion Club", "injuries": []}]
            }))
            .is_none(),
            "unrecognized team entry must fail closed"
        );
        let healthy_payload = json!({
            "injuries": [
                {"displayName": "Charlotte Hornets", "injuries": [{"status": "Out"}]},
                {"displayName": "Sacramento Kings", "injuries": []}
            ]
        });
        let parsed_inj = parse_espn_injuries_payload(&healthy_payload).expect("valid injuries");
        assert_eq!(parsed_inj.get("CHA"), Some(&1));
        assert_eq!(parsed_inj.get("SAC"), Some(&0));

        let partial_healthy_ctx = EspnNbaContext {
            games_by_pair: std::collections::HashMap::new(),
            out_counts_by_team: parsed_inj,
            injuries_feed_healthy: true,
        };
        assert_eq!(partial_healthy_ctx.verified_out_count("CHA"), Some(1));
        assert_eq!(partial_healthy_ctx.verified_out_count("SAC"), Some(0));
        assert_eq!(
            partial_healthy_ctx.verified_out_count("LAL"),
            None,
            "missing team must never be fabricated as Some(0)"
        );

        let unhealthy_ctx = EspnNbaContext::default();
        assert_eq!(unhealthy_ctx.verified_out_count("LAL"), None);

        // Unverified injury feed (`None`) must suppress BPI and block execution fail-closed
        let deep_book = OutcomeOrderBook::from_unsorted_levels(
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
        let unverified_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "OKC",
                book: &deep_book,
                kalshi_mid: Some(0.55),
                sportsbook_prob: Some(0.55),
                bpi_prob: Some(0.75),
                team_out_count: None,
                opp_out_count: None,
                volume_24h_usd: Some(40_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(unverified_rep.action, ExecutionAction::NoTrade);
        assert_eq!(unverified_rep.reason, "unverified_injury_feed");

        // Limited $75 ask depth at 0.52 with strong 0.75 anchors must cap Taker size to <= $75 (not $150!)
        let capped_book = OutcomeOrderBook::from_unsorted_levels(
            "sac-tok",
            vec![BookLevel {
                price: 0.51,
                size_shares: 2_000.0,
            }],
            vec![BookLevel {
                price: 0.52,
                size_shares: 75.0 / 0.52,
            }],
        );
        let capped_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "SAC",
                book: &capped_book,
                kalshi_mid: Some(0.75),
                sportsbook_prob: Some(0.75),
                bpi_prob: Some(0.75),
                team_out_count: Some(0),
                opp_out_count: Some(0),
                volume_24h_usd: Some(50_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &rules,
            },
            &spec,
        );
        assert_eq!(capped_rep.action, ExecutionAction::TakerShockSnipe);
        assert!(
            (capped_rep.recommended_usd - 75.0).abs() < 1e-6,
            "expected $75 cap, got {}",
            capped_rep.recommended_usd
        );
        assert!(capped_book
            .ask_vwap_for_usd(capped_rep.recommended_usd)
            .is_some());
    }

    #[test]
    fn ledger_replays_crash_interrupted_frames_and_foundry_rejects_missing_tx_id() {
        let now_ms = 1_798_006_800_000_i64;
        let spec = NbaCrossMarketSpec::default();
        let rules = passing_rules();

        let make_game = |lal_bid: f64, lal_ask: f64| -> super::model::GameScanReport {
            let lal_book = OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: lal_bid,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: lal_ask,
                    size_shares: 5_000.0,
                }],
            );
            let sac_book = OutcomeOrderBook::from_unsorted_levels(
                "sac-tok",
                vec![BookLevel {
                    price: 0.35,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: 0.36,
                    size_shares: 5_000.0,
                }],
            );
            let lal_rep = evaluate_outcome_weak_signals(
                &OutcomeSignalInput {
                    team: "LAL",
                    book: &lal_book,
                    kalshi_mid: Some(0.642),
                    sportsbook_prob: Some(0.645),
                    bpi_prob: Some(0.660),
                    team_out_count: Some(0),
                    opp_out_count: Some(1),
                    volume_24h_usd: Some(40_000.0),
                    existing_side_filled_usd: 0.0,
                    poly_accepting_orders: true,
                    clock_window: ClockSafetyWindow::PreGameSafe,
                    rule_verdict: &rules,
                },
                &spec,
            );
            let sac_rep = evaluate_outcome_weak_signals(
                &OutcomeSignalInput {
                    team: "SAC",
                    book: &sac_book,
                    kalshi_mid: Some(0.355),
                    sportsbook_prob: Some(0.355),
                    bpi_prob: Some(0.340),
                    team_out_count: Some(1),
                    opp_out_count: Some(0),
                    volume_24h_usd: Some(40_000.0),
                    existing_side_filled_usd: 0.0,
                    poly_accepting_orders: true,
                    clock_window: ClockSafetyWindow::PreGameSafe,
                    rule_verdict: &rules,
                },
                &spec,
            );
            super::model::GameScanReport {
                date_iso: "2026-12-23".to_owned(),
                away_team: "LAL".to_owned(),
                home_team: "SAC".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                kalshi_event_ticker: Some("KXNBAGAME-26DEC23LALSAC".to_owned()),
                poly_rules_text: "Includes overtime.".to_owned(),
                kalshi_away_rules_text: Some("Includes overtime.".to_owned()),
                kalshi_home_rules_text: Some("Includes overtime.".to_owned()),
                clock_window: ClockSafetyWindow::PreGameSafe,
                poly_venue_settled: false,
                poly_accepting_orders: true,
                rule_verdict: rules.clone(),
                volume_24h_usd: Some(40_000.0),
                max_per_game_usd: spec.max_per_game_usd,
                injuries_verified: true,
                away_out_count: Some(0),
                home_out_count: Some(1),
                event_checkpoint: None,
                away_report: lal_rep,
                home_report: sac_rep,
            }
        };

        let dir = tempdir().expect("tempdir");
        // Frame 1 places resting Maker bid on LAL at 0.62
        let (_f1, ledger1, _) = persist_scan_frame_and_ledger(
            dir.path(),
            "2026-12-23",
            &spec,
            vec![make_game(0.62, 0.63)],
            now_ms,
        )
        .expect("frame 1");
        assert_eq!(ledger1.open_maker_quotes.len(), 1);
        let stale_ledger_bytes =
            fs::read(dir.path().join("shadow_ledger.json")).expect("read ledger 1");

        // Frame 2 drops LAL ask to 0.62 (filling the resting 0.62 Maker bid), then simulate crash by restoring ledger 1!
        let (_f2, _ledger2, _) = persist_scan_frame_and_ledger(
            dir.path(),
            "2026-12-23",
            &spec,
            vec![make_game(0.61, 0.62)],
            now_ms + 30_000,
        )
        .expect("frame 2");
        fs::write(dir.path().join("shadow_ledger.json"), stale_ledger_bytes)
            .expect("simulate pre-ledger-write crash");

        // Frame 3 bounces LAL back to 0.62/0.63; replay MUST recover Frame 2's Maker fill!
        let (f3, recovered_ledger, count3) = persist_scan_frame_and_ledger(
            dir.path(),
            "2026-12-23",
            &spec,
            vec![make_game(0.62, 0.63)],
            now_ms + 60_000,
        )
        .expect("frame 3");
        assert_eq!(count3, 3);
        assert_eq!(recovered_ledger.last_applied_frame_sha256, f3.frame_sha256);
        assert_eq!(recovered_ledger.filled_positions.len(), 1);
        assert_eq!(
            recovered_ledger.filled_positions[0].fill_mode,
            "maker_zero_fee_bid"
        );
        assert_eq!(
            recovered_ledger.filled_positions[0].filled_utc_ms,
            now_ms + 30_000
        );

        // Foundry stream batch receipt without tx_id while pending/failed must fail closed
        assert!(!batch_requires_index_poll(&SubmittedBatchReceipt {
            source: "MarketSource".to_owned(),
            row_count: 1,
            tx_id: String::new(),
            final_state: "applied".to_owned(),
        })
        .expect("applied needs no poll"));
        assert!(batch_requires_index_poll(&SubmittedBatchReceipt {
            source: "MarketSource".to_owned(),
            row_count: 1,
            tx_id: String::new(),
            final_state: "pending".to_owned(),
        })
        .is_err());
        assert!(batch_requires_index_poll(&SubmittedBatchReceipt {
            source: "MarketSource".to_owned(),
            row_count: 1,
            tx_id: "tx-1".to_owned(),
            final_state: "failed".to_owned(),
        })
        .is_err());
    }

    #[test]
    fn unverified_injury_cancels_resting_maker_partial_fills_respect_size_and_game_budget_is_shared(
    ) {
        let now_ms = 1_798_006_800_000_i64;
        let spec = NbaCrossMarketSpec::default();

        // 1. Both outcomes qualify on a 0.39/0.40 book vs 0.50 anchors -> total allocation must share $150 cap
        let two_sided_poly = PolymarketNbaGame {
            date_iso: "2026-12-23".to_owned(),
            away_team: "LAL".to_owned(),
            home_team: "SAC".to_owned(),
            slug: "nba-lal-sac-2026-12-23".to_owned(),
            title: "Lakers vs Kings".to_owned(),
            description: "Includes overtime.".to_owned(),
            volume_24h_usd: Some(50_000.0),
            start_time_utc_ms: Some(now_ms + 7_200_000),
            poly_venue_settled: false,
            poly_accepting_orders: true,
            away_token_id: "lal-tok".to_owned(),
            home_token_id: "sac-tok".to_owned(),
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.39,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: 0.40,
                    size_shares: 5_000.0,
                }],
            ),
            home_book: OutcomeOrderBook::from_unsorted_levels(
                "sac-tok",
                vec![BookLevel {
                    price: 0.39,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: 0.40,
                    size_shares: 5_000.0,
                }],
            ),
        };
        let kalshi = KalshiNbaGame {
            event_ticker: "KXNBAGAME-26DEC23LALSAC".to_owned(),
            away_team: "LAL".to_owned(),
            home_team: "SAC".to_owned(),
            away_mid: Some(0.50),
            home_mid: Some(0.50),
            away_rules_text: Some(
                "If Los Angeles wins the Pro Basketball game, then the market resolves to Yes."
                    .to_owned(),
            ),
            home_rules_text: Some(
                "If Sacramento wins the Pro Basketball game, then the market resolves to Yes."
                    .to_owned(),
            ),
        };
        let espn = EspnGameAnchor {
            away_team: "LAL".to_owned(),
            home_team: "SAC".to_owned(),
            state: "pre".to_owned(),
            tipoff_utc_ms: Some(now_ms + 7_200_000),
            away_sportsbook_prob: Some(0.50),
            home_sportsbook_prob: Some(0.50),
            away_bpi_prob: Some(0.50),
            home_bpi_prob: Some(0.50),
            live_status: None,
        };

        let shared_report = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &two_sided_poly,
                kalshi: Some(&kalshi),
                espn: Some(&espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms,
            },
            &spec,
        );
        let combined_usd =
            shared_report.away_report.recommended_usd + shared_report.home_report.recommended_usd;
        assert!(
            (combined_usd - 150.0).abs() < 1e-6,
            "expected shared $150 cap across both outcomes, got {combined_usd}"
        );

        let mut shared_ledger = ShadowLedger::default();
        reconcile_shadow_ledger(&mut shared_ledger, &[shared_report], &spec, now_ms);
        assert!(
            (shared_ledger.game_filled_usd("nba-lal-sac-2026-12-23") - 150.0).abs() < 1e-6,
            "ledger game_filled_usd exceeded $150"
        );

        // Deducting $145 existing filled game exposure leaves < $10 budget -> NoTrade on both sides
        let exhausted_report = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &two_sided_poly,
                kalshi: Some(&kalshi),
                espn: Some(&espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 145.0,
                existing_away_filled_usd: 145.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms,
            },
            &spec,
        );
        assert_eq!(
            exhausted_report.away_report.action,
            ExecutionAction::NoTrade
        );
        assert_eq!(
            exhausted_report.home_report.action,
            ExecutionAction::NoTrade
        );

        // 2. Partial Maker fill on a 1-share ask @ 0.62 records only $0.62 filled and retains $149.38 resting
        let mut maker_ledger = ShadowLedger::default();
        maker_ledger.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                bid_price: 0.62,
                notional_usd: 150.0,
                fair_prob_at_quote: 0.64,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let one_share_touch_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.61,
                    size_shares: 1_000.0,
                }],
                vec![
                    BookLevel {
                        price: 0.62,
                        size_shares: 1.0,
                    },
                    BookLevel {
                        price: 0.64,
                        size_shares: 1_000.0,
                    },
                ],
            ),
            home_book: OutcomeOrderBook::from_unsorted_levels(
                "sac-tok",
                vec![BookLevel {
                    price: 0.36,
                    size_shares: 1_000.0,
                }],
                vec![BookLevel {
                    price: 0.39,
                    size_shares: 1_000.0,
                }],
            ),
            ..two_sided_poly.clone()
        };
        let high_kalshi = KalshiNbaGame {
            away_mid: Some(0.645),
            home_mid: Some(0.355),
            ..kalshi
        };
        let high_espn = EspnGameAnchor {
            away_sportsbook_prob: Some(0.645),
            home_sportsbook_prob: Some(0.355),
            away_bpi_prob: Some(0.650),
            home_bpi_prob: Some(0.350),
            ..espn
        };
        let partial_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &one_share_touch_poly,
                kalshi: Some(&high_kalshi),
                espn: Some(&high_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 150.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        reconcile_shadow_ledger(&mut maker_ledger, &[partial_scan], &spec, now_ms + 30_000);
        assert_eq!(maker_ledger.filled_positions.len(), 1);
        assert!((maker_ledger.filled_positions[0].notional_usd - 0.62).abs() < 1e-6);
        let remaining_open = maker_ledger
            .open_maker_quotes
            .get("nba-lal-sac-2026-12-23:LAL")
            .expect("remaining open Maker quote");
        assert!(
            remaining_open.notional_usd <= 149.38 + 1e-6 && remaining_open.notional_usd > 0.0,
            "expected bounded remaining quote, got {}",
            remaining_open.notional_usd
        );

        // 3. When injury feed becomes unverified on the next cycle, resting Maker quote MUST cancel fail-closed
        let unverified_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &one_share_touch_poly,
                kalshi: Some(&high_kalshi),
                espn: Some(&high_espn),
                away_out_count: None,
                home_out_count: None,
                existing_filled_game_usd: 0.62,
                existing_away_filled_usd: 0.62,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: remaining_open.notional_usd,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 60_000,
            },
            &spec,
        );
        reconcile_shadow_ledger(
            &mut maker_ledger,
            &[unverified_scan],
            &spec,
            now_ms + 60_000,
        );
        assert!(maker_ledger.open_maker_quotes.is_empty());
        assert!(maker_ledger
            .canceled_quotes
            .iter()
            .any(|c| c.quote_key == "nba-lal-sac-2026-12-23:LAL"
                && c.reason == "unverified_injury_feed"));

        // 4. Unknown tipoff clock blocks execution and Kalshi overtime mismatch fails closed
        assert_eq!(
            classify_clock_window(None, None, now_ms, 180),
            ClockSafetyWindow::UnknownClock
        );
        let bad_kalshi = KalshiNbaGame {
            event_ticker: "KXNBAGAME-26DEC23LALSAC".to_owned(),
            away_team: "LAL".to_owned(),
            home_team: "SAC".to_owned(),
            away_mid: Some(0.75),
            home_mid: Some(0.25),
            away_rules_text: Some(
                "If Los Angeles wins the Pro Basketball game, then the market resolves to Yes."
                    .to_owned(),
            ),
            home_rules_text: Some("Settles on regulation only (excluding overtime).".to_owned()),
        };
        let kalshi_verdict = verify_rule_alignment("Includes overtime.", Some(&bad_kalshi));
        assert!(!kalshi_verdict.passed);
        assert!(!kalshi_verdict.kalshi_aligned);
        assert_eq!(
            kalshi_verdict.block_reason.as_deref(),
            Some("kalshi_excludes_overtime")
        );

        let empty_poly_verdict = verify_rule_alignment("   ", None);
        assert!(!empty_poly_verdict.passed);
        assert!(!empty_poly_verdict.poly_includes_overtime);
        assert_eq!(
            empty_poly_verdict.block_reason.as_deref(),
            Some("missing_polymarket_rules_text")
        );

        let missing_kalshi_rule_game = KalshiNbaGame {
            away_rules_text: Some("Includes overtime.".to_owned()),
            home_rules_text: None,
            ..bad_kalshi.clone()
        };
        let missing_k_verdict =
            verify_rule_alignment("Includes overtime.", Some(&missing_kalshi_rule_game));
        assert!(!missing_k_verdict.passed);
        assert!(!missing_k_verdict.kalshi_aligned);
        assert_eq!(
            missing_k_verdict.block_reason.as_deref(),
            Some("missing_kalshi_rules_text")
        );

        for negated_ot in [
            "Overtime does not count.",
            "Overtime is not included.",
            "Not including overtime periods.",
        ] {
            let neg_verdict = verify_rule_alignment(negated_ot, None);
            assert!(
                !neg_verdict.passed && !neg_verdict.poly_includes_overtime,
                "negated overtime text must fail closed: {negated_ot}"
            );
            assert_eq!(
                neg_verdict.block_reason.as_deref(),
                Some("polymarket_excludes_overtime")
            );
        }
        let ambiguous_ot = verify_rule_alignment("See overtime section in rulebook.", None);
        assert!(!ambiguous_ot.passed && !ambiguous_ot.poly_includes_overtime);
        assert_eq!(
            ambiguous_ot.block_reason.as_deref(),
            Some("unverified_polymarket_overtime_rule")
        );

        // 5. Incremental top-up after $100 historical fill when raw Kelly strengthens to $150 records $50 (no double deduction!)
        let strong_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.51,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: 0.52,
                    size_shares: 5_000.0,
                }],
            ),
            home_book: OutcomeOrderBook::from_unsorted_levels(
                "sac-tok",
                vec![BookLevel {
                    price: 0.47,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: 0.48,
                    size_shares: 5_000.0,
                }],
            ),
            ..two_sided_poly
        };
        let strong_kalshi = KalshiNbaGame {
            away_mid: Some(0.75),
            home_mid: Some(0.25),
            away_rules_text: Some("Includes overtime.".to_owned()),
            home_rules_text: Some("Includes overtime.".to_owned()),
            ..bad_kalshi
        };
        let strong_espn = EspnGameAnchor {
            away_sportsbook_prob: Some(0.75),
            home_sportsbook_prob: Some(0.25),
            away_bpi_prob: Some(0.75),
            home_bpi_prob: Some(0.25),
            ..high_espn
        };
        let mut inc_ledger = ShadowLedger::default();
        inc_ledger
            .filled_positions
            .push(super::ledger::FilledShadowPosition {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                fill_mode: "taker_shock_snipe".to_owned(),
                entry_price: 0.52,
                fee_per_share: 0.01248,
                notional_usd: 100.0,
                fair_prob_l2: 0.65,
                filled_utc_ms: now_ms,
                realized_pnl_usd: None,
            });
        let topup_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &strong_poly,
                kalshi: Some(&strong_kalshi),
                espn: Some(&strong_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 100.0,
                existing_away_filled_usd: 100.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 90_000,
            },
            &spec,
        );
        assert_eq!(
            topup_scan.away_report.action,
            ExecutionAction::TakerShockSnipe
        );
        assert!(
            (topup_scan.away_report.recommended_usd - 50.0).abs() < 1e-6,
            "expected $50 incremental top-up, got {}",
            topup_scan.away_report.recommended_usd
        );
        reconcile_shadow_ledger(&mut inc_ledger, &[topup_scan], &spec, now_ms + 90_000);
        assert_eq!(inc_ledger.filled_positions.len(), 2);
        assert!(
            (inc_ledger.game_filled_usd("nba-lal-sac-2026-12-23") - 150.0).abs() < 1e-6,
            "expected $150 total filled after $50 top-up"
        );

        // 6. Crossed Polymarket book cancels resting Maker quote without simulating ask-touch fill
        let mut crossed_ledger = ShadowLedger::default();
        crossed_ledger.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                bid_price: 0.62,
                notional_usd: 80.0,
                fair_prob_at_quote: 0.64,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let crossed_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.63,
                    size_shares: 500.0,
                }],
                vec![BookLevel {
                    price: 0.61,
                    size_shares: 500.0,
                }],
            ),
            ..strong_poly.clone()
        };
        let crossed_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &crossed_poly,
                kalshi: Some(&strong_kalshi),
                espn: Some(&strong_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 80.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 120_000,
            },
            &spec,
        );
        reconcile_shadow_ledger(
            &mut crossed_ledger,
            std::slice::from_ref(&crossed_scan),
            &spec,
            now_ms + 120_000,
        );
        assert!(crossed_ledger.filled_positions.is_empty());
        assert!(crossed_ledger.open_maker_quotes.is_empty());
        assert!(crossed_ledger
            .canceled_quotes
            .iter()
            .any(|c| c.reason == "invalid_or_crossed_polymarket_book"));

        // 7. Missing `volume24hr` does NOT fall back to lifetime cumulative `volume`
        let cumulative_only_ev = json!({
            "slug": "nba-lal-sac-2026-12-23",
            "volume": "95000",
            "markets": [{
                "slug": "nba-lal-sac-2026-12-23",
                "clobTokenIds": ["tok-lal", "tok-sac"],
                "outcomes": ["Lakers", "Kings"]
            }]
        });
        let extracted = extract_polymarket_moneyline_tokens(
            &cumulative_only_ev,
            "nba-lal-sac-2026-12-23",
            "LAL",
            "SAC",
        )
        .expect("matched moneyline tokens");
        assert_eq!(extracted.volume_24h_usd, None);
        assert!(
            !extracted.poly_accepting_orders,
            "missing acceptingOrders/closed must fail closed"
        );

        let null_accepting_ev = json!({
            "slug": "nba-lal-sac-2026-12-23",
            "closed": false,
            "markets": [{
                "slug": "nba-lal-sac-2026-12-23",
                "closed": false,
                "acceptingOrders": null,
                "clobTokenIds": ["tok-lal", "tok-sac"],
                "outcomes": ["Lakers", "Kings"]
            }]
        });
        assert!(
            !extract_polymarket_moneyline_tokens(
                &null_accepting_ev,
                "nba-lal-sac-2026-12-23",
                "LAL",
                "SAC",
            )
            .expect("matched moneyline tokens")
            .poly_accepting_orders
        );

        let explicit_open_ev = json!({
            "slug": "nba-lal-sac-2026-12-23",
            "closed": false,
            "markets": [{
                "slug": "nba-lal-sac-2026-12-23",
                "closed": false,
                "acceptingOrders": true,
                "clobTokenIds": ["tok-lal", "tok-sac"],
                "outcomes": ["Lakers", "Kings"]
            }]
        });
        assert!(
            extract_polymarket_moneyline_tokens(
                &explicit_open_ev,
                "nba-lal-sac-2026-12-23",
                "LAL",
                "SAC",
            )
            .expect("matched moneyline tokens")
            .poly_accepting_orders
        );

        // 8. Acquisition failure persists hash-chained cancel-all frame and survives crash replay
        let fail_dir = tempdir().expect("fail tempdir");
        let resting_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.62,
                    size_shares: 5_000.0,
                }],
                vec![BookLevel {
                    price: 0.63,
                    size_shares: 5_000.0,
                }],
            ),
            ..strong_poly
        };
        let resting_kalshi = KalshiNbaGame {
            away_mid: Some(0.642),
            home_mid: Some(0.358),
            ..strong_kalshi
        };
        let resting_espn = EspnGameAnchor {
            away_sportsbook_prob: Some(0.645),
            home_sportsbook_prob: Some(0.355),
            away_bpi_prob: Some(0.660),
            home_bpi_prob: Some(0.340),
            ..strong_espn
        };
        let initial_maker_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &resting_poly,
                kalshi: Some(&resting_kalshi),
                espn: Some(&resting_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms,
            },
            &spec,
        );
        let (_init_f, init_l, _) = persist_scan_frame_and_ledger(
            fail_dir.path(),
            "2026-12-23",
            &spec,
            vec![initial_maker_scan],
            now_ms,
        )
        .expect("persist initial maker");
        assert_eq!(init_l.open_maker_quotes.len(), 1);
        let canceled_cnt = persist_acquisition_failure_cancel(
            fail_dir.path(),
            "2026-12-23",
            &spec,
            "Kalshi HTTP 503 timeout",
            now_ms + 30_000,
        )
        .expect("persist failure cancel");
        assert_eq!(canceled_cnt, 1);
        let reloaded =
            load_replayed_shadow_ledger(fail_dir.path(), &spec).expect("reload after failure");
        assert!(reloaded.open_maker_quotes.is_empty());
        assert_eq!(
            reloaded.canceled_quotes[0].reason,
            "acquisition_failure_cancel_all"
        );

        // 8b. Uncommitted torn tail (no trailing '\n') rolls back cleanly without blocking cancel-all or next scan,
        // while a '\n'-committed corrupt line still fails closed.
        let torn_dir = tempdir().expect("torn tempdir");
        let torn_init_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &resting_poly,
                kalshi: Some(&resting_kalshi),
                espn: Some(&resting_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms,
            },
            &spec,
        );
        let (committed_f1, committed_l1, _) = persist_scan_frame_and_ledger(
            torn_dir.path(),
            "2026-12-23",
            &spec,
            vec![torn_init_scan],
            now_ms,
        )
        .expect("persist f1 before torn write");
        assert_eq!(committed_l1.open_maker_quotes.len(), 1);
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(torn_dir.path().join("snapshots.jsonl"))
                .expect("open snapshots for simulated ENOSPC torn tail");
            f.write_all(
                b"{\"captured_utc_ms\":1798099999999,\"date_iso\":\"2026-12-23\",\"partial\":",
            )
            .expect("write unterminated torn tail");
        }
        let canceled_after_torn = persist_acquisition_failure_cancel(
            torn_dir.path(),
            "2026-12-23",
            &spec,
            "ESPN socket reset after torn tail",
            now_ms + 30_000,
        )
        .expect("torn tail rolled back and failure cancel persisted");
        assert_eq!(canceled_after_torn, 1);
        let (after_torn_f3, after_torn_l3, after_torn_cnt) = persist_scan_frame_and_ledger(
            torn_dir.path(),
            "2026-12-23",
            &spec,
            Vec::new(),
            now_ms + 60_000,
        )
        .expect("subsequent scan chains cleanly after torn-tail recovery");
        assert_eq!(after_torn_cnt, 3);
        assert!(after_torn_l3.open_maker_quotes.is_empty());
        assert_ne!(after_torn_f3.prev_frame_sha256, committed_f1.frame_sha256);

        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(torn_dir.path().join("snapshots.jsonl"))
                .expect("open snapshots for committed corrupt line");
            f.write_all(b"{\"corrupt_committed_line\":true}\n")
                .expect("write newline-terminated corrupt line");
        }
        assert!(
            load_replayed_shadow_ledger(torn_dir.path(), &spec).is_err(),
            "newline-committed corrupt JSON line must remain fail-closed"
        );

        // 8c. Missing or empty `snapshots.jsonl` with non-genesis `shadow_ledger.json` must fail closed
        // instead of resetting the hash chain to genesis.
        let missing_hist_dir = tempdir().expect("missing hist tempdir");
        let missing_hist_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &resting_poly,
                kalshi: Some(&resting_kalshi),
                espn: Some(&resting_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms,
            },
            &spec,
        );
        persist_scan_frame_and_ledger(
            missing_hist_dir.path(),
            "2026-12-23",
            &spec,
            vec![missing_hist_scan],
            now_ms,
        )
        .expect("persist initial frame");
        fs::remove_file(missing_hist_dir.path().join("snapshots.jsonl"))
            .expect("simulate missing snapshots.jsonl while shadow_ledger.json survives");
        assert!(
            load_replayed_shadow_ledger(missing_hist_dir.path(), &spec).is_err(),
            "missing snapshots.jsonl with non-genesis ledger must fail closed on load"
        );
        assert!(
            persist_scan_frame_and_ledger(
                missing_hist_dir.path(),
                "2026-12-23",
                &spec,
                Vec::new(),
                now_ms + 30_000,
            )
            .is_err(),
            "missing snapshots.jsonl with non-genesis ledger must refuse genesis reset on persist"
        );

        // 9. Missing 24h volume cancels resting Maker quote; intra-cycle Maker fill reprices residual Taker book;
        // and PostGame clock without venue settlement does NOT publish `settled` Instrument to Foundry.
        let mut vol_cancel_ledger = ShadowLedger::default();
        vol_cancel_ledger.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                bid_price: 0.62,
                notional_usd: 150.0,
                fair_prob_at_quote: 0.64,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let missing_vol_poly = PolymarketNbaGame {
            volume_24h_usd: None,
            ..resting_poly.clone()
        };
        let missing_vol_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &missing_vol_poly,
                kalshi: Some(&resting_kalshi),
                espn: Some(&resting_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 150.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        reconcile_shadow_ledger(
            &mut vol_cancel_ledger,
            &[missing_vol_scan],
            &spec,
            now_ms + 30_000,
        );
        assert!(vol_cancel_ledger.open_maker_quotes.is_empty());
        assert!(vol_cancel_ledger
            .canceled_quotes
            .iter()
            .any(|c| c.reason == "insufficient_or_missing_24h_volume"));

        // Intra-cycle Maker partial fill ($62 on 100 shares @ 0.60) consumes the 0.60 rung;
        // residual Taker ($88) must be repriced solely against the remaining 0.65 rung!
        let mut residual_ledger = ShadowLedger::default();
        residual_ledger.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                bid_price: 0.62,
                notional_usd: 150.0,
                fair_prob_at_quote: 0.64,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let two_rung_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.59,
                    size_shares: 1_000.0,
                }],
                vec![
                    BookLevel {
                        price: 0.60,
                        size_shares: 100.0,
                    },
                    BookLevel {
                        price: 0.65,
                        size_shares: 2_000.0,
                    },
                ],
            ),
            ..resting_poly
        };
        let surge_kalshi = KalshiNbaGame {
            away_mid: Some(0.80),
            home_mid: Some(0.20),
            ..resting_kalshi
        };
        let surge_espn = EspnGameAnchor {
            away_sportsbook_prob: Some(0.80),
            home_sportsbook_prob: Some(0.20),
            away_bpi_prob: Some(0.80),
            home_bpi_prob: Some(0.20),
            ..resting_espn
        };
        let residual_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &two_rung_poly,
                kalshi: Some(&surge_kalshi),
                espn: Some(&surge_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 150.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        assert_eq!(
            residual_scan.away_report.action,
            ExecutionAction::TakerShockSnipe
        );
        reconcile_shadow_ledger(
            &mut residual_ledger,
            std::slice::from_ref(&residual_scan),
            &spec,
            now_ms + 30_000,
        );
        assert_eq!(residual_ledger.filled_positions.len(), 2);
        assert_eq!(
            residual_ledger.filled_positions[0].fill_mode,
            "maker_zero_fee_bid"
        );
        assert!((residual_ledger.filled_positions[0].notional_usd - 62.0).abs() < 1e-6);
        assert_eq!(
            residual_ledger.filled_positions[1].fill_mode,
            "taker_shock_snipe"
        );
        assert!(
            (residual_ledger.filled_positions[1].entry_price - 0.65).abs() < 1e-6,
            "expected residual Taker VWAP 0.65 after 0.60 rung consumed, got {}",
            residual_ledger.filled_positions[1].entry_price
        );
        assert!(residual_ledger.game_filled_usd("nba-lal-sac-2026-12-23") <= 150.0 + 1e-6);

        // PostGame clock with poly_venue_settled == false keeps Instrument status "trading" and resolutionState "open"
        let mut post_unsettled_game = residual_scan;
        post_unsettled_game.clock_window = ClockSafetyWindow::PostGame;
        post_unsettled_game.poly_venue_settled = false;
        let post_dir = tempdir().expect("post tempdir");
        let (post_frame, post_ledger, post_cnt) = persist_scan_frame_and_ledger(
            post_dir.path(),
            "2026-12-23",
            &spec,
            vec![post_unsettled_game],
            now_ms + 180_000,
        )
        .expect("persist post unsettled");
        let post_proj = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &post_frame,
            ledger: &post_ledger,
            frame_count: post_cnt,
            code_digest: &"b".repeat(64),
            now_utc_ms: now_ms + 181_000,
            max_stale_ms: 900_000,
        })
        .expect("build post unsettled");
        let inst_batch = post_proj
            .ordered_batches
            .iter()
            .find(|b| b.source == "InstrumentSource")
            .expect("InstrumentSource");
        for inst_row in &inst_batch.rows {
            assert_eq!(
                inst_row.pointer("/properties/status"),
                Some(&json!("trading"))
            );
            assert_eq!(
                inst_row.pointer("/properties/predictionSpec/resolutionState"),
                Some(&json!("open"))
            );
        }

        // 10. Deep 17th-rung ask book (0.30..=0.45 x 1 share + 0.46 x 1000 shares) executes identically in model and ledger
        let mut deep_asks: Vec<BookLevel> = (30..=45)
            .map(|cents| BookLevel {
                price: f64::from(cents) / 100.0,
                size_shares: 1.0,
            })
            .collect();
        deep_asks.push(BookLevel {
            price: 0.46,
            size_shares: 1_000.0,
        });
        let deep_rung_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.29,
                    size_shares: 500.0,
                }],
                deep_asks,
            ),
            ..two_rung_poly.clone()
        };
        let deep_rung_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &deep_rung_poly,
                kalshi: Some(&surge_kalshi),
                espn: None,
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        assert_eq!(
            deep_rung_scan.away_report.action,
            ExecutionAction::TakerShockSnipe
        );
        let expected_deep_usd = deep_rung_scan.away_report.recommended_usd;
        assert!(expected_deep_usd > 30.0);
        let mut deep_ledger = ShadowLedger::default();
        reconcile_shadow_ledger(
            &mut deep_ledger,
            std::slice::from_ref(&deep_rung_scan),
            &spec,
            now_ms + 30_000,
        );
        assert_eq!(deep_ledger.filled_positions.len(), 1);
        assert!((deep_ledger.filled_positions[0].notional_usd - expected_deep_usd).abs() < 1e-6);

        // 11. Full $50 Maker fill does NOT skip residual Taker recommendation in the same cycle
        let mut full_maker_then_taker = ShadowLedger::default();
        full_maker_then_taker.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                bid_price: 0.62,
                notional_usd: 50.0,
                fair_prob_at_quote: 0.64,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let full_maker_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &two_rung_poly,
                kalshi: Some(&surge_kalshi),
                espn: None,
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 50.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        assert!(full_maker_scan.away_report.recommended_usd > 100.0);
        reconcile_shadow_ledger(
            &mut full_maker_then_taker,
            std::slice::from_ref(&full_maker_scan),
            &spec,
            now_ms + 30_000,
        );
        assert!(full_maker_then_taker.open_maker_quotes.is_empty());
        assert_eq!(full_maker_then_taker.filled_positions.len(), 2);
        assert_eq!(
            full_maker_then_taker.filled_positions[0].fill_mode,
            "maker_zero_fee_bid"
        );
        assert!((full_maker_then_taker.filled_positions[0].notional_usd - 50.0).abs() < 1e-6);
        assert_eq!(
            full_maker_then_taker.filled_positions[1].fill_mode,
            "taker_shock_snipe"
        );
        // Residual book costs ~0.646 (with fee) and fair_prob_l2 is ~0.7304, so total Kelly target is ~$89;
        // after deducting the $50 intra-cycle Maker fill, the verified residual Taker top-up is ~$39.
        let residual_topup_usd = full_maker_then_taker.filled_positions[1].notional_usd;
        assert!(
            residual_topup_usd > 30.0 && residual_topup_usd < 50.0,
            "expected residual Kelly top-up in (30, 50) after $50 Maker fill, got {residual_topup_usd}"
        );

        // 12. Exclusive `StateDirWriterLock` rejects a second concurrent writer on the same `state_dir`
        let lock_dir = tempdir().expect("lock tempdir");
        let held_lock =
            StateDirWriterLock::try_acquire(lock_dir.path()).expect("first writer lock");
        assert!(
            StateDirWriterLock::try_acquire(lock_dir.path()).is_err(),
            "second concurrent writer lock must fail closed"
        );
        assert!(
            persist_scan_frame_and_ledger(lock_dir.path(), "2026-12-23", &spec, Vec::new(), now_ms)
                .is_err(),
            "concurrent persist_scan_frame_and_ledger must fail while lock is held"
        );
        drop(held_lock);
        assert!(
            persist_scan_frame_and_ledger(lock_dir.path(), "2026-12-23", &spec, Vec::new(), now_ms)
                .is_ok(),
            "writer succeeds cleanly after previous lock drops"
        );

        // 13. Content-addressed `rulesDigest` changes when contract rule text changes;
        // `feedHealth.crossedTransitions` reflects actual crossed books; and replay binds `spec_params` / `spec_sha256`.
        let mut alt_rules_game = crossed_scan.clone();
        alt_rules_game.poly_rules_text =
            "Updated clause: official NBA final score including all overtime periods.".to_owned();
        alt_rules_game.rule_verdict =
            verify_rule_alignment(&alt_rules_game.poly_rules_text, Some(&surge_kalshi));

        let rules_dir_a = tempdir().expect("rules_dir_a");
        let (fr_a, lg_a, cnt_a) = persist_scan_frame_and_ledger(
            rules_dir_a.path(),
            "2026-12-23",
            &spec,
            vec![crossed_scan],
            now_ms + 120_000,
        )
        .expect("persist rules a");
        let proj_a = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &fr_a,
            ledger: &lg_a,
            frame_count: cnt_a,
            code_digest: &"c".repeat(64),
            now_utc_ms: now_ms + 121_000,
            max_stale_ms: 900_000,
        })
        .expect("proj a");

        let rules_dir_b = tempdir().expect("rules_dir_b");
        let (fr_b, lg_b, cnt_b) = persist_scan_frame_and_ledger(
            rules_dir_b.path(),
            "2026-12-23",
            &spec,
            vec![alt_rules_game],
            now_ms + 120_000,
        )
        .expect("persist rules b");
        let proj_b = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &fr_b,
            ledger: &lg_b,
            frame_count: cnt_b,
            code_digest: &"c".repeat(64),
            now_utc_ms: now_ms + 121_000,
            max_stale_ms: 900_000,
        })
        .expect("proj b");

        let digest_a = proj_a
            .ordered_batches
            .iter()
            .find(|b| b.source == "InstrumentSource")
            .and_then(|b| b.rows[0].pointer("/properties/predictionSpec/rulesDigest"))
            .expect("digest a");
        let digest_b = proj_b
            .ordered_batches
            .iter()
            .find(|b| b.source == "InstrumentSource")
            .and_then(|b| b.rows[0].pointer("/properties/predictionSpec/rulesDigest"))
            .expect("digest b");
        assert_ne!(
            digest_a, digest_b,
            "rulesDigest must change when settlement rule text changes"
        );

        // Crossed away book in `proj_a` must report `crossedTransitions == 1` in isolated shadow ETL
        // and omit unobserved `onchainReorgCount`
        let tel_row = &proj_a
            .shadow_etl_batches
            .iter()
            .find(|b| b.source == "ExecutionTelemetrySource")
            .expect("telemetry shadow etl batch")
            .rows[0];
        assert_eq!(
            tel_row.pointer("/properties/feedHealth/crossedTransitions"),
            Some(&json!(1))
        );
        assert!(tel_row
            .pointer("/properties/feedHealth/onchainReorgCount")
            .is_none());
        assert!(tel_row.pointer("/properties/performance/winRate").is_none());

        // Crash replay under updated runtime `spec` replays the unapplied frame with its embedded `spec_params`,
        // and rejects any legacy frame lacking `spec_params` whose `spec_sha256` mismatches!
        let replay_spec_dir = tempdir().expect("replay_spec_dir");
        let (_sf1, _sl1, _) = persist_scan_frame_and_ledger(
            replay_spec_dir.path(),
            "2026-12-23",
            &spec,
            vec![deep_rung_scan],
            now_ms + 30_000,
        )
        .expect("persist sf1");
        fs::remove_file(replay_spec_dir.path().join("shadow_ledger.json"))
            .expect("simulate crash before ledger write");

        let mut stricter_spec = spec.clone();
        stricter_spec.min_game_volume_usd = 500_000.0;
        // Because `sf1` embedded `spec_params` verified against `sf1.spec_sha256`, replay uses `sf1`'s original spec!
        let replayed_orig = load_replayed_shadow_ledger(replay_spec_dir.path(), &stricter_spec)
            .expect("replay with embedded verified spec_params");
        assert_eq!(replayed_orig.filled_positions.len(), 1);

        // 14. Sub-probe ($50 < $75 default probe) visible ask depth still executes valid TakerShockSnipe
        let fifty_usd_book = OutcomeOrderBook::from_unsorted_levels(
            "subprobe-tok",
            vec![BookLevel {
                price: 0.49,
                size_shares: 500.0,
            }],
            vec![BookLevel {
                price: 0.50,
                size_shares: 100.0,
            }],
        );
        let subprobe_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "BOS",
                book: &fifty_usd_book,
                kalshi_mid: Some(0.75),
                sportsbook_prob: None,
                bpi_prob: None,
                team_out_count: Some(0),
                opp_out_count: Some(0),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &passing_rules(),
            },
            &spec,
        );
        assert_eq!(subprobe_rep.action, ExecutionAction::TakerShockSnipe);
        assert!((subprobe_rep.recommended_usd - 50.0).abs() < 1e-6);

        // 15. Deducting $100 prior side fills from $150 unconstrained Kelly target BEFORE $50 ask-depth cap executes $50 top-up
        let topup_subprobe_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "BOS",
                book: &fifty_usd_book,
                kalshi_mid: Some(0.90),
                sportsbook_prob: None,
                bpi_prob: None,
                team_out_count: Some(0),
                opp_out_count: Some(0),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 100.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &passing_rules(),
            },
            &spec,
        );
        assert_eq!(topup_subprobe_rep.action, ExecutionAction::TakerShockSnipe);
        assert!(
            (topup_subprobe_rep.recommended_usd - 50.0).abs() < 1e-6,
            "expected $50 top-up on $50 ask depth with $100 prior fill and $150 Kelly target, got {}",
            topup_subprobe_rep.recommended_usd
        );

        // 16. Multi-rung Taker fee computes exact share-weighted per-level V2 fee (not concave f(VWAP))
        let split_book = OutcomeOrderBook::from_unsorted_levels(
            "split-fee-tok",
            vec![BookLevel {
                price: 0.09,
                size_shares: 500.0,
            }],
            vec![
                BookLevel {
                    price: 0.10,
                    size_shares: 100.0,
                },
                BookLevel {
                    price: 0.90,
                    size_shares: 100.0,
                },
            ],
        );
        let split_exec = split_book
            .ask_execution_for_usd(100.0, 0.05, 1.0)
            .expect("100 USD covers 100 shares @ 0.10 + 100 shares @ 0.90");
        assert!((split_exec.vwap_ask - 0.50).abs() < 1e-9);
        // Per-level fee at 0.10 and 0.90 with rate=0.05, exp=1.0 is 0.0045/sh (vs f(0.50) = 0.0125/sh).
        assert!(
            (split_exec.fee_per_share - 0.0045).abs() < 1e-9,
            "expected share-weighted per-level fee 0.0045, got {}",
            split_exec.fee_per_share
        );
        let mut fee_spec = spec.clone();
        fee_spec.poly_taker_fee_rate = 0.05;
        fee_spec.poly_taker_fee_exponent = 1.0;
        let positive_ev_split_book = OutcomeOrderBook::from_unsorted_levels(
            "pos-split-fee-tok",
            vec![BookLevel {
                price: 0.19,
                size_shares: 500.0,
            }],
            vec![
                BookLevel {
                    price: 0.20,
                    size_shares: 100.0,
                },
                BookLevel {
                    price: 0.60,
                    size_shares: 100.0,
                },
            ],
        );
        // 100 shares @ 0.20 ($20, fee=0.0080/sh) + 100 shares @ 0.60 ($60, fee=0.0120/sh)
        // => $80 notional, VWAP=0.40, share-weighted fee=0.0100/sh (vs f(0.40) = 0.0120/sh).
        let split_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "BOS",
                book: &positive_ev_split_book,
                kalshi_mid: Some(0.92),
                sportsbook_prob: Some(0.92),
                bpi_prob: None,
                team_out_count: Some(0),
                opp_out_count: Some(0),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &passing_rules(),
            },
            &fee_spec,
        );
        assert_eq!(split_rep.action, ExecutionAction::TakerShockSnipe);
        assert!((split_rep.recommended_usd - 80.0).abs() < 1e-6);
        assert_eq!(split_rep.taker_v2_fee, Some(0.01));

        // 17. Multi-rung cheap depth (<$10 first rung) followed by expensive 0.90 cliff executes exact $20.30 slice
        let cliff_book = OutcomeOrderBook::from_unsorted_levels(
            "cliff-tok",
            vec![BookLevel {
                price: 0.49,
                size_shares: 500.0,
            }],
            vec![
                BookLevel {
                    price: 0.50,
                    size_shares: 10.0,
                },
                BookLevel {
                    price: 0.51,
                    size_shares: 30.0,
                },
                BookLevel {
                    price: 0.90,
                    size_shares: 1_000.0,
                },
            ],
        );
        let cliff_rep = evaluate_outcome_weak_signals(
            &OutcomeSignalInput {
                team: "BOS",
                book: &cliff_book,
                kalshi_mid: Some(0.75),
                sportsbook_prob: None,
                bpi_prob: None,
                team_out_count: Some(0),
                opp_out_count: Some(0),
                volume_24h_usd: Some(25_000.0),
                existing_side_filled_usd: 0.0,
                poly_accepting_orders: true,
                clock_window: ClockSafetyWindow::PreGameSafe,
                rule_verdict: &passing_rules(),
            },
            &spec,
        );
        assert_eq!(cliff_rep.action, ExecutionAction::TakerShockSnipe);
        assert!(
            (cliff_rep.recommended_usd - 20.30).abs() < 1e-6,
            "expected $20.30 across first two positive-EV rungs without sweeping 0.90 cliff, got {}",
            cliff_rep.recommended_usd
        );

        // 18. Out-of-range anchor `Some(0.995)` cancels resting Maker quote BEFORE fill simulation
        let mut oob_anchor_ledger = ShadowLedger::default();
        oob_anchor_ledger.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:LAL".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "LAL".to_owned(),
                token_id: "lal-tok".to_owned(),
                bid_price: 0.62,
                notional_usd: 100.0,
                fair_prob_at_quote: 0.65,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let oob_touch_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.60,
                    size_shares: 500.0,
                }],
                vec![BookLevel {
                    price: 0.61,
                    size_shares: 500.0,
                }],
            ),
            ..two_rung_poly.clone()
        };
        let oob_kalshi = KalshiNbaGame {
            away_mid: Some(0.995),
            home_mid: Some(0.005),
            ..surge_kalshi.clone()
        };
        let oob_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &oob_touch_poly,
                kalshi: Some(&oob_kalshi),
                espn: None,
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 100.0,
                existing_home_open_usd: 0.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        reconcile_shadow_ledger(
            &mut oob_anchor_ledger,
            std::slice::from_ref(&oob_scan),
            &spec,
            now_ms + 30_000,
        );
        assert!(
            oob_anchor_ledger.filled_positions.is_empty(),
            "out-of-range 0.995 anchor must cancel resting Maker quote without filling"
        );
        assert!(oob_anchor_ledger.open_maker_quotes.is_empty());
        assert_eq!(
            oob_anchor_ledger.canceled_quotes[0].reason,
            "no_live_real_money_anchor"
        );

        // 19. Higher-edge away signal preempts lower-priority home resting $150 Maker quote (zero deadlock)
        let mut preempt_ledger = ShadowLedger::default();
        preempt_ledger.open_maker_quotes.insert(
            "nba-lal-sac-2026-12-23:SAC".to_owned(),
            super::ledger::OpenMakerQuote {
                quote_key: "nba-lal-sac-2026-12-23:SAC".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
                team: "SAC".to_owned(),
                token_id: "sac-tok".to_owned(),
                bid_price: 0.39,
                notional_usd: 150.0,
                fair_prob_at_quote: 0.45,
                created_utc_ms: now_ms,
                updated_utc_ms: now_ms,
            },
        );
        let preempt_poly = PolymarketNbaGame {
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel {
                    price: 0.29,
                    size_shares: 1_000.0,
                }],
                vec![BookLevel {
                    price: 0.30,
                    size_shares: 1_000.0,
                }],
            ),
            home_book: OutcomeOrderBook::from_unsorted_levels(
                "sac-tok",
                vec![BookLevel {
                    price: 0.39,
                    size_shares: 1_000.0,
                }],
                vec![BookLevel {
                    price: 0.40,
                    size_shares: 1_000.0,
                }],
            ),
            ..two_rung_poly
        };
        let fifty_kalshi = KalshiNbaGame {
            away_mid: Some(0.50),
            home_mid: Some(0.50),
            ..surge_kalshi
        };
        let fifty_espn = EspnGameAnchor {
            away_sportsbook_prob: Some(0.50),
            home_sportsbook_prob: Some(0.50),
            away_bpi_prob: None,
            home_bpi_prob: None,
            ..surge_espn
        };
        let preempt_scan = evaluate_aligned_game(
            &AlignedGameInput {
                poly: &preempt_poly,
                kalshi: Some(&fifty_kalshi),
                espn: Some(&fifty_espn),
                away_out_count: Some(0),
                home_out_count: Some(0),
                existing_filled_game_usd: 0.0,
                existing_away_filled_usd: 0.0,
                existing_home_filled_usd: 0.0,
                existing_away_open_usd: 0.0,
                existing_home_open_usd: 150.0,
                now_utc_ms: now_ms + 30_000,
            },
            &spec,
        );
        assert!((preempt_scan.away_report.recommended_usd - 150.0).abs() < 1e-6);
        assert_eq!(preempt_scan.home_report.action, ExecutionAction::NoTrade);
        assert_eq!(preempt_scan.home_report.reason, "game_budget_exhausted");
        reconcile_shadow_ledger(
            &mut preempt_ledger,
            std::slice::from_ref(&preempt_scan),
            &spec,
            now_ms + 30_000,
        );
        assert!(
            !preempt_ledger
                .open_maker_quotes
                .contains_key("nba-lal-sac-2026-12-23:SAC"),
            "preempted lower-priority SAC resting Maker quote must be evicted"
        );
        assert_eq!(preempt_ledger.filled_positions.len(), 1);
        assert_eq!(preempt_ledger.filled_positions[0].team, "LAL");
        assert!((preempt_ledger.filled_positions[0].notional_usd - 150.0).abs() < 1e-6);
        assert!(preempt_ledger
            .canceled_quotes
            .iter()
            .any(|c| c.quote_key == "nba-lal-sac-2026-12-23:SAC"
                && c.reason == "preempted_by_game_budget"));
    }

    #[tokio::test]
    async fn rfc8785_jcs_float_canonicalization_and_truncated_foundry_body_fail_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. RFC 8785 / ECMA-262 Number::toString & UTF-16 key order vectors
        assert_eq!(
            canonical_jcs_string(&json!({"net_maker_edge": 0.000001})),
            "{\"net_maker_edge\":0.000001}"
        );
        assert_eq!(
            canonical_jcs_string(&json!({"neg_micro": -0.000001, "nano": 1e-7})),
            "{\"nano\":1e-7,\"neg_micro\":-0.000001}"
        );
        assert_eq!(
            canonical_jcs_string(&json!({"e20": 1e20, "e21": 1e21, "zero": -0.0})),
            "{\"e20\":100000000000000000000,\"e21\":1e+21,\"zero\":0}"
        );
        assert_eq!(
            canonical_jcs_string(&json!({"\u{E000}": 1, "\u{1F600}": 2})),
            "{\"😀\":2,\"\u{E000}\":1}"
        );

        // RFC 8785 §3.2.2.3 / Appendix B IEEE-754 raw JSON input -> canonical JCS table
        let rfc8785_numbers: serde_json::Value = serde_json::from_str(
            "[333333333.33333329, 1E30, 4.50, 2e-3, 0.000000000000000000000000001]",
        )
        .expect("parse RFC 8785 Appendix B vector");
        assert_eq!(
            canonical_jcs_string(&rfc8785_numbers),
            "[333333333.3333333,1e+30,4.5,0.002,1e-27]"
        );

        // 1b. Missing or null ESPN `/status/type/state` must NOT default to `"pre"` (must trigger `UnknownClock`)
        let missing_state_event = json!({
            "date": "2026-12-24T02:00Z",
            "competitions": [{
                "date": "2026-12-24T02:00Z",
                "competitors": [
                    {"homeAway": "away", "team": {"abbreviation": "LAL"}},
                    {"homeAway": "home", "team": {"abbreviation": "SAC"}}
                ]
            }]
        });
        let parsed_missing_state =
            parse_espn_scoreboard_event(&missing_state_event).expect("parsed teams and date");
        assert_eq!(parsed_missing_state.state, "");
        assert_eq!(
            classify_clock_window(
                Some(parsed_missing_state.state.as_str()),
                parsed_missing_state.tipoff_utc_ms,
                1_798_060_800_000,
                180
            ),
            ClockSafetyWindow::UnknownClock
        );

        // 2. Truncated HTTP 200 response body from Foundry must fail closed (never unwrap_or_default -> Ok({}))
        let tmp_dir = tempdir().expect("tempdir");
        let spec = NbaCrossMarketSpec::default();
        let (empty_frame, empty_ledger, cnt) = persist_scan_frame_and_ledger(
            tmp_dir.path(),
            "2026-12-23",
            &spec,
            Vec::new(),
            1_798_060_800_000,
        )
        .expect("persist empty frame");
        let built = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &empty_frame,
            ledger: &empty_ledger,
            frame_count: cnt,
            code_digest: &"c".repeat(64),
            now_utc_ms: 1_798_060_805_000,
            max_stale_ms: 900_000,
        })
        .expect("build projection");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if req_str.contains("/ontology/services/workbench_access") {
                    let ok_body = serde_json::json!({"ontology":"MondayV3","release":"a".repeat(64)}).to_string();
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        ok_body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(ok_body.as_bytes()).await;
                    let _ = stream.shutdown().await;
                } else {
                    assert!(req_str.contains("/ontology/services/submit_stream_batch"));
                    // Declare Content-Length: 200 on HTTP 200 OK with 0 bytes sent and drop socket:
                    // old `unwrap_or_default()` converted this empty string to `Ok({})`!
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                    break;
                }
            }
        });

        let cfg = FoundryTargetConfig {
            foundry_url: format!("http://{addr}"),
            bearer_token: "test-token".to_owned(),
            organization: "monday".to_owned(),
            ontology: "MondayV3".to_owned(),
        };
        let push_res = push_projection_to_foundry(&cfg, &built).await;
        server_task.await.expect("expected submission after metadata read");
        let error = format!("{:#}", push_res.expect_err("truncated HTTP 200 body"));
        assert!(error.contains("response body on /ontology/services/submit_stream_batch"), "{error}");

        // 3. Foundry Balance.available & Portfolio.navUsd deduct incurred unsettled Taker V2 fees ($2.50 on $100 @ 0.50 w/ 0.0125/sh fee -> $4,897.50)
        // and transition cleanly to settled net PnL without double-counting fees.
        let fee_spec = NbaCrossMarketSpec {
            reference_capital_usd: 5_000.0,
            ..Default::default()
        };
        let (fee_frame, _, fee_cnt) = persist_scan_frame_and_ledger(
            tempdir().expect("fee dir").path(),
            "2026-12-23",
            &fee_spec,
            Vec::new(),
            1_798_060_900_000,
        )
        .expect("persist fee frame");
        let mut unsettled_pos = super::ledger::FilledShadowPosition {
            quote_key: "nba-lal-sac-2026-12-23:LAL".to_owned(),
            poly_slug: "nba-lal-sac-2026-12-23".to_owned(),
            team: "LAL".to_owned(),
            token_id: "lal-tok".to_owned(),
            fill_mode: "taker_shock_snipe".to_owned(),
            entry_price: 0.50,
            fee_per_share: 0.0125,
            notional_usd: 100.0,
            fair_prob_l2: 0.60,
            filled_utc_ms: 1_798_060_900_000,
            realized_pnl_usd: None,
        };
        assert!((unsettled_pos.incurred_fee_usd() - 2.50).abs() < 1e-9);
        let mut fee_ledger = ShadowLedger::default();
        fee_ledger.filled_positions.push(unsettled_pos.clone());
        let unsettled_proj = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &fee_frame,
            ledger: &fee_ledger,
            frame_count: fee_cnt,
            code_digest: &"d".repeat(64),
            now_utc_ms: 1_798_060_905_000,
            max_stale_ms: 900_000,
        })
        .expect("unsettled fee projection");
        let bal_row = &unsettled_proj
            .shadow_etl_batches
            .iter()
            .find(|b| b.source == "BalanceSource")
            .expect("BalanceSource")
            .rows[0];
        assert_eq!(
            bal_row.pointer("/properties/available/amount"),
            Some(&json!("4897.5"))
        );
        let port_row = &unsettled_proj
            .shadow_etl_batches
            .iter()
            .find(|b| b.source == "PortfolioSource")
            .expect("PortfolioSource")
            .rows[0];
        assert_eq!(port_row.pointer("/properties/navUsd"), Some(&json!(4997.5)));

        // Settle winning (200 shares * $1.00 = $200 payout => +$97.50 net PnL => $5,097.50 NAV & available, zero double fee!)
        unsettled_pos.realized_pnl_usd = Some(unsettled_pos.compute_settled_net_pnl_usd(true));
        assert_eq!(unsettled_pos.realized_pnl_usd, Some(97.5));
        fee_ledger.filled_positions[0] = unsettled_pos;
        let settled_proj = build_monday_v3_batches(&ProjectionBuildInput {
            options: Default::default(),
            frame: &fee_frame,
            ledger: &fee_ledger,
            frame_count: fee_cnt,
            code_digest: &"d".repeat(64),
            now_utc_ms: 1_798_060_910_000,
            max_stale_ms: 900_000,
        })
        .expect("settled fee projection");
        let settled_bal_row = &settled_proj
            .shadow_etl_batches
            .iter()
            .find(|b| b.source == "BalanceSource")
            .expect("BalanceSource")
            .rows[0];
        assert_eq!(
            settled_bal_row.pointer("/properties/available/amount"),
            Some(&json!("5097.5"))
        );
    }

    #[test]
    fn l2_tape_recorder_hash_chain_and_inplay_shadow_state_machine_enforces_strict_trade_through() {
        use super::l2_inplay_tape::{
            classify_inplay_shadow_phase, is_verified_scheduled_intermission,
            persist_l2_tape_frame, verify_l2_tape_chain, InPlayShadowPhase,
            InPlayShadowStateMachine, NbaL2GameTapeRecord, ShadowDipLimitQuote,
            DEFAULT_L2_TAPE_DEPTH,
        };
        use super::market_data::EspnLiveGameStatus;

        let now_ms = 1_798_000_000_000i64;
        let sb_ev = json!({
            "date": "2026-12-23T23:00:00Z",
            "status": {
                "period": 2,
                "clock": 0.0,
                "displayClock": "0.0",
                "type": { "state": "in", "name": "STATUS_HALFTIME", "shortDetail": "Halftime" }
            },
            "competitions": [{
                "date": "2026-12-23T23:00:00Z",
                "competitors": [
                    { "homeAway": "away", "score": "54", "team": { "abbreviation": "BOS" } },
                    { "homeAway": "home", "score": "60", "team": { "abbreviation": "ORL" } }
                ]
            }]
        });
        let ht_espn = parse_espn_scoreboard_event(&sb_ev).expect("parse halftime ESPN");
        let live_st = ht_espn.live_status.as_ref().expect("live_status");
        assert_eq!(live_st.away_score, Some(54));
        assert_eq!(live_st.home_score, Some(60));
        assert!(is_verified_scheduled_intermission(live_st));

        // Field-level fallback: empty outer `status: {}` must fall back to `competitions[0].status`
        let fallback_ev = json!({
            "date": "2026-12-23T23:00:00Z",
            "status": {},
            "competitions": [{
                "date": "2026-12-23T23:00:00Z",
                "status": {
                    "period": 1,
                    "clock": 0.0,
                    "displayClock": "0.0",
                    "type": { "state": "in", "name": "STATUS_END_PERIOD", "shortDetail": "End of 1st" }
                },
                "competitors": [
                    { "homeAway": "away", "score": "28", "team": { "abbreviation": "BOS" } },
                    { "homeAway": "home", "score": "31", "team": { "abbreviation": "ORL" } }
                ]
            }]
        });
        let fb_espn = parse_espn_scoreboard_event(&fallback_ev).expect("parse fallback ESPN");
        assert_eq!(fb_espn.state, "in");
        assert!(is_verified_scheduled_intermission(
            fb_espn.live_status.as_ref().expect("fallback live_status")
        ));

        // Live mid-quarter play must NOT be classified as a dead-ball intermission
        let live_play_st = EspnLiveGameStatus {
            period: Some(2),
            clock_secs: Some(312.0),
            display_clock: Some("5:12".to_owned()),
            status_name: "STATUS_IN_PROGRESS".to_owned(),
            status_detail: "5:12 - 2nd".to_owned(),
            away_score: Some(42),
            home_score: Some(45),
        };
        assert!(!is_verified_scheduled_intermission(&live_play_st));

        let make_poly = |away_ask: f64, away_ask_shares: f64, crossed: bool| PolymarketNbaGame {
            date_iso: "2026-12-23".to_owned(),
            away_team: "BOS".to_owned(),
            home_team: "ORL".to_owned(),
            slug: "nba-bos-orl-2026-12-23".to_owned(),
            title: "BOS @ ORL".to_owned(),
            description: "Official NBA final score including overtime.".to_owned(),
            volume_24h_usd: Some(50_000.0),
            start_time_utc_ms: Some(now_ms + 3_600_000),
            poly_venue_settled: false,
            poly_accepting_orders: true,
            away_token_id: "bos-tok".to_owned(),
            home_token_id: "orl-tok".to_owned(),
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "bos-tok",
                vec![BookLevel {
                    price: if crossed {
                        away_ask + 0.02
                    } else {
                        away_ask - 0.01
                    },
                    size_shares: 500.0,
                }],
                vec![BookLevel {
                    price: away_ask,
                    size_shares: away_ask_shares,
                }],
            ),
            home_book: OutcomeOrderBook::from_unsorted_levels(
                "orl-tok",
                vec![BookLevel {
                    price: 0.48,
                    size_shares: 500.0,
                }],
                vec![BookLevel {
                    price: 0.50,
                    size_shares: 500.0,
                }],
            ),
        };

        let poly_ht = make_poly(0.50, 500.0, false);
        assert_eq!(
            classify_inplay_shadow_phase(&poly_ht, Some(&ht_espn), now_ms, 180),
            InPlayShadowPhase::InPlayDeadBallIntermission
        );
        let poly_crossed = make_poly(0.50, 500.0, true);
        assert_eq!(
            classify_inplay_shadow_phase(&poly_crossed, Some(&ht_espn), now_ms, 180),
            InPlayShadowPhase::FailClosedBlocked
        );

        // Persist 2 hash-chained L2 tape frames and verify tamper detection
        let td = tempdir().expect("tape tempdir");
        let rec1 = NbaL2GameTapeRecord::build(
            &make_poly(0.55, 500.0, false),
            None,
            Some(&ht_espn),
            now_ms,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let (f1, _) = persist_l2_tape_frame(td.path(), "2026-12-23", now_ms, vec![rec1])
            .expect("persist frame 1");
        let rec2 = NbaL2GameTapeRecord::build(
            &make_poly(0.49, 500.0, false),
            None,
            Some(&ht_espn),
            now_ms + 15_000,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let (f2, _) = persist_l2_tape_frame(td.path(), "2026-12-23", now_ms + 15_000, vec![rec2])
            .expect("persist frame 2");
        assert_eq!(f2.prev_frame_sha256, f1.frame_sha256);

        let (summary, frames) = verify_l2_tape_chain(td.path()).expect("verify tape chain");
        assert_eq!(summary.frame_count, 2);
        assert_eq!(summary.unique_games, 1);
        assert_eq!(summary.intermission_observations, 2);
        assert!(summary.state_machine_synced);

        // State machine passive dip-bid test: limit=0.50 requires ask<=0.49 AND visible depth>=$100
        let mut sm = InPlayShadowStateMachine::default();
        sm.arm_dip_quote(ShadowDipLimitQuote {
            quote_key: "nba-bos-orl-2026-12-23:BOS".to_owned(),
            poly_slug: "nba-bos-orl-2026-12-23".to_owned(),
            team: "BOS".to_owned(),
            token_id: "bos-tok".to_owned(),
            limit_bid_price: 0.50,
            notional_usd: 100.0,
            allow_inplay_dip_fill: true,
            armed_utc_ms: now_ms,
        })
        .expect("arm dip quote");
        // Frame 1 has ask=0.55 -> must NOT fill
        sm.reconcile_frame(&frames[0]);
        assert_eq!(sm.shadow_fills.len(), 0);
        assert_eq!(sm.resting_dip_quotes.len(), 1);
        // Frame 2 has ask=0.49 x 500 shares ($245 depth >= $100) -> strict 1c trade-through zero-fee fill!
        sm.reconcile_frame(&frames[1]);
        assert_eq!(sm.shadow_fills.len(), 1);
        assert_eq!(sm.resting_dip_quotes.len(), 0);
        assert_eq!(sm.shadow_fills[0].fill_price, 0.50);
        assert_eq!(sm.shadow_fills[0].fee_per_share, 0.0);
        assert_eq!(
            sm.shadow_fills[0].phase_at_fill,
            InPlayShadowPhase::InPlayDeadBallIntermission
        );

        // Tampering with l2_tape.jsonl must fail closed
        let tape_path = td.path().join("l2_tape.jsonl");
        let corrupted = fs::read_to_string(&tape_path)
            .expect("read tape")
            .replace("nba-bos-orl-2026-12-23", "nba-tampered-2026-12-23");
        fs::write(&tape_path, corrupted).expect("write tampered tape");
        assert!(verify_l2_tape_chain(td.path()).is_err());

        // Regression 1: Intermission cancels pre-game-only quote (`allow_inplay_dip_fill = false`)
        let mut sm_pre = InPlayShadowStateMachine::default();
        sm_pre
            .arm_dip_quote(ShadowDipLimitQuote {
                quote_key: "nba-bos-orl-2026-12-23:BOS:pre".to_owned(),
                poly_slug: "nba-bos-orl-2026-12-23".to_owned(),
                team: "BOS".to_owned(),
                token_id: "bos-tok".to_owned(),
                limit_bid_price: 0.50,
                notional_usd: 100.0,
                allow_inplay_dip_fill: false,
                armed_utc_ms: now_ms,
            })
            .expect("arm pre-only quote");
        sm_pre.reconcile_frame(&frames[1]);
        assert_eq!(sm_pre.shadow_fills.len(), 0);
        assert_eq!(sm_pre.resting_dip_quotes.len(), 0);
        assert_eq!(sm_pre.cancel_events.len(), 1);

        // Regression 2: Two $100 @ 0.50 quotes (200 sh each) vs 0.49 x 250 shares fills ONLY first quote
        let td2 = tempdir().expect("depth deduction tempdir");
        let rec_250 = NbaL2GameTapeRecord::build(
            &make_poly(0.49, 250.0, false),
            None,
            Some(&ht_espn),
            now_ms + 30_000,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let (f_250, _) =
            persist_l2_tape_frame(td2.path(), "2026-12-23", now_ms + 30_000, vec![rec_250])
                .expect("persist 250sh frame");
        let mut sm_dup = InPlayShadowStateMachine::default();
        for idx in 1..=2 {
            sm_dup
                .arm_dip_quote(ShadowDipLimitQuote {
                    quote_key: format!("nba-bos-orl-2026-12-23:BOS:q{idx}"),
                    poly_slug: "nba-bos-orl-2026-12-23".to_owned(),
                    team: "BOS".to_owned(),
                    token_id: "bos-tok".to_owned(),
                    limit_bid_price: 0.50,
                    notional_usd: 100.0,
                    allow_inplay_dip_fill: true,
                    armed_utc_ms: now_ms + idx,
                })
                .expect("arm dup quote");
        }
        sm_dup.reconcile_frame(&f_250);
        assert_eq!(
            sm_dup.shadow_fills.len(),
            1,
            "only 250 visible shares exist; second 200-share quote must not fill"
        );
        assert_eq!(sm_dup.resting_dip_quotes.len(), 1);

        // Regression 3: Crash recovery preserves verified checkpoint history and replays ONLY suffix frames
        let td3 = tempdir().expect("crash recovery tempdir");
        let r_a = NbaL2GameTapeRecord::build(
            &make_poly(0.55, 500.0, false),
            None,
            Some(&ht_espn),
            now_ms,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let (fa, mut state_after_a) =
            persist_l2_tape_frame(td3.path(), "2026-12-23", now_ms, vec![r_a]).expect("frame a");
        state_after_a
            .arm_dip_quote(ShadowDipLimitQuote {
                quote_key: "nba-bos-orl-2026-12-23:BOS:saved".to_owned(),
                poly_slug: "nba-bos-orl-2026-12-23".to_owned(),
                team: "BOS".to_owned(),
                token_id: "bos-tok".to_owned(),
                limit_bid_price: 0.50,
                notional_usd: 100.0,
                allow_inplay_dip_fill: true,
                armed_utc_ms: now_ms,
            })
            .expect("arm saved quote");
        fs::write(
            td3.path().join("inplay_shadow_state.json"),
            serde_json::to_string_pretty(&state_after_a).expect("serialize state"),
        )
        .expect("write checkpoint state");
        // Append frame B directly to l2_tape.jsonl without updating inplay_shadow_state.json (simulated crash!)
        let r_b = NbaL2GameTapeRecord::build(
            &make_poly(0.49, 500.0, false),
            None,
            Some(&ht_espn),
            now_ms + 15_000,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let (_fb, _state_b) =
            persist_l2_tape_frame(td3.path(), "2026-12-23", now_ms + 15_000, vec![r_b])
                .expect("persist frame b");
        // Overwrite state back to frame A checkpoint so frame B is an unapplied tail frame
        fs::write(
            td3.path().join("inplay_shadow_state.json"),
            serde_json::to_string_pretty(&state_after_a).expect("serialize stale checkpoint"),
        )
        .expect("restore stale checkpoint");
        assert_eq!(state_after_a.last_frame_sha256, fa.frame_sha256);
        let r_c = NbaL2GameTapeRecord::build(
            &make_poly(0.55, 500.0, false),
            None,
            Some(&ht_espn),
            now_ms + 30_000,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let (_fc, recovered_state) =
            persist_l2_tape_frame(td3.path(), "2026-12-23", now_ms + 30_000, vec![r_c])
                .expect("recover checkpoint and persist frame c");
        assert_eq!(
            recovered_state.shadow_fills.len(),
            1,
            "checkpoint quote must survive crash recovery and fill on suffix frame B"
        );

        // Regression 4: One-sided book (ask without bid) fails closed into FailClosedBlocked and never fills
        let mut one_sided_poly = make_poly(0.49, 500.0, false);
        one_sided_poly.away_book.bids.clear();
        assert_eq!(
            classify_inplay_shadow_phase(&one_sided_poly, Some(&ht_espn), now_ms, 180),
            InPlayShadowPhase::FailClosedBlocked
        );
        let one_sided_rec = NbaL2GameTapeRecord::build(
            &one_sided_poly,
            None,
            Some(&ht_espn),
            now_ms + 40_000,
            180,
            DEFAULT_L2_TAPE_DEPTH,
        );
        let td4 = tempdir().expect("one-sided & acquisition failure tempdir");
        let (f_os, _) = persist_l2_tape_frame(
            td4.path(),
            "2026-12-23",
            now_ms + 40_000,
            vec![one_sided_rec],
        )
        .expect("persist one-sided");
        let mut sm_os = InPlayShadowStateMachine::default();
        sm_os
            .arm_dip_quote(ShadowDipLimitQuote {
                quote_key: "nba-bos-orl-2026-12-23:BOS:os".to_owned(),
                poly_slug: "nba-bos-orl-2026-12-23".to_owned(),
                team: "BOS".to_owned(),
                token_id: "bos-tok".to_owned(),
                limit_bid_price: 0.50,
                notional_usd: 100.0,
                allow_inplay_dip_fill: true,
                armed_utc_ms: now_ms,
            })
            .expect("arm os quote");
        sm_os.reconcile_frame(&f_os);
        assert_eq!(sm_os.shadow_fills.len(), 0);
        assert_eq!(sm_os.resting_dip_quotes.len(), 0);

        // Regression 5: Acquisition failure cancels resting L2 dip quotes and repairs missing trailing newline
        use super::l2_inplay_tape::persist_l2_tape_acquisition_failure_cancel;
        let tape4_path = td4.path().join("l2_tape.jsonl");
        let stripped_nl = fs::read_to_string(&tape4_path)
            .expect("read tape4")
            .trim_end_matches('\n')
            .to_owned();
        fs::write(&tape4_path, stripped_nl).expect("strip trailing newline");
        let mut sm_armed: InPlayShadowStateMachine = serde_json::from_str(
            &fs::read_to_string(td4.path().join("inplay_shadow_state.json")).expect("read st4"),
        )
        .expect("parse st4");
        sm_armed
            .arm_dip_quote(ShadowDipLimitQuote {
                quote_key: "nba-bos-orl-2026-12-23:BOS:err".to_owned(),
                poly_slug: "nba-bos-orl-2026-12-23".to_owned(),
                team: "BOS".to_owned(),
                token_id: "bos-tok".to_owned(),
                limit_bid_price: 0.50,
                notional_usd: 100.0,
                allow_inplay_dip_fill: true,
                armed_utc_ms: now_ms,
            })
            .expect("arm err quote");
        fs::write(
            td4.path().join("inplay_shadow_state.json"),
            serde_json::to_string_pretty(&sm_armed).expect("ser armed"),
        )
        .expect("save armed");
        let (_ferr, canceled_sm) = persist_l2_tape_acquisition_failure_cancel(
            td4.path(),
            "2026-12-23",
            now_ms + 50_000,
            "simulated_espn_timeout",
        )
        .expect("persist acquisition failure cancel after missing newline");
        assert!(canceled_sm.resting_dip_quotes.is_empty());
        assert_eq!(canceled_sm.cancel_events.len(), 1);
        let (ver4, _) =
            verify_l2_tape_chain(td4.path()).expect("verify chain after newline repair");
        assert_eq!(ver4.frame_count, 2);

        // Regression 6: Uncommitted partial JSON tail is truncated cleanly on next append without wedging
        let mut with_partial = fs::read_to_string(&tape4_path).expect("read tape4");
        with_partial.push_str("{\"schema_version\":\"monday.nba_l2_inplay_tape.v1\",\"trunc");
        fs::write(&tape4_path, with_partial).expect("write partial crash tail");
        let (_f_rec, _) = persist_l2_tape_acquisition_failure_cancel(
            td4.path(),
            "2026-12-23",
            now_ms + 60_000,
            "post_crash_cancel",
        )
        .expect("recover partial tail and append");
        let (ver5, _) =
            verify_l2_tape_chain(td4.path()).expect("verify chain after partial tail recovery");
        assert_eq!(ver5.frame_count, 3);

        // Regression 7: Corrupted committed checkpoint tail is NOT truncated on disk (fails closed!)
        let orig_bytes = fs::read(&tape4_path).expect("read tape4 bytes");
        let corrupted_committed = &orig_bytes[..orig_bytes.len() - 12];
        fs::write(&tape4_path, corrupted_committed).expect("corrupt committed checkpoint tail");
        assert!(
            persist_l2_tape_frame(td4.path(), "2026-12-23", now_ms + 65_000, Vec::new()).is_err(),
            "corrupted committed checkpoint tail must fail closed"
        );
        assert_eq!(
            fs::read(&tape4_path).expect("re-read tape4"),
            corrupted_committed,
            "corrupted committed checkpoint tail must remain untouched on disk"
        );

        // Regression 8: Missing/empty l2_tape.jsonl with existing state checkpoint refuses to reset history
        fs::write(&tape4_path, "").expect("truncate tape4 to empty");
        assert!(
            persist_l2_tape_frame(td4.path(), "2026-12-23", now_ms + 70_000, Vec::new()).is_err(),
            "missing/empty tape must fail closed when inplay_shadow_state.json holds existing checkpoint"
        );
    }

    #[test]
    fn inplay_ontology_checkpoint_and_deadball_cancel_before_live_resume() {
        use super::inplay_ontology::{
            build_event_checkpoint_for_game, compute_pit_q4_priors_from_scoreboards,
            extract_inplay_player_subgraph, BuildEventCheckpointInput,
            OntologyAdjudicatedInPlayDecision,
        };
        use super::l2_inplay_tape::{
            arm_ontology_adjudicated_dead_ball_quotes, persist_l2_tape_frame, InPlayShadowPhase,
            InPlayShadowStateMachine, NbaL2GameTapeRecord, OutcomeL2DepthSnapshot,
        };
        use super::market_data::EspnLiveGameStatus;

        // 1. Strict PIT Q4 priors ignore same-day games and compute B2B + shrunk Q4 margin from prior day
        let sb_prior = json!({
            "events": [{
                "season": { "type": 2 },
                "competitions": [{
                    "status": { "type": { "completed": true } },
                    "competitors": [
                        {
                            "homeAway": "away",
                            "team": { "abbreviation": "BOS" },
                            "linescores": [
                                { "period": 1, "value": 25.0 },
                                { "period": 2, "value": 25.0 },
                                { "period": 3, "value": 25.0 },
                                { "period": 4, "value": 38.0 }
                            ]
                        },
                        {
                            "homeAway": "home",
                            "team": { "abbreviation": "MIA" },
                            "linescores": [
                                { "period": 1, "value": 26.0 },
                                { "period": 2, "value": 26.0 },
                                { "period": 3, "value": 26.0 },
                                { "period": 4, "value": 22.0 }
                            ]
                        }
                    ]
                }]
            }]
        });
        let priors = compute_pit_q4_priors_from_scoreboards(
            "2026-12-23",
            &[
                ("2026-12-22".to_owned(), sb_prior.clone()),
                ("2026-12-23".to_owned(), sb_prior),
            ],
        );
        let bos_prior = priors.get("BOS").expect("BOS prior");
        assert_eq!(bos_prior.prior_games, 1);
        assert!(bos_prior.is_b2b);
        assert!(bos_prior.q4_margin_shrunk > 1.5);

        // 2. Q1-Q3 PBP subgraph separates tactical late-Q3 star rest from missing-star shock
        let mut plays = Vec::new();
        for idx in 0..20 {
            plays.push(json!({
                "period": { "number": if idx < 10 { 1 } else { 2 } },
                "clock": { "displayValue": "6:00" },
                "team": { "id": "1" },
                "participants": [{ "athlete": { "id": "BOS_STAR" } }],
                "type": { "text": "Jump Shot" },
                "text": "BOS_STAR misses 3pt",
                "shootingPlay": true,
                "scoringPlay": false,
                "pointsAttempted": 3,
                "awayScore": 48,
                "homeScore": 52
            }));
            plays.push(json!({
                "period": { "number": if idx < 10 { 1 } else { 2 } },
                "clock": { "displayValue": "5:30" },
                "team": { "id": "2" },
                "participants": [{ "athlete": { "id": "NYK_STAR" } }],
                "type": { "text": "Jump Shot" },
                "text": "NYK_STAR makes 2pt",
                "shootingPlay": true,
                "scoringPlay": true,
                "pointsAttempted": 2,
                "awayScore": 48,
                "homeScore": 54
            }));
        }
        plays.push(json!({
            "period": { "number": 3 },
            "clock": { "displayValue": "7:00" },
            "team": { "id": "1" },
            "participants": [{ "athlete": { "id": "BOS_STAR" } }],
            "type": { "text": "Jump Shot" },
            "text": "BOS_STAR makes 2pt",
            "shootingPlay": true,
            "scoringPlay": true,
            "pointsAttempted": 2,
            "awayScore": 74,
            "homeScore": 80
        }));
        plays.push(json!({
            "period": { "number": 3 },
            "clock": { "displayValue": "2:15" },
            "team": { "id": "1" },
            "participants": [
                { "athlete": { "id": "BOS_BENCH" } },
                { "athlete": { "id": "BOS_STAR" } }
            ],
            "type": { "text": "Substitution" },
            "text": "BOS_BENCH enters for BOS_STAR",
            "shootingPlay": false,
            "scoringPlay": false,
            "pointsAttempted": 0,
            "awayScore": 76,
            "homeScore": 82
        }));
        let unconfirmed_sum_json = json!({
            "boxscore": {
                "teams": [
                    { "team": { "id": "1", "abbreviation": "BOS" } },
                    { "team": { "id": "2", "abbreviation": "NYK" } }
                ]
            },
            "plays": plays.clone()
        });
        let unconfirmed_sub = extract_inplay_player_subgraph(&unconfirmed_sum_json, "BOS", "NYK")
            .expect("unconfirmed subgraph");
        assert!(!unconfirmed_sub.q3_end_confirmed);

        // ESPN teamless End Period play at 0.0 confirms Q3 end
        plays.push(json!({
            "period": { "number": 3 },
            "clock": { "displayValue": "0.0" },
            "type": { "text": "End Period" },
            "text": "End of the 3rd Quarter",
            "shootingPlay": false,
            "scoringPlay": false,
            "pointsAttempted": 0,
            "awayScore": 76,
            "homeScore": 82
        }));
        let sum_json = json!({
            "boxscore": {
                "teams": [
                    { "team": { "id": "1", "abbreviation": "BOS" } },
                    { "team": { "id": "2", "abbreviation": "NYK" } }
                ]
            },
            "plays": plays
        });
        let sub = extract_inplay_player_subgraph(&sum_json, "BOS", "NYK").expect("valid subgraph");
        assert!(sub.q3_end_confirmed);
        assert_eq!(sub.away_tactical_late_q3_rest, 1);
        assert_eq!(sub.away_star_shock, 0);
        assert_eq!(sub.home_star_shock, 1);

        let espn_q3_end = EspnGameAnchor {
            away_team: "BOS".to_owned(),
            home_team: "NYK".to_owned(),
            state: "in".to_owned(),
            tipoff_utc_ms: Some(1_798_060_000_000),
            away_sportsbook_prob: Some(0.45),
            home_sportsbook_prob: Some(0.55),
            away_bpi_prob: None,
            home_bpi_prob: None,
            live_status: Some(EspnLiveGameStatus {
                period: Some(3),
                clock_secs: Some(0.0),
                display_clock: Some("0.0".to_owned()),
                status_name: "STATUS_END_PERIOD".to_owned(),
                status_detail: "End of 3rd".to_owned(),
                away_score: Some(76),
                home_score: Some(82),
            }),
        };
        let cp = build_event_checkpoint_for_game(&BuildEventCheckpointInput {
            away_team: "BOS",
            home_team: "NYK",
            clock_window: ClockSafetyWindow::InPlayLive,
            poly_venue_settled: false,
            espn: Some(&espn_q3_end),
            inplay_subgraph: Some(&sub),
            pit_priors_verified: true,
            away_prior: Some(bos_prior),
            home_prior: None,
            observed_iso: "2026-12-23T23:55:00.000Z",
        });
        assert_eq!(cp.domain_archetype, "sports_inplay");
        assert_eq!(cp.window_regime, "quiescent_safe");
        assert_eq!(cp.checkpoint_code, "END_Q3");
        assert!(cp.domain_context_json.is_some());

        // Unverified historical Team PIT priors (partial scoreboard fetch failure) MUST keep END_Q3 frozen fail-closed
        let cp_unverified_priors = build_event_checkpoint_for_game(&BuildEventCheckpointInput {
            away_team: "BOS",
            home_team: "NYK",
            clock_window: ClockSafetyWindow::InPlayLive,
            poly_venue_settled: false,
            espn: Some(&espn_q3_end),
            inplay_subgraph: Some(&sub),
            pit_priors_verified: false,
            away_prior: Some(bos_prior),
            home_prior: None,
            observed_iso: "2026-12-23T23:55:00.000Z",
        });
        assert_eq!(cp_unverified_priors.window_regime, "frozen");
        assert!(cp_unverified_priors.invalidation_shock);

        // Lagging/unconfirmed Q3 PBP or scoreboard score mismatch MUST keep END_Q3 frozen fail-closed
        let cp_lagging = build_event_checkpoint_for_game(&BuildEventCheckpointInput {
            away_team: "BOS",
            home_team: "NYK",
            clock_window: ClockSafetyWindow::InPlayLive,
            poly_venue_settled: false,
            espn: Some(&espn_q3_end),
            inplay_subgraph: Some(&unconfirmed_sub),
            pit_priors_verified: true,
            away_prior: Some(bos_prior),
            home_prior: None,
            observed_iso: "2026-12-23T23:55:00.000Z",
        });
        assert_eq!(cp_lagging.window_regime, "frozen");
        assert!(cp_lagging.invalidation_shock);

        let mut espn_score_mismatch = espn_q3_end.clone();
        espn_score_mismatch
            .live_status
            .as_mut()
            .expect("live_status")
            .away_score = Some(79);
        let cp_mismatch = build_event_checkpoint_for_game(&BuildEventCheckpointInput {
            away_team: "BOS",
            home_team: "NYK",
            clock_window: ClockSafetyWindow::InPlayLive,
            poly_venue_settled: false,
            espn: Some(&espn_score_mismatch),
            inplay_subgraph: Some(&sub),
            pit_priors_verified: true,
            away_prior: Some(bos_prior),
            home_prior: None,
            observed_iso: "2026-12-23T23:55:00.000Z",
        });
        assert_eq!(cp_mismatch.window_regime, "frozen");
        assert!(cp_mismatch.invalidation_shock);

        // 3. Ontology-adjudicated dead-ball quote arms during InPlayDeadBallIntermission and auto-cancels on Q4 live resume
        let td = tempdir().expect("tempdir");
        let make_l2 = |tok: &str, bid: f64, ask: f64| -> OutcomeL2DepthSnapshot {
            let book = OutcomeOrderBook::from_unsorted_levels(
                tok,
                vec![BookLevel {
                    price: bid,
                    size_shares: 500.0,
                }],
                vec![BookLevel {
                    price: ask,
                    size_shares: 500.0,
                }],
            );
            OutcomeL2DepthSnapshot::from_book(&book, 5)
        };
        let deadball_rec = NbaL2GameTapeRecord {
            date_iso: "2026-12-23".to_owned(),
            poly_slug: "nba-bos-nyk-2026-12-23".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC23BOSNYK".to_owned()),
            away_team: "BOS".to_owned(),
            home_team: "NYK".to_owned(),
            phase: InPlayShadowPhase::InPlayDeadBallIntermission,
            espn_state: Some("in".to_owned()),
            live_status: espn_q3_end.live_status.clone(),
            kalshi_away_mid: Some(0.41),
            kalshi_home_mid: Some(0.59),
            away_l2: make_l2("tok-bos", 0.37, 0.38),
            home_l2: make_l2("tok-nyk", 0.62, 0.63),
        };
        persist_l2_tape_frame(
            td.path(),
            "2026-12-23",
            1_798_065_000_000,
            vec![deadball_rec.clone()],
        )
        .expect("persist deadball frame");

        let armed = arm_ontology_adjudicated_dead_ball_quotes(
            td.path(),
            &[OntologyAdjudicatedInPlayDecision {
                opportunity_id: "src:opp:nba:2026-12-23:BOS-NYK:BOS".to_owned(),
                underlying_id: "src:underlying:nba:2026-12-23:BOS-NYK".to_owned(),
                poly_slug: "nba-bos-nyk-2026-12-23".to_owned(),
                outcome_team: "BOS".to_owned(),
                token_id: "tok-bos".to_owned(),
                maker_bid_quote: 0.37,
                recommended_usd: 45.0,
                posterior_prob: 0.405,
                market_anchor_prob: 0.385,
                net_maker_edge_bps: 350.0,
                recommended_execution_tier: "maker_zero_fee_bid".to_owned(),
                cancel_before_live_resume: true,
                validation_passed: true,
                recommended_disposition: "shadow_candidate".to_owned(),
                causal_summary: "[END_Q3|BOS] dead_ball_zero_fee_maker".to_owned(),
            }],
            1_798_065_001_000,
        )
        .expect("arm ontology deadball quote");
        assert_eq!(armed, 1);

        // Next frame: Q4 live play resumes without filling -> quote MUST auto-cancel before live latency exposure!
        let mut live_q4_rec = deadball_rec;
        live_q4_rec.phase = InPlayShadowPhase::InPlayLiveActive;
        let (_f2, sm_after_live): (_, InPlayShadowStateMachine) = persist_l2_tape_frame(
            td.path(),
            "2026-12-23",
            1_798_065_120_000,
            vec![live_q4_rec],
        )
        .expect("persist Q4 live resume frame");
        assert!(sm_after_live.resting_dip_quotes.is_empty());
        assert_eq!(sm_after_live.cancel_events.len(), 1);
        assert_eq!(
            sm_after_live.cancel_events[0].reason,
            "cancel_before_live_resume"
        );

        // 4. Subsequent Ontology rejection revokes an already-armed dead-ball quote BEFORE any intra-deadball fill,
        // and first-seen usage tie-breaking (B, C, A with equal usage=300 where only A & B appear in Q3) matches Python (`away_star_shock == 1`)
        let td2 = tempdir().expect("tempdir2");
        let deadball_rec2 = NbaL2GameTapeRecord {
            date_iso: "2026-12-23".to_owned(),
            poly_slug: "nba-bos-nyk-2026-12-23".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC23BOSNYK".to_owned()),
            away_team: "BOS".to_owned(),
            home_team: "NYK".to_owned(),
            phase: InPlayShadowPhase::InPlayDeadBallIntermission,
            espn_state: Some("in".to_owned()),
            live_status: espn_q3_end.live_status.clone(),
            kalshi_away_mid: Some(0.41),
            kalshi_home_mid: Some(0.59),
            away_l2: make_l2("tok-bos", 0.37, 0.38),
            home_l2: make_l2("tok-nyk", 0.62, 0.63),
        };
        persist_l2_tape_frame(
            td2.path(),
            "2026-12-23",
            1_798_065_000_000,
            vec![deadball_rec2.clone()],
        )
        .expect("persist frame 1");
        let approved_dec = OntologyAdjudicatedInPlayDecision {
            opportunity_id: "src:opp:nba:2026-12-23:BOS-NYK:BOS".to_owned(),
            underlying_id: "src:underlying:nba:2026-12-23:BOS-NYK".to_owned(),
            poly_slug: "nba-bos-nyk-2026-12-23".to_owned(),
            outcome_team: "BOS".to_owned(),
            token_id: "tok-bos".to_owned(),
            maker_bid_quote: 0.37,
            recommended_usd: 45.0,
            posterior_prob: 0.405,
            market_anchor_prob: 0.385,
            net_maker_edge_bps: 350.0,
            recommended_execution_tier: "maker_zero_fee_bid".to_owned(),
            cancel_before_live_resume: true,
            validation_passed: true,
            recommended_disposition: "shadow_candidate".to_owned(),
            causal_summary: "[END_Q3|BOS] dead_ball_zero_fee_maker".to_owned(),
        };
        assert_eq!(
            arm_ontology_adjudicated_dead_ball_quotes(
                td2.path(),
                std::slice::from_ref(&approved_dec),
                1_798_065_001_000,
            )
            .expect("arm"),
            1
        );
        // Ontology reassessment revokes approval (empty or rejected) -> resting quote canceled immediately
        assert_eq!(
            arm_ontology_adjudicated_dead_ball_quotes(td2.path(), &[], 1_798_065_030_000)
                .expect("revoke"),
            0
        );
        let mut trade_through_rec2 = deadball_rec2;
        trade_through_rec2.away_l2 = make_l2("tok-bos", 0.33, 0.34);
        let (_f_rev, sm_rev) = persist_l2_tape_frame(
            td2.path(),
            "2026-12-23",
            1_798_065_060_000,
            vec![trade_through_rec2],
        )
        .expect("persist after revocation");
        assert!(sm_rev.shadow_fills.is_empty());
        assert_eq!(
            sm_rev.cancel_events.last().map(|e| e.reason.as_str()),
            Some("ontology_reassessment_revoked")
        );

        // Equal-usage B, C, A tie-break parity test
        let mut tie_plays = Vec::new();
        for ath in ["B", "C", "A"] {
            for _ in 0..3 {
                tie_plays.push(json!({
                    "period": { "number": 1 },
                    "clock": { "displayValue": "8:00" },
                    "team": { "id": "1" },
                    "participants": [{ "athlete": { "id": ath } }],
                    "type": { "text": "Jump Shot" },
                    "text": "shot",
                    "shootingPlay": true,
                    "scoringPlay": false,
                    "pointsAttempted": 2,
                    "awayScore": 50,
                    "homeScore": 50
                }));
            }
        }
        for _ in 0..25 {
            tie_plays.push(json!({
                "period": { "number": 2 },
                "clock": { "displayValue": "4:00" },
                "team": { "id": "2" },
                "participants": [{ "athlete": { "id": "H1" } }],
                "type": { "text": "Jump Shot" },
                "text": "shot",
                "shootingPlay": true,
                "scoringPlay": false,
                "pointsAttempted": 2,
                "awayScore": 50,
                "homeScore": 52
            }));
        }
        for ath in ["A", "B"] {
            tie_plays.push(json!({
                "period": { "number": 3 },
                "clock": { "displayValue": "5:00" },
                "team": { "id": "1" },
                "participants": [{ "athlete": { "id": ath } }],
                "type": { "text": "Jump Shot" },
                "text": "shot",
                "shootingPlay": true,
                "scoringPlay": false,
                "pointsAttempted": 2,
                "awayScore": 70,
                "homeScore": 74
            }));
        }
        let tie_sub = extract_inplay_player_subgraph(
            &json!({
                "boxscore": {
                    "teams": [
                        { "team": { "id": "1", "abbreviation": "BOS" } },
                        { "team": { "id": "2", "abbreviation": "NYK" } }
                    ]
                },
                "plays": tie_plays
            }),
            "BOS",
            "NYK",
        )
        .expect("tie subgraph");
        assert_eq!(tie_sub.away_star_shock, 1);

        // 5. Q3 assister (`participants[1]`) counts as Q3 appearance (`away_star_shock == 0`),
        // unfinalized yesterday games reject PIT prior caching, and `period >= 4` PBP freezes END_Q3 + advances anchor!
        use super::inplay_ontology::all_prior_regular_season_games_finalized;
        use super::market_data::enrich_espn_anchor_from_summary;

        let sb_in_progress = json!({
            "events": [{
                "season": { "type": 2 },
                "competitions": [{
                    "status": { "type": { "completed": false, "name": "STATUS_IN_PROGRESS" } },
                    "competitors": [
                        { "homeAway": "away", "team": { "abbreviation": "BOS" }, "linescores": [{ "period": 1, "value": 25.0 }] },
                        { "homeAway": "home", "team": { "abbreviation": "MIA" }, "linescores": [{ "period": 1, "value": 26.0 }] }
                    ]
                }]
            }]
        });
        assert!(!all_prior_regular_season_games_finalized(
            "2026-12-23",
            &[("2026-12-22".to_owned(), sb_in_progress)]
        ));

        let mut assist_plays = tie_plays.clone();
        // Now "C" appears in Q3 purely as assister (`participants[1]`) on a made 2pt shot -> away_star_shock becomes 0
        assist_plays.push(json!({
            "period": { "number": 3 },
            "clock": { "displayValue": "3:00" },
            "team": { "id": "1" },
            "participants": [
                { "athlete": { "id": "B" } },
                { "athlete": { "id": "C" } }
            ],
            "type": { "text": "Jump Shot" },
            "text": "B makes 2pt (C assists)",
            "shootingPlay": true,
            "scoringPlay": true,
            "pointsAttempted": 2,
            "awayScore": 72,
            "homeScore": 74
        }));
        assist_plays.push(json!({
            "period": { "number": 4 },
            "clock": { "displayValue": "11:45" },
            "team": { "id": "1" },
            "participants": [{ "athlete": { "id": "B" } }],
            "type": { "text": "Jump Shot" },
            "text": "Q4 resumed",
            "shootingPlay": true,
            "scoringPlay": true,
            "pointsAttempted": 2,
            "awayScore": 74,
            "homeScore": 74
        }));
        let q4_resumed_json = json!({
            "boxscore": {
                "teams": [
                    { "team": { "id": "1", "abbreviation": "BOS" } },
                    { "team": { "id": "2", "abbreviation": "NYK" } }
                ]
            },
            "plays": assist_plays
        });
        let q4_resumed_sub = extract_inplay_player_subgraph(&q4_resumed_json, "BOS", "NYK")
            .expect("q4_resumed subgraph");
        assert_eq!(q4_resumed_sub.away_star_shock, 0);
        assert!(q4_resumed_sub.q4_play_resumed);

        // Even before anchor enrichment, build_event_checkpoint_for_game blocks END_Q3 when q4_play_resumed is true
        let mut anchor_end_q3_72_74 = espn_q3_end.clone();
        anchor_end_q3_72_74.live_status.as_mut().unwrap().away_score = Some(72);
        anchor_end_q3_72_74.live_status.as_mut().unwrap().home_score = Some(74);
        let cp_q4_race = build_event_checkpoint_for_game(&BuildEventCheckpointInput {
            away_team: "BOS",
            home_team: "NYK",
            clock_window: ClockSafetyWindow::InPlayLive,
            poly_venue_settled: false,
            espn: Some(&anchor_end_q3_72_74),
            inplay_subgraph: Some(&q4_resumed_sub),
            pit_priors_verified: true,
            away_prior: Some(bos_prior),
            home_prior: None,
            observed_iso: "2026-12-23T23:55:00.000Z",
        });
        assert_eq!(cp_q4_race.window_regime, "live_latency_exposed");
        assert!(cp_q4_race.invalidation_shock);

        // And enrich_espn_anchor_from_summary advances live_status to period 4 active play so L2 tape cancels dead-ball quotes too
        enrich_espn_anchor_from_summary(&mut anchor_end_q3_72_74, &q4_resumed_json);
        assert_eq!(
            anchor_end_q3_72_74
                .live_status
                .as_ref()
                .and_then(|l| l.period),
            Some(4)
        );

        // 6. Crash after fsyncing an L2 tape frame (before state checkpoint write):
        // revoke_unapproved_ontology_dead_ball_quotes MUST replay committed unapplied frames FIRST
        // so historical fills are preserved before applying the current scan's revocation decision.
        use super::l2_inplay_tape::revoke_unapproved_ontology_dead_ball_quotes;
        let td3 = tempdir().expect("tempdir3");
        let deadball_rec3 = NbaL2GameTapeRecord {
            date_iso: "2026-12-23".to_owned(),
            poly_slug: "nba-bos-nyk-2026-12-23".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC23BOSNYK".to_owned()),
            away_team: "BOS".to_owned(),
            home_team: "NYK".to_owned(),
            phase: InPlayShadowPhase::InPlayDeadBallIntermission,
            espn_state: Some("in".to_owned()),
            live_status: espn_q3_end.live_status.clone(),
            kalshi_away_mid: Some(0.41),
            kalshi_home_mid: Some(0.59),
            away_l2: make_l2("tok-bos", 0.37, 0.38),
            home_l2: make_l2("tok-nyk", 0.62, 0.63),
        };
        persist_l2_tape_frame(
            td3.path(),
            "2026-12-23",
            1_798_065_000_000,
            vec![deadball_rec3.clone()],
        )
        .expect("persist crash-test frame 1");
        assert_eq!(
            arm_ontology_adjudicated_dead_ball_quotes(
                td3.path(),
                std::slice::from_ref(&approved_dec),
                1_798_065_001_000,
            )
            .expect("arm crash-test quote"),
            1
        );
        let state_path3 = td3.path().join("inplay_shadow_state.json");
        let stale_checkpoint_bytes = std::fs::read(&state_path3).expect("read armed checkpoint");

        // Frame 2 commits a strict trade-through fill (`0.33 / 0.34 < 0.37`) to l2_tape.jsonl
        let mut fill_rec3 = deadball_rec3;
        fill_rec3.away_l2 = make_l2("tok-bos", 0.33, 0.34);
        persist_l2_tape_frame(
            td3.path(),
            "2026-12-23",
            1_798_065_030_000,
            vec![fill_rec3],
        )
        .expect("persist crash-test frame 2");
        // Simulate crash before state checkpoint updated (restore pre-frame-2 state file)
        std::fs::write(&state_path3, &stale_checkpoint_bytes).expect("restore stale checkpoint");

        let revoked_after_replay =
            revoke_unapproved_ontology_dead_ball_quotes(td3.path(), &[], 1_798_065_060_000)
                .expect("replay then revoke");
        assert_eq!(revoked_after_replay, 0);
        let recovered_sm: InPlayShadowStateMachine = serde_json::from_str(
            &std::fs::read_to_string(&state_path3).expect("read recovered state"),
        )
        .expect("parse recovered state");
        assert_eq!(recovered_sm.shadow_fills.len(), 1);
        assert!(recovered_sm.resting_dip_quotes.is_empty());
        assert!(recovered_sm.cancel_events.is_empty());

        // 7. Full state reconstruction when `inplay_shadow_state.json` is missing:
        // `ontology_quote_events.jsonl` deterministically replays the Ontology quote arming
        // between frame 1 and frame 2 so historical Shadow fills are never lost, AND missing
        // `ontology_quote_events.jsonl` with non-empty state history fails closed.
        std::fs::remove_file(&state_path3).expect("remove state_path3 to force full replay");
        let hold_rec3 = NbaL2GameTapeRecord {
            date_iso: "2026-12-23".to_owned(),
            poly_slug: "nba-bos-nyk-2026-12-23".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC23BOSNYK".to_owned()),
            away_team: "BOS".to_owned(),
            home_team: "NYK".to_owned(),
            phase: InPlayShadowPhase::InPlayLiveActive,
            espn_state: Some("in".to_owned()),
            live_status: espn_q3_end.live_status.clone(),
            kalshi_away_mid: Some(0.41),
            kalshi_home_mid: Some(0.59),
            away_l2: make_l2("tok-bos", 0.40, 0.41),
            home_l2: make_l2("tok-nyk", 0.59, 0.60),
        };
        let (_f3, rebuilt_sm) = persist_l2_tape_frame(
            td3.path(),
            "2026-12-23",
            1_798_065_090_000,
            vec![hold_rec3.clone()],
        )
        .expect("rebuild full state from l2_tape.jsonl + ontology_quote_events.jsonl");
        assert_eq!(rebuilt_sm.shadow_fills.len(), 1);
        assert_eq!(rebuilt_sm.applied_ontology_journal_seq, 1);

        // Removing `ontology_quote_events.jsonl` while `inplay_shadow_state.json` records ontology quote history MUST fail closed
        std::fs::remove_file(td3.path().join("ontology_quote_events.jsonl"))
            .expect("remove ontology journal");
        assert!(persist_l2_tape_frame(
            td3.path(),
            "2026-12-23",
            1_798_065_120_000,
            vec![hold_rec3],
        )
        .is_err());
    }

    #[test]
    fn breaking_injury_rapm_repricing_matches_dec25_luka_shock_and_blocks_overshoot() {
        use super::breaking_injury_stream::{
            evaluate_injury_repricing, parse_breaking_nba_post, parse_jetstream_message,
            parse_x_filtered_stream_line, BreakingEventKind, IncomingSocialPost,
            InjuryRepricingInput, InjuryStatus, RapmPlayerTable, ShadowSnipeVerdict,
            SocialSourceKind, RAPM_PLAYER_TABLE_SCHEMA,
        };
        use super::spec::{sha256_jcs_value, EXECUTION_MODE};
        use std::collections::HashMap;

        let body = json!({
            "schema_version": RAPM_PLAYER_TABLE_SCHEMA,
            "execution_mode": EXECUTION_MODE,
            "as_of_date": "2026-12-24",
            "prior_games_used": 1235,
            "cur_games_used": 438,
            "player_count": 8,
            "players": [
                {
                    "player_norm": "luka doncic",
                    "display_name": "Luka Doncic",
                    "team_abbr": "LAL",
                    "rapm_per48": 12.51,
                    "expected_min_per_game": 36.2,
                    "vor_pts_per_game": 10.94,
                    "spread_impact_pts": 3.50,
                    "out_logit_shift": 0.5075,
                    "typical_starter": true,
                    "cur_season_gp": 25
                },
                {
                    "player_norm": "austin reaves",
                    "display_name": "Austin Reaves",
                    "team_abbr": "LAL",
                    "rapm_per48": 3.2,
                    "expected_min_per_game": 33.0,
                    "vor_pts_per_game": 3.57,
                    "spread_impact_pts": 1.14,
                    "out_logit_shift": 0.165,
                    "typical_starter": true,
                    "cur_season_gp": 26
                },
                {
                    "player_norm": "quentin grimes",
                    "display_name": "Quentin Grimes",
                    "team_abbr": "LAL",
                    "rapm_per48": 0.5,
                    "expected_min_per_game": 22.0,
                    "vor_pts_per_game": 1.14,
                    "spread_impact_pts": 0.36,
                    "out_logit_shift": 0.052,
                    "typical_starter": false,
                    "cur_season_gp": 24
                },
                {
                    "player_norm": "matisse thybulle",
                    "display_name": "Matisse Thybulle",
                    "team_abbr": "LAL",
                    "rapm_per48": 0.2,
                    "expected_min_per_game": 20.0,
                    "vor_pts_per_game": 0.91,
                    "spread_impact_pts": 0.29,
                    "out_logit_shift": 0.042,
                    "typical_starter": false,
                    "cur_season_gp": 22
                },
                {
                    "player_norm": "walker kessler",
                    "display_name": "Walker Kessler",
                    "team_abbr": "LAL",
                    "rapm_per48": 1.8,
                    "expected_min_per_game": 28.0,
                    "vor_pts_per_game": 2.21,
                    "spread_impact_pts": 0.71,
                    "out_logit_shift": 0.103,
                    "typical_starter": false,
                    "cur_season_gp": 25
                },
                {
                    "player_norm": "karl anthony towns",
                    "display_name": "Karl-Anthony Towns",
                    "team_abbr": "NYK",
                    "rapm_per48": 7.5,
                    "expected_min_per_game": 34.0,
                    "vor_pts_per_game": 6.73,
                    "spread_impact_pts": 2.15,
                    "out_logit_shift": 0.312,
                    "typical_starter": true,
                    "cur_season_gp": 27
                },
                {
                    "player_norm": "pj washington",
                    "display_name": "P.J. Washington",
                    "team_abbr": "DAL",
                    "rapm_per48": 2.4,
                    "expected_min_per_game": 31.0,
                    "vor_pts_per_game": 2.84,
                    "spread_impact_pts": 0.91,
                    "out_logit_shift": 0.132,
                    "typical_starter": true,
                    "cur_season_gp": 24
                },
                {
                    "player_norm": "jaren jackson",
                    "display_name": "Jaren Jackson Jr.",
                    "team_abbr": "MEM",
                    "rapm_per48": 5.8,
                    "expected_min_per_game": 32.0,
                    "vor_pts_per_game": 5.20,
                    "spread_impact_pts": 1.66,
                    "out_logit_shift": 0.241,
                    "typical_starter": true,
                    "cur_season_gp": 25
                }
            ]
        });
        let valid_sha = sha256_jcs_value(&body);
        let mut sealed = body.clone();
        sealed
            .as_object_mut()
            .expect("obj")
            .insert("artifact_sha256".to_owned(), json!(valid_sha));

        let table = RapmPlayerTable::from_json_str_verified(&sealed.to_string())
            .expect("verified JCS RAPM table");
        assert_eq!(table.by_norm.len(), 8);

        // Tamper detection MUST fail closed
        let mut tampered = sealed.clone();
        tampered["players"][0]["out_logit_shift"] = json!(0.99);
        assert!(RapmPlayerTable::from_json_str_verified(&tampered.to_string()).is_err());

        // 1. Exact Dec 25 Shams Luka Doncic OUT post parsed cleanly via Bluesky Jetstream format
        let jetstream_frame = json!({
            "did": "did:plc:sa73fbx3vxzh2fw5pu5wmief",
            "time_us": 1_798_160_718_200_000_i64,
            "kind": "commit",
            "commit": {
                "operation": "create",
                "collection": "app.bsky.feed.post",
                "rkey": "abc123",
                "record": {
                    "createdAt": "2026-12-25T01:05:18.000Z",
                    "text": "Lakers' Luka Doncic is out for Christmas Day against the Philadelphia 76ers due to a right quad contusion."
                }
            }
        });
        let mut handle_map = HashMap::new();
        handle_map.insert(
            "did:plc:sa73fbx3vxzh2fw5pu5wmief".to_owned(),
            "shamsbot.bsky.social".to_owned(),
        );
        let (_ts, post_opt) =
            parse_jetstream_message(&jetstream_frame.to_string(), &handle_map, 1_798_160_718_400)
                .expect("jetstream parsed");
        let post = post_opt.expect("post extracted");
        let events = parse_breaking_nba_post(&post, &table);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].player_norm, "luka doncic");
        assert_eq!(events[0].status, InjuryStatus::Out);
        assert_eq!(events[0].kind, BreakingEventKind::DirectInjuryReport);

        // 1a. Early stale Polymarket book (PHI @ 0.42 ask) -> ActionableShadowSnipe
        let phi_early = OutcomeOrderBook::from_unsorted_levels(
            "phi-tok",
            vec![BookLevel {
                price: 0.41,
                size_shares: 2_000.0,
            }],
            vec![BookLevel {
                price: 0.42,
                size_shares: 2_350.0,
            }],
        );
        let lal_book = OutcomeOrderBook::from_unsorted_levels(
            "lal-tok",
            vec![BookLevel {
                price: 0.58,
                size_shares: 2_000.0,
            }],
            vec![BookLevel {
                price: 0.59,
                size_shares: 2_000.0,
            }],
        );
        let dec_early = evaluate_injury_repricing(&InjuryRepricingInput {
            event: &events[0],
            away_team: "PHI",
            home_team: "LAL",
            away_anchor_prob: 0.41,
            away_book: &phi_early,
            home_book: &lal_book,
            away_ws_age_ms: Some(250),
            home_ws_age_ms: Some(250),
            max_poly_ws_age_ms: 30_000,
            kalshi_away_mid: Some(0.41),
            kalshi_home_mid: Some(0.59),
            prior_absence_weight: None,
            min_net_edge_prob: 0.015,
            min_fillable_usd: 25.0,
        })
        .expect("repricing decision");
        assert_eq!(dec_early.beneficiary_team, "PHI");
        assert_eq!(events[0].opponent_hint.as_deref(), Some("PHI"));
        assert!(dec_early.theoretical_fair_prob > 0.52 && dec_early.theoretical_fair_prob < 0.55);
        assert_eq!(dec_early.verdict, ShadowSnipeVerdict::ActionableShadowSnipe);
        assert!(dec_early.fillable_usd_under_ceiling > 900.0);

        // 1a-ii. Stale/unconfirmed WS book MUST fail closed (never snipe REST seed or stale WS)
        let dec_stale = evaluate_injury_repricing(&InjuryRepricingInput {
            event: &events[0],
            away_team: "PHI",
            home_team: "LAL",
            away_anchor_prob: 0.41,
            away_book: &phi_early,
            home_book: &lal_book,
            away_ws_age_ms: None,
            home_ws_age_ms: Some(100),
            max_poly_ws_age_ms: 30_000,
            kalshi_away_mid: Some(0.41),
            kalshi_home_mid: Some(0.59),
            prior_absence_weight: None,
            min_net_edge_prob: 0.015,
            min_fillable_usd: 25.0,
        })
        .expect("stale decision");
        assert_eq!(dec_stale.verdict, ShadowSnipeVerdict::InsufficientEdgeOrDepth);
        assert_eq!(dec_stale.reason, "stale_or_unconfirmed_polymarket_ws_book");

        // 1a-iii. Duplicate confirmation of already-recorded Out status MUST yield delta=0 (no double-counting)
        let dec_dup = evaluate_injury_repricing(&InjuryRepricingInput {
            event: &events[0],
            away_team: "PHI",
            home_team: "LAL",
            away_anchor_prob: 0.51,
            away_book: &phi_early,
            home_book: &lal_book,
            away_ws_age_ms: Some(250),
            home_ws_age_ms: Some(250),
            max_poly_ws_age_ms: 30_000,
            kalshi_away_mid: Some(0.51),
            kalshi_home_mid: Some(0.49),
            prior_absence_weight: Some(1.0),
            min_net_edge_prob: 0.015,
            min_fillable_usd: 25.0,
        })
        .expect("duplicate status decision");
        assert_eq!(dec_dup.verdict, ShadowSnipeVerdict::InsufficientEdgeOrDepth);
        assert_eq!(dec_dup.reason, "duplicate_or_unchanged_player_status");
        assert!((dec_dup.delta_absence_weight).abs() < 1e-9);

        // 1b. Retail overshoot book at dt=+145s (PHI @ 0.54 ask vs Kalshi 0.515) -> OvershootBlocked!
        let phi_overshoot = OutcomeOrderBook::from_unsorted_levels(
            "phi-tok",
            vec![BookLevel {
                price: 0.53,
                size_shares: 2_000.0,
            }],
            vec![BookLevel {
                price: 0.54,
                size_shares: 2_000.0,
            }],
        );
        let dec_over = evaluate_injury_repricing(&InjuryRepricingInput {
            event: &events[0],
            away_team: "PHI",
            home_team: "LAL",
            away_anchor_prob: 0.41,
            away_book: &phi_overshoot,
            home_book: &lal_book,
            away_ws_age_ms: Some(250),
            home_ws_age_ms: Some(250),
            max_poly_ws_age_ms: 30_000,
            kalshi_away_mid: Some(0.515),
            kalshi_home_mid: Some(0.485),
            prior_absence_weight: None,
            min_net_edge_prob: 0.015,
            min_fillable_usd: 25.0,
        })
        .expect("overshoot decision");
        assert_eq!(dec_over.verdict, ShadowSnipeVerdict::OvershootBlocked);

        // 2. Non-injury contract extension post MUST be ignored (zero false positives)
        let ext_post = IncomingSocialPost {
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle: "shamsbot.bsky.social".to_owned(),
            post_id: "at://ext".to_owned(),
            created_utc_ms: 1_798_160_000_000,
            received_utc_ms: 1_798_160_000_200,
            text: "BREAKING: New York Knicks All-Star Karl-Anthony Towns has agreed on a four-year, $220 million contract extension.".to_owned(),
            image_alts: Vec::new(),
        };
        assert!(parse_breaking_nba_post(&ext_post, &table).is_empty());

        // 3. Negation guard ("is not out") MUST not trigger Out
        let neg_post = IncomingSocialPost {
            source_kind: SocialSourceKind::XFilteredStream,
            author_handle: "@ShamsCharania".to_owned(),
            post_id: "x:999".to_owned(),
            created_utc_ms: 1_798_160_000_000,
            received_utc_ms: 1_798_160_000_200,
            text: "Update: Luka Doncic is not out tonight and is expected to play.".to_owned(),
            image_alts: Vec::new(),
        };
        let neg_events = parse_breaking_nba_post(&neg_post, &table);
        assert_eq!(neg_events.len(), 1);
        assert_eq!(neg_events[0].status, InjuryStatus::Available);

        // 4. Starting lineup card alt-text detects Luka Doncic SurpriseLineupOmission
        let lineup_post = IncomingSocialPost {
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle: "dailynbalineups.bsky.social".to_owned(),
            post_id: "at://lineup".to_owned(),
            created_utc_ms: 1_798_160_000_000,
            received_utc_ms: 1_798_160_000_200,
            text: "🏀 12/25 Lakers Starting Lineup vs 76ers".to_owned(),
            image_alts: vec!["Graphical lineup card for the Lakers starting 5 against the 76ers. Flex: Austin Reaves. Flex: Quentin Grimes. Flex: Matisse Thybulle. Flex: Walker Kessler.".to_owned()],
        };
        let lineup_events = parse_breaking_nba_post(&lineup_post, &table);
        assert_eq!(lineup_events.len(), 1);
        assert_eq!(lineup_events[0].kind, BreakingEventKind::SurpriseLineupOmission);
        assert_eq!(lineup_events[0].player_norm, "luka doncic");

        // 5. X API v2 Filtered Stream NDJSON parsing
        let x_line = json!({
            "data": {
                "id": "2004000001",
                "text": "Luka Doncic has been ruled out tonight.",
                "author_id": "42",
                "created_at": "2026-12-25T01:05:18.000Z"
            },
            "includes": {
                "users": [{"id": "42", "username": "ShamsCharania"}]
            }
        });
        let x_post = parse_x_filtered_stream_line(&x_line.to_string(), 1_798_160_718_500)
            .expect("x stream post");
        assert_eq!(x_post.author_handle, "@ShamsCharania");
        assert_eq!(parse_breaking_nba_post(&x_post, &table).len(), 1);

        // 6. Multi-player contrasting status sentence splits cleanly without cross-contaminating statuses
        let multi_post = IncomingSocialPost {
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle: "shamsbot.bsky.social".to_owned(),
            post_id: "at://multi".to_owned(),
            created_utc_ms: 1_798_160_000_000,
            received_utc_ms: 1_798_160_000_200,
            text: "Luka Doncic is out, but Austin Reaves will play tonight.".to_owned(),
            image_alts: Vec::new(),
        };
        let multi_ev = parse_breaking_nba_post(&multi_post, &table);
        assert_eq!(multi_ev.len(), 2);
        assert_eq!(multi_ev[0].player_norm, "luka doncic");
        assert_eq!(multi_ev[0].status, InjuryStatus::Out);
        assert_eq!(multi_ev[1].player_norm, "austin reaves");
        assert_eq!(multi_ev[1].status, InjuryStatus::Available);

        // 6b. Single-player mixed historical + current status in one clause MUST fail closed
        let mixed_single_post = IncomingSocialPost {
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle: "shamsbot.bsky.social".to_owned(),
            post_id: "at://mixed-single".to_owned(),
            created_utc_ms: 1_798_160_000_000,
            received_utc_ms: 1_798_160_000_200,
            text: "Luka Doncic was ruled out yesterday and will play tonight.".to_owned(),
            image_alts: Vec::new(),
        };
        assert!(parse_breaking_nba_post(&mixed_single_post, &table).is_empty());

        // 7. Abbreviations/suffixes ("P.J.", "Jr.") MUST NOT break sentence splitting
        let abbrev_post = IncomingSocialPost {
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle: "shamsbot.bsky.social".to_owned(),
            post_id: "at://abbrev".to_owned(),
            created_utc_ms: 1_798_160_000_000,
            received_utc_ms: 1_798_160_000_200,
            text: "P.J. Washington is out tonight. Jaren Jackson Jr. has been ruled out tonight.".to_owned(),
            image_alts: Vec::new(),
        };
        let abbrev_ev = parse_breaking_nba_post(&abbrev_post, &table);
        assert_eq!(abbrev_ev.len(), 2);
        assert!(abbrev_ev.iter().any(|e| e.player_norm == "pj washington" && e.status == InjuryStatus::Out));
        assert!(abbrev_ev.iter().any(|e| e.player_norm == "jaren jackson" && e.status == InjuryStatus::Out));

        // 8. Back-to-back deterministic game selection: opponent hint disambiguates, ambiguous fails closed
        let mut b2b_games = HashMap::new();
        let now_ms = 1_798_160_000_000_i64;
        b2b_games.insert(
            "nba-phi-lal-2026-12-25".to_owned(),
            super::ws_shock_recorder::TrackedNbaGame {
                date_iso: "2026-12-25".to_owned(),
                poly_slug: "nba-phi-lal-2026-12-25".to_owned(),
                kalshi_event_ticker: None,
                away_team: "PHI".to_owned(),
                home_team: "LAL".to_owned(),
                away_token_id: "phi-tok".to_owned(),
                home_token_id: "lal-tok".to_owned(),
                tipoff_utc_ms: Some(now_ms + 8 * 3_600 * 1_000),
                espn_state: Some("pre".to_owned()),
                away_book: phi_early.clone(),
                home_book: lal_book.clone(),
                away_ws_updated_ms: Some(now_ms - 100),
                home_ws_updated_ms: Some(now_ms - 100),
                kalshi_away_history: std::collections::VecDeque::new(),
                kalshi_home_history: std::collections::VecDeque::new(),
                last_shock_trigger_ms: None,
            },
        );
        b2b_games.insert(
            "nba-lal-sac-2026-12-26".to_owned(),
            super::ws_shock_recorder::TrackedNbaGame {
                date_iso: "2026-12-26".to_owned(),
                poly_slug: "nba-lal-sac-2026-12-26".to_owned(),
                kalshi_event_ticker: None,
                away_team: "LAL".to_owned(),
                home_team: "SAC".to_owned(),
                away_token_id: "lal2-tok".to_owned(),
                home_token_id: "sac-tok".to_owned(),
                tipoff_utc_ms: Some(now_ms + 32 * 3_600 * 1_000),
                espn_state: Some("pre".to_owned()),
                away_book: lal_book.clone(),
                home_book: phi_early.clone(),
                away_ws_updated_ms: Some(now_ms - 100),
                home_ws_updated_ms: Some(now_ms - 100),
                kalshi_away_history: std::collections::VecDeque::new(),
                kalshi_home_history: std::collections::VecDeque::new(),
                last_shock_trigger_ms: None,
            },
        );
        // Opponent hint "PHI" selects PHI@LAL deterministically
        assert_eq!(
            super::ws_shock_recorder::select_matching_pregame_slug(&b2b_games, &events[0], now_ms, 60).as_deref(),
            Some("nba-phi-lal-2026-12-25")
        );
        // Ambiguous post without opponent or "tonight" fails closed (None)
        let mut ambiguous_ev = events[0].clone();
        ambiguous_ev.opponent_hint = None;
        ambiguous_ev.mentions_tonight = false;
        assert_eq!(
            super::ws_shock_recorder::select_matching_pregame_slug(&b2b_games, &ambiguous_ev, now_ms, 60),
            None
        );
    }

    #[test]
    fn cross_venue_shock_detector_and_jcs_shock_tape_chain_detect_lag_overshoot_and_tamper() {
        use super::market_data::{parse_kalshi_fast_events_quotes, parse_kalshi_nba_event_ticker};
        use super::ws_shock_recorder::{
            absence_weight_at_anchor, adjust_away_anchor_for_other_post_anchor_injuries,
            apply_poly_ws_invalidation, build_fresh_markout_sample,
            default_discovery_dates_for_utc_ms, evaluate_cross_venue_shock, is_backfill_stale_post,
            is_superseded_by_newer_record, merge_discovered_games,
            record_player_absence_transition, verify_shock_tape_chain, CrossVenueShockParams,
            DiscoveredGamesSnapshot, MarkoutSampleInput, PlayerAbsenceRecord,
            PostAnchorAdjustInput, ShockTapeWriter, TrackedNbaGame,
        };
        use super::breaking_injury_stream::{InjuryStatus, ShadowSnipeVerdict};
        use std::collections::VecDeque;

        assert_eq!(
            parse_kalshi_nba_event_ticker("KXNBAGAME-26DEC25PHILAL"),
            Some(("2026-12-25".to_owned(), "PHI".to_owned(), "LAL".to_owned()))
        );
        let fast_quotes = parse_kalshi_fast_events_quotes(&json!({
            "events": [{
                "event_ticker": "KXNBAGAME-26DEC25PHILAL",
                "markets": [
                    {"ticker": "KXNBAGAME-26DEC25PHILAL-PHI", "yes_bid_dollars": "0.5100", "yes_ask_dollars": "0.5300"},
                    {"ticker": "KXNBAGAME-26DEC25PHILAL-LAL", "yes_bid_dollars": "0.4700", "yes_ask_dollars": "0.4900"}
                ]
            }]
        }));
        let (ev_t, a_m, h_m) = fast_quotes
            .get(&("2026-12-25".to_owned(), "PHI".to_owned(), "LAL".to_owned()))
            .expect("fast kalshi quote");
        assert_eq!(ev_t, "KXNBAGAME-26DEC25PHILAL");
        assert!((a_m.expect("phi mid") - 0.52).abs() < 1e-9);
        assert!((h_m.expect("lal mid") - 0.48).abs() < 1e-9);

        let now_ms = 1_798_160_765_000_i64; // T-20h before tipoff
        let tipoff_ms = now_ms + 72_000_000;
        let mut game = TrackedNbaGame {
            date_iso: "2026-12-25".to_owned(),
            poly_slug: "nba-phi-lal-2026-12-25".to_owned(),
            kalshi_event_ticker: Some("KXNBAGAME-26DEC25PHILAL".to_owned()),
            away_team: "PHI".to_owned(),
            home_team: "LAL".to_owned(),
            away_token_id: "phi-tok".to_owned(),
            home_token_id: "lal-tok".to_owned(),
            tipoff_utc_ms: Some(tipoff_ms),
            espn_state: Some("pre".to_owned()),
            away_book: OutcomeOrderBook::from_unsorted_levels(
                "phi-tok",
                vec![BookLevel { price: 0.48, size_shares: 1_000.0 }],
                vec![BookLevel { price: 0.49, size_shares: 2_000.0 }],
            ),
            home_book: OutcomeOrderBook::from_unsorted_levels(
                "lal-tok",
                vec![BookLevel { price: 0.51, size_shares: 1_000.0 }],
                vec![BookLevel { price: 0.52, size_shares: 2_000.0 }],
            ),
            away_ws_updated_ms: Some(now_ms - 500),
            home_ws_updated_ms: Some(now_ms - 500),
            kalshi_away_history: VecDeque::new(),
            kalshi_home_history: VecDeque::new(),
            last_shock_trigger_ms: None,
        };
        game.push_kalshi_sample(now_ms - 25_000, Some(0.41), Some(0.59));
        game.push_kalshi_sample(now_ms - 1_000, Some(0.52), Some(0.48));

        let shock_params = CrossVenueShockParams {
            min_kalshi_shock_bps: 300.0,
            shock_lookback_ms: 30_000,
            min_lag_net_edge_bps: 100.0,
            min_fillable_usd: 25.0,
            tipoff_freeze_secs: 60,
            max_poly_ws_age_ms: 30_000,
        };

        // Kalshi PHI jumped +1100bps to 0.52 while Poly WS ask sits at 0.49 -> net edge ~175bps -> ActionableShadowSnipe
        let shock = evaluate_cross_venue_shock(&game, now_ms, &shock_params).expect("shock detected");
        assert_eq!(shock.rising_team, "PHI");
        assert!(shock.kalshi_delta_bps > 1000.0);
        assert_eq!(shock.verdict, ShadowSnipeVerdict::ActionableShadowSnipe);

        // Tipoff freeze (30s before tipoff) MUST suppress shock detection
        let frozen_game = TrackedNbaGame {
            tipoff_utc_ms: Some(now_ms + 30_000),
            ..game.clone()
        };
        assert!(evaluate_cross_venue_shock(&frozen_game, now_ms, &shock_params).is_none());

        // Hash-chained shock_events.jsonl + session_start + freshness-gated markouts + tamper fail-closed check
        // UTC 2026-12-26 01:00:00Z MUST include 2026-12-25 so US evening NBA slates are never dropped at UTC midnight
        let dec26_0100_utc_ms = 1_798_246_800_000_i64;
        assert_eq!(
            default_discovery_dates_for_utc_ms(dec26_0100_utc_ms),
            vec![
                "2026-12-25".to_owned(),
                "2026-12-26".to_owned(),
                "2026-12-27".to_owned(),
            ]
        );
        // Backfill stale social posts (> 120s old) must be separated from live breaking shocks
        assert!(!is_backfill_stale_post(now_ms - 10_000, now_ms));
        assert!(is_backfill_stale_post(now_ms - 180_000, now_ms));

        // Stale Kalshi fallback anchor (>120s) + stale Poly WS MUST return None fail-closed
        let mut stale_anchor_game = game.clone();
        stale_anchor_game.kalshi_away_history.clear();
        stale_anchor_game
            .kalshi_away_history
            .push_back((now_ms - 300_000, 0.41));
        stale_anchor_game.away_ws_updated_ms = Some(now_ms - 120_000);
        assert!(stale_anchor_game
            .pre_shock_away_anchor_prob(now_ms, 30_000)
            .is_none());

        // Rapid retraction alignment: Out recorded at t=0, retraction Available at t=+10s while anchor
        // is still at t=-10s -> absence_weight_at_anchor returns Some(0.0) (delta=0, no false bounce!)
        let hist = vec![PlayerAbsenceRecord {
            ts_ms: now_ms,
            absence_weight: 1.0,
            team_abbr: "LAL".to_owned(),
            out_logit_shift: 0.50,
        }];
        assert_eq!(
            absence_weight_at_anchor(Some(&hist), now_ms - 10_000, InjuryStatus::Available, false),
            Some(0.0)
        );
        // After anchor updates past t=0, absence_weight_at_anchor returns Some(1.0) (real upgrade delta!)
        assert_eq!(
            absence_weight_at_anchor(Some(&hist), now_ms + 30_000, InjuryStatus::Available, false),
            Some(1.0)
        );

        // Out-of-order backfill MUST NOT roll back a newer Available update, MUST be flagged as
        // superseded for live repricing, AND real recorded weight stays 0.0 (never synthetic -0.35)!
        let mut ooo_hist = Vec::new();
        record_player_absence_transition(&mut ooo_hist, now_ms + 60_000, "LAL", 0.50, 0.0);
        assert!(is_superseded_by_newer_record(Some(&ooo_hist), now_ms));
        assert!(!is_superseded_by_newer_record(Some(&ooo_hist), now_ms + 70_000));
        record_player_absence_transition(&mut ooo_hist, now_ms, "LAL", 0.50, 1.0);
        assert_eq!(
            absence_weight_at_anchor(Some(&ooo_hist), now_ms + 90_000, InjuryStatus::Available, true),
            Some(0.0),
            "chronologically newer Available must remain 0.0 after older Out backfill arrives"
        );
        assert_eq!(
            absence_weight_at_anchor(Some(&ooo_hist), now_ms + 90_000, InjuryStatus::Out, true),
            Some(0.0),
            "subsequent Out after Available uses real prior weight 0.0 (delta=1.0, never 1.35)"
        );

        // Concurrent opposing-star injuries after the same pre-news anchor must offset cleanly
        let mut all_hist = std::collections::HashMap::new();
        all_hist.insert((game.poly_slug.clone(), "luka doncic".to_owned()), hist);
        let adj_away_anchor = adjust_away_anchor_for_other_post_anchor_injuries(
            &PostAnchorAdjustInput {
                raw_away_anchor_prob: 0.50,
                all_histories: &all_hist,
                poly_slug: &game.poly_slug,
                exclude_player_norm: "joel embiid",
                away_team: "PHI",
                home_team: "LAL",
                anchor_ts_ms: now_ms - 15_000,
                now_utc_ms: now_ms + 10_000,
            },
        );
        // LAL star Out (+0.50 logit) raises PHI effective anchor from 0.50 to sigmoid(0.50) ~ 0.6225
        assert!((adj_away_anchor - 0.622_459_33).abs() < 1e-4);

        // WS invalidation MUST immediately clear cached depth and freshness timestamp fail-closed
        let mut inv_games = std::collections::HashMap::new();
        inv_games.insert(game.poly_slug.clone(), game.clone());
        let mut tok_map = std::collections::HashMap::new();
        tok_map.insert(game.away_token_id.clone(), (game.poly_slug.clone(), true));
        apply_poly_ws_invalidation(&mut inv_games, &tok_map, Some(&game.away_token_id));
        let inv_g = inv_games.get(&game.poly_slug).expect("game present");
        assert!(inv_g.away_ws_updated_ms.is_none());
        assert!(inv_g.away_book.asks.is_empty());
        assert!(inv_g.home_ws_updated_ms.is_some());

        // Partial discovery failure MUST preserve games belonging to the failed date (2026-12-25)
        let mut tracked = std::collections::HashMap::new();
        tracked.insert(game.poly_slug.clone(), game.clone());
        let mut only_dec26 = std::collections::HashSet::new();
        only_dec26.insert("2026-12-26".to_owned());
        let _ = merge_discovered_games(
            DiscoveredGamesSnapshot {
                games: Vec::new(),
                succeeded_dates: only_dec26,
            },
            &mut tracked,
        );
        assert!(
            tracked.contains_key(&game.poly_slug),
            "2026-12-25 game must be preserved when 2026-12-25 discovery failed"
        );

        // Freshness-gated markout: stale Poly WS (>30s) emits None Poly markout while fresh Kalshi still records
        let mut stale_poly_game = game.clone();
        stale_poly_game.away_ws_updated_ms = Some(now_ms - 60_000);
        let mk_stale = build_fresh_markout_sample(
            &MarkoutSampleInput {
                session_id: "shock-session:test",
                parent_event_id: &shock.event_id,
                parent_kind: "cross_venue_shock",
                poly_slug: &shock.poly_slug,
                beneficiary_team: "PHI",
                trigger_utc_ms: now_ms,
                horizon_secs: 30,
                captured_utc_ms: now_ms,
                trigger_poly_ask: Some(0.49),
                trigger_kalshi_mid: Some(0.52),
            },
            Some(&stale_poly_game),
            30_000,
            30_000,
        );
        assert!(!mk_stale.poly_quote_fresh);
        assert!(mk_stale.poly_mid_now.is_none());
        assert!(mk_stale.gross_markout_bps_vs_poly_mid.is_none());
        assert!(mk_stale.kalshi_quote_fresh);
        assert!(mk_stale.kalshi_mid_now.is_some());

        let td = tempdir().expect("shock tempdir");
        let mut writer = ShockTapeWriter::open(td.path()).expect("open shock tape");
        writer
            .append("session_start", now_ms, json!({"session_id": "shock-session:test"}))
            .expect("append session_start");
        writer
            .append("cross_venue_shock", now_ms, serde_json::to_value(&shock).expect("val"))
            .expect("append 1");
        writer
            .append("markout_sample", now_ms + 5_000, serde_json::to_value(&mk_stale).expect("mk"))
            .expect("append 2");
        let summary = verify_shock_tape_chain(td.path()).expect("verify chain");
        assert_eq!(summary.record_count, 3);
        assert_eq!(summary.session_starts, 1);
        assert_eq!(summary.cross_venue_shocks, 1);
        assert_eq!(summary.markout_samples, 1);

        // Tamper line 1 -> fail-closed error
        let tape_path = td.path().join("shock_events.jsonl");
        let orig = fs::read_to_string(&tape_path).expect("read tape");
        fs::write(&tape_path, orig.replace("\"PHI\"", "\"BOS\"")).expect("tamper tape");
        assert!(verify_shock_tape_chain(td.path()).is_err());

        // Async Foundry MondayV3 shock projection: Program, Cross-Venue Shock, Markout decay update,
        // and strict executable=false + forbidden-shadow-source boundary enforcement
        use super::shock_foundry_v3::{
            assert_shock_foundry_boundary, build_cross_venue_shock_foundry_batch,
            build_markout_decay_update_batch, build_shock_program_batch,
            validate_shock_foundry_url, ShockProgramBatchInput, ShockSlots,
        };
        let rapm_sha = "a".repeat(64);
        let code_sha = "b".repeat(64);
        let rec_sha = "c".repeat(64);
        let prog_built = build_shock_program_batch(&ShockProgramBatchInput {
            observed_utc_ms: now_ms,
            session_id: "shock-session:test",
            rapm_as_of_date: "2026-12-25",
            rapm_table_sha256: &rapm_sha,
            rapm_player_count: 540,
            tracked_underlyings: &["src:underlying:nba:2026-12-25:PHI-LAL".to_owned()],
            code_digest: &code_sha,
        })
        .expect("program batch");
        assert_eq!(prog_built.batches[0].source, "PlaybookProgramSource");
        assert_eq!(
            prog_built.relate_targets[0].relation_names,
            &["addressedDirectives"]
        );
        assert_eq!(
            prog_built.batches[0].rows[0].pointer("/properties/addressedDirectiveRefs"),
            Some(&json!(NBA_ADDRESSED_DIRECTIVES))
        );
        assert_shock_foundry_boundary(&prog_built).expect("program boundary clean");

        let mut slots = ShockSlots::default();
        let mut rejected = shock.clone();
        rejected.verdict = ShadowSnipeVerdict::InsufficientEdgeOrDepth;
        assert!(build_cross_venue_shock_foundry_batch(
            &rec_sha,
            now_ms,
            "2026-12-25",
            &rapm_sha,
            &rejected,
            &mut slots,
        )
        .unwrap()
        .is_none());
        let shock_built = build_cross_venue_shock_foundry_batch(
            &rec_sha,
            now_ms,
            "2026-12-25",
            &rapm_sha,
            &shock,
            &mut slots,
        )
        .expect("shock batch")
        .expect("actionable");
        assert_eq!(shock_built.batches.len(), 2);
        assert_eq!(shock_built.batches[0].source, "OpportunitySource");
        let opp_row = &shock_built.batches[0].rows[0];
        assert_eq!(opp_row["key"], "src:opp:nba-shock:slot-01");
        assert_eq!(
            opp_row.pointer("/properties/executable"),
            Some(&json!(false))
        );
        assert_eq!(
            opp_row.pointer("/properties/horizonKind"),
            Some(&json!("sub_second"))
        );
        assert!(opp_row.pointer("/properties/mandateRef").is_none());
        assert_eq!(
            opp_row.pointer("/properties/forecastAssessment/recommendedExecutionTier"),
            Some(&json!("taker_shock_snipe"))
        );
        assert!(
            opp_row.pointer("/properties/decayWindow/peakNetBps").is_none(),
            "theoretical pre-trade edge must not pollute realized decayWindow.peakNetBps"
        );
        assert_eq!(
            shock_built.batches[1].rows[0].pointer("/properties/marketRef"),
            Some(&json!(format!(
                "src:market:polymarket:{}:PHI",
                shock.poly_slug
            )))
        );

        // Stale Poly quote with fresh Kalshi gross markout must NOT write un-fee-adjusted gross bps into peakNetBps
        let stale_mk_built = build_markout_decay_update_batch(opp_row, &rec_sha, &mk_stale)
            .expect("stale poly markout decay update");
        assert!(
            stale_mk_built.batches[0].rows[0]
                .pointer("/properties/decayWindow/peakNetBps")
                .is_none(),
            "stale Poly quote must not leak un-fee-adjusted Kalshi gross markout into peakNetBps"
        );

        let mut closed_mk = mk_stale.clone();
        closed_mk.horizon_secs = 180;
        closed_mk.poly_quote_fresh = true;
        closed_mk.net_markout_bps_vs_poly_mid = Some(-125.0);
        let mk_built = build_markout_decay_update_batch(opp_row, &rec_sha, &closed_mk)
            .expect("markout decay update");
        assert_eq!(
            mk_built.batches[0].rows[0].pointer("/properties/decayWindow/closeReason"),
            Some(&json!("confirmed_closed"))
        );
        assert_eq!(
            mk_built.batches[0].rows[0].pointer("/properties/decayWindow/survivedMs"),
            Some(&json!(180_000))
        );
        assert_eq!(
            mk_built.batches[0].rows[0].pointer("/properties/decayWindow/peakNetBps"),
            Some(&json!(-125.0))
        );
        assert!(validate_shock_foundry_url("http://127.0.0.1:4780").is_ok());
        assert!(validate_shock_foundry_url("http://evil.example.com").is_err());
    }

    #[test]
    fn daemon_watermarks_preserve_rfc8785_chains_and_fail_closed_on_tamper() {
        use super::l2_inplay_tape::{
            persist_l2_tape_frame_cached, verify_l2_tape_chain, VerifiedTapeWatermark,
        };
        use super::ledger::{
            load_replayed_shadow_ledger_locked_cached,
            persist_scan_frame_and_ledger_locked_cached, StateDirWriterLock,
            VerifiedLedgerWatermark,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        let tape_dir = tmp.path().join("l2-tape");
        let spec = NbaCrossMarketSpec::default();

        // 1. Ledger watermark O(1) steady-state append + full chain verification
        let lock = StateDirWriterLock::try_acquire(&state_dir).expect("state lock");
        let mut lwm = VerifiedLedgerWatermark::default();
        let _ = load_replayed_shadow_ledger_locked_cached(&lock, &spec, &mut lwm)
            .expect("initial load");
        let (f1, _, cnt1) = persist_scan_frame_and_ledger_locked_cached(
            &lock,
            "2026-12-26",
            &spec,
            Vec::new(),
            1_798_300_000_000,
            &mut lwm,
        )
        .expect("frame 1");
        assert_eq!(cnt1, 1);

        let led_cached = load_replayed_shadow_ledger_locked_cached(&lock, &spec, &mut lwm)
            .expect("cached load");
        assert_eq!(led_cached.last_applied_frame_sha256, f1.frame_sha256);

        let (f2, _, cnt2) = persist_scan_frame_and_ledger_locked_cached(
            &lock,
            "2026-12-27",
            &spec,
            Vec::new(),
            1_798_300_010_000,
            &mut lwm,
        )
        .expect("frame 2");
        assert_eq!(cnt2, 2);
        assert_eq!(f2.prev_frame_sha256, f1.frame_sha256);

        // Equal-length in-place overwrite ONLY on historical frame 1 (last frame untouched!) ->
        // cached watermark MUST detect the historical prefix change and fail closed.
        let snap_path = state_dir.join("snapshots.jsonl");
        let raw_snaps = std::fs::read_to_string(&snap_path).expect("read snapshots");
        let tampered_snaps = raw_snaps.replacen("2026-12-26", "2026-12-29", 1);
        assert_eq!(tampered_snaps.len(), raw_snaps.len());
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut fh = std::fs::OpenOptions::new()
                .write(true)
                .open(&snap_path)
                .expect("open snapshots in-place");
            fh.seek(SeekFrom::Start(0)).expect("seek 0");
            fh.write_all(tampered_snaps.as_bytes())
                .expect("in-place overwrite snapshots");
            fh.sync_data().expect("sync snapshots");
        }
        assert!(
            load_replayed_shadow_ledger_locked_cached(&lock, &spec, &mut lwm).is_err(),
            "equal-length historical frame-1 tamper in snapshots.jsonl must fail closed"
        );
        assert!(
            persist_scan_frame_and_ledger_locked_cached(
                &lock,
                "2026-12-28",
                &spec,
                Vec::new(),
                1_798_300_020_000,
                &mut lwm,
            )
            .is_err(),
            "append after equal-length historical frame-1 tamper in snapshots.jsonl must fail closed"
        );

        // 2. L2 tape watermark steady-state append + full chain verification
        let mut twm = VerifiedTapeWatermark::default();
        let (tf1, st1) = persist_l2_tape_frame_cached(
            &tape_dir,
            "2026-12-26",
            1_798_300_000_000,
            Vec::new(),
            &mut twm,
        )
        .expect("tape frame 1");
        assert_eq!(st1.frame_count, 1);
        let (tf2, st2) = persist_l2_tape_frame_cached(
            &tape_dir,
            "2026-12-27",
            1_798_300_010_000,
            Vec::new(),
            &mut twm,
        )
        .expect("tape frame 2");
        assert_eq!(st2.frame_count, 2);
        assert_eq!(tf2.prev_frame_sha256, tf1.frame_sha256);

        let (summary, frames) = verify_l2_tape_chain(&tape_dir).expect("full tape chain valid");
        assert_eq!(summary.frame_count, 2);
        assert_eq!(frames.len(), 2);
        assert!(summary.state_machine_synced);

        // Equal-length in-place overwrite ONLY on historical frame 1 (last frame untouched!) ->
        // cached tape watermark MUST detect the historical prefix change and fail closed.
        let tape_path = tape_dir.join("l2_tape.jsonl");
        let raw_tape = std::fs::read_to_string(&tape_path).expect("read tape");
        let tampered_tape = raw_tape.replacen("2026-12-26", "2026-12-29", 1);
        assert_eq!(tampered_tape.len(), raw_tape.len());
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut fh = std::fs::OpenOptions::new()
                .write(true)
                .open(&tape_path)
                .expect("open tape in-place");
            fh.seek(SeekFrom::Start(0)).expect("seek 0");
            fh.write_all(tampered_tape.as_bytes())
                .expect("in-place overwrite tape");
            fh.sync_data().expect("sync tape");
        }
        assert!(
            persist_l2_tape_frame_cached(
                &tape_dir,
                "2026-12-28",
                1_798_300_020_000,
                Vec::new(),
                &mut twm,
            )
            .is_err(),
            "equal-length historical frame-1 tamper in l2_tape.jsonl must fail closed"
        );
    }
}
