#![forbid(unsafe_code)]
//! Stateless research release tools and shared Build/admission verification contracts.
//! No database, cluster reconciler, trading, or cloud provisioning authority.
#[cfg(feature = "native-admission")]
pub mod admission;
pub mod build;
#[cfg(feature = "publisher")]
pub mod build_objects;
pub mod execution;
pub mod orchestrator;
#[cfg(feature = "release-verification")]
pub mod release;
#[cfg(feature = "publisher")]
pub mod release_budget;
#[cfg(feature = "publisher")]
pub mod release_oss;
#[cfg(feature = "publisher")]
pub mod release_publisher;
pub mod research;
#[cfg(feature = "native-admission")]
pub mod revocation;
#[cfg(feature = "native-admission")]
pub mod terminal_audit;

use hft_research_worker_contracts::{identity, sha256, valid_digest};
