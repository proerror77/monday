//! MondayV3 read-only manifest index and source projections.
//! Contracts live in monday-foundry-solution/solution-v3/resources/sources.mjs
//! and solution-v3/ontology/domains/*.mjs.

use crate::redact::{assert_no_secrets, redact_text, sanitize_json_value};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{open_bound_dir, read_regular_at, sha256_bytes};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;

/// Incompatible with the retired V2 domain and source catalog.
pub const MANIFEST_INDEX_SCHEMA_VERSION: &str = "monday-foundry-seam/v3";

/// Maximum manifest size accepted during bounded verification (32 MiB).
const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

/// Authoritative Business Domains fed by `monday-export-manifests`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DomainName {
    Market,
    Opportunity,
    Strategy,
    Trading,
    Risk,
    Research,
    Operations,
}

impl DomainName {
    /// Declaration order in solution-v3/resources/sources.mjs.
    pub const ALL: [Self; 7] = [
        Self::Market,
        Self::Opportunity,
        Self::Strategy,
        Self::Trading,
        Self::Risk,
        Self::Research,
        Self::Operations,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Market => "Market",
            Self::Opportunity => "Opportunity",
            Self::Strategy => "Strategy",
            Self::Trading => "Trading",
            Self::Risk => "Risk",
            Self::Research => "Research",
            Self::Operations => "Operations",
        }
    }

    pub const fn filename(self) -> &'static str {
        match self {
            Self::Market => "market.json",
            Self::Opportunity => "opportunity.json",
            Self::Strategy => "strategy.json",
            Self::Trading => "trading.json",
            Self::Risk => "risk.json",
            Self::Research => "research.json",
            Self::Operations => "operations.json",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == value)
    }
}

/// Source fields from solution-v3/ontology/domains. Derived properties are read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceTypeSpec {
    pub object_type: &'static str,
    pub domain: DomainName,
    pub primary_key: &'static str,
    // Each record also requires its primary key and title.
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

/// V3_SOURCES in declaration order, including the nonstandard DecisionObservation.id.
pub const DOMAIN_SOURCE_SPECS: &[SourceTypeSpec] = &[
    SourceTypeSpec {
        object_type: "Underlying",
        domain: DomainName::Market,
        primary_key: "underlyingId",
        required: &["symbol", "kind", "assetClass"],
        optional: &[
            "eventOutcomeSpace",
            "expectedResolutionAt",
            "eventCheckpoint",
            "mutuallyExclusiveRefs",
            "impliesRefs",
        ],
    },
    SourceTypeSpec {
        object_type: "SettlementUnit",
        domain: DomainName::Market,
        primary_key: "unitId",
        required: &["underlyingRef", "custodyModel"],
        optional: &[
            "custodyVenueRef",
            "decimals",
            "bridgeLatencySec",
            "chainId",
            "contractAddress",
        ],
    },
    SourceTypeSpec {
        object_type: "TransferCorridor",
        domain: DomainName::Market,
        primary_key: "corridorId",
        required: &[
            "fromUnitRef",
            "toUnitRef",
            "corridorKind",
            "status",
            "asOf",
            "knownAt",
            "sourceSystem",
            "evidenceDigest",
        ],
        optional: &["feeUsd", "etaSeconds", "minAmountUsd"],
    },
    SourceTypeSpec {
        object_type: "Instrument",
        domain: DomainName::Market,
        primary_key: "instrumentId",
        required: &["productKind", "status"],
        optional: &[
            "underlyingRef",
            "quoteUnderlyingRef",
            "componentInstrumentRefs",
            "parityPeerRefs",
            "payoffShape",
            "derivativeSpec",
            "predictionSpec",
            "syntheticFormula",
        ],
    },
    SourceTypeSpec {
        object_type: "ExecutionVenue",
        domain: DomainName::Market,
        primary_key: "venueId",
        required: &["venueCode", "kind", "exchangeModel", "status"],
        optional: &[
            "timeRegime",
            "settlementModel",
            "custodyModel",
            "rulesVersion",
            "capabilities",
            "networkFamily",
            "chainId",
            "settlementChainId",
            "protocolId",
            "slotDurationMs",
            "finalityBlocks",
        ],
    },
    SourceTypeSpec {
        object_type: "Market",
        domain: DomainName::Market,
        primary_key: "marketId",
        required: &["venueRef", "instrumentRef"],
        optional: &[
            "baseUnitRef",
            "quoteUnitRef",
            "venueSymbol",
            "status",
            "marketMechanism",
            "timeRegime",
            "feePpm",
            "poolId",
            "precisionSpec",
            "contractSpec",
            "priceSeriesRef",
            "fundingSeriesRef",
            "spreadBpsSeries",
        ],
    },
    SourceTypeSpec {
        object_type: "MarketRegime",
        domain: DomainName::Market,
        primary_key: "regimeId",
        required: &[
            "marketRef",
            "regimeState",
            "eventAt",
            "knownAt",
            "sourceSystem",
            "evidenceDigest",
        ],
        optional: &[
            "midPrice",
            "bidPrice",
            "askPrice",
            "spreadBps",
            "fundingRateBpsPerHour",
            "fundingIntervalHours",
            "fundingAprPct",
            "nextFundingAt",
            "pricingSurface",
            "nativeEventId",
        ],
    },
    SourceTypeSpec {
        object_type: "Opportunity",
        domain: DomainName::Opportunity,
        primary_key: "opportunityId",
        required: &[
            "opportunityFamily",
            "principal",
            "estimatedEdgeBps",
            "estimatedCostBps",
            "costCoverage",
            "costBreakdown",
            "isBenchmark",
            "executable",
            "detectedAt",
            "knownAt",
            "evidenceDigest",
        ],
        optional: &[
            "mandateRef",
            "programRef",
            "paradigm",
            "horizonKind",
            "forecastAssessment",
            "decayWindow",
            "riskProfile",
            "riskState",
            "rejectionReason",
            "triageNotes",
            "atomicRequired",
            "sourceSystem",
        ],
    },
    SourceTypeSpec {
        object_type: "OpportunityLeg",
        domain: DomainName::Opportunity,
        primary_key: "legId",
        required: &[
            "opportunityRef",
            "marketRef",
            "legIndex",
            "side",
            "size",
            "entryPrice",
            "entryAt",
        ],
        optional: &[
            "role",
            "mechanic",
            "exitPrice",
            "verificationMethod",
            "exitAt",
        ],
    },
    SourceTypeSpec {
        object_type: "PlaybookProgram",
        domain: DomainName::Strategy,
        primary_key: "programId",
        required: &[
            "archetype",
            "paradigm",
            "objective",
            "executionRules",
            "codeDigest",
        ],
        optional: &[
            "studyRef",
            "baselineProgramRef",
            "primaryEvaluationRef",
            "targetUnderlyingRefs",
            "addressedDirectiveRefs",
            "strategyFamily",
            "isBaselineAnchor",
            "upstreamHealth",
            "applicableRegimes",
            "modelArtifactResourceId",
            "factorAstJson",
            "strategyConfigJson",
            "parameterDigest",
            "bundleDigest",
            "sealedEvaluationConclusion",
            "sealedEvaluationHash",
            "sealedEvaluationEvidenceDigest",
            "sealedEvaluationAttestedBy",
            "sealedEvaluationAttestedAt",
            "knownAt",
        ],
    },
    SourceTypeSpec {
        object_type: "TradingMandate",
        domain: DomainName::Strategy,
        primary_key: "mandateId",
        required: &[
            "programRef",
            "portfolioRef",
            "riskPolicyRef",
            "state",
            "environment",
            "desiredState",
            "observedState",
            "allocatedCapital",
            "computeEndpointResourceId",
            "requestedBy",
            "configDigest",
        ],
        optional: &[
            "marginAccountRefs",
            "targetMarketRefs",
            "lastReceiptRef",
            "lastTelemetryRef",
            "syncDriftStatus",
            "heartbeatAgeSeconds",
            "candidateBundleResourceId",
            "observedDigest",
            "riskState",
            "riskProfile",
            "netBpsSeriesRef",
            "markout16sSeries",
            "observedAt",
            "retiredAt",
        ],
    },
    SourceTypeSpec {
        object_type: "ExecutionReceipt",
        domain: DomainName::Strategy,
        primary_key: "receiptId",
        required: &[
            "operationId",
            "status",
            "sequence",
            "providerRef",
            "externalId",
            "observedAt",
            "verifiedSource",
            "payloadDigest",
        ],
        optional: &["mandateRef", "computeEndpointResourceId"],
    },
    SourceTypeSpec {
        object_type: "Portfolio",
        domain: DomainName::Trading,
        primary_key: "portfolioId",
        required: &["kind", "status", "baseAsset"],
        optional: &[
            "navUsd",
            "benchmark",
            "riskProfile",
            "equitySeriesRef",
            "drawdownPctSeries",
        ],
    },
    SourceTypeSpec {
        object_type: "MarginAccount",
        domain: DomainName::Trading,
        primary_key: "accountId",
        required: &[
            "portfolioRef",
            "venueRef",
            "accountMode",
            "marginMode",
            "status",
            "reconciliationStatus",
            "asOf",
            "nativeSource",
        ],
        optional: &[
            "equityUsd",
            "maintenanceMarginUsd",
            "marginBufferRatio",
            "mismatchCount",
        ],
    },
    SourceTypeSpec {
        object_type: "Balance",
        domain: DomainName::Trading,
        primary_key: "balanceId",
        required: &["amount", "reconciliationStatus", "asOf", "nativeSource"],
        optional: &[
            "accountRef",
            "settlementUnitRef",
            "available",
            "inFlightTransfer",
        ],
    },
    SourceTypeSpec {
        object_type: "PositionGroup",
        domain: DomainName::Trading,
        primary_key: "groupId",
        required: &["portfolioRef", "structureKind", "state"],
        optional: &[
            "mandateRef",
            "realizedNetPnl",
            "fundingCarryEarned",
            "riskProfile",
        ],
    },
    SourceTypeSpec {
        object_type: "Position",
        domain: DomainName::Trading,
        primary_key: "positionId",
        required: &[
            "quantity",
            "vwapPrice",
            "reconciliationStatus",
            "asOf",
            "nativeSource",
        ],
        optional: &[
            "accountRef",
            "marketRef",
            "groupRef",
            "side",
            "markPrice",
            "liquidationPrice",
            "unrealizedPnl",
            "realizedPnl",
            "riskState",
            "riskProfile",
        ],
    },
    SourceTypeSpec {
        object_type: "ExecutionTelemetry",
        domain: DomainName::Trading,
        primary_key: "telemetryId",
        required: &[
            "mandateRef",
            "environment",
            "windowFrom",
            "windowTo",
            "performance",
            "knownAt",
            "sourceSystem",
            "evidenceDigest",
        ],
        optional: &[
            "portfolioRef",
            "marketRef",
            "markouts",
            "selectivity",
            "feedHealth",
            "pnlAttribution",
        ],
    },
    SourceTypeSpec {
        object_type: "RiskPolicy",
        domain: DomainName::Risk,
        primary_key: "policyId",
        required: &["version", "scope", "authority"],
        optional: &[
            "allowLiveExecution",
            "maxOrderNotionalUsd",
            "maxSlippageBps",
            "dailyKillSwitchPct",
            "minMarginBufferRatio",
            "maxAbsDeltaUsd",
            "maxAbsGammaUsd",
            "maxSingleLegUnhedgedMs",
            "maxInventorySkewRatio",
            "maxEventJumpLossUsd",
            "allowCrossOracleBasis",
            "maxPromotionsPerWindow",
            "promotionWindowDays",
            "validFrom",
            "validUntil",
        ],
    },
    SourceTypeSpec {
        object_type: "ValidationSplit",
        domain: DomainName::Research,
        primary_key: "splitId",
        required: &["role", "frozen", "rangeFrom", "rangeTo"],
        optional: &[
            "studyRef",
            "datasetFamily",
            "rule",
            "inputSnapshotResourceId",
            "boundaryProjectionVersion",
            "boundaryAuthorityProducer",
            "boundaryCompleteness",
            "boundaryGeneratedAt",
            "boundaryExpiresAt",
            "protectedWindowCount",
            "protectedWindowsJson",
            "restrictedRefDigestsJson",
            "boundaryIntegrityDigest",
            "dataClassification",
            "markings",
            "knownAt",
            "evidenceDigest",
        ],
    },
    SourceTypeSpec {
        object_type: "EvaluationReport",
        domain: DomainName::Research,
        primary_key: "reportId",
        required: &[
            "studyRef",
            "conclusion",
            "evaluatorRole",
            "protocolVersion",
            "metrics",
            "evidenceDigest",
            "dataClassification",
            "markings",
        ],
        optional: &[
            "programRef",
            "splitRef",
            "modelArtifactResourceId",
            "restatesReportId",
            "restatementBasis",
            "reconciliationMethod",
            "costBreakdown",
            "predictionMetrics",
            "predictionMetricsJson",
            "sealedEvaluationHash",
            "knownAt",
        ],
    },
    SourceTypeSpec {
        object_type: "DecisionObservation",
        domain: DomainName::Research,
        primary_key: "id",
        required: &["decisionId", "observedAt", "evidence"],
        optional: &[
            "mandateRef",
            "telemetryRef",
            "studyRef",
            "evaluationReportRef",
            "splitRef",
            "observationDomain",
            "metrics",
            "sourceSystem",
        ],
    },
    SourceTypeSpec {
        object_type: "VenueApiSurface",
        domain: DomainName::Operations,
        primary_key: "surfaceId",
        required: &[
            "venueRef",
            "surfaceKey",
            "driftStatus",
            "sourceKind",
            "sourceUrl",
            "lastCheckedAt",
            "sourceSystem",
            "lastObservedDigest",
        ],
        optional: &[
            "impactScope",
            "contractVersion",
            "consumerServices",
            "consumerCrates",
        ],
    },
    SourceTypeSpec {
        object_type: "VenueApiChangeNotice",
        domain: DomainName::Operations,
        primary_key: "noticeId",
        required: &[
            "venueRef",
            "surfaceRef",
            "noticeKind",
            "severity",
            "mitigationStatus",
            "summary",
            "sourceUrl",
            "externalNoticeId",
            "publishedAt",
            "detectedAt",
            "sourceSystem",
            "evidenceDigest",
        ],
        optional: &[
            "impactScope",
            "effectiveAt",
            "remediationRef",
            "triageNotes",
            "affectedServices",
            "affectedCrates",
        ],
    },
];

/// Returns the V3 `*Source` metadata for `object_type`, if defined.
pub fn source_type_spec(object_type: &str) -> Option<SourceTypeSpec> {
    DOMAIN_SOURCE_SPECS
        .iter()
        .copied()
        .find(|spec| spec.object_type == object_type)
}

/// Returns all `*Source` object types owned by `domain`.
pub fn source_types_for_domain(domain: DomainName) -> Vec<SourceTypeSpec> {
    DOMAIN_SOURCE_SPECS
        .iter()
        .copied()
        .filter(|spec| spec.domain == domain)
        .collect()
}

fn governance_reserved_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:gov|claim|v1|auto-review|auto-risk|auto-recon|dec):")
            .expect("valid governance reserved key regex")
    })
}

fn ontology_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:/-]{0,199}$").expect("valid ontology key regex")
    })
}

fn raw_holdout_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)^(raw[_-]?rows?|holdout[_-]?rows?|sealed[_-]?holdout[_-]?data|",
            r"(?:raw[_-]?|market[_-]?)?(?:ticks?|quotes?|order[_-]?books?(?:[_-]?(?:rows?|snapshots?|fp))?)|",
            r"bids|asks|raw[_-]?candles?|raw[_-]?bars?|feature[_-]?matrix|raw[_-]?holdout|",
            r"raw[_-]?(?:market[_-]?data|trades?|payload|bytes)|candles?|rows|bars|ohlcv|klines|trades|",
            r"parquet[_-]?(?:base64|bytes)|blob|series[_-]?data|holdout[_-]?data|sealed[_-]?holdout[_-]?rows?)$"
        ))
        .expect("valid raw holdout field regex")
    })
}

/// Validates that `value` is a 64-character lowercase hexadecimal SHA-256 string.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validates that `key` matches the MondayV3 key syntax.
pub fn is_valid_ontology_key(key: &str) -> bool {
    ontology_key_re().is_match(key)
}

/// Sanitizes a free-form identifier fragment into a valid MondayV3 key segment.
pub fn sanitize_key_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else if trimmed.len() > 120 {
        trimmed[..120].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Inspect both structural JSON and JSON stored as text. Use one depth budget across decodes.
pub fn reject_raw_holdout_fields(value: &Value, context: &str) -> Result<(), SeamError> {
    inspect_payload(value, context, "", 0, false)
}

fn inspect_payload(
    value: &Value,
    context: &str,
    field: &str,
    depth: usize,
    embedded: bool,
) -> Result<(), SeamError> {
    if depth >= 128 {
        return Err(SeamError::Validation(
            "nested source JSON exceeds the depth limit".into(),
        ));
    }
    let split_rule = context == "ValidationSplit" && depth == 1 && field == "rule";
    if (field.ends_with("Json") || split_rule) && !value.is_string() {
        return Err(SeamError::Schema(format!(
            "expected {context}.{field} text"
        )));
    }
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                if raw_holdout_field_re().is_match(key) {
                    return Err(SeamError::Validation(format!(
                        "forbidden raw market/holdout payload field '{key}' in {context}"
                    )));
                }
                // The outer sanitizer cannot remove a credential inside encoded JSON.
                if embedded && crate::redact::is_forbidden_field(key) {
                    return Err(SeamError::RedactionViolation(format!(
                        "credential field in {context} embedded JSON"
                    )));
                }
                inspect_payload(val, context, key, depth + 1, embedded)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                inspect_payload(item, context, "", depth + 1, embedded)?;
            }
        }
        Value::String(text)
            if field.ends_with("Json") || text.trim_start().starts_with(['{', '[', '"']) =>
        {
            let parsed = match serde_json::from_str::<Value>(text) {
                Ok(parsed) => parsed,
                Err(error) if field.ends_with("Json") => return Err(error.into()),
                Err(_) => return Ok(()), // Free text can start with a bracket.
            };
            if split_rule
                && (parsed["kind"] == "holdout_claim" || parsed["v1Type"] == "HoldoutClaim")
            {
                return Err(SeamError::SingleWriterViolation(
                    "ValidationSplit declares a governance holdout_claim".into(),
                ));
            }
            inspect_payload(&parsed, context, "", depth + 1, true)?;
            assert_no_secrets(&parsed, context)?;
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn validate_pipeline_key(object_type: &str, primary_key: &str) -> Result<(), SeamError> {
    if !is_valid_ontology_key(primary_key) {
        return Err(SeamError::Schema(format!(
            "{object_type} primary key '{}' violates MondayV3 key syntax",
            redact_text(primary_key)
        )));
    }
    if governance_reserved_key_re().is_match(primary_key) {
        return Err(SeamError::SingleWriterViolation(format!(
            "{object_type} key '{}' is in a governance-reserved namespace",
            redact_text(primary_key)
        )));
    }
    Ok(())
}

/// Largest integer exactly representable as a safe count by the Solution's JavaScript validators.
pub(crate) const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Solution's PerformanceMetrics is a closed struct with one required count.
fn validate_performance(value: &Value, context: &str) -> Result<(), SeamError> {
    use hft_governance_contracts::account_ledger_projection::is_valid_signed_decimal_str;

    let fields = value
        .as_object()
        .filter(|obj| obj.contains_key("tradeCount"))
        .ok_or_else(|| SeamError::Schema(format!("{context} requires tradeCount")))?;
    for (key, val) in fields {
        let valid = match key.as_str() {
            "tradeCount" => val.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER),
            "effectiveTrialCount" => val
                .as_u64()
                .is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n)),
            "grossAccountingBasis" => {
                matches!(val.as_str(), Some("pre_all_costs" | "post_slippage_legacy"))
            }
            "netPnl" => val
                .as_str()
                .is_some_and(|p| p.len() <= 100 && is_valid_signed_decimal_str(p)),
            "quoteAsset" => val
                .as_str()
                .is_some_and(|s| s.len() <= 120 && is_valid_ontology_key(s)),
            "winRate" => val.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)),
            "turnover" | "luckBarThreshold" | "maxDrawdownRatioVsBaseline" => {
                val.as_f64().is_some_and(|n| n >= 0.0)
            }
            "netReturnBps"
            | "grossReturnBps"
            | "realizedSlippageBps"
            | "sharpe"
            | "maxDrawdownPct"
            | "meanNetBps"
            | "realizedHalfSpreadP50Bps"
            | "realizedHalfSpreadP90Bps"
            | "tStat"
            | "deflatedSharpe"
            | "pairedExcessTStatVsBaseline" => val.is_number(),
            _ => false,
        };
        if !valid {
            return Err(SeamError::Schema(format!(
                "invalid {context}.{}",
                redact_text(key)
            )));
        }
    }
    Ok(())
}

/// Normalizes and validates one read-only `*Source` record against V3 single-writer,
/// primary-key, title, holdout-isolation, and secret-redaction rules.
pub fn normalize_pipeline_record(
    domain: DomainName,
    object_type: &str,
    raw: &Value,
) -> Result<Value, SeamError> {
    let Some(spec) = source_type_spec(object_type) else {
        return Err(SeamError::Schema(format!(
            "unknown *Source object type: {object_type}"
        )));
    };
    if spec.domain != domain {
        return Err(SeamError::Schema(format!(
            "{object_type} belongs to domain {}, not {}",
            spec.domain.as_str(),
            domain.as_str()
        )));
    }
    if !raw.is_object() {
        return Err(SeamError::Schema(format!(
            "{object_type} record must be a JSON object"
        )));
    }
    reject_raw_holdout_fields(raw, object_type)?;
    // Only omission is optional. Sanitization prunes explicit null, "" and [].
    if object_type == "MarginAccount"
        && raw
            .get("mismatchCount")
            .is_some_and(|count| count.as_u64().is_none_or(|n| n > MAX_SAFE_INTEGER))
    {
        return Err(SeamError::Schema(
            "invalid MarginAccount.mismatchCount".into(),
        ));
    }
    let sanitized = sanitize_json_value(raw);
    let obj = sanitized
        .as_object()
        .ok_or_else(|| SeamError::Schema(format!("{object_type} record must be a JSON object")))?;

    let primary_key = obj
        .get(spec.primary_key)
        .and_then(Value::as_str)
        .ok_or_else(|| {
            SeamError::Schema(format!(
                "{object_type} record is missing required primary key '{}'",
                spec.primary_key
            ))
        })?;
    validate_pipeline_key(object_type, primary_key)?;
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            SeamError::Schema(format!("{object_type} record is missing required 'title'"))
        })?;
    if title.len() > 4000 {
        return Err(SeamError::Schema(format!(
            "{object_type} title exceeds maximum 4000 characters"
        )));
    }

    for field in spec.required {
        if !obj.contains_key(*field) {
            return Err(SeamError::Schema(format!(
                "{object_type} missing required field '{field}'"
            )));
        }
    }
    for field in obj.keys() {
        if field != spec.primary_key
            && field != "title"
            && !spec.required.contains(&field.as_str())
            && !spec.optional.contains(&field.as_str())
        {
            return Err(SeamError::Schema(format!(
                "unknown {object_type} field '{}'",
                redact_text(field)
            )));
        }
    }
    if object_type == "Position" {
        use hft_governance_contracts::account_ledger_projection::{
            is_valid_non_negative_decimal_str, is_valid_signed_decimal_str,
        };
        if !obj["quantity"]
            .as_str()
            .is_some_and(|q| q.len() <= 100 && is_valid_signed_decimal_str(q))
            || !obj["vwapPrice"]
                .as_str()
                .is_some_and(|p| p.len() <= 100 && is_valid_non_negative_decimal_str(p))
        {
            return Err(SeamError::Schema(
                "Position needs exact decimal quantity and vwapPrice strings".into(),
            ));
        }
    }
    for field in ["evidenceDigest", "payloadDigest", "configDigest"] {
        if let Some(digest) = obj.get(field) {
            if !digest.as_str().is_some_and(is_sha256_hex) {
                return Err(SeamError::Schema(format!("invalid {object_type}.{field}")));
            }
        }
    }
    if object_type == "Market"
        && obj.get("status").is_some_and(|v| {
            !matches!(
                v.as_str(),
                Some("trading" | "halted" | "delisted" | "unknown")
            )
        })
    {
        return Err(SeamError::Schema("invalid Market.status".into()));
    }
    if object_type == "Opportunity" && obj["executable"] != false {
        return Err(SeamError::Schema(
            "Opportunity.executable must be false".into(),
        ));
    }
    match object_type {
        "ExecutionTelemetry" => {
            validate_performance(&obj["performance"], "ExecutionTelemetry.performance")?
        }
        "EvaluationReport" => validate_performance(&obj["metrics"], "EvaluationReport.metrics")?,
        "MarginAccount"
            if !matches!(
                obj["marginMode"].as_str(),
                Some(
                    "self_custody_wallet"
                        | "spot_cash"
                        | "isolated_margin"
                        | "cross_margin"
                        | "portfolio_margin"
                )
            ) =>
        {
            return Err(SeamError::Schema("invalid MarginAccount.marginMode".into()));
        }
        _ => {}
    }
    assert_no_secrets(&sanitized, object_type)?;
    Ok(sanitized)
}

/// Per-domain manifest JSON (`<domain>.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainManifest {
    pub scope: String,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    pub records: BTreeMap<String, Vec<Value>>,
}

impl DomainManifest {
    pub fn new(scope: impl Into<String>) -> Self {
        Self {
            scope: redact_text(&scope.into()),
            complete: true,
            errors: Vec::new(),
            records: BTreeMap::new(),
        }
    }

    /// Marks this domain manifest incomplete with a redacted error reason.
    pub fn mark_incomplete(&mut self, error: impl AsRef<str>) {
        self.complete = false;
        self.errors.push(redact_text(error.as_ref()));
    }

    /// Computes total records across all object-type arrays, matching `manifestStats`.
    pub fn record_count(&self) -> usize {
        self.records.values().map(Vec::len).sum()
    }

    /// Effective completeness.
    pub fn effective_complete(&self) -> bool {
        self.complete && self.errors.is_empty()
    }

    /// Inserts a record after full V3 normalization & single-writer verification.
    pub fn push_record(
        &mut self,
        domain: DomainName,
        object_type: &str,
        raw: Value,
    ) -> Result<(), SeamError> {
        let normalized = normalize_pipeline_record(domain, object_type, &raw)?;
        self.records
            .entry(object_type.to_string())
            .or_default()
            .push(normalized);
        Ok(())
    }

    /// Deduplicates records by `(object_type, primary_key)` and sorts deterministically.
    pub fn finalize_records(&mut self, domain: DomainName) -> Result<(), SeamError> {
        for (object_type, list) in &mut self.records {
            let Some(spec) = source_type_spec(object_type) else {
                return Err(SeamError::Schema(format!(
                    "unknown object type {object_type} in domain {}",
                    domain.as_str()
                )));
            };
            let mut by_key: BTreeMap<String, (String, Value)> = BTreeMap::new();
            for item in std::mem::take(list) {
                let key = item
                    .get(spec.primary_key)
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        SeamError::Schema(format!(
                            "{object_type} record missing primary key {}",
                            spec.primary_key
                        ))
                    })?
                    .to_string();
                let digest = sha256_bytes(&serde_json::to_vec(&item)?);
                if let Some((prev_digest, _)) = by_key.get(&key) {
                    if prev_digest != &digest {
                        return Err(SeamError::Schema(format!(
                            "conflicting duplicate records for {object_type} {key}"
                        )));
                    }
                    continue;
                }
                by_key.insert(key, (digest, item));
            }
            *list = by_key.into_values().map(|(_, v)| v).collect();
        }
        self.records.retain(|_, list| !list.is_empty());
        if !self.errors.is_empty() {
            self.complete = false;
        }
        Ok(())
    }
}

/// Entry inside `manifest-index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainIndexEntry {
    pub file: String,
    pub sha256: String,
    pub record_count: usize,
    pub complete: bool,
}

/// Root `manifest-index.json` for `monday-foundry-seam/v3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestIndex {
    pub schema_version: String,
    pub generated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monday_commit: Option<String>,
    pub domains: BTreeMap<String, DomainIndexEntry>,
}

/// Verifies an exported `monday-foundry-seam/v3` directory with fail-closed checks.
/// - Symlink confinement via `open_bound_dir` + `read_regular_at`
/// - `schemaVersion == "monday-foundry-seam/v3"`
/// - Exact 64-hex SHA-256 digest of every listed domain manifest's raw bytes
/// - Matching `recordCount` and `complete` flags
/// - Secret redaction and single-writer validation of every record
pub fn verify_manifest_bundle(dir: &Path) -> Result<ManifestIndex, SeamError> {
    let canonical = std::fs::canonicalize(dir).map_err(|error| {
        SeamError::Io(format!(
            "canonicalize manifest dir {}: {error}",
            dir.display()
        ))
    })?;
    let bound_dir = open_bound_dir(&canonical)?;
    let (index_bytes, _) = read_regular_at(
        &bound_dir,
        OsStr::new("manifest-index.json"),
        MAX_MANIFEST_BYTES,
    )?;
    let index: ManifestIndex = serde_json::from_slice(&index_bytes)?;

    if index.schema_version != MANIFEST_INDEX_SCHEMA_VERSION {
        return Err(SeamError::Schema(format!(
            "unsupported schemaVersion '{}'; expected '{MANIFEST_INDEX_SCHEMA_VERSION}'",
            redact_text(&index.schema_version)
        )));
    }
    if index.domains.len() != DomainName::ALL.len() {
        return Err(SeamError::Schema(
            "manifest-index.json must declare all seven MondayV3 domains".to_string(),
        ));
    }

    for (domain_key, entry) in &index.domains {
        let Some(domain) = DomainName::parse(domain_key) else {
            return Err(SeamError::Schema(format!(
                "manifest-index.json lists unknown Business Domain '{}'",
                redact_text(domain_key)
            )));
        };
        if entry.file != domain.filename() {
            return Err(SeamError::Schema(format!(
                "unsafe manifest filename '{}' for {}",
                redact_text(&entry.file),
                domain.as_str()
            )));
        }
        if !is_sha256_hex(&entry.sha256) {
            return Err(SeamError::Schema(format!(
                "invalid sha256 digest for domain {}",
                domain.as_str()
            )));
        }
        let (bytes, _) = read_regular_at(&bound_dir, OsStr::new(&entry.file), MAX_MANIFEST_BYTES)?;
        let actual_sha = sha256_bytes(&bytes);
        if actual_sha != entry.sha256 {
            return Err(SeamError::Schema(format!(
                "SHA-256 mismatch for {} ({}): expected {}, got {actual_sha}",
                domain.as_str(),
                entry.file,
                entry.sha256
            )));
        }
        let manifest: DomainManifest = serde_json::from_slice(&bytes)?;
        let raw_value: Value = serde_json::from_slice(&bytes)?;
        assert_no_secrets(&raw_value, domain.as_str())?;
        reject_raw_holdout_fields(&raw_value, domain.as_str())?;

        if manifest.record_count() != entry.record_count {
            return Err(SeamError::Schema(format!(
                "recordCount mismatch for {}: expected {}, got {}",
                domain.as_str(),
                entry.record_count,
                manifest.record_count()
            )));
        }
        if manifest.effective_complete() != entry.complete {
            return Err(SeamError::Schema(format!(
                "complete flag mismatch for {}: expected {}, got {}",
                domain.as_str(),
                entry.complete,
                manifest.effective_complete()
            )));
        }
        for (object_type, records) in &manifest.records {
            if source_type_spec(object_type).is_none_or(|spec| spec.domain != domain) {
                return Err(SeamError::Schema(format!(
                    "invalid source type {object_type} in {domain_key}"
                )));
            }
            for record in records {
                if normalize_pipeline_record(domain, object_type, record)? != *record {
                    return Err(SeamError::Schema(format!(
                        "unsanitized {object_type} record"
                    )));
                }
            }
        }
    }

    Ok(index)
}
