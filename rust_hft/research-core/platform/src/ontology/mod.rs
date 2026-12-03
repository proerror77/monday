//! Monday V3 Palantir Ontology foundation (Phase 1+2+3+5 in `control` workspace).
//!
//! - `schema`: pure static RID, Object/Link/Interface/Action registry, Mandatory Markings,
//!   CBAC clearance rules, and canonical wire DTOs (zero DB/network deps).
//! - `projection`: pure-Rust projectors from existing Monday control-plane types,
//!   Marking-enforced in-memory `OntologyStore`, and read-only Functions on Objects (FoO).
//! - `actions`: Phase 3 Kinetic Layer — declarative Action Types, optimistic revision fencing,
//!   idempotency, immutable action audits, and human-gated pending proposals.
//! - `gateway`: Phase 5 Dynamic / AI Layer — Marking- and CBAC-enforced Ontology Agent Gateway.
//! - `pg` (`control` feature): offline additive PostgreSQL Object Storage V2 projection,
//!   Action audit/proposal persistence, and SQL-enforced Marking query engine.
pub mod actions;
pub mod gateway;
pub mod projection;
pub use hft_ontology_schema as schema;

#[cfg(feature = "control")]
pub mod pg;
