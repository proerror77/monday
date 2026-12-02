use chrono::{DateTime, Duration, Utc};
use ploy_operator_contracts::{
    DeploymentRuntimeMode, DeploymentState, DesiredState, ObservedState,
};
use ploy_platform::ControlPlane;
use std::io;

#[derive(Debug, Clone)]
pub struct LiveHealthConfig {
    pub listen_addr: String,
    pub venue_stale_after_ms: u64,
}

pub fn mark_runtime_healthy(
    control_plane: &mut ControlPlane,
    config: &LiveHealthConfig,
    latest_trade_time: Option<DateTime<Utc>>,
) {
    control_plane.system.note_trade(latest_trade_time);

    if control_plane.system.is_degraded() {
        control_plane.system.mark_recovering(&config.listen_addr);
    } else {
        control_plane.system.mark_running(&config.listen_addr);
    }
}

pub fn mark_venue_healthy(control_plane: &mut ControlPlane, config: &LiveHealthConfig) {
    control_plane.system.note_source_heartbeat(
        "venue:polymarket",
        "venue",
        Duration::milliseconds(config.venue_stale_after_ms as i64),
    );
}

pub fn mark_live_runtime_degraded(
    control_plane: &mut ControlPlane,
    config: &LiveHealthConfig,
    err: &io::Error,
) {
    control_plane.system.mark_degraded(&config.listen_addr);
    control_plane.system.note_source_failure(
        "venue:polymarket",
        "venue",
        Duration::milliseconds(config.venue_stale_after_ms as i64),
        err.to_string(),
    );

    for record in control_plane.deployments.records() {
        if record.runtime_mode != DeploymentRuntimeMode::Live
            || record.deployment_state == DeploymentState::Archived
            || record.desired_state != DesiredState::Running
        {
            continue;
        }

        control_plane
            .deployments
            .set_observed_state(&record.deployment_id, ObservedState::Degraded);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        mark_live_runtime_degraded, mark_runtime_healthy, mark_venue_healthy, LiveHealthConfig,
    };
    use chrono::Utc;
    use ploy_operator_contracts::{DeploymentState, DesiredState, ObservedState};
    use ploy_platform::{ControlPlane, DeploymentRecord};
    use rust_decimal_macros::dec;
    use std::io;

    fn config() -> LiveHealthConfig {
        LiveHealthConfig {
            listen_addr: "127.0.0.1:8081".to_string(),
            venue_stale_after_ms: 15_000,
        }
    }

    #[test]
    fn healthy_and_degraded_transitions_round_trip() {
        let mut control_plane = ControlPlane::default();
        control_plane.deployments.upsert(DeploymentRecord {
            deployment_id: "example.live".to_string(),
            bundle_id: "example".to_string(),
            runtime_mode: ploy_operator_contracts::DeploymentRuntimeMode::Live,
            account_id: "acct-live".to_string(),
            max_gross_exposure: Some(dec!(5)),
            deployment_state: DeploymentState::Enabled,
            desired_state: DesiredState::Running,
            observed_state: ObservedState::Degraded,
        });

        mark_venue_healthy(&mut control_plane, &config());
        mark_runtime_healthy(&mut control_plane, &config(), None);
        assert_eq!(
            control_plane.system.status().status,
            "running@127.0.0.1:8081"
        );

        mark_live_runtime_degraded(
            &mut control_plane,
            &config(),
            &io::Error::other("gateway offline"),
        );
        assert!(control_plane.system.is_degraded());
        assert_eq!(
            control_plane
                .deployments
                .get("example.live")
                .expect("deployment")
                .observed_state,
            ObservedState::Degraded
        );
    }

    #[test]
    fn local_runtime_health_does_not_forge_venue_freshness() {
        let mut control_plane = ControlPlane::default();

        mark_runtime_healthy(&mut control_plane, &config(), None);

        assert!(!control_plane
            .system
            .source_is_fresh_at("venue:polymarket", Utc::now()));
    }
}
