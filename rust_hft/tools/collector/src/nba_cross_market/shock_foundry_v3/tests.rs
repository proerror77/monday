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

fn checkpoints() -> ShockSlots {
    ShockSlots {
        event_checkpoints: true,
        ..Default::default()
    }
}

#[test]
fn one_opt_in_checkpoint_preserves_every_injury_and_veto_but_only_actionable_slots() {
    let signals = [
        signal("player a", 'a', false),
        signal("player b", 'b', true),
        signal("player c", 'c', false),
    ];
    for n in [2, 3] {
        let group = build_game_injuries(signals[..n].iter().map(input), &mut checkpoints())
            .unwrap()
            .unwrap();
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
        for (i, signal) in signals[..n].iter().enumerate() {
            assert_eq!(context["events"][i]["eventId"], signal.event_id);
            assert_eq!(context["events"][i]["evidenceDigest"], signal.record_sha256);
        }
        assert_eq!(group.cached_opportunities.len(), n - 1);
        assert_eq!(group.relate_targets.len(), 2);
        for (i, target) in group.relate_targets.iter().enumerate() {
            assert_eq!(target.object_ids.len(), n - 1);
            assert!(target
                .object_ids
                .iter()
                .zip(&group.batches[i + 1].rows)
                .all(|(id, row)| row["key"] == *id));
        }
        for (i, (id, row)) in group.cached_opportunities.iter().enumerate() {
            assert_eq!(id, &signals[i * 2].event_id);
            assert_eq!(
                row["properties"]["evidenceDigest"],
                signals[i * 2].record_sha256
            );
            assert_eq!(row["properties"]["executable"], false);
            assert_eq!(
                group.batches[2].rows[i]["properties"]["opportunityRef"],
                row["key"]
            );
        }
    }
}

#[test]
fn skips_rejected_injuries_and_never_reuses_a_slot_for_a_late_markout() {
    let mut slots = ShockSlots::default();
    let blocked = signal("blocked", 'f', true);
    assert!(build_game_injuries([input(&blocked)], &mut slots)
        .unwrap()
        .is_none());
    assert!(build_game_injuries([input(&blocked)], &mut checkpoints())
        .unwrap()
        .is_none());
    let mut keys = BTreeSet::new();
    for n in 0..17 {
        let event = signal(&format!("player {n}"), 'a', false);
        let mut current = input(&event);
        current.observed_utc_ms += n;
        let group = build_game_injuries([current], &mut slots).unwrap().unwrap();
        assert_eq!(group.batches.len(), 2);
        assert_eq!(group.batches[0].source, "OpportunitySource");
        assert_eq!(group.batches[1].source, "OpportunityLegSource");
        let key = format!("src:opp:nba-shock:slot-{:02}", n % 8 + 1);
        assert_eq!(group.batches[0].rows[0]["key"], key);
        assert_eq!(group.batches[1].rows[0]["key"], format!("{key}:0"));
        assert_eq!(
            group.batches[1].rows[0]["properties"]["opportunityRef"],
            key
        );
        keys.insert(key);
        if n >= 8 {
            let old = signal(&format!("player {}", n - 8), 'a', false);
            assert!(!slots.parents.contains_key(&old.event_id));
        }
        slots.parents.extend(group.cached_opportunities);
        assert!(slots.parents.len() <= 8);
    }
    assert_eq!(keys.len(), 8);
}

#[test]
fn isolates_observations_and_keeps_single_event_unchanged() {
    let first = signal("player a", 'a', false);
    let mut second = signal("player b", 'b', false);
    second.decision.poly_best_ask = None;
    let single = build_game_injuries([input(&first)], &mut checkpoints())
        .unwrap()
        .unwrap();
    let original = build_breaking_injury_foundry_batch(&input(&first), &mut checkpoints())
        .unwrap()
        .unwrap();
    assert_eq!(single.batch_tag, original.batch_tag);
    assert_eq!(single.batches[0].rows, original.batches[0].rows);
    let group = build_game_injuries([input(&second), input(&first)], &mut checkpoints())
        .unwrap()
        .unwrap();
    assert_eq!(group.batches[1].rows.len(), 1);
    assert_eq!(group.batches[2].rows.len(), 1);
    assert_eq!(group.relate_targets[1].object_ids.len(), 1);
    assert_eq!(
        group.batches[0].rows[0]["properties"]["eventCheckpoint"]["invalidationShock"],
        false
    );
    assert!(build_game_injuries([input(&first), input(&first)], &mut checkpoints()).is_err());
    let mut other = input(&second);
    other.observed_utc_ms += 1;
    assert!(build_game_injuries([input(&first), other], &mut checkpoints()).is_err());
    let mut other = input(&second);
    other.home_team = "LAL";
    assert!(build_game_injuries([input(&first), other], &mut checkpoints()).is_err());
    second.event.post_id = "other-post".into();
    assert!(build_game_injuries([input(&first), input(&second)], &mut checkpoints()).is_err());
}

#[test]
fn simultaneous_overflow_stays_on_tape_and_checkpoint_commits_every_digest() {
    let signals = (0..65)
        .map(|i| {
            let mut s = signal(&format!("player {i}"), 'f', i == 64);
            s.record_sha256 = format!("{i:064x}");
            s
        })
        .collect::<Vec<_>>();
    let mut slots = checkpoints();
    let group = build_game_injuries(signals.iter().map(input), &mut slots)
        .unwrap()
        .unwrap();
    assert_eq!(group.cached_opportunities.len(), 8);
    for (i, target) in group.relate_targets.iter().enumerate() {
        assert_eq!(target.object_ids.iter().collect::<BTreeSet<_>>().len(), 8);
        assert_eq!(group.batches[i + 1].rows.len(), 8);
    }
    let cp = &group.batches[0].rows[0]["properties"]["eventCheckpoint"];
    let encoded = cp["domainContextJson"].as_str().unwrap();
    assert!(encoded.chars().count() <= 8_000);
    let context: Value = serde_json::from_str(encoded).unwrap();
    assert_eq!(context["eventCount"], 65);
    assert_eq!(context["eventSetDigest"].as_str().unwrap().len(), 64);
    assert_eq!(context["lastEvidenceDigest"], signals[64].record_sha256);
    assert_eq!(cp["windowRegime"], "frozen");
    assert!(build_game_injuries([input(&signals[1])], &mut slots)
        .unwrap()
        .is_none());
}
