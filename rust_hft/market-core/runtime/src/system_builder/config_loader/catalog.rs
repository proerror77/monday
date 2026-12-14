//! Resolve instrument and venue metadata for v2 configuration.
use super::{LoaderError, RuntimeVenueOverlay, ValidationContext, VenueConfig, VenueType};
use crate::system_builder::VenueCapabilities;
use hft_core::VenueId;
use serde::Deserialize;
use shared_config as shared;
use shared_instrument::{InstrumentCatalog, InstrumentCatalogConfig, VenueMeta};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

pub(super) fn convert_venue_config(
    cfg: shared::VenueConfig,
    venue_overlay: RuntimeVenueOverlay,
    instrument_catalog: Option<&InstrumentCatalog>,
    venue_catalog: Option<&HashMap<VenueId, VenueMeta>>,
    auto_fill: bool,
    ctx: &mut ValidationContext,
) -> VenueConfig {
    let shared::VenueConfig {
        name,
        account_id,
        venue_type,
        mut symbol_catalog,
        capabilities: cfg_caps,
        inst_type,
        simulate_execution,
        execution_mode,
        data_config,
        execution_config,
    } = cfg;

    let mut venue_meta: Option<VenueMeta> = None;
    if let Some(cat) = instrument_catalog {
        match cat.venue(&venue_type) {
            Ok(meta) => venue_meta = Some(meta.clone()),
            Err(_) => ctx.warn(format!(
                "venue {:?} 未在 instrument catalog 中記錄，將沿用配置預設",
                venue_type
            )),
        }
    }

    if venue_meta.is_none() {
        if let Some(map) = venue_catalog {
            if let Some(meta) = map.get(&venue_type) {
                venue_meta = Some(meta.clone());
            } else {
                ctx.warn(format!(
                    "venue {:?} 未在 venue catalog 中記錄，維持基本配置",
                    venue_type
                ));
            }
        }
    }

    if symbol_catalog.is_empty() {
        if auto_fill {
            if let Some(cat) = instrument_catalog {
                let fallback = cat.instrument_ids_for_venue(&venue_type);
                if fallback.is_empty() {
                    ctx.warn(format!(
                        "symbol_catalog 缺失且 Instrument catalog 中沒有 {:?} 的商品，請補充",
                        venue_type
                    ));
                } else {
                    info!(
                        "symbol_catalog 未設定，從 Instrument catalog 為 {:?} 自動載入 {} 個商品",
                        venue_type,
                        fallback.len()
                    );
                    symbol_catalog = fallback;
                }
            } else {
                ctx.warn(format!(
                    "symbol_catalog 未設定，且缺少 Instrument catalog 以供推導: {:?}",
                    venue_type
                ));
            }
        } else {
            ctx.warn(format!(
                "symbol_catalog 未設定，且未啟用自動補齊 (HFT_AUTOFILL_SYMBOLS=1) - venue {:?}",
                venue_type
            ));
        }
    }

    if let Some(cat) = instrument_catalog {
        for instrument_id in &symbol_catalog {
            if cat.instrument(instrument_id).is_err() {
                ctx.warn(format!(
                    "instrument {} 未在 instrument catalog 中定義",
                    instrument_id.0
                ));
            }
        }
    }

    let capabilities = venue_meta
        .as_ref()
        .map(|meta| &meta.capabilities)
        .cloned()
        .unwrap_or_default();

    let combined_caps = VenueCapabilities {
        supports_incremental_book: cfg_caps.supports_incremental_book
            || capabilities.supports_incremental_book,
        supports_private_ws: cfg_caps.supports_private_ws || capabilities.supports_private_ws,
        allows_post_only: cfg_caps.allows_post_only || capabilities.allows_post_only,
        max_subscriptions: cfg_caps
            .max_subscriptions
            .or(capabilities.max_subscriptions),
        ws_order_placement: venue_overlay
            .capabilities
            .ws_order_placement
            .unwrap_or(cfg_caps.supports_private_ws || capabilities.supports_private_ws),
        snapshot_crc: venue_overlay
            .capabilities
            .snapshot_crc
            .unwrap_or(cfg_caps.snapshot_crc || capabilities.snapshot_crc),
        all_in_one_topics: venue_overlay.capabilities.all_in_one_topics.unwrap_or(
            cfg_caps.supports_incremental_book || capabilities.supports_incremental_book,
        ),
        private_ws_heartbeat: venue_overlay
            .capabilities
            .private_ws_heartbeat
            .unwrap_or(cfg_caps.private_ws_heartbeat || capabilities.private_ws_heartbeat),
        use_incremental_books: venue_overlay.capabilities.use_incremental_books.unwrap_or(
            cfg_caps.supports_incremental_book || capabilities.supports_incremental_book,
        ),
        dynamic_subscriptions: cfg_caps.dynamic_subscriptions || capabilities.dynamic_subscriptions,
    };

    VenueConfig {
        name,
        account_id,
        venue_type: map_venue_type(venue_type),
        ws_public: venue_overlay.ws_public.or_else(|| {
            venue_meta
                .as_ref()
                .and_then(|meta| meta.ws_public_endpoint.clone())
        }),
        ws_private: venue_overlay.ws_private.or_else(|| {
            venue_meta
                .as_ref()
                .and_then(|meta| meta.ws_private_endpoint.clone())
        }),
        rest: venue_overlay.rest.or_else(|| {
            venue_meta
                .as_ref()
                .and_then(|meta| meta.rest_endpoint.clone())
        }),
        api_key: venue_overlay.api_key,
        secret: venue_overlay.secret,
        passphrase: venue_overlay.passphrase,
        secret_ref_api_key: venue_overlay.secret_ref_api_key,
        secret_ref_secret: venue_overlay.secret_ref_secret,
        secret_ref_passphrase: venue_overlay.secret_ref_passphrase,
        execution_mode,
        capabilities: combined_caps,
        inst_type,
        simulate_execution,
        symbol_catalog,
        data_config,
        execution_config,
    }
}

fn map_venue_type(venue_id: VenueId) -> VenueType {
    match venue_id {
        VenueId::BINANCE => VenueType::Binance,
        VenueId::BINANCE_PREDICTION => VenueType::BinancePrediction,
        VenueId::BITGET => VenueType::Bitget,
        VenueId::BYBIT => VenueType::Bybit,
        VenueId::HYPERLIQUID => VenueType::Hyperliquid,
        VenueId::LIGHTER => VenueType::Lighter,
        VenueId::BACKPACK => VenueType::Backpack,
        VenueId::POLYMARKET => VenueType::Polymarket,
        VenueId::MOCK => VenueType::Mock,
        _ => VenueType::Mock,
    }
}

pub(super) fn load_instrument_catalog(
    explicit_path: Option<&std::ffi::OsStr>,
) -> Result<Option<InstrumentCatalog>, LoaderError> {
    if let Some(path) = explicit_path {
        if path.to_str().is_some_and(|value| value.trim().is_empty()) {
            return Ok(None);
        }
        return read_instrument_catalog(Path::new(path)).map(Some);
    }

    Ok(
        read_instrument_catalog(Path::new("config/instruments.yaml"))
            .inspect_err(|err| warn!("{err}"))
            .ok(),
    )
}

fn read_instrument_catalog(path: &Path) -> Result<InstrumentCatalog, LoaderError> {
    let content = std::fs::read_to_string(path).map_err(|source| LoaderError::ReadCatalog {
        path: path.to_owned(),
        source,
    })?;
    let config = serde_yaml::from_str::<InstrumentCatalogConfig>(&content).map_err(|source| {
        LoaderError::ParseCatalog {
            path: path.to_owned(),
            source,
        }
    })?;
    Ok(InstrumentCatalog::new(config))
}

pub(super) fn load_venue_catalog() -> Option<HashMap<VenueId, VenueMeta>> {
    #[derive(Debug, Deserialize)]
    struct VenueCatalogConfig {
        #[serde(default)]
        venues: Vec<VenueMeta>,
    }

    let path: PathBuf = std::env::var("HFT_VENUE_CATALOG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("config/venues.yaml"));

    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            warn!("無法讀取 venue catalog {:?}: {}", path, err);
            return None;
        }
    };

    match serde_yaml::from_str::<VenueCatalogConfig>(&content) {
        Ok(cfg) => {
            let map = cfg
                .venues
                .into_iter()
                .map(|meta| (meta.venue_id, meta))
                .collect();
            Some(map)
        }
        Err(err) => {
            warn!("venue catalog 解析失敗 {:?}: {}", path, err);
            None
        }
    }
}
