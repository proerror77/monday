//! Fail-closed startup metadata, precision, and `VenueExecutionCapabilities` gate.
//!
//! Invoked inside `SystemRuntime::start()` before any market stream or execution worker opens.

#![forbid(unsafe_code)]

use super::startup_exchange_fetch::register_startup_precisions_atomic;
pub use super::startup_precision_provider::validate_precision_for_canonical_book;
use super::startup_precision_provider::{
    build_ledger_instrument, catalog_precision_for, find_venue_rest_url,
    finite_positive_f64_to_decimal, verify_precision_match, BundlePrecisionExpectation,
    LabeledPrecision, LiveExchangeInfoPrecisionProvider, StartupPrecisionProvider,
};
use super::venue_validation::{
    requires_authoritative_balance_reconciliation, venue_config_to_execution_venue_id,
};
use super::{RuntimeStrategyConfig, StrategyParams, SystemConfig, SystemRuntime};
use account_ledger::LedgerInstrument;
use hft_core::{HftError, HftResult, InstrumentPrecision, Symbol, TimeInForce, VenueId};
use ports::VenueExecutionCapabilities;
use std::collections::{BTreeMap, BTreeSet};
use tracing::info;

/// Execution capability requirements declared or derived for a strategy at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategyExecutionRequirements {
    pub strategy_name: String,
    pub venue: VenueId,
    pub required_tifs: Vec<TimeInForce>,
    pub requires_native_modify: bool,
    pub requires_batch_orders: bool,
    pub requires_cancel_all: bool,
    pub requires_cancel_by_client_id: bool,
    pub max_client_order_id_len: usize,
}

/// Verified startup metadata summary recorded before feeds open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupMetadataGateReport {
    pub live_mode: bool,
    pub registered_precisions: Vec<(VenueId, Symbol, InstrumentPrecision)>,
    pub validated_capabilities: Vec<StrategyExecutionRequirements>,
}

/// Validates every strategy execution requirement against `VenueExecutionCapabilities::for_venue`.
pub fn validate_strategy_execution_capabilities(
    requirements: &[StrategyExecutionRequirements],
) -> HftResult<()> {
    for req in requirements {
        let caps = VenueExecutionCapabilities::for_venue(req.venue);
        for tif in &req.required_tifs {
            if !caps.supports_tif(*tif) {
                return Err(HftError::Config(format!(
                    "startup capabilities gate rejected strategy '{}' on venue {}: unsupported TimeInForce {:?}",
                    req.strategy_name, req.venue, tif
                )));
            }
        }
        for (needed, supported, label) in [
            (
                req.requires_native_modify,
                caps.supports_native_modify,
                "native modify_order",
            ),
            (
                req.requires_batch_orders,
                caps.supports_batch_orders,
                "batch orders",
            ),
            (
                req.requires_cancel_all,
                caps.supports_cancel_all,
                "cancel_all",
            ),
            (
                req.requires_cancel_by_client_id,
                caps.can_cancel_by_client_id,
                "cancel_by_client_id",
            ),
        ] {
            if needed && !supported {
                return Err(HftError::Config(format!(
                    "startup capabilities gate rejected strategy '{}' on venue {}: {label} is unsupported",
                    req.strategy_name, req.venue
                )));
            }
        }
        if req.max_client_order_id_len > caps.client_order_id_max_len {
            return Err(HftError::Config(format!(
                "startup capabilities gate rejected strategy '{}' on venue {}: max_client_order_id_len {} exceeds venue cap {}",
                req.strategy_name,
                req.venue,
                req.max_client_order_id_len,
                caps.client_order_id_max_len
            )));
        }
    }
    Ok(())
}

/// Derives baseline `StrategyExecutionRequirements` from configured runtime strategies,
/// resolving per-instance routing (`name:symbol` for Formula/FrozenModel, `name` otherwise)
/// across `StrategyMap`, `SameVenue`, `RoundRobin`, and strategy-account bindings.
pub fn derive_strategy_execution_requirements(
    config: &SystemConfig,
) -> HftResult<Vec<StrategyExecutionRequirements>> {
    let mut out = Vec::with_capacity(config.strategies.len());
    for strategy in &config.strategies {
        let (required_tifs, requires_cancel_by_client_id, max_client_order_id_len) =
            match &strategy.params {
                StrategyParams::GbdtWick { .. } => {
                    (vec![TimeInForce::PostOnly, TimeInForce::IOC], true, 36)
                }
                StrategyParams::XsPolicy { cross_spread, .. } => {
                    let tif = if *cross_spread {
                        TimeInForce::IOC
                    } else {
                        TimeInForce::PostOnly
                    };
                    (vec![tif], false, 36)
                }
                StrategyParams::ProbabilityReversal { .. } => {
                    (vec![TimeInForce::GTC, TimeInForce::IOC], false, 48)
                }
                StrategyParams::Formula {
                    execution_contract: Some(contract),
                    ..
                }
                | StrategyParams::FrozenModel {
                    execution_contract: contract,
                    ..
                } => {
                    let tif = if contract.cross_spread {
                        TimeInForce::IOC
                    } else {
                        TimeInForce::GTC
                    };
                    (vec![tif], false, 36)
                }
                StrategyParams::Formula {
                    execution_contract: None,
                    ..
                } => (vec![TimeInForce::IOC], false, 36),
            };
        for (instance_id, _) in strategy_instances(strategy) {
            for venue in resolve_strategy_instance_venues(config, strategy, &instance_id)? {
                out.push(StrategyExecutionRequirements {
                    strategy_name: instance_id.clone(),
                    venue,
                    required_tifs: required_tifs.clone(),
                    requires_native_modify: false,
                    requires_batch_orders: false,
                    requires_cancel_all: true,
                    requires_cancel_by_client_id,
                    max_client_order_id_len,
                });
            }
        }
    }
    Ok(out)
}

fn strategy_instances(strategy: &RuntimeStrategyConfig) -> Vec<(String, Vec<Symbol>)> {
    match strategy.strategy_type {
        super::StrategyType::Formula | super::StrategyType::FrozenModel
            if !strategy.symbols.is_empty() =>
        {
            strategy
                .symbols
                .iter()
                .map(|sym| {
                    (
                        format!("{}:{}", strategy.name, sym.as_str()),
                        vec![sym.clone()],
                    )
                })
                .collect()
        }
        _ => vec![(strategy.name.clone(), strategy.symbols.clone())],
    }
}

fn parse_router_venue_id(raw: &str) -> HftResult<VenueId> {
    VenueId::from_str(raw)
        .or_else(|| VenueId::from_str(&raw.to_uppercase()))
        .ok_or_else(|| {
            HftError::Config(format!(
                "startup metadata gate: unknown router venue '{raw}'"
            ))
        })
}

fn resolve_strategy_instance_venues(
    config: &SystemConfig,
    strategy: &RuntimeStrategyConfig,
    instance_id: &str,
) -> HftResult<Vec<VenueId>> {
    match &strategy.params {
        StrategyParams::GbdtWick { target_venue, .. }
        | StrategyParams::XsPolicy { target_venue, .. } => Ok(vec![*target_venue]),
        StrategyParams::ProbabilityReversal { .. } => Ok(vec![VenueId::POLYMARKET]),
        StrategyParams::Formula {
            execution_contract: Some(contract),
            ..
        }
        | StrategyParams::FrozenModel {
            execution_contract: contract,
            ..
        } => Ok(vec![contract.venue]),
        StrategyParams::Formula {
            execution_contract: None,
            ..
        } => {
            if let Some(account) = config
                .strategy_accounts
                .get(instance_id)
                .or_else(|| config.strategy_accounts.get(&strategy.name))
            {
                let matched: Vec<VenueId> = config
                    .venues
                    .iter()
                    .filter(|v| v.account_id.as_deref() == Some(account.as_str()))
                    .map(|v| venue_config_to_execution_venue_id(v).map_err(HftError::Config))
                    .collect::<HftResult<_>>()?;
                if !matched.is_empty() {
                    return Ok(matched);
                }
            }
            match &config.router {
                Some(ports::RouterConfig::StrategyMap {
                    strategy_venues,
                    default_venue,
                }) => {
                    let target = strategy_venues.get(instance_id).unwrap_or(default_venue);
                    Ok(vec![parse_router_venue_id(target)?])
                }
                Some(ports::RouterConfig::SameVenue { default_venue }) => {
                    Ok(vec![parse_router_venue_id(default_venue)?])
                }
                Some(ports::RouterConfig::RoundRobin { venues }) => {
                    if venues.is_empty() {
                        return Err(HftError::Config(
                            "startup metadata gate rejects empty RoundRobin router venues"
                                .to_string(),
                        ));
                    }
                    venues
                        .iter()
                        .map(|raw| parse_router_venue_id(raw))
                        .collect()
                }
                None => {
                    if let Some(venue) = config.venues.first() {
                        return Ok(vec![
                            venue_config_to_execution_venue_id(venue).map_err(HftError::Config)?
                        ]);
                    }
                    Ok(vec![VenueId::MOCK])
                }
            }
        }
    }
}

type TargetKey = (VenueId, String);

struct CollectedStrategyBundles {
    bundle_expectations: BTreeMap<TargetKey, BundlePrecisionExpectation>,
    strategy_targets: BTreeSet<TargetKey>,
    all_targets: BTreeSet<TargetKey>,
}

fn insert_or_verify_bundle_expectation(
    bundle_expectations: &mut BTreeMap<TargetKey, BundlePrecisionExpectation>,
    rhs_label: &str,
    exp: BundlePrecisionExpectation,
) -> HftResult<TargetKey> {
    let exp_prec = exp.to_instrument_precision()?;
    validate_precision_for_canonical_book(exp.venue, &exp.symbol, &exp_prec)?;
    let key = (exp.venue, exp.symbol.as_str().to_string());
    if let Some(existing) = bundle_expectations.get(&key) {
        let existing_prec = existing.to_instrument_precision()?;
        verify_precision_match(
            exp.venue,
            &exp.symbol,
            LabeledPrecision {
                label: "strategy_bundle",
                precision: &existing_prec,
            },
            LabeledPrecision {
                label: rhs_label,
                precision: &exp_prec,
            },
            existing.min_order_qty.is_some() && exp.min_order_qty.is_some(),
            existing.min_notional.is_some() && exp.min_notional.is_some(),
        )?;
    } else {
        bundle_expectations.insert(key.clone(), exp);
    }
    Ok(key)
}

fn collect_strategy_bundles(
    config: &SystemConfig,
    explicit: &[BundlePrecisionExpectation],
) -> HftResult<CollectedStrategyBundles> {
    let mut bundle_expectations: BTreeMap<TargetKey, BundlePrecisionExpectation> = BTreeMap::new();
    let mut strategy_targets: BTreeSet<TargetKey> = BTreeSet::new();
    let mut all_targets: BTreeSet<TargetKey> = BTreeSet::new();

    for strategy in &config.strategies {
        for (instance_id, symbols) in strategy_instances(strategy) {
            for venue in resolve_strategy_instance_venues(config, strategy, &instance_id)? {
                for symbol in &symbols {
                    let key = (venue, symbol.as_str().to_string());
                    strategy_targets.insert(key.clone());
                    all_targets.insert(key);
                }
            }
        }
        match &strategy.params {
            StrategyParams::GbdtWick {
                precisions,
                target_venue,
                ..
            }
            | StrategyParams::XsPolicy {
                precisions,
                target_venue,
                ..
            } => {
                for p in precisions {
                    let sym = Symbol::new(&p.symbol);
                    let exp = BundlePrecisionExpectation {
                        venue: *target_venue,
                        symbol: sym,
                        tick_size: finite_positive_f64_to_decimal(
                            "gbdt_wick.tick_size",
                            p.tick_size,
                        )?,
                        lot_size: finite_positive_f64_to_decimal("gbdt_wick.qty_step", p.qty_step)?,
                        min_order_qty: Some(finite_positive_f64_to_decimal(
                            "gbdt_wick.min_order_qty",
                            p.min_order_qty,
                        )?),
                        min_notional: Some(finite_positive_f64_to_decimal(
                            "gbdt_wick.min_notional_value",
                            p.min_notional_value,
                        )?),
                    };
                    let key = insert_or_verify_bundle_expectation(
                        &mut bundle_expectations,
                        "strategy_bundle",
                        exp,
                    )?;
                    all_targets.insert(key);
                }
            }
            StrategyParams::Formula {
                execution_contract: Some(contract),
                ..
            }
            | StrategyParams::FrozenModel {
                execution_contract: contract,
                ..
            } => {
                for sym in &strategy.symbols {
                    let exp = BundlePrecisionExpectation {
                        venue: contract.venue,
                        symbol: sym.clone(),
                        tick_size: contract.venue_spec.tick_size.0,
                        lot_size: contract.venue_spec.lot_size.0,
                        min_order_qty: Some(contract.venue_spec.min_qty.0),
                        min_notional: Some(contract.venue_spec.min_notional),
                    };
                    let key = insert_or_verify_bundle_expectation(
                        &mut bundle_expectations,
                        "strategy_bundle",
                        exp,
                    )?;
                    all_targets.insert(key);
                }
            }
            _ => {}
        }
    }

    for exp in explicit {
        let key = insert_or_verify_bundle_expectation(
            &mut bundle_expectations,
            "explicit_bundle",
            exp.clone(),
        )?;
        all_targets.insert(key);
    }

    Ok(CollectedStrategyBundles {
        bundle_expectations,
        strategy_targets,
        all_targets,
    })
}

impl SystemRuntime {
    /// Fail-closed startup gate executed before market streams or execution workers start.
    pub(super) async fn run_startup_metadata_gate(&mut self) -> HftResult<()> {
        let mut capabilities = derive_strategy_execution_requirements(&self.config)?;
        capabilities.extend(self.strategy_execution_requirements.iter().cloned());
        validate_strategy_execution_capabilities(&capabilities)?;

        if let Some(catalog) = &self.instrument_catalog {
            for meta in catalog.instruments() {
                let precision = meta.precision().map_err(|error| {
                    HftError::Config(format!(
                        "startup catalog entry {}:{} invalid precision: {error}",
                        meta.venue, meta.symbol
                    ))
                })?;
                validate_precision_for_canonical_book(meta.venue, &meta.symbol, &precision)?;
            }
        }

        let CollectedStrategyBundles {
            bundle_expectations,
            strategy_targets,
            mut all_targets,
        } = collect_strategy_bundles(&self.config, &self.bundle_precision_expectations)?;
        for (_, _, instruments) in &self.market_plans {
            for inst in instruments {
                all_targets.insert((inst.venue, inst.symbol.as_str().to_string()));
            }
        }

        let require_authoritative = requires_authoritative_balance_reconciliation(&self.config);
        let is_mock_only_harness = !self.execution_client_venues.is_empty()
            && self
                .execution_client_venues
                .iter()
                .all(|venue| *venue == VenueId::MOCK);
        let is_real_live_mode = require_authoritative && !is_mock_only_harness;

        let mut provider_precisions: BTreeMap<TargetKey, InstrumentPrecision> = BTreeMap::new();
        let mut by_venue: BTreeMap<VenueId, Vec<Symbol>> = BTreeMap::new();
        for (venue, sym_str) in &all_targets {
            by_venue
                .entry(*venue)
                .or_default()
                .push(Symbol::new(sym_str));
        }

        if let Some(provider) = &self.startup_precision_provider {
            for (venue, symbols) in &by_venue {
                let rest = find_venue_rest_url(&self.config.venues, *venue);
                let fetched = provider.fetch_precisions(*venue, rest, symbols).await?;
                for (sym, prec) in fetched {
                    validate_precision_for_canonical_book(*venue, &sym, &prec)?;
                    provider_precisions.insert((*venue, sym.as_str().to_string()), prec);
                }
            }
        } else if is_real_live_mode {
            let live_provider = LiveExchangeInfoPrecisionProvider;
            for (venue, symbols) in &by_venue {
                if LiveExchangeInfoPrecisionProvider::supports_venue(*venue) {
                    let rest = find_venue_rest_url(&self.config.venues, *venue);
                    let fetched = live_provider
                        .fetch_precisions(*venue, rest, symbols)
                        .await?;
                    for (sym, prec) in fetched {
                        validate_precision_for_canonical_book(*venue, &sym, &prec)?;
                        provider_precisions.insert((*venue, sym.as_str().to_string()), prec);
                    }
                }
            }
        }

        let mut to_register: Vec<(LedgerInstrument, InstrumentPrecision)> =
            Vec::with_capacity(all_targets.len());
        let mut registered_precisions = Vec::with_capacity(all_targets.len());

        for (venue, sym_str) in &all_targets {
            let key = (*venue, sym_str.clone());
            let symbol = Symbol::new(sym_str);
            let provider_prec = provider_precisions.get(&key).cloned();
            let catalog_entry = match &self.instrument_catalog {
                Some(catalog) => catalog_precision_for(catalog, *venue, &symbol)?,
                None => None,
            };
            let bundle_entry = bundle_expectations.get(&key);
            let bundle_prec = match bundle_entry {
                Some(exp) => Some(exp.to_instrument_precision()?),
                None => None,
            };

            for prec in provider_prec
                .iter()
                .chain(catalog_entry.as_ref().map(|(p, _)| p))
                .chain(bundle_prec.iter())
            {
                validate_precision_for_canonical_book(*venue, &symbol, prec)?;
            }

            if let (Some(prov), Some((cat, meta))) =
                (provider_prec.as_ref(), catalog_entry.as_ref())
            {
                verify_precision_match(
                    *venue,
                    &symbol,
                    LabeledPrecision {
                        label: "authoritative_exchange",
                        precision: prov,
                    },
                    LabeledPrecision {
                        label: "instrument_catalog",
                        precision: cat,
                    },
                    meta.min_order_qty.is_some(),
                    meta.min_notional_value.is_some(),
                )?;
            }
            if let (Some(prov), Some(bundle), Some(exp)) =
                (provider_prec.as_ref(), bundle_prec.as_ref(), bundle_entry)
            {
                verify_precision_match(
                    *venue,
                    &symbol,
                    LabeledPrecision {
                        label: "authoritative_exchange",
                        precision: prov,
                    },
                    LabeledPrecision {
                        label: "runtime_bundle",
                        precision: bundle,
                    },
                    exp.min_order_qty.is_some(),
                    exp.min_notional.is_some(),
                )?;
            }
            if let (Some((cat, meta)), Some(bundle), Some(exp)) =
                (catalog_entry.as_ref(), bundle_prec.as_ref(), bundle_entry)
            {
                verify_precision_match(
                    *venue,
                    &symbol,
                    LabeledPrecision {
                        label: "instrument_catalog",
                        precision: cat,
                    },
                    LabeledPrecision {
                        label: "runtime_bundle",
                        precision: bundle,
                    },
                    meta.min_order_qty.is_some() && exp.min_order_qty.is_some(),
                    meta.min_notional_value.is_some() && exp.min_notional.is_some(),
                )?;
            }

            let catalog_meta = catalog_entry.as_ref().map(|(_, meta)| *meta);
            let resolved = provider_prec
                .or_else(|| catalog_entry.map(|(prec, _)| prec))
                .or(bundle_prec);
            match resolved {
                Some(precision) => {
                    let ledger_inst =
                        build_ledger_instrument(*venue, &symbol, catalog_meta, precision.clone());
                    to_register.push((ledger_inst, precision.clone()));
                    registered_precisions.push((*venue, symbol, precision));
                }
                None if (is_real_live_mode || self.startup_precision_provider.is_some())
                    && strategy_targets.contains(&key) =>
                {
                    return Err(HftError::Config(format!(
                        "startup metadata gate missing authoritative InstrumentPrecision for {venue}:{symbol}"
                    )));
                }
                None => {}
            }
        }

        if !to_register.is_empty() {
            let mut engine = self.engine.lock().await;
            register_startup_precisions_atomic(&mut engine, to_register)?;
        }

        info!(
            live_mode = is_real_live_mode,
            registered_precisions = registered_precisions.len(),
            validated_capabilities = capabilities.len(),
            "startup metadata, precision, and VenueExecutionCapabilities gate passed"
        );
        self.startup_metadata_report = Some(StartupMetadataGateReport {
            live_mode: is_real_live_mode,
            registered_precisions,
            validated_capabilities: capabilities,
        });
        Ok(())
    }
}
