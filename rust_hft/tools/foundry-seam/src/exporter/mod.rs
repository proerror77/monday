//! Stateless read-only exporter producing an atomic `monday-foundry-seam/v1` bundle
//! (`manifest-index.json` + 7 `<domain>.json` manifests).

mod directories;
mod feedback;
mod ledger_projection;

use self::directories::{ingest_collector_receipts_dir, ingest_host_health_dir, ingest_research_dir};
use self::feedback::ingest_feedback_log;
use self::ledger_projection::ingest_ledger_projections_dir;
use crate::redact::{assert_no_secrets, redact_text};
use crate::seam_schema::{
    sanitize_key_fragment, DomainIndexEntry, DomainManifest, DomainName, ManifestIndex,
    MANIFEST_INDEX_SCHEMA_VERSION,
};
use crate::telemetry::monday_v2_rollup::ingest_execution_rollups_dir;
use crate::SeamError;
use chrono::{DateTime, Utc};
use ed25519_dalek::VerifyingKey;
use hft_fs_safety::{
    ensure_real_directory, read_bound_regular, sha256_bytes, write_atomic_replace, WritePolicy,
};
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shared_config::{RiskConfig, StrategyConfig, StrategyType, SystemConfig, VenueConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) const MAX_INPUT_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ExportConfig {
    pub out_dir: PathBuf,
    pub system_config: Option<PathBuf>,
    pub feedback_log: Option<PathBuf>,
    pub trusted_keys: Option<PathBuf>,
    pub collector_receipts_dir: Option<PathBuf>,
    pub host_health_dir: Option<PathBuf>,
    pub research_dir: Option<PathBuf>,
    pub execution_rollups_dir: Option<PathBuf>,
    pub ledger_projections_dir: Option<PathBuf>,
    pub monday_commit: Option<String>,
    pub scope: String,
    pub generated_at: DateTime<Utc>,
}

/// Summary returned after writing an atomic `monday-foundry-seam/v1` bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    pub out_dir: PathBuf,
    pub index: ManifestIndex,
}

/// Executes a read-only export across all configured inputs and writes an atomic
/// `monday-foundry-seam/v1` bundle (`<domain>.json` + `manifest-index.json`).
pub fn export_manifests(cfg: &ExportConfig) -> Result<ExportSummary, SeamError> {
    let mut domains: BTreeMap<DomainName, DomainManifest> = DomainName::ALL
        .iter()
        .map(|&domain| {
            let scope = format!("{}:{}", cfg.scope, domain.source_name());
            (domain, DomainManifest::new(scope))
        })
        .collect();

    if let Some(path) = cfg.system_config.as_deref() {
        ingest_system_config(path, &cfg.scope, &mut domains);
    }

    if let Some(path) = cfg.feedback_log.as_deref() {
        ingest_feedback_log(path, cfg.trusted_keys.as_deref(), &mut domains);
    }

    if let Some(dir) = cfg.collector_receipts_dir.as_deref() {
        ingest_collector_receipts_dir(dir, cfg.generated_at, &mut domains);
    }

    if let Some(dir) = cfg.host_health_dir.as_deref() {
        ingest_host_health_dir(dir, cfg.generated_at, &mut domains);
    }

    if let Some(dir) = cfg.research_dir.as_deref() {
        ingest_research_dir(dir, &mut domains);
    }

    if let Some(dir) = cfg.execution_rollups_dir.as_deref() {
        ingest_execution_rollups_dir(dir, &mut domains);
    }

    if let Some(dir) = cfg.ledger_projections_dir.as_deref() {
        ingest_ledger_projections_dir(dir, &mut domains);
    }

    ensure_real_directory(&cfg.out_dir)?;
    let write_policy = WritePolicy::default()
        .with_mode(0o644)
        .with_create_parent(true)
        .with_sync_parent(true);

    let mut index_entries = BTreeMap::new();
    for domain in DomainName::ALL {
        let manifest = domains
            .get_mut(&domain)
            .ok_or_else(|| SeamError::Schema(format!("missing domain {}", domain.as_str())))?;
        if let Err(error) = manifest.finalize_records(domain) {
            manifest.records.clear();
            manifest.mark_incomplete(format!("domain finalization failed: {error}"));
        }

        let manifest_val = serde_json::to_value(&*manifest)?;
        assert_no_secrets(&manifest_val, domain.as_str())?;

        let mut bytes = serde_json::to_vec_pretty(&*manifest)?;
        bytes.push(b'\n');
        let sha256 = sha256_bytes(&bytes);
        let out_path = cfg.out_dir.join(domain.filename());
        write_atomic_replace(&out_path, &bytes, write_policy)?;

        index_entries.insert(
            domain.as_str().to_string(),
            DomainIndexEntry {
                file: domain.filename().to_string(),
                sha256,
                record_count: manifest.record_count(),
                complete: manifest.effective_complete(),
            },
        );
    }

    let index = ManifestIndex {
        schema_version: MANIFEST_INDEX_SCHEMA_VERSION.to_string(),
        generated_at: cfg.generated_at,
        monday_commit: cfg
            .monday_commit
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(redact_text),
        domains: index_entries,
    };
    let index_val = serde_json::to_value(&index)?;
    assert_no_secrets(&index_val, "manifest-index.json")?;
    let mut index_bytes = serde_json::to_vec_pretty(&index)?;
    index_bytes.push(b'\n');
    write_atomic_replace(
        &cfg.out_dir.join("manifest-index.json"),
        &index_bytes,
        write_policy,
    )?;

    Ok(ExportSummary {
        out_dir: cfg.out_dir.clone(),
        index,
    })
}

pub(crate) fn mark_domains_incomplete(
    domains: &mut BTreeMap<DomainName, DomainManifest>,
    targets: &[DomainName],
    reason: &str,
) {
    for target in targets {
        if let Some(manifest) = domains.get_mut(target) {
            manifest.mark_incomplete(reason);
        }
    }
}

fn ingest_system_config(
    path: &Path,
    scope: &str,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = [
        DomainName::Trading,
        DomainName::Strategy,
        DomainName::Portfolio,
        DomainName::Risk,
    ];
    let bytes = match read_bound_regular(path, MAX_INPUT_FILE_BYTES) {
        Ok(b) => b,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("failed to read system-config: {error}"),
            );
            return;
        }
    };
    let config_sha = sha256_bytes(&bytes);
    let yaml_str = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("system-config is not valid UTF-8: {error}"),
            );
            return;
        }
    };
    let config = match SystemConfig::from_yaml_str(yaml_str) {
        Ok(c) => c,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("failed to parse system-config YAML: {error}"),
            );
            return;
        }
    };

    if let Err(error) = emit_system_config_records(&config, &config_sha, scope, domains) {
        mark_domains_incomplete(
            domains,
            &affected,
            &format!("system-config record validation failed: {error}"),
        );
    }
}

fn emit_system_config_records(
    config: &SystemConfig,
    config_sha: &str,
    scope: &str,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let short_sha = &config_sha[..12];
    let runtime_id = format!("src:runtime:{}", sanitize_key_fragment(scope));
    let engine_version = config
        .schema_version
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("hft-live");

    if let Some(trading) = domains.get_mut(&DomainName::Trading) {
        trading.push_record(
            DomainName::Trading,
            "TradingRuntime",
            json!({
                "runtimeId": runtime_id,
                "title": format!("Monday Trading Runtime ({})", redact_text(scope)),
                "engineVersion": engine_version,
                "health": "healthy",
            }),
        )?;
    }

    for venue in &config.venues {
        emit_venue_records(venue, domains)?;
    }

    for strategy in &config.strategies {
        emit_strategy_record(strategy, domains)?;
    }

    let all_simulated = !config.venues.is_empty() && config.venues.iter().all(|v| v.simulate_execution);
    let portfolio_kind = if all_simulated { "simulated" } else { "live" };
    for portfolio in &config.portfolios {
        let portfolio_id = format!("src:portfolio:{}", sanitize_key_fragment(&portfolio.name));
        let currency = portfolio
            .currency
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .unwrap_or("USD");
        if let Some(pf) = domains.get_mut(&DomainName::Portfolio) {
            pf.push_record(
                DomainName::Portfolio,
                "Portfolio",
                json!({
                    "portfolioId": portfolio_id,
                    "title": format!("Portfolio {}", portfolio.name),
                    "kind": portfolio_kind,
                    "currency": currency,
                    "status": "active",
                }),
            )?;
            if let Some(max_notional) = portfolio.max_notional.and_then(|d| d.to_f64()) {
                if max_notional.is_finite() {
                    pf.push_record(
                        DomainName::Portfolio,
                        "CapitalAllocation",
                        json!({
                            "allocationId": format!("src:allocation:{}", sanitize_key_fragment(&portfolio.name)),
                            "title": format!("Configured allocation for {}", portfolio.name),
                            "portfolioRef": portfolio_id,
                            "kind": "desired",
                            "amount": max_notional,
                            "currency": currency,
                        }),
                    )?;
                }
            }
        }
    }

    emit_risk_config_records(&config.risk, short_sha, scope, domains)?;
    Ok(())
}

fn emit_venue_records(
    venue: &VenueConfig,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let venue_slug = sanitize_key_fragment(&venue.name.to_ascii_lowercase());
    let venue_id = format!("src:venue:{venue_slug}");
    let venue_kind = if venue.venue_type.as_str().eq_ignore_ascii_case("polymarket") {
        "chain"
    } else {
        "exchange"
    };
    let rules_version = format!(
        "caps:inc={},pws={},po={}",
        venue.capabilities.supports_incremental_book,
        venue.capabilities.supports_private_ws,
        venue.capabilities.allows_post_only
    );

    if let Some(trading) = domains.get_mut(&DomainName::Trading) {
        trading.push_record(
            DomainName::Trading,
            "ExecutionVenue",
            json!({
                "venueId": venue_id,
                "title": format!("Venue {}", venue.name),
                "kind": venue_kind,
                "rulesVersion": rules_version,
                "status": "active",
            }),
        )?;

        for instrument in &venue.symbol_catalog {
            let sym = instrument
                .symbol()
                .map(|s| s.as_str().to_string())
                .unwrap_or_else(|| instrument.0.clone());
            let inst_id = format!(
                "src:instrument:{}:{}",
                venue_slug,
                sanitize_key_fragment(&sym)
            );
            trading.push_record(
                DomainName::Trading,
                "Instrument",
                json!({
                    "instrumentId": inst_id,
                    "title": format!("{} on {}", sym, venue.name),
                    "venueRef": venue_id,
                    "symbol": sym,
                    "status": "trading",
                }),
            )?;
        }
    }

    let account_label = venue.account_id.as_deref().unwrap_or(&venue.name);
    let account_mode = venue
        .execution_mode
        .as_deref()
        .unwrap_or(if venue.simulate_execution {
            "simulated"
        } else {
            "live"
        });
    if let Some(portfolio) = domains.get_mut(&DomainName::Portfolio) {
        portfolio.push_record(
            DomainName::Portfolio,
            "TradingAccount",
            json!({
                "accountId": format!("src:account:{}:{}", venue_slug, sanitize_key_fragment(account_label)),
                "title": format!("Trading Account {} ({})", account_label, venue.name),
                "venueRef": venue_id,
                "accountMode": account_mode,
            }),
        )?;
    }
    Ok(())
}

fn emit_strategy_record(
    strategy: &StrategyConfig,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let method_category = match strategy.strategy_type {
        StrategyType::Formula => "formula",
        StrategyType::FrozenModel => "frozen_model",
        StrategyType::ProbabilityReversal => "probability_reversal",
        StrategyType::GbdtWick => "gbdt_wick",
    };
    let markets = strategy
        .symbols
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(",");
    if let Some(strat_domain) = domains.get_mut(&DomainName::Strategy) {
        strat_domain.push_record(
            DomainName::Strategy,
            "Strategy",
            json!({
                "strategyId": format!("src:strategy:{}", sanitize_key_fragment(&strategy.name)),
                "title": format!("Strategy {}", strategy.name),
                "methodCategory": method_category,
                "markets": if markets.is_empty() { Value::Null } else { Value::String(markets) },
                "owner": "monday-runtime",
            }),
        )?;
    }
    Ok(())
}

fn emit_risk_config_records(
    risk: &RiskConfig,
    short_sha: &str,
    scope: &str,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let Some(risk_domain) = domains.get_mut(&DomainName::Risk) else {
        return Ok(());
    };
    let policy_id = format!("src:risk-policy:{short_sha}");
    risk_domain.push_record(
        DomainName::Risk,
        "RiskPolicy",
        json!({
            "policyId": policy_id,
            "title": format!("Native Risk Policy ({})", risk.risk_type),
            "version": short_sha,
            "scope": scope,
            "authority": "monday-native-risk-engine",
        }),
    )?;

    let global_limits: [(&str, Option<f64>, &str); 5] = [
        (
            "global_position_limit",
            risk.global_position_limit.to_f64(),
            "units",
        ),
        (
            "global_notional_limit",
            risk.global_notional_limit.to_f64(),
            "USD",
        ),
        ("max_daily_loss", risk.max_daily_loss.to_f64(), "USD"),
        ("max_drawdown_pct", Some(risk.max_drawdown_pct), "pct"),
        (
            "max_orders_per_second",
            Some(f64::from(risk.max_orders_per_second)),
            "orders/s",
        ),
    ];
    for (measure, threshold_opt, unit) in global_limits {
        if let Some(threshold) = threshold_opt.filter(|v| v.is_finite()) {
            risk_domain.push_record(
                DomainName::Risk,
                "RiskLimit",
                json!({
                    "limitId": format!("src:risk-limit:{short_sha}:{measure}"),
                    "title": format!("Global {measure}"),
                    "policyRef": policy_id,
                    "scope": scope,
                    "measure": measure,
                    "threshold": threshold,
                    "unit": unit,
                }),
            )?;
        }
    }

    if let Some(max_conc) = risk.max_concurrent_positions {
        risk_domain.push_record(
            DomainName::Risk,
            "RiskLimit",
            json!({
                "limitId": format!("src:risk-limit:{short_sha}:max_concurrent_positions"),
                "title": "Global max_concurrent_positions",
                "policyRef": policy_id,
                "scope": scope,
                "measure": "max_concurrent_positions",
                "threshold": max_conc as f64,
                "unit": "positions",
            }),
        )?;
    }
    if let Some(max_pending) = risk.max_pending_order_notional.and_then(|d| d.to_f64()).filter(|v| v.is_finite()) {
        risk_domain.push_record(
            DomainName::Risk,
            "RiskLimit",
            json!({
                "limitId": format!("src:risk-limit:{short_sha}:max_pending_order_notional"),
                "title": "Global max_pending_order_notional",
                "policyRef": policy_id,
                "scope": scope,
                "measure": "max_pending_order_notional",
                "threshold": max_pending,
                "unit": "USD",
            }),
        )?;
    }
    if let Some(ref enhanced) = risk.enhanced {
        if enhanced.circuit_breaker_enabled {
            if let Some(cb_loss) = enhanced.cb_daily_loss_threshold.to_f64().filter(|v| v.is_finite() && *v > 0.0) {
                risk_domain.push_record(
                    DomainName::Risk,
                    "RiskLimit",
                    json!({
                        "limitId": format!("src:risk-limit:{short_sha}:cb_daily_loss_threshold"),
                        "title": "Circuit breaker daily loss threshold",
                        "policyRef": policy_id,
                        "scope": scope,
                        "measure": "cb_daily_loss_threshold",
                        "threshold": cb_loss,
                        "unit": "USD",
                    }),
                )?;
            }
            if enhanced.cb_drawdown_threshold.is_finite() && enhanced.cb_drawdown_threshold > 0.0 {
                risk_domain.push_record(
                    DomainName::Risk,
                    "RiskLimit",
                    json!({
                        "limitId": format!("src:risk-limit:{short_sha}:cb_drawdown_threshold"),
                        "title": "Circuit breaker drawdown threshold",
                        "policyRef": policy_id,
                        "scope": scope,
                        "measure": "cb_drawdown_threshold",
                        "threshold": enhanced.cb_drawdown_threshold,
                        "unit": "pct",
                    }),
                )?;
            }
        }
    }

    let mut override_keys: Vec<&String> = risk.strategy_overrides.keys().collect();
    override_keys.sort();
    for strat_key in override_keys {
        let ov = &risk.strategy_overrides[strat_key];
        let slug = sanitize_key_fragment(strat_key);
        if let Some(max_notional) = ov.max_notional.and_then(|d| d.to_f64()) {
            if max_notional.is_finite() {
                risk_domain.push_record(
                    DomainName::Risk,
                    "RiskLimit",
                    json!({
                        "limitId": format!("src:risk-limit:{short_sha}:{slug}:max_notional"),
                        "title": format!("Strategy {strat_key} max_notional"),
                        "policyRef": policy_id,
                        "scope": strat_key,
                        "measure": "max_notional",
                        "threshold": max_notional,
                        "unit": "USD",
                    }),
                )?;
            }
        }
        if let Some(max_daily_loss) = ov.max_daily_loss.and_then(|d| d.to_f64()) {
            if max_daily_loss.is_finite() {
                risk_domain.push_record(
                    DomainName::Risk,
                    "RiskLimit",
                    json!({
                        "limitId": format!("src:risk-limit:{short_sha}:{slug}:max_daily_loss"),
                        "title": format!("Strategy {strat_key} max_daily_loss"),
                        "policyRef": policy_id,
                        "scope": strat_key,
                        "measure": "max_daily_loss",
                        "threshold": max_daily_loss,
                        "unit": "USD",
                    }),
                )?;
            }
        }
    }
    Ok(())
}

/// Decodes a `BTreeMap<key_id, hex_verifying_key>` JSON file matching `hft-live`.
pub fn load_trusted_verifying_keys(path: &Path) -> Result<BTreeMap<String, VerifyingKey>, SeamError> {
    let bytes = read_bound_regular(path, 1024 * 1024)?;
    let encoded: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
    let mut out = BTreeMap::new();
    for (key_id, hex_value) in encoded {
        if key_id.trim().is_empty() {
            return Err(SeamError::Validation(
                "trusted key_id cannot be empty".to_string(),
            ));
        }
        let raw = hex::decode(hex_value.trim()).map_err(|error| {
            SeamError::Validation(format!("trusted key '{key_id}' is not valid hex: {error}"))
        })?;
        let arr: [u8; 32] = raw.try_into().map_err(|_| {
            SeamError::Validation(format!("trusted key '{key_id}' must be 32 bytes"))
        })?;
        let vk = VerifyingKey::from_bytes(&arr).map_err(|error| {
            SeamError::Validation(format!(
                "trusted key '{key_id}' is not a valid Ed25519 verifying key: {error}"
            ))
        })?;
        out.insert(key_id, vk);
    }
    Ok(out)
}

