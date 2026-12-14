#![forbid(unsafe_code)]
use alloy_primitives::{Address, U256};
use hft_clmm_book::*;
use hft_core::{Price, Quantity};

fn n(s: &str) -> U256 {
    s.parse().unwrap()
}
fn spec(invert: bool) -> PoolSpec {
    PoolSpec::V3(UniswapV3PoolSpec {
        chain_id: 1,
        pool_address: Address::repeat_byte(3),
        token0: Address::repeat_byte(1),
        token1: Address::repeat_byte(2),
        token0_decimals: if invert { 6 } else { 18 },
        token1_decimals: 18,
        fee_pips: 500,
        tick_spacing: 10,
        invert_pair: invert,
    })
}

#[test]
fn canonical_q96_vectors_and_inverse_intervals() {
    for (tick, value) in [
        (MIN_TICK, "4295128739"),
        (-200000, "3598751819609688046946419"),
        (-60, "78990846045029531151608375686"),
        (-1, "79224201403219477170569942574"),
        (0, "79228162514264337593543950336"),
        (1, "79232123823359799118286999568"),
        (60, "79466191966197645195421774833"),
        (200000, "1744244129640337381386292603617838"),
        (
            MAX_TICK,
            "1461446703485210103287273052203988822378723970342",
        ),
    ] {
        let ratio = n(value);
        assert_eq!(get_sqrt_ratio_at_tick(tick).unwrap(), ratio);
        assert_eq!(get_tick_at_sqrt_ratio(ratio).unwrap(), tick);
        if tick > MIN_TICK {
            assert_eq!(get_tick_at_sqrt_ratio(ratio - U256::ONE).unwrap(), tick - 1);
        }
    }
    assert!(get_sqrt_ratio_at_tick(i32::MIN).is_err());
    assert!(get_tick_at_sqrt_ratio(MAX_SQRT_RATIO + U256::ONE).is_err());
    assert!(ClmmPoolState::new(spec(false), MAX_SQRT_RATIO, MAX_TICK).is_err());
}

#[test]
fn wide_product_and_exact_input_fee_rounding() {
    let max = U256::MAX;
    assert_eq!(mul_div(max, max, max).unwrap(), max);
    assert!(mul_div(max, max, U256::ONE).is_err());
    assert!(mul_div(max, max, U256::ZERO).is_err());
    assert_eq!(
        mul_div_rounding_up(max, U256::ONE, U256::from(2)).unwrap(),
        U256::ONE << 255usize
    );
    let l = 1_000_000;
    let two = Q96 * U256::from(2);
    assert_eq!(
        get_amount0_delta(Q96, two, l, true).unwrap(),
        U256::from(500000)
    );
    assert_eq!(
        get_amount1_delta(Q96, two, l, false).unwrap(),
        U256::from(l)
    );
    for target in [two, Q96 >> 1usize] {
        let s = compute_swap_step(Q96, target, l, U256::from(1000), 3000).unwrap();
        assert_eq!(s.amount_in, U256::from(997));
        assert_eq!(s.fee_amount, U256::from(3));
        assert_eq!(s.amount_out, U256::from(996));
        assert_ne!(s.sqrt_price_next, target);
        let full = compute_swap_step(Q96, target, l, max, 3000).unwrap();
        assert_eq!(full.sqrt_price_next, target);
        assert_eq!(full.amount_in, U256::from(l));
        assert_eq!(full.fee_amount, U256::from(3010));
    }
    assert!(compute_swap_step(Q96, two, l, max, 1_000_000).is_err());
}

#[test]
fn bitmap_crossings_empty_pool_and_atomic_rejection() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    assert_eq!(
        project_l2_book(&p, Depth::levels(3)).unwrap(),
        ProjectedBook::default()
    );
    p.apply_mint(-5130, 5130, 100).unwrap();
    p.apply_modify_liquidity(-2560, 2560, 400).unwrap();
    p.apply_log(
        7,
        4,
        PoolUpdate::Modify {
            lower: -10,
            upper: 10,
            delta: 300,
        },
    )
    .unwrap();
    assert_eq!(p.active_liquidity(), 800);
    for (from, down, expected) in [
        (0, true, -10),
        (-11, true, -2560),
        (-2561, true, -5130),
        (-2561, false, -2560),
        (10, false, 2560),
        (2560, false, 5130),
    ] {
        assert_eq!(p.next_initialized_tick(from, down), Some(expected))
    }
    let before = p.clone();
    for (a, b) in [(-1, 10), (10, 10), (0, -10), (-887280, 0)] {
        assert!(p.apply_mint(a, b, 100).is_err())
    }
    assert!(p.apply_burn(-10, 20, 1).is_err());
    for (b, i) in [(6, 99), (7, 3), (7, 4)] {
        assert_eq!(
            p.apply_log(
                b,
                i,
                PoolUpdate::Modify {
                    lower: -10,
                    upper: 10,
                    delta: 1
                }
            ),
            Err(ClmmError::Stale)
        )
    }
    assert!(p.apply_swap(Q96, 0, 2).is_err());
    assert_eq!(p.apply_swap(Q96, 799, 0), Err(ClmmError::Liquidity));
    assert_eq!(before, p);
    for (tick, active) in [
        (10, 500),
        (2560, 100),
        (5130, 0),
        (-11, 500),
        (-2561, 100),
        (-5131, 0),
        (0, 800),
    ] {
        let liquidity: i128 = p.ticks().range(..=tick).map(|(_, t)| t.liquidity_net).sum();
        assert_eq!(liquidity, active);
        p.apply_swap(
            get_sqrt_ratio_at_tick(tick).unwrap(),
            liquidity as u128,
            tick,
        )
        .unwrap();
        assert_eq!(p.active_liquidity(), active as u128);
    }
    p.apply_burn(-10, 10, 300).unwrap();
    assert_eq!(p.active_liquidity(), 500);
    assert_eq!(p.next_initialized_tick(0, true), Some(-2560));
    p.apply_swap(get_sqrt_ratio_at_tick(-2560).unwrap(), 100, -2561)
        .unwrap();
    assert_eq!(p.next_initialized_tick(-2561, false), Some(-2560));
}

#[test]
fn inverted_usdc_weth_three_ranges_conserve_raw_units() {
    let mut p =
        ClmmPoolState::new(spec(true), n("1446501726624926496477173928747177"), 196256).unwrap();
    for (a, b, l) in [
        (196250, 196260, 3),
        (196220, 196290, 2),
        (196190, 196320, 1),
    ] {
        p.apply_mint(a, b, l * 100_000_000_000_000_000).unwrap();
    }
    let mid = mid_price(&p).unwrap();
    assert_eq!(mid, Price::from_str("3000").unwrap());
    let b = project_l2_book(&p, Depth::levels(10)).unwrap();
    assert_eq!((b.bids.len(), b.asks.len()), (3, 3));
    assert_eq!(
        b.bids[0].price,
        Price::from_str("2997.9524978296192621725432041").unwrap()
    );
    assert_eq!(
        b.asks[0].price,
        Price::from_str("3002.4534775216083940714189462").unwrap()
    );
    use hft_core::tick_lot::{Decimal, DecimalStep, InstrumentPrecision, LotQty, TickPrice};
    let precision = InstrumentPrecision::new(
        DecimalStep::new(1, 2).unwrap(),
        DecimalStep::new(1, 6).unwrap(),
        LotQty::ZERO,
        None,
        Decimal::ZERO,
        None,
    )
    .unwrap();
    let ticks = b.tick_lot(&precision).unwrap();
    assert_eq!(ticks.bids[0], (TickPrice(299795), LotQty(2001560)));
    assert_eq!(ticks.asks[0], (TickPrice(300246), LotQty(3476023)));
    assert!(b.bids[0].price < mid && mid < b.asks[0].price);
    assert!(b.bids.windows(2).all(|w| w[0].price > w[1].price));
    assert!(b.asks.windows(2).all(|w| w[0].price < w[1].price));
    assert_eq!(
        b.bid_totals,
        RawTotals {
            base: n("12975285915206404396"),
            quote: n("38819362091")
        }
    );
    assert_eq!(
        b.ask_totals,
        RawTotals {
            base: n("14414142731482926392"),
            quote: n("43362212974")
        }
    );
    assert_eq!(
        b.bids[0].quantity,
        Quantity::from_str("2.001560076200055683").unwrap()
    );
    assert_eq!(
        b.asks[0].quantity,
        Quantity::from_str("3.476023474180505005").unwrap()
    );
}

#[test]
fn standard_pair_input_buckets_and_fee() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    p.apply_mint(-100, 100, 10u128.pow(21)).unwrap();
    let cap = U256::from(10u128.pow(18));
    let b = project_l2_book(
        &p,
        Depth {
            levels: 3,
            bid_input: Some(cap),
            ask_input: Some(cap),
        },
    )
    .unwrap();
    assert_eq!(b.bid_totals.base, cap * U256::from(3));
    assert_eq!(b.ask_totals.quote, cap * U256::from(3));
    assert!(b.bids[0].price < Price::from_str("0.9995").unwrap());
    assert!(b.asks[0].price > Price::from_str("1.0005").unwrap());
}

#[test]
fn production_math_excludes_floats() {
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
        let path = entry.unwrap().path();
        let source = std::fs::read_to_string(&path).unwrap();
        assert!(
            !source.contains("f64") && !source.contains("f32"),
            "{path:?}"
        );
    }
}

#[test]
fn pool_id_uses_five_abi_words_and_protocol_fee_is_directional() {
    let mut key = UniswapV4PoolKey {
        currency0: Address::ZERO,
        currency1: Address::repeat_byte(2),
        fee: 3000,
        tick_spacing: 60,
        hooks: Address::ZERO,
        pool_manager: Address::repeat_byte(3),
        invert_pair: false,
    };
    let mut words = [0u8; 160];
    words[44..64].fill(2);
    words[92..96].copy_from_slice(&3000u32.to_be_bytes());
    words[127] = 60;
    let expected = alloy_primitives::keccak256(words);
    assert_eq!(key.pool_id().unwrap(), expected);
    key.invert_pair = true;
    assert_eq!(key.pool_id().unwrap(), expected);
    let spec = PoolSpec::V4 {
        key,
        state_view: Address::repeat_byte(4),
        chain_id: 1,
        token0_decimals: 18,
        token1_decimals: 18,
    };
    let mut p = ClmmPoolState::new(spec, Q96, 0).unwrap();
    p.apply_log(1, 1, PoolUpdate::ProtocolFee(1000 | (500 << 12)))
        .unwrap();
    assert_eq!(p.swap_fee(true), 3997);
    assert_eq!(p.swap_fee(false), 3499);
    assert_eq!(
        p.apply_log(1, 2, PoolUpdate::ProtocolFee(1001)),
        Err(ClmmError::UnsupportedFee)
    );
    assert_eq!(p.last_log_index(), Some(1));
}

#[test]
fn overflow_at_second_boundary_does_not_commit_the_first() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    p.apply_mint(-100, 100, i128::MAX as u128).unwrap();
    let saved = p.clone();
    assert_eq!(p.apply_mint(-200, 100, 2), Err(ClmmError::Liquidity));
    assert_eq!(p, saved);
}

#[test]
fn word_rounding_precedes_level_aggregation() {
    for (liquidity, fee, expected) in [(1_000, 3_000, (28, 35)), (1_000_000, 500, (29_551, 30_471))]
    {
        let PoolSpec::V3(mut s) = spec(false) else {
            unreachable!()
        };
        s.tick_spacing = 1;
        s.fee_pips = fee;
        let mut pool = ClmmPoolState::new(PoolSpec::V3(s), Q96, 0).unwrap();
        pool.apply_mint(-600, 600, liquidity).unwrap();
        let b = project_l2_book(&pool, Depth::levels(1)).unwrap();
        assert_eq!(b.asks.len(), 1);
        assert_eq!(
            b.ask_totals,
            RawTotals {
                base: U256::from(expected.0),
                quote: U256::from(expected.1)
            }
        );
        for (ticks, totals) in [
            ([255, 511, 600], b.ask_totals),
            ([-256, -512, -600], b.bid_totals),
        ] {
            let mut price = Q96;
            let mut sums = [U256::ZERO; 3];
            for (i, t) in ticks.into_iter().enumerate() {
                let target = get_sqrt_ratio_at_tick(t).unwrap();
                let step = compute_swap_step(price, target, liquidity, U256::MAX, fee).unwrap();
                if fee == 3_000 && t > 0 {
                    let (out, gross) = [(12, 14), (12, 15), (4, 6)][i];
                    assert_eq!(
                        (step.amount_out, step.amount_in + step.fee_amount),
                        (U256::from(out), U256::from(gross))
                    );
                }
                sums[0] += step.amount_in;
                sums[1] += step.amount_out;
                sums[2] += step.fee_amount;
                price = target;
            }
            if fee == 500 && ticks[0] > 0 {
                assert_eq!(sums, [30_454, 29_551, 17].map(U256::from));
            }
            let (gross, out) = if ticks[0] > 0 {
                (totals.quote, totals.base)
            } else {
                (totals.base, totals.quote)
            };
            assert_eq!((gross, out), (sums[0] + sums[2], sums[1]));
        }
        if fee == 500 {
            let capped = project_l2_book(
                &pool,
                Depth {
                    ask_input: Some(U256::from(20_000)),
                    ..Depth::levels(1)
                },
            )
            .unwrap();
            assert_eq!(capped.ask_totals.quote, U256::from(20_000));
        }
    }
}

#[test]
fn zero_liquidity_gap_has_reachable_depth_on_both_sides() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    assert_eq!(
        project_l2_book(&p, Depth::levels(1)).unwrap(),
        ProjectedBook::default()
    );
    p.apply_mint(30, 50, 10u128.pow(20)).unwrap();
    let one = project_l2_book(&p, Depth::levels(1)).unwrap();
    assert!(one.bids.is_empty());
    assert_eq!(one.ask_totals.base, n("99795224325957071"));
    p.apply_mint(-50, -30, 10u128.pow(20)).unwrap();
    assert_eq!(p.active_liquidity(), 0);
    let both = project_l2_book(&p, Depth::levels(2)).unwrap();
    assert_eq!((both.bids.len(), both.asks.len()), (1, 1));
    assert_eq!(both.bid_totals.quote, n("99795224325957071"));
    assert_eq!(both.ask_totals, one.ask_totals);
}

#[test]
fn initialized_boundary_requires_directional_tick_and_liquidity() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    p.apply_mint(-20, 20, 100).unwrap();
    p.apply_mint(-10, 10, 70).unwrap();
    for (boundary, wrong, correct) in [(10, 9, 10), (-10, -10, -11)] {
        let price = get_sqrt_ratio_at_tick(boundary).unwrap();
        let before = p.clone();
        assert_eq!(p.apply_swap(price, 170, wrong), Err(ClmmError::InvalidTick));
        assert_eq!(p.apply_swap(price, 170, correct), Err(ClmmError::Liquidity));
        assert_eq!(p, before);
        p.apply_swap(price, 100, correct).unwrap();
        p.apply_swap(get_sqrt_ratio_at_tick(30).unwrap(), 0, 30)
            .unwrap();
    }
}

#[test]
fn tick_lot_omits_only_positive_sub_lot_dust() {
    use hft_core::tick_lot::{Decimal, DecimalStep, InstrumentPrecision, LotQty, TickPrice};
    let mut grid = InstrumentPrecision::new(
        DecimalStep::new(1, 2).unwrap(),
        DecimalStep::new(1, 1).unwrap(),
        LotQty::ZERO,
        None,
        Decimal::ZERO,
        None,
    )
    .unwrap();
    let mut b = ProjectedBook::default();
    for (price, qty) in [("1.021", "1.39"), ("1.019", "1.29"), ("1.01", "0.09")] {
        b.bids.push(ports::BookLevel {
            price: Price::from_str(price).unwrap(),
            quantity: Quantity::from_str(qty).unwrap(),
        });
    }
    assert_eq!(
        b.tick_lot(&grid).unwrap().bids,
        [(TickPrice(102), LotQty(13)), (TickPrice(101), LotQty(12))]
    );
    grid.tick_size = DecimalStep::new(5, 2).unwrap();
    assert_eq!(
        b.tick_lot(&grid).unwrap().bids,
        [(TickPrice(20), LotQty(25))]
    );
    b.bids[2].price = Price(Decimal::ZERO);
    assert_eq!(b.tick_lot(&grid), Err(ClmmError::Precision));
    assert!(DecimalStep::new(0, 1).is_err());
    assert!(DecimalStep::new(-1, 1).is_err());
}

#[test]
fn amount0_overflow_uses_evm_intermediate_floor() {
    let step = compute_swap_step(
        MAX_SQRT_RATIO - U256::ONE,
        Q96,
        10u128.pow(31),
        U256::ONE << 97usize,
        0,
    )
    .unwrap();
    assert_eq!(step.sqrt_price_next, n("4999999999999999982893662875042"));
}

#[test]
fn uninitialized_boundary_respects_swap_direction_and_word_edges() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    p.apply_mint(-20, 20, 100).unwrap();
    let price = get_sqrt_ratio_at_tick(10).unwrap();
    let before = p.clone();
    assert_eq!(p.apply_swap(price, 100, 9), Err(ClmmError::InvalidTick));
    assert_eq!(p, before);
    p.apply_swap(price, 100, 10).unwrap();
    p.apply_mint(10, 20, 70).unwrap();
    assert_eq!(p.active_liquidity(), 170);

    let interior = get_sqrt_ratio_at_tick(-10).unwrap();
    assert_eq!(
        p.apply_swap(interior, 100, -11),
        Err(ClmmError::InvalidTick)
    );
    p.apply_swap(interior, 100, -10).unwrap();
    p.apply_swap(get_sqrt_ratio_at_tick(-2560).unwrap(), 0, -2561)
        .unwrap();
}

#[test]
fn leftward_word_lower_edge_requires_previous_tick() {
    let mut p = ClmmPoolState::initialized_at(spec(false), Q96, 0, 7, 4).unwrap();
    p.apply_mint(-3000, 20, 100).unwrap();
    let swap = |tick| PoolUpdate::Swap {
        sqrt_price_x96: get_sqrt_ratio_at_tick(-2560).unwrap(),
        liquidity: 100,
        tick,
    };
    let before = p.clone();
    assert_eq!(p.apply_log(8, 1, swap(-2560)), Err(ClmmError::InvalidTick));
    assert_eq!(p, before);
    assert_eq!(
        (p.last_block_number(), p.last_log_index()),
        (Some(7), Some(4))
    );
    p.apply_log(8, 1, swap(-2561)).unwrap();
    p.apply_mint(-2560, 20, 70).unwrap();
    assert_eq!(p.active_liquidity(), 100);
}

#[test]
fn unchanged_price_rejects_uninitialized_interior_crossing() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    p.apply_mint(-20, 20, 100).unwrap();
    let swap = |tick| PoolUpdate::Swap {
        sqrt_price_x96: get_sqrt_ratio_at_tick(10).unwrap(),
        liquidity: 100,
        tick,
    };
    p.apply_log(7, 4, swap(10)).unwrap();
    let before = p.clone();
    assert_eq!(p.apply_log(8, 1, swap(9)), Err(ClmmError::InvalidTick));
    assert_eq!(p, before);
    assert_eq!(
        (p.last_block_number(), p.last_log_index()),
        (Some(7), Some(4))
    );
    p.apply_mint(10, 20, 70).unwrap();
    assert_eq!(p.active_liquidity(), 170);
}

#[test]
fn unchanged_price_crosses_initialized_tick_in_both_directions() {
    let mut p = ClmmPoolState::new(spec(false), Q96, 0).unwrap();
    p.apply_mint(-20, 20, 100).unwrap();
    p.apply_mint(10, 20, 70).unwrap();
    let price = get_sqrt_ratio_at_tick(10).unwrap();
    p.apply_swap(price, 170, 10).unwrap();
    for (tick, liquidity) in [(9, 100), (10, 170)] {
        let before = p.clone();
        assert_eq!(
            p.apply_swap(price, p.active_liquidity(), tick),
            Err(ClmmError::Liquidity)
        );
        assert_eq!(p, before);
        p.apply_swap(price, liquidity, tick).unwrap();
        assert_eq!((p.current_tick(), p.active_liquidity()), (tick, liquidity));
    }
}

#[test]
fn unchanged_price_word_edges_allow_only_the_search_direction() {
    for (canonical, old, new) in [
        (-2560, -2560, -2561),
        (0, 0, -1),
        (2560, 2560, 2559),
        (-10, -11, -10),
        (2550, 2549, 2550),
    ] {
        let price = get_sqrt_ratio_at_tick(canonical).unwrap();
        let mut p = ClmmPoolState::new(spec(false), price, old).unwrap();
        p.apply_swap(price, 0, new).unwrap();
        p.apply_swap(price, 0, new).unwrap();
        let before = p.clone();
        assert_eq!(p.apply_swap(price, 0, old), Err(ClmmError::InvalidTick));
        assert_eq!(p, before);
    }
    assert_eq!(
        ClmmPoolState::new(spec(false), Q96, 2),
        Err(ClmmError::InvalidTick)
    );
}

fn extreme_pool(lower: i32, price: U256) -> ClmmPoolState {
    let PoolSpec::V3(mut s) = spec(false) else {
        unreachable!()
    };
    s.tick_spacing = 1;
    // Scale each extreme into the representable Decimal price range.
    (s.token0_decimals, s.token1_decimals) = if lower == MIN_TICK { (18, 0) } else { (0, 18) };
    let mut p = ClmmPoolState::new(PoolSpec::V3(s), price, lower).unwrap();
    p.apply_mint(lower, lower + 1, 10u128.pow(29)).unwrap();
    p
}

#[test]
fn projection_stops_at_minimum_swappable_price() {
    let p = extreme_pool(MIN_TICK, MIN_SQRT_RATIO + U256::ONE);
    let b = project_l2_book(&p, Depth::levels(1)).unwrap();
    assert!(b.bids.is_empty());
    assert_eq!(b.bid_totals, RawTotals::default());
    assert_eq!(b.asks.len(), 1);
}

#[test]
fn projection_stops_at_maximum_swappable_price() {
    let p = extreme_pool(MAX_TICK - 1, MAX_SQRT_RATIO - U256::ONE);
    let b = project_l2_book(&p, Depth::levels(1)).unwrap();
    assert!(b.asks.is_empty());
    assert_eq!(b.ask_totals, RawTotals::default());
    assert_eq!(b.bids.len(), 1);
}

#[test]
fn projection_clamps_the_last_step_before_each_endpoint() {
    for (lower, target, down) in [
        (MIN_TICK, MIN_SQRT_RATIO + U256::ONE, true),
        (MAX_TICK - 1, MAX_SQRT_RATIO - U256::ONE, false),
    ] {
        let price = (get_sqrt_ratio_at_tick(lower).unwrap()
            + get_sqrt_ratio_at_tick(lower + 1).unwrap())
            >> 1usize;
        let p = extreme_pool(lower, price);
        let b = project_l2_book(&p, Depth::levels(2)).unwrap();
        let step = compute_swap_step(
            price,
            target,
            p.active_liquidity(),
            U256::MAX,
            p.swap_fee(down),
        )
        .unwrap();
        let gross = step.amount_in + step.fee_amount;
        if down {
            assert_eq!(
                (b.bid_totals.base, b.bid_totals.quote),
                (gross, step.amount_out)
            );
        } else {
            assert_eq!(
                (b.ask_totals.quote, b.ask_totals.base),
                (gross, step.amount_out)
            );
        }
    }
}
