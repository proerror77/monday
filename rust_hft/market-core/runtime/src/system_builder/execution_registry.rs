#[cfg(feature = "adapter-binance-execution")]
use super::binance_execution_market;
#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution",
    feature = "adapter-bybit-execution"
))]
use super::execution_config_value;
#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution"
))]
use super::{binance_data_market, BinanceMarketIdentity};
use super::{SystemBuilder, VenueConfig, VenueType};
use tracing::{info, warn};

#[cfg(feature = "adapter-binance-execution")]
const BINANCE_USDM_REST_LIVE: &str = "https://fapi.binance.com";
#[cfg(feature = "adapter-binance-execution")]
const BINANCE_USDM_WS_LIVE: &str = "wss://fstream.binance.com/private/ws";
#[cfg(feature = "adapter-binance-execution")]
const BINANCE_USDM_REST_TESTNET: &str = "https://demo-fapi.binance.com";
#[cfg(feature = "adapter-binance-execution")]
const BINANCE_USDM_WS_TESTNET: &str = "wss://demo-fstream.binance.com/private/ws";

#[cfg(feature = "adapter-binance-execution")]
fn is_known_binance_spot_rest_endpoint(url: &str) -> bool {
    matches!(
        url.trim_end_matches('/'),
        "https://api.binance.com"
            | "https://api1.binance.com"
            | "https://api2.binance.com"
            | "https://api3.binance.com"
            | "https://api4.binance.com"
            | "https://data-api.binance.vision"
    )
}

#[cfg(feature = "adapter-binance-execution")]
fn is_known_binance_spot_ws_endpoint(url: &str) -> bool {
    matches!(
        url.trim_end_matches('/'),
        "wss://data-stream.binance.vision/ws"
            | "wss://stream.binance.com:9443/ws"
            | "wss://stream.binance.com:9443/stream"
            | "wss://stream.binance.com/ws"
            | "wss://stream.binance.com"
    )
}

#[cfg(feature = "adapter-binance-execution")]
fn is_binance_usdm_live_rest_endpoint(url: &str) -> bool {
    url.trim_end_matches('/') == BINANCE_USDM_REST_LIVE
}

#[cfg(feature = "adapter-binance-execution")]
fn is_binance_usdm_testnet_rest_endpoint(url: &str) -> bool {
    url.trim_end_matches('/') == BINANCE_USDM_REST_TESTNET
}

#[cfg(feature = "adapter-binance-execution")]
fn is_binance_usdm_live_ws_endpoint(url: &str) -> bool {
    url.trim_end_matches('/') == BINANCE_USDM_WS_LIVE
}

#[cfg(feature = "adapter-binance-execution")]
fn is_binance_usdm_testnet_ws_endpoint(url: &str) -> bool {
    url.trim_end_matches('/') == BINANCE_USDM_WS_TESTNET
}

#[cfg(feature = "adapter-binance-execution")]
fn configured_binance_usdm_endpoint(
    configured: Option<&str>,
    testnet: bool,
    rest: bool,
) -> Result<String, String> {
    let configured = configured.map(str::trim).filter(|value| !value.is_empty());
    if rest {
        if testnet {
            if configured.is_none() || configured.is_some_and(is_known_binance_spot_rest_endpoint) {
                return Ok(BINANCE_USDM_REST_TESTNET.to_string());
            }
            if configured.is_some_and(is_binance_usdm_live_rest_endpoint) {
                return Err(format!(
                    "Binance USD-M Testnet cannot use the production REST endpoint {BINANCE_USDM_REST_LIVE}"
                ));
            }
            if configured.is_some_and(is_binance_usdm_testnet_rest_endpoint) {
                return Ok(BINANCE_USDM_REST_TESTNET.to_string());
            }
            if let Some(value) = configured {
                return Ok(value.to_string());
            }
        } else {
            if configured.is_none()
                || configured.is_some_and(is_known_binance_spot_rest_endpoint)
                || configured.is_some_and(is_binance_usdm_live_rest_endpoint)
            {
                return Ok(BINANCE_USDM_REST_LIVE.to_string());
            }
            if configured.is_some_and(is_binance_usdm_testnet_rest_endpoint) {
                return Err(format!(
                    "Binance USD-M Live cannot use the Testnet REST endpoint {BINANCE_USDM_REST_TESTNET}"
                ));
            }
            if let Some(value) = configured {
                return Ok(value.to_string());
            }
        }
    } else if testnet {
        if configured.is_none() || configured.is_some_and(is_known_binance_spot_ws_endpoint) {
            return Ok(BINANCE_USDM_WS_TESTNET.to_string());
        }
        if configured.is_some_and(is_binance_usdm_live_ws_endpoint) {
            return Err(format!(
                "Binance USD-M Testnet cannot use the production private stream endpoint {BINANCE_USDM_WS_LIVE}"
            ));
        }
        if configured.is_some_and(is_binance_usdm_testnet_ws_endpoint) {
            return Ok(BINANCE_USDM_WS_TESTNET.to_string());
        }
        if let Some(value) = configured {
            return Ok(value.to_string());
        }
    } else {
        if configured.is_none()
            || configured.is_some_and(is_known_binance_spot_ws_endpoint)
            || configured.is_some_and(is_binance_usdm_live_ws_endpoint)
        {
            return Ok(BINANCE_USDM_WS_LIVE.to_string());
        }
        if configured.is_some_and(is_binance_usdm_testnet_ws_endpoint) {
            return Err(format!(
                "Binance USD-M Live cannot use the Testnet private stream endpoint {BINANCE_USDM_WS_TESTNET}"
            ));
        }
        if let Some(value) = configured {
            return Ok(value.to_string());
        }
    }
    unreachable!("configured Binance USD-M endpoint branch must return")
}

#[cfg(feature = "adapter-binance-execution")]
fn parse_binance_ws_order_ed25519_signer(
    venue: &VenueConfig,
) -> Result<Option<integration::signing::BinanceEd25519Signer>, String> {
    let Some(auth) = execution_config_value(venue.execution_config.as_ref(), "ws_order_auth")
    else {
        return Ok(None);
    };
    match auth.trim().to_ascii_lowercase().as_str() {
        "" | "hmac" => Ok(None),
        "ed25519" => {
            let api_key = venue
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Binance execution_config.ws_order_auth=ed25519 requires venue api_key"
                        .to_string()
                })?;
            let secret = venue
                .secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Binance execution_config.ws_order_auth=ed25519 requires Ed25519 private key in venue secret"
                        .to_string()
                })?;
            integration::signing::BinanceEd25519Signer::from_private_key_str(
                api_key.to_string(),
                secret,
            )
            .map(Some)
            .map_err(|error| error.to_string())
        }
        other => Err(format!(
            "unsupported Binance execution_config.ws_order_auth '{other}'; expected hmac or ed25519"
        )),
    }
}

#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution"
))]
fn validate_binance_usdm_execution_config(
    execution_config: Option<&serde_yaml::Value>,
) -> Result<(), String> {
    let one_way = ["one_way", "one-way", "oneway", "both", "single"];
    if let Some(account_mode) = execution_config_value(execution_config, "account_mode") {
        if !one_way
            .iter()
            .any(|allowed| account_mode.trim().eq_ignore_ascii_case(allowed))
        {
            return Err(format!(
                "unsupported Binance USD-M account_mode '{account_mode}'; only one-way/BOTH is supported"
            ));
        }
    }
    if let Some(position_mode) = execution_config_value(execution_config, "position_mode") {
        if !one_way
            .iter()
            .any(|allowed| position_mode.trim().eq_ignore_ascii_case(allowed))
        {
            return Err(format!(
                "unsupported Binance USD-M position_mode '{position_mode}'; only one-way/BOTH is supported"
            ));
        }
    }
    if let Some(order_mode) = execution_config_value(execution_config, "order_mode") {
        if !order_mode.trim().eq_ignore_ascii_case("standard") {
            return Err(format!(
                "unsupported Binance USD-M order_mode '{order_mode}'; only standard MARKET/LIMIT orders are supported"
            ));
        }
    }
    if let Some(account_type) = execution_config_value(execution_config, "account_type") {
        let accepted = [
            "usdm",
            "usd-m",
            "usdⓈ-m",
            "usdt_futures",
            "usdt-futures",
            "usdm_futures",
        ];
        if !accepted
            .iter()
            .any(|allowed| account_type.trim().eq_ignore_ascii_case(allowed))
        {
            return Err(format!(
                "unsupported Binance USD-M account_type '{account_type}'"
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "adapter-bybit-execution")]
fn parse_bybit_mutation_verification_mode(
    venue: &VenueConfig,
) -> Result<adapter_bybit_execution::BybitMutationVerificationMode, String> {
    use adapter_bybit_execution::BybitMutationVerificationMode;

    let Some(mode) =
        execution_config_value(venue.execution_config.as_ref(), "mutation_verification")
    else {
        return Ok(BybitMutationVerificationMode::StrictRestReadback);
    };
    match mode.trim().to_ascii_lowercase().as_str() {
        "" | "strict" | "strict_rest_readback" => {
            Ok(BybitMutationVerificationMode::StrictRestReadback)
        }
        "private_stream" | "authoritative_private_stream" => {
            Ok(BybitMutationVerificationMode::AuthoritativePrivateStream)
        }
        other => Err(format!(
            "unsupported Bybit execution_config.mutation_verification '{other}'; expected strict_rest_readback or private_stream"
        )),
    }
}

impl SystemBuilder {
    pub(crate) fn register_execution_clients_from_config(mut self) -> Self {
        let venues = self.config.venues.clone();
        for venue in venues {
            self = self.register_execution_clients_for_venue(&venue);
        }
        self
    }

    fn register_execution_clients_for_venue(self, venue: &VenueConfig) -> Self {
        match venue.venue_type {
            VenueType::Bitget => self.register_bitget_adapters(venue),
            VenueType::Binance => self.register_binance_adapters(venue),
            VenueType::BinancePrediction => self.register_binance_prediction_adapters(venue),
            VenueType::Bybit => self.register_bybit_adapters(venue),
            VenueType::Hyperliquid | VenueType::Lighter | VenueType::Backpack => {
                warn!(
                    "已退役的 runtime venue 不註冊執行客戶端: {:?}",
                    venue.venue_type
                );
                self
            }
            VenueType::Polymarket => self.register_polymarket_adapters(venue),
            VenueType::Mock => {
                if venue.simulate_execution {
                    info!("Mock: 使用模擬執行客戶端 (SimulatedExecutionClient)");
                    self.register_simulated_execution_client(hft_core::VenueId::MOCK)
                } else {
                    info!("Mock 適配器不註冊執行客戶端（僅行情）");
                    self
                }
            }
        }
    }
}

impl SystemBuilder {
    #[cfg(feature = "adapter-polymarket-execution")]
    pub(crate) fn register_polymarket_adapters(mut self, venue: &VenueConfig) -> Self {
        use adapter_polymarket_execution::{
            PolymarketExecutionClient, PolymarketExecutionConfig, WalletSignatureType,
        };
        use secrecy::SecretString;
        use std::str::FromStr;

        if venue.simulate_execution {
            info!(
                "Polymarket simulate_execution is enabled; registering Monday simulated execution"
            );
            return self.register_simulated_execution_client(hft_core::VenueId::POLYMARKET);
        }
        if !venue
            .execution_mode
            .as_deref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("live"))
        {
            info!("Polymarket live execution is disabled; registering Monday simulated execution");
            return self.register_simulated_execution_client(hft_core::VenueId::POLYMARKET);
        }

        let settings = match venue.execution_config.clone() {
            Some(value) => {
                match serde_yaml::from_value::<PolymarketRuntimeExecutionConfig>(value) {
                    Ok(settings) => settings,
                    Err(error) => {
                        warn!(%error, "Polymarket execution_config is invalid; signature_type must be explicit");
                        return self;
                    }
                }
            }
            None => {
                warn!("Polymarket Live execution requires execution_config.signature_type");
                return self;
            }
        };
        let signature_type = match WalletSignatureType::from_str(&settings.signature_type) {
            Ok(value) => value,
            Err(error) => {
                warn!(%error, "Polymarket execution signature_type is invalid");
                return self;
            }
        };
        let config = PolymarketExecutionConfig {
            host: venue
                .rest
                .clone()
                .unwrap_or_else(|| "https://clob.polymarket.com".to_string()),
            ws_url: venue
                .ws_private
                .clone()
                .or_else(|| venue.ws_public.clone())
                .unwrap_or_else(|| "wss://ws-subscriptions-clob.polymarket.com".to_string()),
            data_api_host: settings.data_api_host,
            private_key: venue
                .secret
                .clone()
                .filter(|value| !value.trim().is_empty() && !value.contains("${"))
                .map(|value| SecretString::new(value.into())),
            funder: settings.funder,
            signature_type,
            use_server_time: settings.use_server_time,
            minimum_collateral: settings.minimum_collateral,
        };
        match PolymarketExecutionClient::new(config) {
            Ok(client) => {
                let account = venue
                    .account_id
                    .as_ref()
                    .map(|value| hft_core::AccountId(value.clone()));
                self = self.register_execution_client_with_key(
                    client,
                    hft_core::VenueId::POLYMARKET,
                    account,
                );
                info!("registered Monday-native Polymarket live execution client");
            }
            Err(error) => warn!(%error, "Polymarket live execution is not configured"),
        }
        self
    }

    #[cfg(not(feature = "adapter-polymarket-execution"))]
    pub(crate) fn register_polymarket_adapters(self, venue: &VenueConfig) -> Self {
        if venue
            .execution_mode
            .as_deref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("live"))
        {
            warn!("Polymarket live execution adapter is not enabled");
            self
        } else {
            self.register_simulated_execution_client(hft_core::VenueId::POLYMARKET)
        }
    }

    #[cfg(feature = "adapter-binance-prediction-execution")]
    pub(crate) fn register_binance_prediction_adapters(mut self, venue: &VenueConfig) -> Self {
        use adapter_binance_prediction_execution as prediction;

        let settings = venue.execution_config.clone().and_then(|value| {
            serde_yaml::from_value::<prediction::BinancePredictionVenueConfig>(value).ok()
        });
        let Some(settings) = settings else {
            warn!("Binance Prediction requires execution_config with wallet and funding settings");
            return self;
        };
        let mode = match venue.execution_mode.as_deref().unwrap_or("Paper") {
            "Live" => prediction::ExecutionMode::Live,
            "Testnet" => prediction::ExecutionMode::Testnet,
            _ => prediction::ExecutionMode::Paper,
        };
        let config = prediction::BinancePredictionExecutionConfig {
            api_key: venue.api_key.clone().unwrap_or_default(),
            api_secret: venue.secret.clone().unwrap_or_default(),
            wallet_address: settings.wallet_address,
            wallet_id: settings.wallet_id,
            rest_base_url: venue
                .rest
                .clone()
                .unwrap_or_else(|| "https://api.binance.com".to_string()),
            timeout_ms: settings.timeout_ms,
            mode,
            account_type: settings.account_type,
            funding_source: settings.funding_source,
        };
        match prediction::BinancePredictionExecutionClient::new(config) {
            Ok(client) => {
                let account = venue
                    .account_id
                    .as_ref()
                    .map(|value| hft_core::AccountId(value.clone()));
                self = self.register_execution_client_with_key(
                    client,
                    hft_core::VenueId::BINANCE_PREDICTION,
                    account,
                );
            }
            Err(error) => warn!(%error, "failed to configure Binance Prediction execution"),
        }
        self
    }

    #[cfg(not(feature = "adapter-binance-prediction-execution"))]
    pub(crate) fn register_binance_prediction_adapters(self, _venue: &VenueConfig) -> Self {
        warn!("Binance Prediction execution adapter is not enabled");
        self
    }

    #[cfg(feature = "adapter-bitget-execution")]
    pub(crate) fn register_bitget_adapters(mut self, venue: &VenueConfig) -> Self {
        info!("註冊 Bitget 適配器");
        #[cfg(feature = "adapter-bitget-execution")]
        {
            use adapter_bitget_execution as bitget_exec;
            let execution_mode = match venue.execution_mode.as_deref().unwrap_or("Paper") {
                "Live" => bitget_exec::ExecutionMode::Live,
                _ => bitget_exec::ExecutionMode::Paper,
            };

            let credentials = integration::signing::BitgetCredentials::new(
                venue.api_key.clone().unwrap_or_default(),
                venue.secret.clone().unwrap_or_default(),
                venue.passphrase.clone().unwrap_or_default(),
            );

            let cfg = bitget_exec::BitgetExecutionConfig {
                credentials,
                mode: execution_mode,
                rest_base_url: venue
                    .rest
                    .clone()
                    .unwrap_or_else(|| "https://api.bitget.com".to_string()),
                ws_private_url: venue
                    .ws_private
                    .clone()
                    .unwrap_or_else(|| "wss://ws.bitget.com/v2/ws/private".to_string()),
                timeout_ms: 5000,
            };

            match bitget_exec::BitgetExecutionClient::new(cfg) {
                Ok(client) => {
                    let account = venue
                        .account_id
                        .as_ref()
                        .map(|s| hft_core::AccountId(s.clone()));
                    self = self.register_execution_client_with_key(
                        client,
                        hft_core::VenueId::BITGET,
                        account,
                    );
                }
                Err(e) => warn!("無法創建 Bitget 執行客戶端: {}", e),
            }
        }
        self
    }

    #[cfg(not(feature = "adapter-bitget-execution"))]
    pub(crate) fn register_bitget_adapters(self, _venue: &VenueConfig) -> Self {
        warn!("Bitget 適配器未啟用 (缺少 feature flag)");
        self
    }

    #[cfg(any(
        feature = "adapter-binance-data",
        feature = "adapter-binance-execution"
    ))]
    pub(crate) fn register_binance_adapters(self, venue: &VenueConfig) -> Self {
        info!("註冊 Binance 適配器");
        if let Err(error) = super::validate_binance_market_config(venue) {
            warn!(%error, "Binance market identity is invalid; adapters not registered");
            return self;
        }
        if venue.simulate_execution {
            let market = match binance_data_market(venue) {
                Ok(market) => market,
                Err(error) => {
                    warn!(%error, "Binance market identity is unsupported; simulated execution client not registered");
                    return self;
                }
            };
            if market == BinanceMarketIdentity::Usdm {
                if let Err(error) =
                    validate_binance_usdm_execution_config(venue.execution_config.as_ref())
                {
                    warn!(%error, "Binance USD-M execution_config is unsupported; simulated execution client not registered");
                    return self;
                }
            }
            let simulated_venue = if market == BinanceMarketIdentity::Usdm {
                hft_core::VenueId::BINANCE_FUTURES
            } else {
                hft_core::VenueId::BINANCE
            };
            let account = venue
                .account_id
                .as_ref()
                .map(|s| hft_core::AccountId(s.clone()));
            match parse_trade_through_paper_config(venue.execution_config.as_ref()) {
                Ok(Some(cfg)) => {
                    info!(
                        venue = %simulated_venue,
                        fill_delay_ms = cfg.fill_delay_ms,
                        cancel_delay_ms = cfg.cancel_delay_ms,
                        "Binance simulate_execution enabled with TradeThroughPaperConfig"
                    );
                    return self.register_simulated_trade_through_execution_client(
                        simulated_venue,
                        cfg,
                        account,
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(
                        venue = %simulated_venue,
                        %error,
                        "invalid Binance trade_through execution_config; fail-closed execution client not registered"
                    );
                    return self;
                }
            }
            let client = super::simulated_execution::SimulatedExecutionClient::new(simulated_venue)
                .with_telemetry(std::sync::Arc::clone(&self.selectivity_telemetry));
            let mut this = self;
            this.simulated_market_bindings.push(client.market_binding());
            this.simulated_execution_telemetries
                .push(client.telemetry());
            return this.register_execution_client_with_key(client, simulated_venue, account);
        }
        #[cfg(feature = "adapter-binance-execution")]
        {
            use adapter_binance_execution as binance_exec;
            let market = match binance_execution_market(venue.execution_config.as_ref()) {
                Ok(market) => market,
                Err(error) => {
                    warn!(%error, "Binance execution_config market identity is unsupported; execution client not registered");
                    return self;
                }
            };
            let exec_mode = match venue.execution_mode.as_deref().unwrap_or("Paper") {
                "Live" => binance_exec::ExecutionMode::Live,
                "Testnet" => binance_exec::ExecutionMode::Testnet,
                _ => binance_exec::ExecutionMode::Paper,
            };
            let ed25519_signer = match parse_binance_ws_order_ed25519_signer(venue) {
                Ok(signer) => signer,
                Err(error) => {
                    warn!(%error, "Binance execution_config.ws_order_auth is invalid; execution client not registered");
                    return self;
                }
            };
            if market == BinanceMarketIdentity::Usdm {
                if let Err(error) =
                    validate_binance_usdm_execution_config(venue.execution_config.as_ref())
                {
                    warn!(%error, "Binance USD-M execution_config is unsupported; execution client not registered");
                    return self;
                }
                let testnet = exec_mode == binance_exec::ExecutionMode::Testnet;
                let rest_base_url = match configured_binance_usdm_endpoint(
                    venue.rest.as_deref(),
                    testnet,
                    true,
                ) {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        warn!(%error, "Binance USD-M REST endpoint is incompatible with execution mode; execution client not registered");
                        return self;
                    }
                };
                let ws_base_url = match configured_binance_usdm_endpoint(
                    venue.ws_private.as_deref(),
                    testnet,
                    false,
                ) {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        warn!(%error, "Binance USD-M private stream endpoint is incompatible with execution mode; execution client not registered");
                        return self;
                    }
                };
                let cfg = binance_exec::BinanceUsdMExecutionConfig {
                    credentials: integration::signing::BinanceCredentials::new(
                        venue.api_key.clone().unwrap_or_default(),
                        venue.secret.clone().unwrap_or_default(),
                    ),
                    rest_base_url,
                    ws_base_url,
                    timeout_ms: 5000,
                    mode: exec_mode,
                    account_capability: hft_core::AccountCapability::default(),
                };
                let mut execution_client = binance_exec::BinanceUsdMExecutionClient::new(cfg);
                if let Some(signer) = ed25519_signer {
                    execution_client = execution_client.with_ed25519_session_auth(signer);
                }
                let account = venue
                    .account_id
                    .as_ref()
                    .map(|s| hft_core::AccountId(s.clone()));
                return self
                    .register_binance_usdm_execution_client_with_key(execution_client, account);
            }
            let cfg = binance_exec::BinanceExecutionConfig {
                credentials: integration::signing::BinanceCredentials::new(
                    venue.api_key.clone().unwrap_or_default(),
                    venue.secret.clone().unwrap_or_default(),
                ),
                rest_base_url: venue
                    .rest
                    .clone()
                    .unwrap_or_else(|| "https://api.binance.com".to_string()),
                ws_base_url: venue
                    .ws_private
                    .clone()
                    .unwrap_or_else(|| "wss://stream.binance.com:9443/ws".to_string()),
                timeout_ms: 5000,
                mode: exec_mode,
                account_capability: hft_core::AccountCapability::default(),
            };
            let mut execution_client = binance_exec::BinanceExecutionClient::new(cfg);
            if let Some(signer) = ed25519_signer {
                execution_client = execution_client.with_ed25519_session_auth(signer);
            }
            let account = venue
                .account_id
                .as_ref()
                .map(|s| hft_core::AccountId(s.clone()));
            self.register_execution_client_with_key(
                execution_client,
                hft_core::VenueId::BINANCE,
                account,
            )
        }
        #[cfg(not(feature = "adapter-binance-execution"))]
        {
            self
        }
    }

    #[cfg(not(any(
        feature = "adapter-binance-data",
        feature = "adapter-binance-execution"
    )))]
    pub(crate) fn register_binance_adapters(self, _venue: &VenueConfig) -> Self {
        warn!("Binance 適配器未啟用 (缺少 feature flag)");
        self
    }

    pub(crate) fn register_bybit_adapters(mut self, venue: &VenueConfig) -> Self {
        let is_linear = match super::bybit_is_linear(venue) {
            Ok(linear) => linear,
            Err(error) => {
                warn!(venue = %venue.name, %error, "invalid Bybit market identity; skipping execution client");
                return self;
            }
        };
        let target_venue = if is_linear {
            hft_core::VenueId::BYBIT_LINEAR
        } else {
            hft_core::VenueId::BYBIT
        };
        let account = venue
            .account_id
            .as_ref()
            .map(|s| hft_core::AccountId(s.clone()));

        if venue.simulate_execution {
            match parse_trade_through_paper_config(venue.execution_config.as_ref()) {
                Ok(Some(cfg)) => {
                    info!(
                        venue = %target_venue,
                        fill_delay_ms = cfg.fill_delay_ms,
                        cancel_delay_ms = cfg.cancel_delay_ms,
                        "Bybit simulate_execution enabled with TradeThroughPaperConfig"
                    );
                    return self.register_simulated_trade_through_execution_client(
                        target_venue,
                        cfg,
                        account,
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(
                        venue = %target_venue,
                        %error,
                        "invalid Bybit trade_through execution_config; fail-closed execution client not registered"
                    );
                    return self;
                }
            }
            info!(
                venue = %target_venue,
                "Bybit simulate_execution enabled; registering SimulatedExecutionClient"
            );
            let client = super::simulated_execution::SimulatedExecutionClient::new(target_venue)
                .with_telemetry(std::sync::Arc::clone(&self.selectivity_telemetry));
            self.simulated_market_bindings.push(client.market_binding());
            self.simulated_execution_telemetries
                .push(client.telemetry());
            return self.register_execution_client_with_key(client, target_venue, account);
        }

        if is_linear {
            warn!(
                venue = %venue.name,
                "live Bybit Linear execution is disabled in PR 2; set simulate_execution=true for Paper/Shadow"
            );
            return self;
        }

        #[cfg(feature = "adapter-bybit-execution")]
        {
            use adapter_bybit_execution as bybit_exec;
            let verification_mode = match parse_bybit_mutation_verification_mode(venue) {
                Ok(mode) => mode,
                Err(error) => {
                    warn!(
                        venue = %venue.name,
                        %error,
                        "invalid Bybit mutation_verification execution_config; fail-closed execution client not registered"
                    );
                    return self;
                }
            };
            let exec_mode = match venue.execution_mode.as_deref().unwrap_or("Paper") {
                "Live" => bybit_exec::ExecutionMode::Live,
                "Testnet" => bybit_exec::ExecutionMode::Testnet,
                _ => bybit_exec::ExecutionMode::Paper,
            };
            let cfg = bybit_exec::BybitExecutionConfig {
                credentials: integration::signing::BybitCredentials::new(
                    venue.api_key.clone().unwrap_or_default(),
                    venue.secret.clone().unwrap_or_default(),
                ),
                mode: exec_mode,
                rest_base_url: venue
                    .rest
                    .clone()
                    .unwrap_or_else(|| "https://api.bybit.com".to_string()),
                ws_private_url: venue
                    .ws_private
                    .clone()
                    .unwrap_or_else(|| "wss://stream.bybit.com/v5/private".to_string()),
                timeout_ms: 5000,
            };
            match bybit_exec::BybitExecutionClient::new(cfg) {
                Ok(client) => {
                    let client = client.with_mutation_verification_mode(verification_mode);
                    self = self.register_execution_client_with_key(
                        client,
                        hft_core::VenueId::BYBIT,
                        account,
                    );
                }
                Err(e) => warn!("無法創建 Bybit 執行客戶端: {}", e),
            }
        }
        #[cfg(not(feature = "adapter-bybit-execution"))]
        {
            warn!("Bybit 適配器未啟用 (缺少 feature flag)");
        }
        self
    }
}

pub(super) fn parse_trade_through_paper_config(
    execution_config: Option<&serde_yaml::Value>,
) -> hft_core::HftResult<Option<super::TradeThroughPaperConfig>> {
    let Some(mapping) = execution_config.and_then(serde_yaml::Value::as_mapping) else {
        return Ok(None);
    };
    if let Some(sub) = mapping.get(serde_yaml::Value::String("trade_through".into())) {
        let cfg = serde_yaml::from_value::<super::TradeThroughPaperConfig>(sub.clone()).map_err(
            |err| hft_core::HftError::Config(format!("invalid trade_through YAML config: {err}")),
        )?;
        cfg.validate()?;
        return Ok(Some(cfg));
    }
    let Some(mode) = mapping
        .get(serde_yaml::Value::String("simulation_mode".into()))
        .and_then(serde_yaml::Value::as_str)
    else {
        return Ok(None);
    };
    if mode.eq_ignore_ascii_case("trade_through") {
        let cfg = super::TradeThroughPaperConfig::default();
        cfg.validate()?;
        Ok(Some(cfg))
    } else {
        Ok(None)
    }
}

#[cfg(feature = "adapter-polymarket-execution")]
#[derive(Debug, serde::Deserialize)]
struct PolymarketRuntimeExecutionConfig {
    #[serde(default = "default_polymarket_data_api_host")]
    data_api_host: String,
    #[serde(default)]
    funder: Option<String>,
    signature_type: String,
    #[serde(default = "default_true")]
    use_server_time: bool,
    #[serde(default)]
    minimum_collateral: rust_decimal::Decimal,
}

#[cfg(feature = "adapter-polymarket-execution")]
fn default_polymarket_data_api_host() -> String {
    "https://data-api.polymarket.com".to_string()
}

#[cfg(feature = "adapter-polymarket-execution")]
const fn default_true() -> bool {
    true
}

#[cfg(test)]
#[allow(unused_imports)]
mod tests {
    use super::super::{SystemConfig, VenueCapabilities};
    use super::*;
    use shared_instrument::InstrumentId;

    #[cfg(feature = "adapter-binance-execution")]
    #[test]
    fn binance_usdm_endpoint_selection_is_mode_bound_and_catalog_aware() {
        assert_eq!(
            configured_binance_usdm_endpoint(None, true, true).unwrap(),
            BINANCE_USDM_REST_TESTNET
        );
        assert_eq!(
            configured_binance_usdm_endpoint(Some("https://api.binance.com"), true, true).unwrap(),
            BINANCE_USDM_REST_TESTNET
        );
        assert!(
            configured_binance_usdm_endpoint(Some(BINANCE_USDM_REST_LIVE), true, true).is_err()
        );
        assert_eq!(
            configured_binance_usdm_endpoint(
                Some("wss://stream.binance.com:9443/stream"),
                true,
                false
            )
            .unwrap(),
            BINANCE_USDM_WS_TESTNET
        );
        assert_eq!(
            configured_binance_usdm_endpoint(None, false, false).unwrap(),
            BINANCE_USDM_WS_LIVE
        );
        assert!(
            configured_binance_usdm_endpoint(Some(BINANCE_USDM_WS_TESTNET), false, false).is_err()
        );
        assert_eq!(
            configured_binance_usdm_endpoint(Some("http://127.0.0.1:18080"), true, true).unwrap(),
            "http://127.0.0.1:18080"
        );
    }

    #[cfg(feature = "adapter-binance-execution")]
    #[test]
    fn binance_usdm_routes_to_the_dedicated_futures_execution_client() {
        let venue = VenueConfig {
            name: "binance-usdm".to_string(),
            account_id: Some("usdm-main".to_string()),
            venue_type: VenueType::Binance,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("usdm".to_string()),
            simulate_execution: false,
            symbol_catalog: vec![InstrumentId::new("BTCUSDT@BINANCE")],
            data_config: None,
            execution_config: Some(serde_yaml::from_str("market: usdm").unwrap()),
        };
        let mut config = SystemConfig::default();
        config.venues.push(venue);

        let builder = SystemBuilder::new(config).register_execution_clients_from_config();

        assert_eq!(builder.execution_clients.len(), 1);
        assert_eq!(
            builder.execution_client_venues,
            vec![hft_core::VenueId::BINANCE_FUTURES]
        );
        assert_eq!(builder.execution_client_is_binance_usdm, vec![true]);
    }

    #[cfg(feature = "adapter-binance-execution")]
    #[test]
    fn binance_without_explicit_usdm_execution_config_keeps_spot_routing() {
        let venue = VenueConfig {
            name: "binance-spot".to_string(),
            account_id: None,
            venue_type: VenueType::Binance,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("usdm".to_string()),
            simulate_execution: false,
            symbol_catalog: Vec::new(),
            data_config: None,
            execution_config: None,
        };
        let mut config = SystemConfig::default();
        config.venues.push(venue);

        let builder = SystemBuilder::new(config).register_execution_clients_from_config();

        assert_eq!(builder.execution_clients.len(), 1);
        assert_eq!(
            builder.execution_client_venues,
            vec![hft_core::VenueId::BINANCE]
        );
        assert_eq!(builder.execution_client_is_binance_usdm, vec![false]);
    }

    #[cfg(feature = "adapter-binance-execution")]
    #[test]
    fn binance_usdm_rejects_unsupported_account_mode_before_registration() {
        let venue = VenueConfig {
            name: "binance-usdm-hedge".to_string(),
            account_id: None,
            venue_type: VenueType::Binance,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("usdm".to_string()),
            simulate_execution: false,
            symbol_catalog: Vec::new(),
            data_config: None,
            execution_config: Some(
                serde_yaml::from_str("market: usdm\naccount_mode: hedge").unwrap(),
            ),
        };
        let mut config = SystemConfig::default();
        config.venues.push(venue);

        let builder = SystemBuilder::new(config).register_execution_clients_from_config();

        assert!(builder.execution_clients.is_empty());
        assert!(builder.execution_client_venues.is_empty());
    }

    #[cfg(any(
        feature = "adapter-binance-data",
        feature = "adapter-binance-execution"
    ))]
    #[test]
    fn simulated_usdm_uses_the_futures_venue_identity_without_a_live_client_marker() {
        let venue = VenueConfig {
            name: "binance-usdm-paper".to_string(),
            account_id: None,
            venue_type: VenueType::Binance,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("usdm".to_string()),
            simulate_execution: true,
            symbol_catalog: Vec::<InstrumentId>::new(),
            data_config: None,
            execution_config: Some(serde_yaml::from_str("market: usdm").unwrap()),
        };
        let mut config = SystemConfig::default();
        config.venues.push(venue);

        let builder = SystemBuilder::new(config).register_execution_clients_from_config();

        assert_eq!(
            builder.execution_client_venues,
            vec![hft_core::VenueId::BINANCE_FUTURES]
        );
        assert_eq!(builder.execution_client_is_binance_usdm, vec![false]);
    }

    #[cfg(any(
        feature = "adapter-binance-data",
        feature = "adapter-binance-execution"
    ))]
    #[test]
    fn simulated_usdm_with_trade_through_binds_trade_stream_and_account() {
        let venue = VenueConfig {
            name: "binance".to_string(),
            account_id: Some("binance_usdm_paper".to_string()),
            venue_type: VenueType::Binance,
            ws_public: Some("wss://fstream.binance.com/ws".to_string()),
            ws_private: None,
            rest: Some("https://fapi.binance.com".to_string()),
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("usdm".to_string()),
            simulate_execution: true,
            symbol_catalog: vec![InstrumentId::new("BTCUSDT@BINANCE_FUTURES")],
            data_config: Some(
                serde_yaml::from_str(
                    "depth_levels: 1\nsubscribe_kline_1m: true\nwarmup_kline_1m_bars: 1500\n",
                )
                .unwrap(),
            ),
            execution_config: Some(
                serde_yaml::from_str(
                    "market: usdm\nsimulation_mode: trade_through\ntrade_through:\n  maker_fee_bps: \"2.0\"\n  taker_fee_bps: \"5.0\"\n",
                )
                .unwrap(),
            ),
        };
        let mut config = SystemConfig::default();
        config.venues.push(venue);

        let builder = SystemBuilder::new(config).register_execution_clients_from_config();

        assert_eq!(
            builder.execution_client_venues,
            vec![hft_core::VenueId::BINANCE_FUTURES]
        );
        assert_eq!(
            builder.execution_client_accounts,
            vec![Some(hft_core::AccountId("binance_usdm_paper".to_string()))]
        );
        assert_eq!(builder.execution_client_is_binance_usdm, vec![false]);
        assert_eq!(builder.simulated_market_bindings.len(), 1);
        assert_eq!(builder.simulated_trade_bindings.len(), 1);
    }

    #[cfg(feature = "adapter-binance-prediction-execution")]
    #[test]
    fn binance_prediction_registers_as_execution_only_client() {
        let venue = VenueConfig {
            name: "binance-prediction".to_string(),
            account_id: Some("prediction-main".to_string()),
            venue_type: VenueType::BinancePrediction,
            ws_public: None,
            ws_private: None,
            rest: Some("https://api.binance.com".to_string()),
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: None,
            simulate_execution: false,
            symbol_catalog: Vec::<InstrumentId>::new(),
            data_config: None,
            execution_config: Some(
                serde_yaml::from_str(
                    r#"
wallet_address: "0x1234"
wallet_id: wallet-1
account_type: SPOT
funding_source: CEX
"#,
                )
                .unwrap(),
            ),
        };
        let mut config = SystemConfig::default();
        config.venues.push(venue);

        let builder = SystemBuilder::new(config).register_execution_clients_from_config();

        assert_eq!(builder.execution_clients.len(), 1);
        assert_eq!(
            builder.execution_client_venues,
            vec![hft_core::VenueId::BINANCE_PREDICTION]
        );
    }

    #[cfg(feature = "adapter-binance-execution")]
    #[test]
    fn binance_ws_order_ed25519_auth_accepts_valid_key_and_fails_closed_on_invalid() {
        let valid_hex_seed = "07".repeat(32);
        let valid_venue = VenueConfig {
            name: "binance-usdm".to_string(),
            account_id: Some("usdm-ed".to_string()),
            venue_type: VenueType::Binance,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: Some("ed-api-key".to_string()),
            secret: Some(valid_hex_seed),
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Testnet".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("usdm".to_string()),
            simulate_execution: false,
            symbol_catalog: Vec::<InstrumentId>::new(),
            data_config: None,
            execution_config: Some(
                serde_yaml::from_str("market: usdm\nws_order_auth: ed25519\n").unwrap(),
            ),
        };
        let mut ok_cfg = SystemConfig::default();
        ok_cfg.venues.push(valid_venue.clone());
        let ok_builder = SystemBuilder::new(ok_cfg).register_execution_clients_from_config();
        assert_eq!(ok_builder.execution_clients.len(), 1);

        let mut bad_key = valid_venue.clone();
        bad_key.secret = Some("not-a-valid-ed25519-key".to_string());
        let mut bad_cfg = SystemConfig::default();
        bad_cfg.venues.push(bad_key);
        let bad_builder = SystemBuilder::new(bad_cfg).register_execution_clients_from_config();
        assert!(bad_builder.execution_clients.is_empty());

        let mut bad_auth = valid_venue;
        bad_auth.execution_config =
            Some(serde_yaml::from_str("market: usdm\nws_order_auth: rsa\n").unwrap());
        let mut bad_auth_cfg = SystemConfig::default();
        bad_auth_cfg.venues.push(bad_auth);
        let bad_auth_builder =
            SystemBuilder::new(bad_auth_cfg).register_execution_clients_from_config();
        assert!(bad_auth_builder.execution_clients.is_empty());
    }

    #[cfg(feature = "adapter-bybit-execution")]
    #[test]
    fn bybit_mutation_verification_mode_parses_explicit_modes_and_fails_closed_on_invalid() {
        let base_venue = VenueConfig {
            name: "bybit-spot".to_string(),
            account_id: Some("bybit-main".to_string()),
            venue_type: VenueType::Bybit,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: Some("bybit-key".to_string()),
            secret: Some("bybit-secret".to_string()),
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Testnet".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("spot".to_string()),
            simulate_execution: false,
            symbol_catalog: Vec::<InstrumentId>::new(),
            data_config: None,
            execution_config: None,
        };
        assert_eq!(
            parse_bybit_mutation_verification_mode(&base_venue).unwrap(),
            adapter_bybit_execution::BybitMutationVerificationMode::StrictRestReadback
        );

        let mut fast_venue = base_venue.clone();
        fast_venue.execution_config =
            Some(serde_yaml::from_str("mutation_verification: private_stream\n").unwrap());
        assert_eq!(
            parse_bybit_mutation_verification_mode(&fast_venue).unwrap(),
            adapter_bybit_execution::BybitMutationVerificationMode::AuthoritativePrivateStream
        );
        let mut ok_cfg = SystemConfig::default();
        ok_cfg.venues.push(fast_venue);
        let ok_builder = SystemBuilder::new(ok_cfg).register_execution_clients_from_config();
        assert_eq!(ok_builder.execution_clients.len(), 1);

        let mut invalid_venue = base_venue;
        invalid_venue.execution_config =
            Some(serde_yaml::from_str("mutation_verification: optimistic_skip\n").unwrap());
        assert!(parse_bybit_mutation_verification_mode(&invalid_venue).is_err());
        let mut bad_cfg = SystemConfig::default();
        bad_cfg.venues.push(invalid_venue);
        let bad_builder = SystemBuilder::new(bad_cfg).register_execution_clients_from_config();
        assert!(bad_builder.execution_clients.is_empty());
    }
}
