use super::types::ClientSelectionStrategy;
use super::ExecutionWorker;
use crate::rate_budget::RateBudgetOperation;
use hft_core::{AccountId, ProductType, VenueId};
use ports::{AccountReadbackState, AssetInventoryCapability, OrderIntent};
use std::sync::atomic::Ordering;
use tracing::debug;

impl ExecutionWorker {
    /// 反查某 client 對應的 VenueId（若唯一對應）
    pub(super) fn venue_for_client(&self, client_idx: usize) -> Option<VenueId> {
        let mut matched = None;
        for (venue, idx) in &self.venue_to_client {
            if *idx == client_idx {
                if matched.is_some() {
                    // Multiple venues sharing one client make account/venue admission ambiguous.
                    return None;
                }
                matched = Some(*venue);
            }
        }
        matched.or_else(|| {
            let mut account_venue: Option<VenueId> = None;
            for (account_id, bound_client_idx) in &self.account_to_client {
                if *bound_client_idx == client_idx {
                    if let Some(admission) = self.account_admissions.get(account_id) {
                        match account_venue {
                            Some(existing) if existing != admission.venue => return None,
                            None => account_venue = Some(admission.venue),
                            Some(_) => {}
                        }
                    }
                }
            }
            account_venue
        })
    }

    pub(super) fn is_binance_usdm_client(&self, client_idx: usize) -> bool {
        self.binance_usdm_client_indices.contains(&client_idx)
            && self.venue_for_client(client_idx) == Some(VenueId::BINANCE_FUTURES)
            && self
                .execution_clients
                .get(client_idx)
                .is_some_and(|client| {
                    matches!(
                        client.asset_inventory_capability(),
                        AssetInventoryCapability::PositionSnapshotRequired
                    )
                })
    }

    pub(super) fn validate_client_product_scope(
        &self,
        intent: &OrderIntent,
        client_idx: usize,
    ) -> Result<(), &'static str> {
        let client = self
            .execution_clients
            .get(client_idx)
            .ok_or("selected execution client is unavailable")?;
        if intent.product_type == ProductType::Perp && client.is_simulated_execution() {
            return Ok(());
        }
        if intent.product_type == ProductType::Spot
            && self.venue_for_client(client_idx) == Some(VenueId::BINANCE_FUTURES)
        {
            return Err("Spot intents cannot use the Binance USD-M execution client");
        }
        if matches!(
            intent.product_type,
            ProductType::Perp | ProductType::Futures
        ) && self.is_binance_usdm_client(client_idx)
        {
            return Ok(());
        }
        if intent.product_type != ProductType::Spot {
            return Err("product requires a venue-specific account admission policy");
        }
        Ok(())
    }

    /// Refuse execution unless the runtime client binding and fresh external account proof agree.
    /// Tokenized securities remain outside this generic gate until #700 supplies its own
    /// product/compliance attestation policy.
    pub(super) fn validate_account_admission(
        &self,
        account_id: &AccountId,
        intent: &OrderIntent,
        client_idx: usize,
        now: u64,
    ) -> Result<(), &'static str> {
        let admission = self
            .account_admissions
            .get(account_id)
            .ok_or("account has no current external admission")?;
        let selected_venue = self
            .venue_for_client(client_idx)
            .ok_or("selected execution client has no venue binding")?;
        let bound_environment = self
            .account_environments
            .get(account_id)
            .ok_or("account environment is not bound to an execution client")?;

        if &admission.account_id != account_id {
            return Err("account admission identity does not match intent account");
        }
        if intent
            .target_venue
            .is_some_and(|venue| venue != selected_venue)
        {
            return Err("intent venue does not match selected execution client");
        }
        if admission.venue != selected_venue {
            return Err("account admission venue does not match selected execution client");
        }
        if admission.environment != *bound_environment {
            return Err("account admission environment does not match execution client");
        }
        if admission.product_type != intent.product_type {
            return Err("account admission product scope does not match intent");
        }
        if intent.product_type != hft_core::ProductType::Spot
            && !self.is_binance_usdm_client(client_idx)
        {
            return Err("product requires a dedicated Binance USD-M execution client");
        }
        if !admission.ready {
            return Err("account admission is not ready");
        }
        if admission.kill_switch_active {
            return Err("account kill switch is active");
        }
        if admission.credential_reference.trim().is_empty() {
            return Err("account admission has no credential reference");
        }
        if admission.readback.state != AccountReadbackState::Enabled {
            return Err("external account readback is not enabled");
        }
        if admission
            .readback
            .regional_compliance_attestation_id
            .trim()
            .is_empty()
            || admission.readback.receipt_id.trim().is_empty()
            || admission.readback.evidence_digest.trim().is_empty()
        {
            return Err("account admission has incomplete external evidence");
        }
        if admission.readback.validated_at == 0
            || admission.readback.validated_at > now
            || admission.readback.valid_until < admission.readback.validated_at
            || now > admission.readback.valid_until
        {
            return Err("account external readback is stale or invalid");
        }
        if intent.product_type == hft_core::ProductType::Spot
            && !admission.readback.capability.can_trade_crypto_spot
        {
            return Err("account capability does not permit crypto spot execution");
        }
        if admission.readback.balances.is_empty() {
            return Err("account admission has no externally read-back assets");
        }
        if admission.readback.balances.iter().any(|balance| {
            balance.asset.trim().is_empty()
                || balance.available < rust_decimal::Decimal::ZERO
                || balance.frozen < rust_decimal::Decimal::ZERO
                || balance.total < rust_decimal::Decimal::ZERO
                || balance.available + balance.frozen != balance.total
                || balance
                    .usd_value
                    .is_some_and(|usd_value| usd_value < rust_decimal::Decimal::ZERO)
                || (balance.usd_value.is_none()
                    && (balance.available != rust_decimal::Decimal::ZERO
                        || balance.frozen != rust_decimal::Decimal::ZERO
                        || balance.total != rust_decimal::Decimal::ZERO))
        }) {
            return Err("account admission has malformed externally read-back assets");
        }
        if admission.max_order_notional <= rust_decimal::Decimal::ZERO {
            return Err("account order-notional limit is not positive");
        }
        if admission.max_open_orders == 0 {
            return Err("account open-order limit is not positive");
        }
        let price = intent
            .price
            .ok_or("account notional limit requires a priced intent")?;
        let notional = price
            .0
            .checked_mul(intent.quantity.0)
            .ok_or("account order notional overflowed")?;
        if notional > admission.max_order_notional {
            return Err("account order-notional limit exceeded");
        }
        let reconciled_order_ids = self
            .reconciled_open_order_ids
            .get(account_id)
            .ok_or("account open-order reconciliation is incomplete")?;
        let tracked_order_ids = self
            .tracked_orders
            .iter()
            .filter(|(_, order)| order.account_id.as_ref() == Some(account_id))
            .map(|(order_id, _)| order_id)
            .filter(|order_id| !reconciled_order_ids.contains(*order_id));
        let open_orders = reconciled_order_ids.len() + tracked_order_ids.count();
        if open_orders >= admission.max_open_orders {
            return Err("account open-order limit reached");
        }
        Ok(())
    }

    pub(super) fn admit_new_order_rate_budget(
        &mut self,
        account_id: Option<&AccountId>,
        intent: &OrderIntent,
        client_idx: usize,
    ) -> Result<(), String> {
        if self.execution_clients[client_idx].is_simulated_execution()
            || !matches!(
                intent.product_type,
                ProductType::Spot
                    | ProductType::Futures
                    | ProductType::Perp
                    | ProductType::TokenizedSecuritySpot
            )
        {
            return Ok(());
        }
        let account_id = account_id.ok_or("missing canonical account identity for rate budget")?;
        let admission = self
            .account_admissions
            .get(account_id)
            .ok_or("missing account admission for rate budget")?;
        let egress = self
            .account_egress
            .get(account_id)
            .ok_or("missing runtime-bound egress identity for rate budget")?;
        self.rate_budget.admit(
            admission.venue,
            intent.product_type,
            RateBudgetOperation::NewOrder,
            account_id,
            egress,
        )
    }

    /// 选择执行客户端（Phase 1 重構：支持路由器或舊邏輯 + 強制目標場約束）
    pub(super) fn select_execution_client(&self, intent: &OrderIntent) -> Result<usize, String> {
        // 0) 策略→客戶端映射（支援同交易所多帳戶）
        if let Some(map) = &self.strategy_to_client {
            if let Some(&idx) = map.get(&intent.strategy_id) {
                return Ok(idx);
            }
            if let Some(pos) = intent.strategy_id.find(':') {
                let base = &intent.strategy_id[..pos];
                if let Some(&idx) = map.get(base) {
                    return Ok(idx);
                }
            }
        }
        if self.execution_clients.is_empty() {
            return Err("沒有可用的執行客戶端".to_string());
        }

        // Phase 1 重構：如果有路由器，使用新邏輯
        if let Some(ref router) = self.router {
            if let Some(decision) = router.route_order(intent, &self.venue_to_client, None) {
                debug!(
                    "Router '{}' decision: target_venue={}, client_index={}, reason='{}'",
                    router.name(),
                    decision.target_venue,
                    decision.client_index,
                    decision.reason
                );

                // 安全檢查：確保 client_index 在有效範圍內
                if decision.client_index >= self.execution_clients.len() {
                    return Err(format!(
                        "Router '{}' returned out-of-range client_index={} (available clients: {})",
                        router.name(),
                        decision.client_index,
                        self.execution_clients.len()
                    ));
                }

                return Ok(decision.client_index);
            } else {
                return Err(format!(
                    "Router '{}' failed to find route for intent: strategy_id={}, symbol={}",
                    router.name(),
                    intent.strategy_id,
                    intent.symbol.as_str()
                ));
            }
        }

        // 🔥 Phase 1.1: 強制目標場約束 - 多個執行客戶端且無路由器時，target_venue 必須存在
        if self.execution_clients.len() > 1 {
            if let Some(target_venue) = &intent.target_venue {
                // 檢查 target_venue 是否有對應的客戶端
                if let Some(&client_index) = self.venue_to_client.get(target_venue) {
                    if client_index < self.execution_clients.len() {
                        debug!(
                            "使用指定的目標場: {} (client_index: {})",
                            target_venue, client_index
                        );
                        return Ok(client_index);
                    } else {
                        return Err(format!(
                            "指定的目標場 '{}' 對應的客戶端索引 {} 超出範圍 (總客戶端數: {})",
                            target_venue,
                            client_index,
                            self.execution_clients.len()
                        ));
                    }
                } else {
                    let available_venues: Vec<String> =
                        self.venue_to_client.keys().map(|v| v.to_string()).collect();
                    return Err(format!(
                        "指定的目標場 '{}' 不存在。可用場所: {:?}",
                        target_venue, available_venues
                    ));
                }
            } else {
                // 🔥 關鍵：多客戶端無路由器時強制要求 target_venue
                let available_venues: Vec<String> =
                    self.venue_to_client.keys().map(|v| v.to_string()).collect();
                return Err(format!("多個執行客戶端且無路由器時，訂單意圖必須指定 target_venue。策略: {}, 可用場所: {:?}",
                    intent.strategy_id, available_venues));
            }
        }

        // 單個客戶端時的舊邏輯：保持向後兼容性
        match self.config.client_selection {
            ClientSelectionStrategy::ConsistentHash => {
                // 使用品种名称的 FNV-1a hash，确保同一品种总是路由到同一客户端
                let mut hash: u32 = 2166136261;
                for byte in intent.symbol.as_str().as_bytes() {
                    hash ^= *byte as u32;
                    hash = hash.wrapping_mul(16777619);
                }
                Ok((hash as usize) % self.execution_clients.len())
            }
            ClientSelectionStrategy::RoundRobin => {
                // 轮询策略，确保各客户端负载均衡
                let current = self.round_robin_counter.fetch_add(1, Ordering::Relaxed);
                Ok(current % self.execution_clients.len())
            }
        }
    }
}
