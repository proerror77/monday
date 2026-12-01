//! Bybit V5 READ-ONLY preflight & risk-isolation auditor (PAPER ONLY).
//!
//! - Only signed `GET` requests (`/v5/user/query-api`, `/v5/account/wallet-balance`,
//!   `/v5/account/fee-rate`, `/v5/position/list`). No order / cancel / transfer endpoint is reachable.
//! - The API secret is never printed or written. The API key is masked `first4...last4`.
//!   IP whitelists are reduced to `WILDCARD_ALL` / `WHITELISTED(N)`; account / user IDs are dropped.
//! - Fails (non-zero exit) when `HFT_EXECUTION_MODE != "Paper"` or `BYBIT_LIVE_ENABLED != "false"`
//!   BEFORE any network call is made.

#[path = "bybit_common/mod.rs"]
mod bybit_common;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use bybit_common::{env_get, load_env_file, pf, ReadOnlyBybit, ENV_LOCAL_PATH};
use clap::Parser;
use serde_json::{json, Value};

const DEFAULT_OUT: &str =
    "/Users/proerror/.gemini/antigravity-cli/brain/5a6e9ec1-ba36-4589-af9b-8278a08383af/scratch/bybit_preflight_audit.json";
const FEE_REPORT_SYMBOLS: &[&str] = &["KORUUSDT", "SOXLUSDT", "SNXXUSDT", "MUUUSDT", "TRUMPUSDT", "XLMUSDT"];
const ALLOWED_PERMISSION_CATEGORIES: &[&str] = &["ContractTrade", "Derivatives"];

#[derive(Parser, Debug)]
#[command(about = "Bybit V5 read-only preflight (PAPER ONLY, GET only)")]
struct Cli {
    #[arg(long, default_value = DEFAULT_OUT)]
    out: PathBuf,
}

fn env_f64(file: &std::collections::BTreeMap<String, String>, key: &str, default: f64) -> f64 {
    env_get(file, key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_report(out: &PathBuf, report: &Value) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out, format!("{}\n", serde_json::to_string_pretty(report)?))?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let file = load_env_file(ENV_LOCAL_PATH);

    let mode = env_get(&file, "HFT_EXECUTION_MODE").unwrap_or_default();
    let live_enabled = env_get(&file, "BYBIT_LIVE_ENABLED").unwrap_or_default();
    let live_trading_disabled = mode == "Paper" && live_enabled == "false";
    let capital = env_f64(&file, "INITIAL_CAPITAL_USD", 100.0);
    let tier1 = env_f64(&file, "MAX_DRAWDOWN_PCT", 5.0);
    let tier2 = env_f64(&file, "REDUCE_ONLY_DRAWDOWN_PCT", 10.0);
    let tier3 = env_f64(&file, "KILL_SWITCH_DRAWDOWN_PCT", 15.0);

    let risk_gates = json!({
        "allocated_capital_usd": capital,
        "tier1_warn_shrink": { "drawdown_pct": tier1, "loss_usd": -(capital * tier1 / 100.0) },
        "tier2_reduce_only": { "drawdown_pct": tier2, "loss_usd": -(capital * tier2 / 100.0) },
        "tier3_hard_kill": { "drawdown_pct": tier3, "loss_usd": -(capital * tier3 / 100.0) },
        "gates_monotonic": tier1 < tier2 && tier2 < tier3 && tier3 > 0.0,
    });
    let env_gates = json!({
        "hft_execution_mode": mode,
        "bybit_live_enabled": live_enabled,
        "live_trading_disabled": live_trading_disabled,
        "env_file_present": !file.is_empty(),
    });

    let mut report = json!({
        "schema_version": "monday.bybit_preflight_audit.v1",
        "generated_at_unix_ms": now_ms(),
        "read_only_get_only": true,
        "env_gates": env_gates,
        "risk_gates": risk_gates,
    });

    // Fail closed BEFORE any network call.
    if !live_trading_disabled {
        report["preflight_pass"] = json!(false);
        report["errors"] = json!(["live trading is not disabled (need HFT_EXECUTION_MODE=Paper and BYBIT_LIVE_ENABLED=false); no API call made"]);
        write_report(&cli.out, &report)?;
        eprintln!("[preflight] FAIL: live trading not disabled; no API call made");
        std::process::exit(2);
    }

    let Some(api) = ReadOnlyBybit::from_env(&file) else {
        report["preflight_pass"] = json!(false);
        report["errors"] = json!(["BYBIT_API_KEY / BYBIT_API_SECRET not available"]);
        write_report(&cli.out, &report)?;
        eprintln!("[preflight] FAIL: credentials not available");
        std::process::exit(3);
    };
    report["api_key_masked"] = json!(api.api_key_masked());

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 1. API key info (permissions / IP mode) -- sanitized.
    match api.get("/v5/user/query-api", "").await {
        Ok(v) => {
            let r = &v["result"];
            let read_only = r.get("readOnly").and_then(|x| x.as_i64()).unwrap_or(-1);
            let ips: Vec<String> = r
                .get("ips")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|i| i.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let ip_mode = if ips.is_empty() || ips.iter().any(|i| i == "*") {
                "WILDCARD_ALL".to_string()
            } else {
                format!("WHITELISTED({})", ips.len())
            };
            let perms = r.get("permissions").cloned().unwrap_or(Value::Null);
            let mut enabled: serde_json::Map<String, Value> = serde_json::Map::new();
            let mut excess: Vec<String> = Vec::new();
            let mut has_withdraw = false;
            if let Some(obj) = perms.as_object() {
                for (cat, list) in obj {
                    let names: Vec<String> = list
                        .as_array()
                        .map(|a| a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    if names.is_empty() {
                        continue;
                    }
                    if cat == "Wallet" && names.iter().any(|n| n == "Withdraw") {
                        has_withdraw = true;
                    }
                    if !ALLOWED_PERMISSION_CATEGORIES.contains(&cat.as_str()) {
                        excess.push(format!("{cat}:[{}]", names.join(",")));
                    }
                    enabled.insert(cat.clone(), json!(names));
                }
            }
            if has_withdraw {
                warnings.push("API key HAS Withdraw permission (risk-isolation violation)".into());
            }
            if read_only == 0 {
                warnings.push("API key is NOT read-only (can trade); paper runner uses GET only".into());
            }
            if ip_mode == "WILDCARD_ALL" {
                warnings.push("API key IP whitelist is wildcard (no IP binding)".into());
            }
            if !excess.is_empty() {
                warnings.push(format!("excess permission categories enabled: {}", excess.join("; ")));
            }
            report["api_info"] = json!({
                "read_only": read_only,
                "vip_level": r.get("vipLevel").cloned().unwrap_or(Value::Null),
                "mkt_maker_level": r.get("mktMakerLevel").cloned().unwrap_or(Value::Null),
                "uta": r.get("uta").cloned().unwrap_or(Value::Null),
                "ip_mode": ip_mode,
                "permissions": Value::Object(enabled),
                "has_withdraw_permission": has_withdraw,
                "excess_permissions": excess,
                "expired_at": r.get("expiredAt").cloned().unwrap_or(Value::Null),
            });
        }
        Err(e) => errors.push(format!("query-api: {e}")),
    }

    // 2. Wallet balance (unified).
    match api.get("/v5/account/wallet-balance", "accountType=UNIFIED").await {
        Ok(v) => {
            let acct = &v["result"]["list"][0];
            let total_equity = acct.get("totalEquity").and_then(pf).unwrap_or(0.0);
            let total_avail = acct.get("totalAvailableBalance").and_then(pf).unwrap_or(0.0);
            let usdt_wallet = acct
                .get("coin")
                .and_then(|c| c.as_array())
                .and_then(|a| a.iter().find(|c| c.get("coin").and_then(|n| n.as_str()) == Some("USDT")))
                .and_then(|c| c.get("walletBalance").and_then(pf))
                .unwrap_or(0.0);
            let excess_equity = (total_equity - capital).max(0.0);
            if excess_equity > 0.0 {
                warnings.push(format!(
                    "account equity ${total_equity:.2} exceeds the ${capital:.2} risk budget by ${excess_equity:.2}"
                ));
            }
            report["wallet"] = json!({
                "account_type": "UNIFIED",
                "total_equity_usd": total_equity,
                "total_available_balance_usd": total_avail,
                "usdt_wallet_balance": usdt_wallet,
                "allocated_capital_usd": capital,
                "unallocated_excess_equity_usd": excess_equity,
            });
        }
        Err(e) => errors.push(format!("wallet-balance: {e}")),
    }

    // 3. Fee rates.
    match api.get("/v5/account/fee-rate", "category=linear").await {
        Ok(v) => {
            let list = v["result"]["list"].as_array().cloned().unwrap_or_default();
            let mut zero_maker = 0usize;
            let mut per_symbol = serde_json::Map::new();
            for item in &list {
                let sym = item.get("symbol").and_then(|s| s.as_str()).unwrap_or("");
                let maker = item.get("makerFeeRate").and_then(pf);
                let taker = item.get("takerFeeRate").and_then(pf);
                if maker.map(|m| m <= 0.0).unwrap_or(false) {
                    zero_maker += 1;
                }
                if FEE_REPORT_SYMBOLS.contains(&sym) {
                    per_symbol.insert(
                        sym.to_string(),
                        json!({
                            "maker_fee_bps": maker.map(|m| m * 10_000.0),
                            "taker_fee_bps": taker.map(|t| t * 10_000.0),
                        }),
                    );
                }
            }
            report["fees"] = json!({
                "symbols_returned": list.len(),
                "zero_maker_fee_symbols": zero_maker,
                "selected_symbols": Value::Object(per_symbol),
            });
        }
        Err(e) => errors.push(format!("fee-rate: {e}")),
    }

    // 4. Open positions.
    match api.get("/v5/position/list", "category=linear&settleCoin=USDT&limit=200").await {
        Ok(v) => {
            let list = v["result"]["list"].as_array().cloned().unwrap_or_default();
            let open = list
                .iter()
                .filter(|p| p.get("size").and_then(pf).map(|s| s != 0.0).unwrap_or(false))
                .count();
            if open > 0 {
                warnings.push(format!("{open} open linear position(s) exist on the account"));
            }
            report["positions"] = json!({ "open_positions_count": open });
        }
        Err(e) => errors.push(format!("position-list: {e}")),
    }

    let has_withdraw = report["api_info"]["has_withdraw_permission"].as_bool().unwrap_or(false);
    let gates_ok = report["risk_gates"]["gates_monotonic"].as_bool().unwrap_or(false);
    let preflight_pass = errors.is_empty() && gates_ok && live_trading_disabled;
    report["risk_isolation_ok"] = json!(!has_withdraw);
    report["preflight_pass"] = json!(preflight_pass);
    report["warnings"] = json!(warnings);
    report["errors"] = json!(errors);
    write_report(&cli.out, &report)?;

    eprintln!(
        "[preflight] key={} live_trading_disabled={} preflight_pass={} risk_isolation_ok={} warnings={} errors={}",
        api.api_key_masked(),
        live_trading_disabled,
        preflight_pass,
        !has_withdraw,
        report["warnings"].as_array().map(|a| a.len()).unwrap_or(0),
        report["errors"].as_array().map(|a| a.len()).unwrap_or(0),
    );
    eprintln!("[preflight] wrote {}", cli.out.display());
    if !preflight_pass {
        std::process::exit(1);
    }
    Ok(())
}
