//! Deterministic randomized state-machine property tests verifying every
//! `AccountLedger` invariant across 3,000+ transitions.

use account_ledger::{
    AccountLedger, LedgerAction, LedgerOrderState, LedgerTransition, RejectionOrigin,
    ACCOUNTING_EVENT_REPLAY_CAPACITY,
};
use hft_core::{
    AccountId, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use ports::{
    OpenOrder, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle, OrderIntentSpec, OrderStatus,
};
use rust_decimal::Decimal;
use std::collections::HashMap;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

#[derive(Clone)]
struct LedgerSnapshot {
    sequence: u64,
    cash_balance: Decimal,
    total_fees: Decimal,
    realized_pnl: Decimal,
    unrealized_pnl: Decimal,
    positions: Vec<(String, Decimal, Decimal, Decimal, Decimal)>,
    open_orders: Vec<(
        String,
        Option<String>,
        LedgerOrderState,
        Decimal,
        Decimal,
        Decimal,
    )>,
    pending_exposures: Vec<(String, String, Decimal, Decimal, bool, bool, bool)>,
}

fn capture(ledger: &AccountLedger) -> LedgerSnapshot {
    let view = ledger.view();
    LedgerSnapshot {
        sequence: view.ledger_sequence(),
        cash_balance: view.account().cash_balance,
        total_fees: view.total_fees(),
        realized_pnl: view.account().realized_pnl,
        unrealized_pnl: view.account().unrealized_pnl,
        positions: view
            .positions()
            .iter()
            .map(|p| {
                (
                    p.symbol.as_str().to_string(),
                    p.quantity,
                    p.vwap_price,
                    p.realized_pnl,
                    p.unrealized_pnl,
                )
            })
            .collect(),
        open_orders: view
            .open_orders()
            .iter()
            .map(|o| {
                (
                    o.client_order_id.clone(),
                    o.order_id.as_ref().map(|id| id.0.clone()),
                    o.state,
                    o.original_qty.0,
                    o.filled_qty.0,
                    o.remaining_qty.0,
                )
            })
            .collect(),
        pending_exposures: view
            .pending_risk_exposures()
            .iter()
            .map(|e| {
                (
                    e.strategy_id.clone(),
                    e.symbol.as_str().to_string(),
                    e.quantity.0,
                    e.notional,
                    e.is_passive_post_only,
                    e.cancel_requested,
                    e.reduce_only,
                )
            })
            .collect(),
    }
}

fn assert_all_invariants(ledger: &AccountLedger, known_clients: &[String]) {
    let view = ledger.view();

    // 1. Sequence consistency
    assert_eq!(view.ledger_sequence(), ledger.sequence());

    // 2. Zero phantom positions in both LedgerView and embedded AccountView
    assert_eq!(view.positions().len(), view.account().positions.len());
    for pair in view.positions().windows(2) {
        assert!(pair[0].symbol.as_str() <= pair[1].symbol.as_str());
    }
    for pos in view.positions() {
        assert_ne!(
            pos.quantity,
            Decimal::ZERO,
            "phantom zero-quantity position stored for {}",
            pos.symbol
        );
        assert!(pos.vwap_price >= Decimal::ZERO);
        let acct_pos = view
            .account()
            .positions
            .get(&pos.symbol)
            .expect("AccountView position must match LedgerPositionView");
        assert_eq!(acct_pos.quantity.0, pos.quantity);
        assert_eq!(acct_pos.avg_price.0, pos.vwap_price);
        assert_eq!(acct_pos.realized_pnl, pos.realized_pnl);
        assert_eq!(acct_pos.unrealized_pnl, pos.unrealized_pnl);
        assert_eq!(view.position(&pos.symbol), Some(pos));
    }

    // 3. open_orders contains ONLY non-terminal orders, deterministic order, exact qty conservation
    for pair in view.open_orders().windows(2) {
        let k0 = (
            pair[0].client_order_id.as_str(),
            pair[0].order_id.as_ref().map_or("", |id| id.0.as_str()),
        );
        let k1 = (
            pair[1].client_order_id.as_str(),
            pair[1].order_id.as_ref().map_or("", |id| id.0.as_str()),
        );
        assert!(k0 <= k1, "open_orders must stay deterministically sorted");
    }
    for ord in view.open_orders() {
        assert!(
            ord.state.is_open(),
            "terminal order leaked into open_orders"
        );
        assert_eq!(
            ord.filled_qty.0 + ord.remaining_qty.0,
            ord.original_qty.0,
            "filled + remaining != original for {}",
            ord.client_order_id
        );
        assert!(ord.remaining_qty.0 > Decimal::ZERO);
        assert_eq!(view.open_order_by_client(&ord.client_order_id), Some(ord));
        if let Some(ref oid) = ord.order_id {
            assert_eq!(view.open_order(oid), Some(ord));
        }
        assert!(view.has_open_order_for_symbol(&ord.symbol));
    }

    // 4. pending_risk_exposures matches active non-terminal + awaiting_final_readback orders
    let mut expected_exposure_count = 0usize;
    for cid in known_clients {
        if let Some(ord) = ledger.order_by_client(cid) {
            if ord.has_active_reservation() && ord.remaining_qty.0 > Decimal::ZERO {
                expected_exposure_count += 1;
            }
        }
    }
    assert_eq!(
        view.pending_risk_exposures().len(),
        expected_exposure_count,
        "pending_risk_exposures drifted from active + awaiting_final_readback orders"
    );

    // 5. Journal replay capacity bound
    assert!(ledger.journal().recent_accounting_event_ids.len() <= ACCOUNTING_EVENT_REPLAY_CAPACITY);
}

#[test]
fn randomized_3000_step_state_machine_preserves_all_ledger_invariants() {
    let mut rng = SplitMix64(0x2026_1209_cafe_babe);
    let mut ledger = AccountLedger::with_account(
        AccountId::from("acct:prop-test"),
        VenueId::BYBIT_LINEAR,
        Decimal::from(100_000),
        1_000,
    );

    let symbols = ["BTCUSDT", "ETHUSDT", "SOLUSDT", "XRPUSDT"];
    let strategies = ["strat-a", "strat-b"];
    let mut known_clients: Vec<String> = Vec::new();
    let mut bound_order_ids: Vec<OrderId> = Vec::new();
    let mut used_fill_ids: Vec<(OrderId, String)> = Vec::new();
    let mut used_fee_ids: Vec<(OrderId, String)> = Vec::new();
    let mut next_cid = 0u64;
    let mut next_oid = 0u64;
    let mut next_evt = 0u64;

    let mut committed_count = 0usize;
    let mut duplicate_count = 0usize;
    let mut error_count = 0usize;

    for step in 0..3_000u64 {
        let ts = 2_000 + step * 10;
        let before = capture(&ledger);

        let action = match rng.range(12) {
            // SubmitOrder (valid + occasional reduce_only / duplicate / invalid qty)
            0..=2 => {
                let sym = symbols[rng.range(symbols.len())];
                let side = if rng.next_bool() {
                    Side::Buy
                } else {
                    Side::Sell
                };
                let qty_units = (rng.range(6)) as i64; // 0 triggers deliberate validation error
                let price_units = 50 + rng.range(200) as i64;
                let tif = match rng.range(4) {
                    0 => TimeInForce::PostOnly,
                    1 => TimeInForce::GTC,
                    2 => TimeInForce::IOC,
                    _ => TimeInForce::FOK,
                };
                let reduce_only = rng.range(5) == 0;
                let cid = if !known_clients.is_empty() && rng.range(10) == 0 {
                    known_clients[rng.range(known_clients.len())].clone()
                } else {
                    next_cid += 1;
                    format!("cid-{next_cid}")
                };
                let mut lifecycle = OrderIntentLifecycle::new(ts, ts + 1_000_000);
                lifecycle.reduce_only = reduce_only;
                let env = OrderIntentEnvelope::new(
                    OrderIntent::crypto_spot(
                        OrderIntentSpec {
                            symbol: Symbol::new(sym),
                            side,
                            quantity: Quantity(Decimal::new(qty_units, 1)),
                            order_type: OrderType::Limit,
                            price: Some(Price(Decimal::from(price_units))),
                            time_in_force: tif,
                            strategy_id: strategies[rng.range(strategies.len())].to_string(),
                        },
                        Some(VenueId::BYBIT_LINEAR),
                    ),
                    lifecycle,
                )
                .with_client_order_id(cid.clone())
                .with_account_id(AccountId::from("acct:prop-test"));
                if !known_clients.contains(&cid) {
                    known_clients.push(cid);
                }
                LedgerAction::SubmitOrder {
                    envelope: env,
                    timestamp_us: ts,
                }
            }
            // AckOrder (binding PendingNew or venue ack or deliberate mismatch)
            3..=4 => {
                let pending: Vec<_> = ledger
                    .view()
                    .open_orders()
                    .iter()
                    .filter(|o| o.state == LedgerOrderState::PendingNew)
                    .cloned()
                    .collect();
                if let Some(target) = pending.get(rng.range(pending.len().max(1))) {
                    let oid = target.order_id.clone().unwrap_or_else(|| {
                        next_oid += 1;
                        OrderId(format!("oid-{next_oid}"))
                    });
                    let bad_qty = if rng.range(8) == 0 {
                        Quantity(target.original_qty.0 + Decimal::ONE)
                    } else {
                        target.original_qty
                    };
                    LedgerAction::AckOrder {
                        order_id: oid,
                        client_order_id: Some(target.client_order_id.clone()),
                        account_id: target.account_id.clone(),
                        venue: target.venue,
                        symbol: target.symbol.clone(),
                        side: target.side,
                        quantity: bad_qty,
                        requested_price: target.limit_price,
                        strategy_id: target.strategy_id.clone(),
                        is_venue_ack: rng.next_bool(),
                        timestamp_us: ts,
                    }
                } else {
                    LedgerAction::AckOrder {
                        order_id: OrderId("oid-nonexistent".into()),
                        client_order_id: Some("cid-nonexistent".into()),
                        account_id: Some(AccountId::from("acct:prop-test")),
                        venue: Some(VenueId::BYBIT_LINEAR),
                        symbol: Symbol::new("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(Decimal::ONE),
                        requested_price: Some(Price(Decimal::from(100))),
                        strategy_id: "strat-a".into(),
                        is_venue_ack: true,
                        timestamp_us: ts,
                    }
                }
            }
            // ApplyFill (valid partial/full, duplicate, empty id, unknown order, overfill)
            5..=6 => {
                let mode = rng.range(10);
                if mode == 0 && !used_fill_ids.is_empty() {
                    let (oid, fid) = &used_fill_ids[rng.range(used_fill_ids.len())];
                    LedgerAction::ApplyFill {
                        order_id: oid.clone(),
                        fill_id: fid.clone(),
                        price: Price(Decimal::from(100)),
                        quantity: Quantity(Decimal::new(1, 1)),
                        timestamp_us: ts,
                    }
                } else if mode == 1 {
                    LedgerAction::ApplyFill {
                        order_id: OrderId("unknown-oid".into()),
                        fill_id: format!("f-unk-{step}"),
                        price: Price(Decimal::from(100)),
                        quantity: Quantity(Decimal::new(1, 1)),
                        timestamp_us: ts,
                    }
                } else {
                    let bound_open: Vec<_> = ledger
                        .view()
                        .open_orders()
                        .iter()
                        .filter(|o| o.order_id.is_some())
                        .cloned()
                        .collect();
                    if let Some(target) = bound_open.get(rng.range(bound_open.len().max(1))) {
                        let oid = target.order_id.clone().unwrap();
                        let fill_qty = if mode == 2 {
                            // Deliberate overfill
                            target.remaining_qty.0 + Decimal::ONE
                        } else if rng.next_bool() {
                            target.remaining_qty.0
                        } else {
                            (target.remaining_qty.0 / Decimal::from(2))
                                .round_dp(1)
                                .max(Decimal::new(1, 1))
                                .min(target.remaining_qty.0)
                        };
                        let fid = if mode == 3 {
                            String::new()
                        } else {
                            next_evt += 1;
                            format!("fill-{next_evt}")
                        };
                        let fill_price = target.limit_price.unwrap_or(Price(Decimal::from(100)));
                        LedgerAction::ApplyFill {
                            order_id: oid,
                            fill_id: fid,
                            price: fill_price,
                            quantity: Quantity(fill_qty),
                            timestamp_us: ts,
                        }
                    } else {
                        LedgerAction::MarkPrices {
                            prices: HashMap::from([(
                                Symbol::new(symbols[rng.range(symbols.len())]),
                                Price(Decimal::from(80 + rng.range(150) as i64)),
                            )]),
                            timestamp_us: ts,
                        }
                    }
                }
            }
            // ApplyFee (valid, duplicate, or invalid)
            7 => {
                if !used_fee_ids.is_empty() && rng.range(4) == 0 {
                    let (oid, fid) = &used_fee_ids[rng.range(used_fee_ids.len())];
                    LedgerAction::ApplyFee {
                        order_id: oid.clone(),
                        fee_id: fid.clone(),
                        amount: Decimal::new(5, 2),
                        timestamp_us: ts,
                    }
                } else if !bound_order_ids.is_empty() {
                    let oid = bound_order_ids[rng.range(bound_order_ids.len())].clone();
                    next_evt += 1;
                    let amount = if rng.range(10) == 0 {
                        Decimal::new(-1, 2)
                    } else {
                        Decimal::new(1 + rng.range(25) as i64, 2)
                    };
                    LedgerAction::ApplyFee {
                        order_id: oid,
                        fee_id: format!("fee-{next_evt}"),
                        amount,
                        timestamp_us: ts,
                    }
                } else {
                    LedgerAction::ApplyFee {
                        order_id: OrderId("oid-missing".into()),
                        fee_id: format!("fee-m-{step}"),
                        amount: Decimal::new(1, 2),
                        timestamp_us: ts,
                    }
                }
            }
            // RequestCancel / CancelOrder / RejectOrder
            8 => {
                let open = ledger.view().open_orders();
                if let Some(target) = open.get(rng.range(open.len().max(1))).cloned() {
                    match target.order_id {
                        None => LedgerAction::RejectOrder {
                            order_id: OrderId(target.client_order_id),
                            origin: RejectionOrigin::UnsubmittedIntent,
                            reason: "prop-unsent".into(),
                            final_venue_proof: false,
                            timestamp_us: ts,
                        },
                        Some(oid) => match rng.range(3) {
                            0 => LedgerAction::RequestCancel {
                                order_id: oid,
                                timestamp_us: ts,
                            },
                            1 => LedgerAction::CancelOrder {
                                order_id: oid,
                                final_venue_proof: rng.next_bool(),
                                timestamp_us: ts,
                            },
                            _ => LedgerAction::RejectOrder {
                                order_id: oid,
                                origin: RejectionOrigin::VenueReport,
                                reason: "prop-venue-reject".into(),
                                final_venue_proof: rng.next_bool(),
                                timestamp_us: ts,
                            },
                        },
                    }
                } else {
                    LedgerAction::RequestCancel {
                        order_id: OrderId("oid-none".into()),
                        timestamp_us: ts,
                    }
                }
            }
            // ModifyOrder (valid shrink or illegal expansion)
            9 => {
                let bound_open: Vec<_> = ledger
                    .view()
                    .open_orders()
                    .iter()
                    .filter(|o| o.order_id.is_some())
                    .cloned()
                    .collect();
                if let Some(target) = bound_open.get(rng.range(bound_open.len().max(1))) {
                    let oid = target.order_id.clone().unwrap();
                    let new_qty = if rng.range(3) == 0 {
                        // Illegal increase
                        Some(Quantity(target.original_qty.0 + Decimal::ONE))
                    } else {
                        let shrunk =
                            (target.original_qty.0 - Decimal::new(1, 1)).max(target.filled_qty.0);
                        Some(Quantity(shrunk))
                    };
                    LedgerAction::ModifyOrder {
                        order_id: oid,
                        new_quantity: new_qty,
                        new_price: None,
                        timestamp_us: ts,
                    }
                } else {
                    LedgerAction::ModifyOrder {
                        order_id: OrderId("oid-missing".into()),
                        new_quantity: Some(Quantity(Decimal::ONE)),
                        new_price: None,
                        timestamp_us: ts,
                    }
                }
            }
            // MarkPrices
            10 => {
                let sym = Symbol::new(symbols[rng.range(symbols.len())]);
                let px = if rng.range(12) == 0 {
                    Decimal::ZERO
                } else {
                    Decimal::from(50 + rng.range(200) as i64)
                };
                LedgerAction::MarkPrices {
                    prices: HashMap::from([(sym, Price(px))]),
                    timestamp_us: ts,
                }
            }
            // ReconcileSnapshot matching current bound open orders (releases awaiting_final_readback)
            _ => {
                let exchange_orders: Vec<OpenOrder> = ledger
                    .view()
                    .open_orders()
                    .iter()
                    .filter_map(|ord| {
                        ord.order_id.as_ref().map(|oid| OpenOrder {
                            order_id: oid.clone(),
                            client_order_id: Some(ord.client_order_id.clone()),
                            symbol: ord.symbol.clone(),
                            side: ord.side,
                            order_type: ord.order_type,
                            original_quantity: ord.original_qty,
                            remaining_quantity: ord.remaining_qty,
                            filled_quantity: ord.filled_qty,
                            price: ord.limit_price,
                            status: OrderStatus::Accepted,
                            created_at: ord.state_changed_at_us,
                            updated_at: ts,
                        })
                    })
                    .collect();
                LedgerAction::ReconcileSnapshot {
                    exchange_orders,
                    exchange_positions: None,
                    exchange_cash_balance: None,
                    exchange_account_readback: None,
                    reconciled_at_us: ts,
                }
            }
        };

        match ledger.apply(action) {
            Ok(LedgerTransition::Committed { sequence, kind }) => {
                committed_count += 1;
                assert_eq!(sequence, before.sequence + 1);
                match kind {
                    account_ledger::LedgerTransitionKind::OrderAcknowledged {
                        order_id, ..
                    } => {
                        if !bound_order_ids.contains(&order_id) {
                            bound_order_ids.push(order_id);
                        }
                    }
                    account_ledger::LedgerTransitionKind::FillApplied {
                        order_id, fill_id, ..
                    } => {
                        used_fill_ids.push((order_id, fill_id));
                    }
                    account_ledger::LedgerTransitionKind::FeeApplied {
                        order_id, fee_id, ..
                    } => {
                        used_fee_ids.push((order_id, fee_id));
                    }
                    _ => {}
                }
            }
            Ok(LedgerTransition::DuplicateIgnored { sequence, .. }) => {
                duplicate_count += 1;
                assert_eq!(sequence, before.sequence);
                let after = capture(&ledger);
                assert_eq!(after.cash_balance, before.cash_balance);
                assert_eq!(after.total_fees, before.total_fees);
                assert_eq!(after.realized_pnl, before.realized_pnl);
                assert_eq!(after.positions, before.positions);
                assert_eq!(after.open_orders, before.open_orders);
                assert_eq!(after.pending_exposures, before.pending_exposures);
            }
            Err(_) => {
                error_count += 1;
                let after = capture(&ledger);
                // Validate-before-mutate: zero partial writes on Err!
                assert_eq!(after.sequence, before.sequence);
                assert_eq!(after.cash_balance, before.cash_balance);
                assert_eq!(after.total_fees, before.total_fees);
                assert_eq!(after.realized_pnl, before.realized_pnl);
                assert_eq!(after.unrealized_pnl, before.unrealized_pnl);
                assert_eq!(after.positions, before.positions);
                assert_eq!(after.open_orders, before.open_orders);
                assert_eq!(after.pending_exposures, before.pending_exposures);
            }
        }

        // Periodically exercise terminal order pruning and prove pinned orders are never evicted
        if step % 25 == 0 {
            let pinned_before: Vec<String> = known_clients
                .iter()
                .filter(|cid| {
                    ledger
                        .order_by_client(cid)
                        .is_some_and(|o| o.reservation.awaiting_final_readback)
                })
                .cloned()
                .collect();
            let pruned = ledger.prune_terminal_orders(16);
            for cid in &pinned_before {
                assert!(
                    !pruned.contains(cid),
                    "prune_terminal_orders illegally evicted pinned order {cid}"
                );
                assert!(ledger.order_by_client(cid).is_some());
            }
        }

        assert_all_invariants(&ledger, &known_clients);
    }

    assert!(committed_count > 500, "committed={committed_count}");
    assert!(duplicate_count > 10, "duplicates={duplicate_count}");
    assert!(error_count > 100, "errors={error_count}");
}
