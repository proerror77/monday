//! Frozen cold AccountLedger-to-MondayV2 1:1 semantic ID projection contract
//! (`monday.account_ledger_projection.v1`).
//!
//! Aligns 1:1 field-for-field with `#/$defs/accountLedgerProjection` in
//! `monday-foundry-solution/contracts/monday-cold-execution-telemetry.v1.schema.json`.
//! Strictly cold/offline: enforces `hot_path_foundry_calls_forbidden == true`
//! (ADR-0005, §7.3) and never pulls hot-path execution or Foundry clients.

#![forbid(unsafe_code)]

use crate::attribution::AttributionMode;
use crate::cold_telemetry::{MAX_IDENTIFIER_LEN, MAX_SYMBOL_LEN};
use crate::runtime_bundle::{canonical_hash, digest, RuntimeBundleError};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Pinned schema version tag for `accountLedgerProjection` payloads.
pub const ACCOUNT_LEDGER_PROJECTION_SCHEMA_VERSION: &str = "monday.account_ledger_projection.v1";

/// Validation and canonical digest errors for [`AccountLedgerProjectionV1`].
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum AccountLedgerProjectionError {
    #[error(
        "unsupported schema_version '{0}'; expected '{ACCOUNT_LEDGER_PROJECTION_SCHEMA_VERSION}'"
    )]
    InvalidSchemaVersion(String),
    #[error("hot_path_foundry_calls_forbidden must be true (ADR-0005 / §7.3 airgap invariant)")]
    HotPathFoundryCallsNotForbidden,
    #[error("{0} cannot be empty or whitespace")]
    EmptyField(&'static str),
    #[error("{field} exceeds maximum length of {max} characters")]
    FieldTooLong { field: &'static str, max: usize },
    #[error("{field} is not a valid canonical signed decimal string: '{value}'")]
    InvalidSignedDecimal { field: &'static str, value: String },
    #[error("{field} is not a valid canonical non-negative decimal string: '{value}'")]
    InvalidNonNegativeDecimal { field: &'static str, value: String },
    #[error("timestamp microseconds {0} is out of valid UTC DateTime range")]
    InvalidTimestamp(u64),
    #[error("payload_digest must be a lowercase 64-hex SHA-256 string")]
    InvalidPayloadDigest,
    #[error("payload_digest does not match canonical AccountLedger projection payload")]
    PayloadDigestMismatch,
    #[error("canonical AccountLedger projection serialization failed")]
    Serialization,
}

impl From<RuntimeBundleError> for AccountLedgerProjectionError {
    fn from(_: RuntimeBundleError) -> Self {
        Self::Serialization
    }
}

/// Account operating mode aligned with `#/$defs/accountMode` and MondayV2 `TradingAccount.accountMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AccountModeV1 {
    #[serde(rename = "PAPER_ONLY_ZERO_REAL_MONEY")]
    PaperOnlyZeroRealMoney,
    #[serde(rename = "SHADOW")]
    Shadow,
    #[serde(rename = "LIVE_SMALL")]
    LiveSmall,
    #[serde(rename = "LIVE")]
    Live,
}

impl AccountModeV1 {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PaperOnlyZeroRealMoney => "PAPER_ONLY_ZERO_REAL_MONEY",
            Self::Shadow => "SHADOW",
            Self::LiveSmall => "LIVE_SMALL",
            Self::Live => "LIVE",
        }
    }
}

impl fmt::Display for AccountModeV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<AttributionMode> for AccountModeV1 {
    fn from(mode: AttributionMode) -> Self {
        match mode {
            AttributionMode::Paper => Self::PaperOnlyZeroRealMoney,
            AttributionMode::Shadow => Self::Shadow,
            AttributionMode::LiveSmall => Self::LiveSmall,
        }
    }
}

/// Order side aligned with `#/$defs/ledgerOpenOrder.properties.side`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LedgerOrderSideV1 {
    Buy,
    Sell,
}

/// Order type aligned with `#/$defs/ledgerOpenOrder.properties.order_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LedgerOrderTypeV1 {
    Limit,
    Market,
}

/// Time-in-force policy aligned with `#/$defs/ledgerOpenOrder.properties.tif`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LedgerTimeInForceV1 {
    PostOnly,
    GTC,
    IOC,
    FOK,
}

/// Active non-terminal open-order state aligned with `#/$defs/ledgerOpenOrder.properties.state`.
/// Terminal states (`Filled`, `Canceled`, `Rejected`, `Expired`, `Replaced`) are unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LedgerOpenOrderStateV1 {
    PendingNew,
    Accepted,
    PartiallyFilled,
    CancelPending,
}

/// Exact-decimal position projection aligned with `#/$defs/ledgerPosition`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerPositionProjectionV1 {
    pub symbol: String,
    pub venue_symbol: String,
    pub exact_decimal_qty: String,
    pub vwap_price: String,
    pub realized_pnl_usd: String,
    pub unrealized_pnl_usd: String,
    pub updated_at: DateTime<Utc>,
}

/// Exact-decimal open order projection aligned with `#/$defs/ledgerOpenOrder`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerOpenOrderProjectionV1 {
    pub order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: LedgerOrderSideV1,
    pub order_type: LedgerOrderTypeV1,
    pub tif: LedgerTimeInForceV1,
    pub reduce_only: bool,
    pub limit_price: Option<String>,
    pub original_qty: String,
    pub filled_qty: String,
    pub remaining_qty: String,
    pub state: LedgerOpenOrderStateV1,
}

/// Reconciliation state projection aligned with `#/$defs/ledgerReconciliation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerReconciliationProjectionV1 {
    pub exchange_reconciled: bool,
    pub mismatch_count: u64,
    pub last_reconciled_at: DateTime<Utc>,
}

/// 1:1 semantic ID refs aligned with `#/$defs/mondayV2Refs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MondayV2RefsV1 {
    pub execution_venue_ref: String,
    pub trading_account_ref: String,
    pub strategy_version_ref: String,
    pub portfolio_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_snapshot_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_receipt_ref: Option<String>,
}

/// Cold 1:1 AccountLedger-to-MondayV2 projection payload aligned with
/// `#/$defs/accountLedgerProjection` (`monday.account_ledger_projection.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountLedgerProjectionV1 {
    pub schema_version: String,
    pub projected_at: DateTime<Utc>,
    pub hot_path_foundry_calls_forbidden: bool,
    pub ledger_sequence: u64,
    pub strategy_version_id: String,
    pub account_id: String,
    pub venue_id: String,
    pub portfolio_id: String,
    pub account_mode: AccountModeV1,
    pub positions: Vec<LedgerPositionProjectionV1>,
    pub open_orders: Vec<LedgerOpenOrderProjectionV1>,
    pub reconciliation: LedgerReconciliationProjectionV1,
    pub monday_v2_refs: MondayV2RefsV1,
    pub payload_digest: String,
}

/// Pre-digest representation covering fields 1-13 (all fields except `payload_digest`).
#[derive(Serialize)]
struct AccountLedgerProjectionDigestInput<'a> {
    schema_version: &'a str,
    projected_at: DateTime<Utc>,
    hot_path_foundry_calls_forbidden: bool,
    ledger_sequence: u64,
    strategy_version_id: &'a str,
    account_id: &'a str,
    venue_id: &'a str,
    portfolio_id: &'a str,
    account_mode: AccountModeV1,
    positions: &'a [LedgerPositionProjectionV1],
    open_orders: &'a [LedgerOpenOrderProjectionV1],
    reconciliation: &'a LedgerReconciliationProjectionV1,
    monday_v2_refs: &'a MondayV2RefsV1,
}

/// Metadata parameters for constructing an [`AccountLedgerProjectionV1`] via [`AccountLedgerProjectionV1::new`].
#[derive(Debug, Clone)]
pub struct AccountLedgerProjectionParams {
    pub projected_at: DateTime<Utc>,
    pub ledger_sequence: u64,
    pub strategy_version_id: String,
    pub account_id: String,
    pub venue_id: String,
    pub portfolio_id: String,
    pub account_mode: AccountModeV1,
    pub positions: Vec<LedgerPositionProjectionV1>,
    pub open_orders: Vec<LedgerOpenOrderProjectionV1>,
    pub reconciliation: LedgerReconciliationProjectionV1,
    pub monday_v2_refs: MondayV2RefsV1,
}

/// Converts a microsecond Unix epoch timestamp (`hft_core::Timestamp`) to UTC `DateTime<Utc>`.
pub fn timestamp_us_to_utc(
    timestamp_us: u64,
) -> Result<DateTime<Utc>, AccountLedgerProjectionError> {
    let secs = i64::try_from(timestamp_us / 1_000_000)
        .map_err(|_| AccountLedgerProjectionError::InvalidTimestamp(timestamp_us))?;
    let nanos = u32::try_from((timestamp_us % 1_000_000) * 1_000)
        .map_err(|_| AccountLedgerProjectionError::InvalidTimestamp(timestamp_us))?;
    DateTime::from_timestamp(secs, nanos)
        .ok_or(AccountLedgerProjectionError::InvalidTimestamp(timestamp_us))
}

/// Returns `true` iff `value` strictly matches `#/$defs/nonNegativeDecimalString`:
/// `^(?:0|[1-9][0-9]*)(?:\.[0-9]+)?$`.
pub fn is_valid_non_negative_decimal_str(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut parts = value.split('.');
    let int_part = match parts.next() {
        Some(part) if !part.is_empty() => part,
        _ => return false,
    };
    let frac_part = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let int_ok = if int_part == "0" {
        true
    } else {
        let bytes = int_part.as_bytes();
        (b'1'..=b'9').contains(&bytes[0]) && bytes[1..].iter().all(u8::is_ascii_digit)
    };
    if !int_ok {
        return false;
    }
    match frac_part {
        None => true,
        Some(frac) => !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// Returns `true` iff `value` strictly matches `#/$defs/signedDecimalString`:
/// `^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?$`.
pub fn is_valid_signed_decimal_str(value: &str) -> bool {
    match value.strip_prefix('-') {
        Some(rest) => is_valid_non_negative_decimal_str(rest),
        None => is_valid_non_negative_decimal_str(value),
    }
}

/// Formats an exact `Decimal` into a canonical `signedDecimalString` (`-0` -> `"0"`,
/// stripped trailing fractional zeros, never scientific notation).
pub fn format_signed_decimal(value: Decimal) -> String {
    if value.is_zero() {
        "0".to_string()
    } else {
        value.normalize().to_string()
    }
}

/// Formats a non-negative `Decimal` into a canonical `nonNegativeDecimalString`.
pub fn format_non_negative_decimal(
    field: &'static str,
    value: Decimal,
) -> Result<String, AccountLedgerProjectionError> {
    if value.is_sign_negative() && !value.is_zero() {
        return Err(AccountLedgerProjectionError::InvalidNonNegativeDecimal {
            field,
            value: value.to_string(),
        });
    }
    Ok(format_signed_decimal(value))
}

fn normalize_decimal_digits(unsigned: &str, negative: bool) -> String {
    let normalized = match unsigned.split_once('.') {
        Some((int_part, frac_part)) => {
            let trimmed_frac = frac_part.trim_end_matches('0');
            if trimmed_frac.is_empty() {
                int_part.to_string()
            } else {
                format!("{int_part}.{trimmed_frac}")
            }
        }
        None => unsigned.to_string(),
    };
    if normalized == "0" {
        "0".to_string()
    } else if negative {
        format!("-{normalized}")
    } else {
        normalized
    }
}

fn normalize_signed_decimal_str(
    field: &'static str,
    raw: &str,
) -> Result<String, AccountLedgerProjectionError> {
    if !is_valid_signed_decimal_str(raw) {
        return Err(AccountLedgerProjectionError::InvalidSignedDecimal {
            field,
            value: raw.to_string(),
        });
    }
    let (negative, unsigned) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    Ok(normalize_decimal_digits(unsigned, negative))
}

fn normalize_non_negative_decimal_str(
    field: &'static str,
    raw: &str,
) -> Result<String, AccountLedgerProjectionError> {
    if !is_valid_non_negative_decimal_str(raw) {
        return Err(AccountLedgerProjectionError::InvalidNonNegativeDecimal {
            field,
            value: raw.to_string(),
        });
    }
    Ok(normalize_decimal_digits(raw, false))
}

fn validate_id(
    field: &'static str,
    value: &str,
    max: usize,
) -> Result<(), AccountLedgerProjectionError> {
    if value.trim().is_empty() {
        return Err(AccountLedgerProjectionError::EmptyField(field));
    }
    if value.chars().count() > max {
        return Err(AccountLedgerProjectionError::FieldTooLong { field, max });
    }
    Ok(())
}

impl LedgerPositionProjectionV1 {
    /// Constructs a canonical position projection from exact `Decimal` quantities.
    pub fn from_decimals(
        symbol: impl Into<String>,
        venue_symbol: impl Into<String>,
        exact_decimal_qty: Decimal,
        vwap_price: Decimal,
        realized_pnl_usd: Decimal,
        unrealized_pnl_usd: Decimal,
        updated_at: DateTime<Utc>,
    ) -> Result<Self, AccountLedgerProjectionError> {
        let pos = Self {
            symbol: symbol.into(),
            venue_symbol: venue_symbol.into(),
            exact_decimal_qty: format_signed_decimal(exact_decimal_qty),
            vwap_price: format_non_negative_decimal("positions.vwap_price", vwap_price)?,
            realized_pnl_usd: format_signed_decimal(realized_pnl_usd),
            unrealized_pnl_usd: format_signed_decimal(unrealized_pnl_usd),
            updated_at,
        };
        pos.validate()?;
        Ok(pos)
    }

    pub fn validate(&self) -> Result<(), AccountLedgerProjectionError> {
        validate_id("positions.symbol", &self.symbol, MAX_SYMBOL_LEN)?;
        validate_id("positions.venue_symbol", &self.venue_symbol, MAX_SYMBOL_LEN)?;
        if !is_valid_signed_decimal_str(&self.exact_decimal_qty) {
            return Err(AccountLedgerProjectionError::InvalidSignedDecimal {
                field: "positions.exact_decimal_qty",
                value: self.exact_decimal_qty.clone(),
            });
        }
        if !is_valid_non_negative_decimal_str(&self.vwap_price) {
            return Err(AccountLedgerProjectionError::InvalidNonNegativeDecimal {
                field: "positions.vwap_price",
                value: self.vwap_price.clone(),
            });
        }
        if !is_valid_signed_decimal_str(&self.realized_pnl_usd) {
            return Err(AccountLedgerProjectionError::InvalidSignedDecimal {
                field: "positions.realized_pnl_usd",
                value: self.realized_pnl_usd.clone(),
            });
        }
        if !is_valid_signed_decimal_str(&self.unrealized_pnl_usd) {
            return Err(AccountLedgerProjectionError::InvalidSignedDecimal {
                field: "positions.unrealized_pnl_usd",
                value: self.unrealized_pnl_usd.clone(),
            });
        }
        Ok(())
    }

    fn normalize(&mut self) -> Result<(), AccountLedgerProjectionError> {
        self.exact_decimal_qty =
            normalize_signed_decimal_str("positions.exact_decimal_qty", &self.exact_decimal_qty)?;
        self.vwap_price =
            normalize_non_negative_decimal_str("positions.vwap_price", &self.vwap_price)?;
        self.realized_pnl_usd =
            normalize_signed_decimal_str("positions.realized_pnl_usd", &self.realized_pnl_usd)?;
        self.unrealized_pnl_usd =
            normalize_signed_decimal_str("positions.unrealized_pnl_usd", &self.unrealized_pnl_usd)?;
        Ok(())
    }
}

impl LedgerOpenOrderProjectionV1 {
    pub fn validate(&self) -> Result<(), AccountLedgerProjectionError> {
        validate_id("open_orders.order_id", &self.order_id, MAX_IDENTIFIER_LEN)?;
        validate_id(
            "open_orders.client_order_id",
            &self.client_order_id,
            MAX_IDENTIFIER_LEN,
        )?;
        validate_id("open_orders.symbol", &self.symbol, MAX_SYMBOL_LEN)?;
        if let Some(ref limit_price) = self.limit_price {
            if !is_valid_non_negative_decimal_str(limit_price) {
                return Err(AccountLedgerProjectionError::InvalidNonNegativeDecimal {
                    field: "open_orders.limit_price",
                    value: limit_price.clone(),
                });
            }
        }
        for (field, value) in [
            ("open_orders.original_qty", &self.original_qty),
            ("open_orders.filled_qty", &self.filled_qty),
            ("open_orders.remaining_qty", &self.remaining_qty),
        ] {
            if !is_valid_non_negative_decimal_str(value) {
                return Err(AccountLedgerProjectionError::InvalidNonNegativeDecimal {
                    field,
                    value: value.clone(),
                });
            }
        }
        Ok(())
    }

    fn normalize(&mut self) -> Result<(), AccountLedgerProjectionError> {
        if let Some(ref price) = self.limit_price {
            self.limit_price = Some(normalize_non_negative_decimal_str(
                "open_orders.limit_price",
                price,
            )?);
        }
        self.original_qty =
            normalize_non_negative_decimal_str("open_orders.original_qty", &self.original_qty)?;
        self.filled_qty =
            normalize_non_negative_decimal_str("open_orders.filled_qty", &self.filled_qty)?;
        self.remaining_qty =
            normalize_non_negative_decimal_str("open_orders.remaining_qty", &self.remaining_qty)?;
        Ok(())
    }
}

impl MondayV2RefsV1 {
    pub fn validate(&self) -> Result<(), AccountLedgerProjectionError> {
        validate_id(
            "monday_v2_refs.execution_venue_ref",
            &self.execution_venue_ref,
            MAX_IDENTIFIER_LEN,
        )?;
        validate_id(
            "monday_v2_refs.trading_account_ref",
            &self.trading_account_ref,
            MAX_IDENTIFIER_LEN,
        )?;
        validate_id(
            "monday_v2_refs.strategy_version_ref",
            &self.strategy_version_ref,
            MAX_IDENTIFIER_LEN,
        )?;
        validate_id(
            "monday_v2_refs.portfolio_ref",
            &self.portfolio_ref,
            MAX_IDENTIFIER_LEN,
        )?;
        if let Some(ref snap) = self.latest_snapshot_ref {
            validate_id(
                "monday_v2_refs.latest_snapshot_ref",
                snap,
                MAX_IDENTIFIER_LEN,
            )?;
        }
        if let Some(ref receipt) = self.latest_receipt_ref {
            validate_id(
                "monday_v2_refs.latest_receipt_ref",
                receipt,
                MAX_IDENTIFIER_LEN,
            )?;
        }
        Ok(())
    }
}

impl AccountLedgerProjectionV1 {
    /// Builds and finalizes a canonical [`AccountLedgerProjectionV1`] with
    /// `schema_version = "monday.account_ledger_projection.v1"` and
    /// `hot_path_foundry_calls_forbidden = true`.
    pub fn new(
        params: AccountLedgerProjectionParams,
    ) -> Result<Self, AccountLedgerProjectionError> {
        Self {
            schema_version: ACCOUNT_LEDGER_PROJECTION_SCHEMA_VERSION.to_string(),
            projected_at: params.projected_at,
            hot_path_foundry_calls_forbidden: true,
            ledger_sequence: params.ledger_sequence,
            strategy_version_id: params.strategy_version_id,
            account_id: params.account_id,
            venue_id: params.venue_id,
            portfolio_id: params.portfolio_id,
            account_mode: params.account_mode,
            positions: params.positions,
            open_orders: params.open_orders,
            reconciliation: params.reconciliation,
            monday_v2_refs: params.monday_v2_refs,
            payload_digest: String::new(),
        }
        .finalize()
    }

    /// Validates all 13 pre-digest fields against the frozen schema constraints.
    pub fn validate_fields(&self) -> Result<(), AccountLedgerProjectionError> {
        if self.schema_version != ACCOUNT_LEDGER_PROJECTION_SCHEMA_VERSION {
            return Err(AccountLedgerProjectionError::InvalidSchemaVersion(
                self.schema_version.clone(),
            ));
        }
        if !self.hot_path_foundry_calls_forbidden {
            return Err(AccountLedgerProjectionError::HotPathFoundryCallsNotForbidden);
        }
        validate_id(
            "strategy_version_id",
            &self.strategy_version_id,
            MAX_IDENTIFIER_LEN,
        )?;
        validate_id("account_id", &self.account_id, MAX_IDENTIFIER_LEN)?;
        validate_id("venue_id", &self.venue_id, MAX_IDENTIFIER_LEN)?;
        validate_id("portfolio_id", &self.portfolio_id, MAX_IDENTIFIER_LEN)?;
        for pos in &self.positions {
            pos.validate()?;
        }
        for order in &self.open_orders {
            order.validate()?;
        }
        self.monday_v2_refs.validate()?;
        Ok(())
    }

    /// Computes the canonical lowercase 64-hex SHA-256 `payload_digest` over
    /// recursively key-sorted JSON of fields 1-13.
    pub fn calculated_payload_digest(&self) -> Result<String, AccountLedgerProjectionError> {
        self.validate_fields()?;
        let input = AccountLedgerProjectionDigestInput {
            schema_version: &self.schema_version,
            projected_at: self.projected_at,
            hot_path_foundry_calls_forbidden: self.hot_path_foundry_calls_forbidden,
            ledger_sequence: self.ledger_sequence,
            strategy_version_id: &self.strategy_version_id,
            account_id: &self.account_id,
            venue_id: &self.venue_id,
            portfolio_id: &self.portfolio_id,
            account_mode: self.account_mode,
            positions: &self.positions,
            open_orders: &self.open_orders,
            reconciliation: &self.reconciliation,
            monday_v2_refs: &self.monday_v2_refs,
        };
        let canonical_value = serde_json::to_value(&input)
            .map_err(|_| AccountLedgerProjectionError::Serialization)?;
        Ok(canonical_hash(&canonical_value)?)
    }

    /// Validates, normalizes exact decimal strings (`-0` -> `"0"`, stripped trailing fractional zeros),
    /// sorts `positions` by `symbol` and `open_orders` by `(client_order_id, order_id)`,
    /// and seals `payload_digest`.
    pub fn finalize(mut self) -> Result<Self, AccountLedgerProjectionError> {
        self.validate_fields()?;
        for pos in &mut self.positions {
            pos.normalize()?;
        }
        for order in &mut self.open_orders {
            order.normalize()?;
        }
        self.positions.sort_by(|a, b| {
            a.symbol
                .cmp(&b.symbol)
                .then_with(|| a.venue_symbol.cmp(&b.venue_symbol))
        });
        self.open_orders.sort_by(|a, b| {
            a.client_order_id
                .cmp(&b.client_order_id)
                .then_with(|| a.order_id.cmp(&b.order_id))
        });
        self.payload_digest = self.calculated_payload_digest()?;
        Ok(self)
    }

    /// Validates all schema constraints and verifies `payload_digest` fail-closed.
    pub fn validate(&self) -> Result<(), AccountLedgerProjectionError> {
        self.validate_fields()?;
        if !digest(&self.payload_digest) {
            return Err(AccountLedgerProjectionError::InvalidPayloadDigest);
        }
        let expected = self.calculated_payload_digest()?;
        if self.payload_digest != expected {
            return Err(AccountLedgerProjectionError::PayloadDigestMismatch);
        }
        Ok(())
    }
}
