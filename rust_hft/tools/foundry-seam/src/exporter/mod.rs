//! Stateless read-only exporter producing an atomic `monday-foundry-seam/v3` bundle
//! (`manifest-index.json` + 7 `<domain>.json` manifests).

mod directories;
mod feedback;
mod ledger_projection;

use self::directories::ingest_source_dir;
pub(crate) use self::directories::json_files;
use self::feedback::ingest_feedback_log;
use self::ledger_projection::ingest_ledger_projections_dir;
use crate::redact::{assert_no_secrets, redact_text};
use crate::seam_schema::{
    sanitize_key_fragment, DomainIndexEntry, DomainManifest, DomainName, ManifestIndex,
    MANIFEST_INDEX_SCHEMA_VERSION,
};
use crate::telemetry::rollup::ingest_execution_rollups_dir;
use crate::SeamError;
use chrono::{DateTime, Utc};
use ed25519_dalek::VerifyingKey;
use hft_fs_safety::{
    ensure_real_directory, read_bound_regular, sha256_bytes, write_atomic_replace, WritePolicy,
};
use hft_governance_contracts::account_ledger_projection::AccountLedgerProjectionV1;
use serde::{Deserialize, Serialize};
use serde_json::json;
use shared_config::{SystemConfig, VenueConfig};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) const MAX_INPUT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Normalizes venue identifiers (e.g. `BYBIT_LINEAR`, `bybit-linear`, `BybitLinear`) to a common
/// alphanumeric lowercase key so feedback events resolve to configured venue slugs.
pub(crate) fn normalize_venue_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Match the component syntax and 80-character limit in solution-v3/integrations/seam-v3.mjs.
pub(crate) fn source_slug(raw: &str) -> String {
    use std::sync::OnceLock;
    static INVALID: OnceLock<regex::Regex> = OnceLock::new();
    INVALID
        .get_or_init(|| regex::Regex::new(r"[^A-Za-z0-9._:/-]+").expect("source slug"))
        .replace_all(raw, "-")
        .chars()
        .take(80)
        .collect()
}

fn market_id(venue: &str, symbol: &str) -> String {
    format!(
        "src:market:mkt:{}:{}",
        source_slug(venue),
        source_slug(symbol)
    )
}

type VenueAccountKey = (String, String);

#[derive(Debug, Clone)]
struct ProjectionRefEntry {
    projected_at: DateTime<Utc>,
    ledger_sequence: u64,
    portfolio_ref: String,
}

/// Cross-source lookup index populated from `SystemConfig` and verified `AccountLedgerProjectionV1`
/// snapshots so feedback records resolve to real configured venue slugs, authoritative account
/// references, and PIT portfolio references.
#[derive(Debug, Default)]
pub(crate) struct ExportLookupContext {
    venue_slug_by_norm: BTreeMap<String, Option<String>>,
    venue_slug_by_norm_account: BTreeMap<VenueAccountKey, Option<String>>,
    venue_slug_by_account: BTreeMap<String, Option<String>>,
    /// Aliases resolve feedback only when they identify one exact venue per account.
    ledger_venue_by_norm_account: BTreeMap<VenueAccountKey, Option<String>>,
    /// Time-ordered PIT history per raw `(venue_id, account_id)`.
    projection_history_by_venue_account: BTreeMap<VenueAccountKey, Vec<ProjectionRefEntry>>,
    portfolio_ref_by_strategy: BTreeMap<String, Option<String>>,
    configured_portfolio_names: BTreeSet<String>,
    single_portfolio_ref: Option<String>,
}

impl ExportLookupContext {
    fn insert_unique<K: Ord>(map: &mut BTreeMap<K, Option<String>>, key: K, val: String) {
        map.entry(key)
            .and_modify(|existing| {
                if existing.as_deref() != Some(val.as_str()) {
                    *existing = None;
                }
            })
            .or_insert(Some(val));
    }

    pub(crate) fn index_system_config(&mut self, config: &SystemConfig) {
        for venue in &config.venues {
            let slug = source_slug(&venue.name.to_ascii_lowercase());
            let name_norm = normalize_venue_token(&venue.name);
            let type_norm = normalize_venue_token(venue.venue_type.as_str());
            Self::insert_unique(
                &mut self.venue_slug_by_norm,
                name_norm.clone(),
                slug.clone(),
            );
            Self::insert_unique(
                &mut self.venue_slug_by_norm,
                type_norm.clone(),
                slug.clone(),
            );
            if let Some(ref account_id) = venue.account_id {
                Self::insert_unique(
                    &mut self.venue_slug_by_norm_account,
                    (name_norm, account_id.clone()),
                    slug.clone(),
                );
                Self::insert_unique(
                    &mut self.venue_slug_by_norm_account,
                    (type_norm, account_id.clone()),
                    slug.clone(),
                );
                Self::insert_unique(&mut self.venue_slug_by_account, account_id.clone(), slug);
            }
        }
        for portfolio in &config.portfolios {
            let pf_ref = format!("src:portfolio:{}", sanitize_key_fragment(&portfolio.name));
            self.configured_portfolio_names
                .insert(portfolio.name.clone());
            self.configured_portfolio_names.insert(pf_ref.clone());
            for strategy_name in &portfolio.strategies {
                Self::insert_unique(
                    &mut self.portfolio_ref_by_strategy,
                    strategy_name.clone(),
                    pf_ref.clone(),
                );
            }
        }
        if config.portfolios.len() == 1 {
            self.single_portfolio_ref = Some(format!(
                "src:portfolio:{}",
                sanitize_key_fragment(&config.portfolios[0].name)
            ));
        }
    }

    pub(crate) fn index_ledger_projection(
        &mut self,
        proj: &AccountLedgerProjectionV1,
    ) -> Result<String, SeamError> {
        let history = self
            .projection_history_by_venue_account
            .entry((proj.venue_id.clone(), proj.account_id.clone()))
            .or_default();
        history.push(ProjectionRefEntry {
            projected_at: proj.projected_at,
            ledger_sequence: proj.ledger_sequence,
            portfolio_ref: proj.monday_v2_refs.portfolio_ref.clone(),
        });
        history.sort_by_key(|e| (e.projected_at, e.ledger_sequence));
        // Keep raw IDs in the history. Only cross-domain references use the configured name.
        let slug = self
            .resolve_venue_slug(Some(&proj.venue_id), Some(&proj.account_id))?
            .ok_or_else(|| SeamError::Schema("missing ledger venue".into()))?;
        for alias in [&proj.venue_id, &slug] {
            Self::insert_unique(
                &mut self.ledger_venue_by_norm_account,
                (normalize_venue_token(alias), proj.account_id.clone()),
                proj.venue_id.clone(),
            );
        }
        Self::insert_unique(
            &mut self.venue_slug_by_account,
            proj.account_id.clone(),
            slug.clone(),
        );
        Ok(slug)
    }

    fn ledger_venue(&self, venue: &str, account: &str) -> Option<&str> {
        if let Some(((raw, _), _)) = self
            .projection_history_by_venue_account
            .get_key_value(&(venue.to_owned(), account.to_owned()))
        {
            return Some(raw);
        }
        self.ledger_venue_by_norm_account
            .get(&(normalize_venue_token(venue), account.to_owned()))?
            .as_deref()
    }

    pub(crate) fn resolve_venue_slug(
        &self,
        raw_venue: Option<&str>,
        account_id: Option<&str>,
    ) -> Result<Option<String>, SeamError> {
        let Some(raw) = raw_venue.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(account_id
                .and_then(|acct| self.venue_slug_by_account.get(acct))
                .cloned()
                .flatten());
        };
        let norm = normalize_venue_token(raw);
        let configured = account_id
            .and_then(|acct| {
                self.venue_slug_by_norm_account
                    .get(&(norm.clone(), acct.to_owned()))
            })
            .or_else(|| self.venue_slug_by_norm.get(&norm));
        if let Some(candidate) = configured {
            return candidate
                .clone()
                .map(Some)
                .ok_or_else(|| SeamError::Schema("ambiguous configured venue alias".into()));
        }
        let venue = account_id
            .and_then(|acct| self.ledger_venue(raw, acct))
            .unwrap_or(raw);
        Ok(Some(source_slug(&venue.to_ascii_lowercase())))
    }

    /// Resolves `portfolioRef` point-in-time at `observed_at`:
    /// 1. Explicit `mission_id` when it names a known configured or projected portfolio.
    /// 2. Most recent ledger projection for `(venue_id, account_id)` at or before `observed_at` (PIT).
    /// 3. Configured `strategy_id -> portfolio` mapping from `SystemConfig`.
    /// 4. Single configured portfolio fallback when unambiguous.
    pub(crate) fn resolve_portfolio_ref(
        &self,
        venue: Option<&str>,
        venue_slug: Option<&str>,
        account_id: Option<&str>,
        strategy_id: Option<&str>,
        mission_id: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Option<String> {
        if let Some(mission) = mission_id {
            // Preserve exact projected `portfolio_ref` values verbatim (e.g. `pf:...`).
            if self
                .projection_history_by_venue_account
                .values()
                .any(|entries| entries.iter().any(|e| e.portfolio_ref == mission))
            {
                return Some(mission.to_string());
            }
            let candidate_ref = if mission.starts_with("src:portfolio:") {
                mission.to_string()
            } else {
                format!("src:portfolio:{}", sanitize_key_fragment(mission))
            };
            if self.configured_portfolio_names.contains(mission)
                || self.configured_portfolio_names.contains(&candidate_ref)
                || self
                    .projection_history_by_venue_account
                    .values()
                    .any(|entries| entries.iter().any(|e| e.portfolio_ref == candidate_ref))
            {
                return Some(candidate_ref);
            }
        }
        if let Some(acct) = account_id {
            if let Some(venue_slug) = venue_slug {
                let raw = venue
                    .and_then(|v| self.ledger_venue(v, acct))
                    .or_else(|| self.ledger_venue(venue_slug, acct));
                if let Some(history) = raw.and_then(|id| {
                    self.projection_history_by_venue_account
                        .get(&(id.to_owned(), acct.to_owned()))
                }) {
                    if let Some(entry) =
                        history.iter().rev().find(|e| e.projected_at <= observed_at)
                    {
                        return Some(entry.portfolio_ref.clone());
                    }
                }
            } else {
                let mut candidates = self
                    .projection_history_by_venue_account
                    .iter()
                    .filter(|((_, a), _)| a == acct)
                    .filter_map(|(_, history)| {
                        history
                            .iter()
                            .rev()
                            .find(|e| e.projected_at <= observed_at)
                            .map(|e| e.portfolio_ref.as_str())
                    });
                if let Some(first) = candidates.next() {
                    if candidates.all(|pf| pf == first) {
                        return Some(first.to_string());
                    }
                }
            }
        }
        if let Some(strat) = strategy_id {
            if let Some(Some(pf_ref)) = self.portfolio_ref_by_strategy.get(strat) {
                return Some(pf_ref.clone());
            }
        }
        self.single_portfolio_ref.clone()
    }
}

#[derive(Debug, Clone)]
pub struct ExportConfig {
    pub out_dir: PathBuf,
    pub system_config: Option<PathBuf>,
    pub feedback_log: Option<PathBuf>,
    pub trusted_keys: Option<PathBuf>,
    pub sources_dir: Option<PathBuf>,
    pub research_dir: Option<PathBuf>,
    pub execution_rollups_dir: Option<PathBuf>,
    pub ledger_projections_dir: Option<PathBuf>,
    pub monday_commit: Option<String>,
    pub scope: String,
    pub generated_at: DateTime<Utc>,
}

/// Summary returned after writing an atomic `monday-foundry-seam/v3` bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    pub out_dir: PathBuf,
    pub index: ManifestIndex,
}

/// Executes a read-only export across all configured inputs and writes an atomic
/// `monday-foundry-seam/v3` bundle (`<domain>.json` + `manifest-index.json`).
pub fn export_manifests(cfg: &ExportConfig) -> Result<ExportSummary, SeamError> {
    let mut domains: BTreeMap<DomainName, DomainManifest> = DomainName::ALL
        .iter()
        .map(|&domain| {
            let scope = format!("{}:{}", cfg.scope, domain.as_str());
            (domain, DomainManifest::new(scope))
        })
        .collect();

    let mut lookup = ExportLookupContext::default();

    if let Some(path) = cfg.system_config.as_deref() {
        ingest_system_config(path, &cfg.scope, &mut lookup, &mut domains);
    }

    // A ledger snapshot can reconcile a sourced account but cannot establish its margin mode.
    if let Some(dir) = cfg.sources_dir.as_deref() {
        ingest_source_dir(dir, None, &mut domains);
    }

    if let Some(dir) = cfg.ledger_projections_dir.as_deref() {
        if let Err(error) = ingest_ledger_projections_dir(dir, &mut lookup, &mut domains) {
            mark_domains_incomplete(
                &mut domains,
                &[DomainName::Trading],
                &format!("ledger projection rejected: {error}"),
            );
        }
    }

    if let Some(path) = cfg.feedback_log.as_deref() {
        ingest_feedback_log(path, cfg.trusted_keys.as_deref(), &lookup, &mut domains);
    }

    if let Some(dir) = cfg.research_dir.as_deref() {
        ingest_source_dir(dir, Some(DomainName::Research), &mut domains);
    }

    if let Some(dir) = cfg.execution_rollups_dir.as_deref() {
        ingest_execution_rollups_dir(dir, &mut domains);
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

        // Never publish a partial view of a failed domain as usable source records.
        if !manifest.effective_complete() {
            manifest.records.clear();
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
    lookup: &mut ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = [DomainName::Market, DomainName::Trading, DomainName::Risk];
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

    lookup.index_system_config(&config);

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
    // SystemConfig contains no program code digest or reviewed mandate. Never invent them.
    let market = domains.get_mut(&DomainName::Market).expect("Market domain");
    for venue in &config.venues {
        emit_venue_records(venue, market)?;
    }
    let simulated = !config.venues.is_empty() && config.venues.iter().all(|v| v.simulate_execution);
    let trading = domains
        .get_mut(&DomainName::Trading)
        .expect("Trading domain");
    for portfolio in &config.portfolios {
        let currency = portfolio
            .currency
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("USD");
        trading.push_record(
            DomainName::Trading,
            "Portfolio",
            json!({
                "portfolioId": format!("src:portfolio:{}", sanitize_key_fragment(&portfolio.name)),
                "title": format!("Portfolio {}", portfolio.name),
                "kind": if simulated { "simulated" } else { "live" },
                "baseAsset": currency,
                "status": "active",
            }),
        )?;
    }
    // Configured aggregate and pending limits are not V3 per-order limits.
    let risk = domains.get_mut(&DomainName::Risk).expect("Risk domain");
    risk.push_record(
        DomainName::Risk,
        "RiskPolicy",
        json!({
            "policyId": format!("src:risk-policy:{}", &config_sha[..12]),
            "title": format!("Native Risk Policy ({})", config.risk.risk_type),
            "version": &config_sha[..12],
            "scope": scope,
            "authority": "monday-native-risk-engine",
            "allowLiveExecution": false,
        }),
    )
}

fn emit_venue_records(venue: &VenueConfig, market: &mut DomainManifest) -> Result<(), SeamError> {
    let slug = source_slug(&venue.name.to_ascii_lowercase());
    let id = format!("src:venue:{slug}");
    let code = venue.venue_type.as_str();
    let prediction =
        code.eq_ignore_ascii_case("polymarket") || code.to_ascii_lowercase().contains("prediction");
    let product = match venue
        .inst_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "spot" => "spot",
        "swap" | "perpetual" | "perp" => "perpetual",
        "future" | "futures" => "future",
        "option" | "options" => "option",
        _ if prediction => "prediction_outcome",
        _ => "other",
    };
    market.push_record(
        DomainName::Market,
        "ExecutionVenue",
        json!({
            "venueId": id,
            "title": format!("Venue {}", venue.name),
            "venueCode": code,
            "kind": if prediction { "prediction_clob" } else { "exchange" },
            "exchangeModel": if code.eq_ignore_ascii_case("polymarket") { "hybrid" } else { "cex" },
            "status": "unknown",
        }),
    )?;
    for instrument in &venue.symbol_catalog {
        let symbol = instrument
            .symbol()
            .map(|s| s.as_str().to_owned())
            .unwrap_or_else(|| instrument.0.clone());
        let inst_id = format!("src:instrument:{slug}:{}", source_slug(&symbol));
        market.push_record(
            DomainName::Market,
            "Instrument",
            json!({
                "instrumentId": inst_id,
                "title": format!("{symbol} on {}", venue.name),
                "productKind": product,
                "status": "unknown",
            }),
        )?;
        market.push_record(
            DomainName::Market,
            "Market",
            json!({
                "marketId": market_id(&slug, &symbol),
                "title": format!("{} {symbol}", venue.name),
                "venueRef": id,
                "instrumentRef": inst_id,
                "venueSymbol": symbol,
                "status": "unknown",
            }),
        )?;
    }
    Ok(())
}

/// Decodes a `BTreeMap<key_id, hex_verifying_key>` JSON file matching `hft-live`.
pub fn load_trusted_verifying_keys(
    path: &Path,
) -> Result<BTreeMap<String, VerifyingKey>, SeamError> {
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
