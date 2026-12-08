//! Criterion benchmark harness crate for `hft-engine`.
//!
//! Keeping Criterion benchmarks in a dedicated workspace crate keeps `criterion`,
//! `rayon`, `plotters`, and adapter benchmark dependencies out of `hft-engine`'s
//! `[dev-dependencies]` and `cargo test -p hft-engine` critical path.
