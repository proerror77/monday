#![forbid(unsafe_code)]
//! Stateless research release tools and shared Build verification contracts.
//! No database, cluster reconciler, trading, or cloud provisioning authority.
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

use hft_research_worker_contracts::{identity, sha256, valid_digest};
