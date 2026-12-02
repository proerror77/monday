use super::audit::AuditLog;
use super::deployments::DeploymentRegistry;
use super::health::{snapshot, HealthSnapshot};
use super::system::SystemService;

#[derive(Debug, Default)]
pub struct ControlPlane {
    pub deployments: DeploymentRegistry,
    pub audit: AuditLog,
    pub system: SystemService,
}

impl ControlPlane {
    pub fn health(&self) -> HealthSnapshot {
        snapshot(self.deployments.summaries().len())
    }
}
