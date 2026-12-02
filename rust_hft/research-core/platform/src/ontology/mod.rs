//! Monday V3 Palantir Ontology foundation (Phase 1+2 bootstrap in `control` workspace).
//!
//! - `schema`: pure static RID, Object/Link/Interface/Action registry, Mandatory Markings,
//!   CBAC clearance rules, and canonical wire DTOs (zero DB/network deps).
//! - `projection`: pure-Rust projectors from existing Monday control-plane types,
//!   Marking-enforced in-memory `OntologyStore`, and read-only Functions on Objects (FoO).
//! - `pg` (`control` feature): offline additive PostgreSQL Object Storage V2 projection
//!   and SQL-enforced Marking query engine.
pub mod projection;
pub mod schema;

#[cfg(feature = "control")]
pub mod pg;
