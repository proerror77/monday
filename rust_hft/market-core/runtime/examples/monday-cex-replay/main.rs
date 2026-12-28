//! One-shot CEX replay over an admitted, non-sealed, single-symbol tape.
//! Usage: monday-cex-replay REQUEST.json TAPE.ndjson[.gz] [FORWARD_PERMIT.json]
//!
//! The caller verifies the study, split, immutable input and approval before launch.
//! This executable uses only the receive clock and the virtual IOC simulator.
//! The native trade-through defaults model 2/5.5 bp maker/taker on both venues.
//! IOC uses the marketable BBO after latency. No depth sweep, extra slippage,
//! funding or forced liquidation is modeled. Cash is not marked equity.
//! The ledger already deducts fees from realized PnL. Do not deduct them twice.
//! The caller supplies tick, lot and minimums for this instrument and split.

#![forbid(unsafe_code)]

mod clock;
mod forward;
mod tape;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::atomic::Ordering;

use hft_core::{
    InstrumentPrecision, LotQty, LotSize, Price, Quantity, RoundingMode, Symbol, TickSize, VenueId,
};
use hft_factor_dsl::{validate_live_formula, FactorAst, LiveEventDomain};
use ports::VenueSpec;
use runtime::replay::{ReplayConfig, ReplayDriver, ReplaySummary};
use runtime::system_builder::{
    ClockMode, ReplayClockSource, SimulatedExecutionConfig, TradeThroughPaperConfig,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use strategy_formula::{FormulaProgram, FormulaStrategy, FormulaStrategyConfig};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// v1 stops at 2026-08-31T00:00:00Z. Preserve 24 hours before the first
// protected MondayV3 window. A narrower approved split always takes precedence.
const HISTORICAL_SCHEMA: &str = "monday.cex_replay.request.v1";
const NONSEALED_END_US: u64 = 1_788_134_400_000_000;
const DAY_MS: u64 = 86_400_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    schema: String,
    study_id: String,
    split_id: String,
    venue: String,
    symbol: String,
    from_us: u64,
    to_us: u64,
    tape_sha256: String,
    initial_cash_usd: String,
    tick_size: String,
    lot_size: String,
    min_qty: String,
    min_notional_usd: String,
    max_order_notional_usd: String,
    interval_ms: u64,
    threshold: f64,
    latency_ms: u64,
    formula: FactorAst,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    schema: &'static str,
    engine: &'static str,
    request_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    forward_permit_sha256: Option<String>,
    study_id: String,
    split_id: String,
    summary: ReplaySummary,
    account: Account,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    cash_balance_usd: String,
    realized_pnl_usd: String,
    total_fees_usd: String,
    position_qty: String,
}

fn positive(raw: &str) -> Result<Decimal> {
    let digits = |s: &str| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    let (whole, fraction) = raw
        .split_once('.')
        .map_or((raw, None), |(w, f)| (w, Some(f)));
    if !digits(whole) || fraction.is_some_and(|s| !digits(s)) {
        return Err("expected unsigned decimal with at most eight digits per part".into());
    }
    let value = Decimal::from_str_exact(raw)?;
    if value.is_zero() {
        return Err("expected positive decimal".into());
    }
    Ok(value)
}

impl Request {
    fn configure(&self) -> Result<(ReplayConfig, clock::ClockedFormula)> {
        let id_ok = |id: &str| {
            (1..=200).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b":._-".contains(&b))
        };
        if !id_ok(&self.study_id) || !id_ok(&self.split_id) {
            return Err("invalid request identity".into());
        }
        let venue = match self.venue.as_str() {
            "bybit_linear" => VenueId::BYBIT_LINEAR,
            "binance_usdm" => VenueId::BINANCE_FUTURES,
            _ => return Err("unsupported perpetual venue".into()),
        };
        if !(5..=32).contains(&self.symbol.len())
            || !self.symbol.ends_with("USDT")
            || !self
                .symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err("expected one USDT perpetual symbol".into());
        }
        match self.schema.as_str() {
            HISTORICAL_SCHEMA if self.to_us <= NONSEALED_END_US => {}
            forward::REQUEST_SCHEMA if forward::valid_window(self) => {}
            _ => return Err("unsupported replay schema or window".into()),
        }
        if self.from_us == 0
            || self.to_us <= self.from_us
            || self.to_us - self.from_us > DAY_MS * 1000
            || !(1..=DAY_MS).contains(&self.interval_ms)
            || self.latency_ms > 60_000
            || !self.threshold.is_finite()
            || self.threshold < 0.0
        {
            return Err("invalid replay window, cadence, latency or threshold".into());
        }
        if validate_live_formula(&self.formula)?.event_domain != LiveEventDomain::Snapshot {
            return Err("only order book formulas are supported".into());
        }

        let cash = positive(&self.initial_cash_usd)?;
        let max_order = positive(&self.max_order_notional_usd)?;
        let minimum = positive(&self.min_notional_usd)?;
        if max_order > cash || max_order < minimum {
            return Err("order budget outside minimum and starting cash".into());
        }
        let tick = TickSize::from_decimal(positive(&self.tick_size)?)?;
        let lot = LotSize::from_decimal(positive(&self.lot_size)?)?;
        let min_qty = positive(&self.min_qty)?;
        let min_lots = LotQty(lot.quantize_steps(min_qty, RoundingMode::Exact)?);
        let precision = InstrumentPrecision::new(tick, lot, min_lots, None, minimum, None)?;
        let symbol = Symbol::new(self.symbol.clone());
        let model = TradeThroughPaperConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_delay_ms: self.latency_ms,
            ..Default::default()
        };
        let formula = FormulaStrategy::new(FormulaStrategyConfig {
            name: "cex-replay".into(),
            symbol: symbol.clone(),
            program: FormulaProgram::Formula(self.formula.clone()),
            max_order_notional: max_order,
            signal_threshold: self.threshold,
            target_position: true,
            evaluation_interval_millis: Some(self.interval_ms),
            target_venue: Some(venue),
            venue_spec: Some(VenueSpec {
                name: venue.as_str().into(),
                tick_size: Price(tick.exact()),
                lot_size: Quantity(lot.exact()),
                min_qty: Quantity(min_qty),
                max_quantity: None,
                min_notional: minimum,
                maker_fee_bps: Some(model.maker_fee_bps),
                taker_fee_bps: Some(model.taker_fee_bps),
                rate_limit: None,
            }),
            cross_spread: Some(true),
        })?;
        let config = ReplayConfig::new(venue, ReplayClockSource::Receive)
            .with_initial_cash_usd(cash)
            .with_precision(symbol, precision)
            .with_max_allowed_ts_us(self.to_us)
            .with_simulator_config(SimulatedExecutionConfig::from_trade_through(model));
        Ok((config, clock::ClockedFormula::new(formula, self)))
    }
}

fn run(
    request: &[u8],
    tape_path: &Path,
    permit_path: Option<&Path>,
    authority: &forward::Authority<'_>,
) -> Result<Receipt> {
    let input: Request = serde_json::from_slice(request).map_err(|_| "malformed replay request")?;
    // FactorAst::Call accepts unknown keys through its native serde implementation.
    // Require its exact JSON shape without changing the shared DSL.
    let raw: serde_json::Value = serde_json::from_slice(request)?;
    if raw.get("formula") != Some(&serde_json::to_value(&input.formula)?) {
        return Err("expected a request object with a canonical formula".into());
    }
    let (config, strategy) = input.configure()?;
    let request_sha256 = hex::encode(Sha256::digest(request));
    let forward_permit_sha256 = match (input.schema.as_str(), permit_path) {
        (HISTORICAL_SCHEMA, None) => None,
        (forward::REQUEST_SCHEMA, Some(path)) => {
            Some(authority.verify(path, &request_sha256, input.to_us)?)
        }
        _ => return Err("permit required only for forward replay".into()),
    };
    let tape = tape::load(tape_path, &input, &config)?;
    let depth_fault = strategy.depth_fault.clone();
    let (summary, checkpoint) = ReplayDriver::run_frames_with_checkpoint(
        config,
        input.tape_sha256,
        &tape.frames,
        tape.stats,
        Box::new(strategy),
    )
    .map_err(|_| "deterministic replay failed")?;
    if depth_fault.is_some_and(|fault| fault.load(Ordering::Relaxed)) {
        return Err("formula requires five levels on each side".into());
    }
    if summary.gapped_frames != 0 || summary.crossed_frames != 0 || summary.stale_frames != 0 {
        return Err("invalid feed during replay".into());
    }
    let qty = checkpoint
        .positions
        .get(&Symbol::new(input.symbol))
        .map_or(Decimal::ZERO, |p| p.quantity);
    Ok(Receipt {
        schema: "monday.cex_replay.receipt.v1",
        engine: "hft-runtime/ReplayDriver",
        request_sha256,
        forward_permit_sha256,
        study_id: input.study_id,
        split_id: input.split_id,
        summary,
        account: Account {
            cash_balance_usd: checkpoint.account.cash_balance.to_string(),
            realized_pnl_usd: checkpoint.account.realized_pnl.to_string(),
            total_fees_usd: checkpoint.account.total_fees.to_string(),
            position_qty: qty.to_string(),
        },
    })
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (request, tape, permit) = match args.as_slice() {
        [request, tape] => (request, tape, None),
        [request, tape, permit] => (request, tape, Some(Path::new(permit))),
        _ => {
            return Err(
                "usage: monday-cex-replay REQUEST.json TAPE.ndjson[.gz] [FORWARD_PERMIT.json]"
                    .into(),
            )
        }
    };
    let receipt = run(
        &tape::read(Path::new(request), 64 * 1024)?,
        Path::new(tape),
        permit,
        &forward::Authority::host(),
    )?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}
