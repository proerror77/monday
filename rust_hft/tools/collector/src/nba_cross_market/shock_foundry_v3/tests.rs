use super::*;
use crate::nba_cross_market::breaking_injury_stream::{
    BreakingEventKind, InjuryStatus, SocialSourceKind,
};

const RECEIVED: i64 = 1_798_675_505_427;

fn signal(name: &str, digest: char, blocked: bool) -> InjurySignal {
    InjurySignal {
        event_id: format!("injury:{name}:WAS:{RECEIVED}"),
        record_sha256: digest.to_string().repeat(64),
        event: BreakingInjuryEvent {
            kind: BreakingEventKind::DirectInjuryReport,
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle: "example.test".into(),
            post_id: "same-post".into(),
            created_utc_ms: RECEIVED - 900,
            received_utc_ms: RECEIVED,
            player_norm: name.into(),
            display_name: name.into(),
            team_abbr: "WAS".into(),
            opponent_hint: None,
            mentions_tonight: false,
            status: InjuryStatus::Out,
            absence_weight: 1.0,
            rapm_per48: 4.0,
            out_logit_shift: 0.2,
            matched_excerpt: format!("{name} out"),
        },
        decision: InjuryRepricingDecision {
            execution_mode: EXECUTION_MODE.into(),
            beneficiary_team: "TOR".into(),
            affected_team: "WAS".into(),
            anchor_prob_beneficiary: 0.715,
            prior_absence_weight: 0.0,
            delta_absence_weight: 1.0,
            effective_logit_shift: 0.2,
            theoretical_fair_prob: 0.76,
            poly_best_bid: Some(0.71),
            poly_best_ask: Some(0.72),
            poly_ws_age_ms: Some(20),
            poly_v2_fee_at_ask: None,
            max_buy_price_ceiling: 0.74,
            kalshi_beneficiary_mid: Some(0.715),
            net_edge_bps_at_best_ask: None,
            fillable_usd_under_ceiling: 100.0,
            vwap_under_ceiling: Some(0.72),
            verdict: if blocked {
                ShadowSnipeVerdict::OvershootBlocked
            } else {
                ShadowSnipeVerdict::ActionableShadowSnipe
            },
            reason: "test".into(),
        },
    }
}

fn input(s: &InjurySignal) -> InjuryProjectionInput<'_> {
    InjuryProjectionInput {
        event_id: &s.event_id,
        record_sha256: &s.record_sha256,
        observed_utc_ms: RECEIVED,
        date_iso: "2026-12-30",
        poly_slug: "nba-was-tor-2026-12-30",
        away_team: "WAS",
        home_team: "TOR",
        rapm_table_sha256: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        event: &s.event,
        decision: &s.decision,
    }
}

#[test]
fn one_checkpoint_preserves_each_simultaneous_injury_and_any_veto() {
    let signals = [
        signal("player a", 'a', false),
        signal("player b", 'b', true),
        signal("player c", 'c', false),
    ];
    let singles = signals
        .iter()
        .map(|s| build_breaking_injury_foundry_batch(&input(s)).unwrap())
        .collect::<Vec<_>>();
    // Two independent writes previously conflicted under this same object key and time.
    assert_eq!(singles[0].observed_iso, singles[1].observed_iso);
    assert_eq!(
        singles[0].batches[0].rows[0]["key"],
        singles[1].batches[0].rows[0]["key"]
    );
    assert_ne!(
        singles[0].batches[0].rows[0]["properties"],
        singles[1].batches[0].rows[0]["properties"]
    );
    for n in [2, 3] {
        let group = build_game_injuries(signals[..n].iter().map(input)).unwrap();
        assert_eq!(group.observed_iso, "2026-12-31T00:05:05.427Z");
        assert_eq!(group.batches.len(), 3);
        assert_eq!(group.batches[0].source, "UnderlyingSource");
        assert_eq!(group.batches[0].rows.len(), 1);
        let cp = &group.batches[0].rows[0]["properties"]["eventCheckpoint"];
        assert_eq!(cp["knownAt"], group.observed_iso);
        assert_eq!(cp["observedAt"], group.observed_iso);
        assert_eq!(cp["windowRegime"], "frozen");
        assert_eq!(cp["invalidationShock"], true);
        let context: Value =
            serde_json::from_str(cp["domainContextJson"].as_str().unwrap()).unwrap();
        assert_eq!(context["events"].as_array().unwrap().len(), n);
        assert_eq!(group.cached_opportunities.len(), n);
        assert_eq!(group.relate_targets.len(), 2);
        for target in &group.relate_targets {
            assert_eq!(target.object_ids.len(), n);
        }
        for i in 0..n {
            assert_eq!(context["events"][i]["eventId"], signals[i].event_id);
            assert_eq!(
                context["events"][i]["evidenceDigest"],
                signals[i].record_sha256
            );
            assert_eq!(
                group.cached_opportunities[i],
                singles[i].cached_opportunities[0]
            );
            for source in [1, 2] {
                let row = &group.batches[source].rows[i];
                assert_eq!(row, &singles[i].batches[source].rows[0]);
                assert_eq!(row["key"], group.relate_targets[source - 1].object_ids[i]);
            }
            assert_eq!(group.batches[1].rows[i]["properties"]["executable"], false);
            assert_eq!(
                group.batches[2].rows[i]["properties"]["opportunityRef"],
                group.batches[1].rows[i]["key"]
            );
        }
        assert_eq!(
            group.batch_tag,
            build_game_injuries(signals[..n].iter().map(input))
                .unwrap()
                .batch_tag
        );
        assert_ne!(group.batch_tag, singles[0].batch_tag);
    }
}

#[test]
fn isolates_observations_and_keeps_single_event_unchanged() {
    let first = signal("player a", 'a', false);
    let mut second = signal("player b", 'b', false);
    second.decision.poly_best_ask = None;
    let single = build_game_injuries([input(&first)]).unwrap();
    let original = build_breaking_injury_foundry_batch(&input(&first)).unwrap();
    assert_eq!(single.batch_tag, original.batch_tag);
    assert_eq!(single.batches[0].rows, original.batches[0].rows);
    let group = build_game_injuries([input(&second), input(&first)]).unwrap();
    assert_eq!(group.batches[1].rows.len(), 2);
    assert_eq!(group.batches[2].rows.len(), 1);
    assert_eq!(group.relate_targets[1].object_ids.len(), 1);
    assert_eq!(
        group.batches[0].rows[0]["properties"]["eventCheckpoint"]["invalidationShock"],
        false
    );
    assert!(build_game_injuries([input(&first), input(&first)]).is_err());
    let mut other = input(&second);
    other.observed_utc_ms += 1;
    assert!(build_game_injuries([input(&first), other]).is_err());
    let mut other = input(&second);
    other.home_team = "LAL";
    assert!(build_game_injuries([input(&first), other]).is_err());
    second.event.post_id = "other-post".into();
    assert!(build_game_injuries([input(&first), input(&second)]).is_err());
}

#[test]
fn relation_requests_preserve_all_ids_at_the_32_object_boundary() {
    let signals = (0..65)
        .map(|i| {
            let mut s = signal(&format!("player {i}"), 'f', i == 64);
            s.record_sha256 = format!("{i:064x}");
            s
        })
        .collect::<Vec<_>>();
    for n in [32, 33, 65] {
        let group = build_game_injuries(signals[..n].iter().map(input)).unwrap();
        let chunks = relation_chunks(&group.relate_targets).collect::<Vec<_>>();
        assert_eq!(chunks.len(), 2 * n.div_ceil(32));
        assert!(chunks.iter().all(|(_, ids)| (1..=32).contains(&ids.len())));
        for (index, kind) in [(1, "Opportunity"), (2, "OpportunityLeg")] {
            let ids = chunks
                .iter()
                .filter(|(target, _)| target.object_type == kind)
                .flat_map(|(_, ids)| ids.iter().map(String::as_str))
                .collect::<Vec<_>>();
            assert_eq!(ids.len(), n);
            assert!(ids
                .iter()
                .zip(&group.batches[index].rows)
                .all(|(id, row)| row["key"] == *id));
        }
        let cp = &group.batches[0].rows[0]["properties"]["eventCheckpoint"];
        let encoded = cp["domainContextJson"].as_str().unwrap();
        assert!(encoded.chars().count() <= 8_000);
        if n == 65 {
            let context: Value = serde_json::from_str(encoded).unwrap();
            assert_eq!(context["eventCount"], n);
            assert_eq!(context["eventSetDigest"].as_str().unwrap().len(), 64);
            assert_eq!(context["lastEvidenceDigest"], signals[n - 1].record_sha256);
            assert_eq!(cp["windowRegime"], "frozen");
            assert_eq!(group.cached_opportunities.len(), n);
            assert_eq!(
                group.batches[1].rows[n - 1]["properties"]["evidenceDigest"],
                signals[n - 1].record_sha256
            );
        }
    }
}
