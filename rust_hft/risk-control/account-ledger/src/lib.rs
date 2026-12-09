//! Canonical pure in-process `AccountLedger`, typed atomic `LedgerAction`
//! transitions, and zero-copy `LedgerView`.
//!
//! Strictly airgapped from MDN Foundry / Ontology / HTTP / DB / async runtime
//! dependencies (ADR-0005, §7.3). All state mutations pass exclusively through
//! [`AccountLedger::apply`] with validate-before-mutate atomicity.

#![forbid(unsafe_code)]

mod accounting;
pub mod action;
mod cancel_recovery;
pub mod checkpoint;
mod checkpoint_digest;
mod journal;
pub mod ledger;
mod order_updates;
mod pruning;
mod reconcile;
mod settlement;
mod transitions;
pub mod types;
pub mod view;
mod view_builder;

pub use action::{LedgerAction, LedgerTransition, LedgerTransitionKind, RejectionOrigin};
pub use checkpoint::LedgerCheckpoint;
pub use ledger::AccountLedger;
pub use types::{
    LedgerAccount, LedgerError, LedgerFillJournal, LedgerInstrument, LedgerOrder, LedgerOrderState,
    LedgerPosition, LedgerReconciliation, LedgerReservation, ACCOUNTING_EVENT_REPLAY_CAPACITY,
    DEFAULT_MAX_JOURNAL_ID_ENTRIES, DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
    DEFAULT_MIN_TERMINAL_RETENTION_US, DEFAULT_PENDING_FILL_TIMEOUT_US,
};
pub use view::{
    AccountLedgerProjectionInput, LedgerOpenOrderProjectionInput, LedgerOrderView,
    LedgerPositionProjectionInput, LedgerPositionView, LedgerReconciliationProjectionInput,
    LedgerReconciliationView, LedgerView,
};
