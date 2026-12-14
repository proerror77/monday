#![forbid(unsafe_code)]

use crate::*;
use alloy_primitives::U256;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickLiquidity {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
}

impl TickLiquidity {
    pub(crate) fn cross(self, liquidity: u128, down: bool) -> Result<u128, ClmmError> {
        let magnitude = self.liquidity_net.unsigned_abs();
        if down == (self.liquidity_net > 0) {
            liquidity.checked_sub(magnitude)
        } else {
            liquidity.checked_add(magnitude)
        }
        .ok_or(ClmmError::Liquidity)
    }

    fn modified(self, delta: i128, lower: bool) -> Result<Self, ClmmError> {
        let gross = self
            .liquidity_gross
            .checked_add_signed(delta)
            .ok_or(ClmmError::Liquidity)?;
        let net = if lower {
            self.liquidity_net.checked_add(delta)
        } else {
            self.liquidity_net.checked_sub(delta)
        }
        .ok_or(ClmmError::Liquidity)?;
        if net.unsigned_abs() > gross {
            return Err(ClmmError::Liquidity);
        }
        Ok(Self {
            liquidity_gross: gross,
            liquidity_net: net,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub enum PoolUpdate {
    ProtocolFee(u32),
    Modify {
        lower: i32,
        upper: i32,
        delta: i128,
    },
    Swap {
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClmmPoolState {
    pub(crate) spec: PoolSpec,
    pub(crate) sqrt_price_x96: U256,
    pub(crate) current_tick: i32,
    pub(crate) active_liquidity: u128,
    protocol_fee: u32,
    cursor: Option<(u64, u64)>,
    pub(crate) ticks: BTreeMap<i32, TickLiquidity>,
    words: BTreeMap<i32, U256>,
}

impl ClmmPoolState {
    pub fn new(spec: PoolSpec, price: U256, tick: i32) -> Result<Self, ClmmError> {
        spec.validate()?;
        let mut pool = Self {
            spec,
            sqrt_price_x96: price,
            current_tick: tick,
            active_liquidity: 0,
            protocol_fee: 0,
            cursor: None,
            ticks: BTreeMap::new(),
            words: BTreeMap::new(),
        };
        pool.apply_swap(price, 0, tick)?;
        Ok(pool)
    }

    pub fn initialized_at(
        spec: PoolSpec,
        price: U256,
        tick: i32,
        block: u64,
        index: u64,
    ) -> Result<Self, ClmmError> {
        if get_tick_at_sqrt_ratio(price)? != tick {
            return Err(ClmmError::InvalidTick);
        }
        let mut state = Self::new(spec, price, tick)?;
        state.cursor = Some((block, index));
        Ok(state)
    }

    pub fn protocol_fee(&self) -> u32 {
        self.protocol_fee
    }
    pub fn swap_fee(&self, down: bool) -> u32 {
        let protocol = if down {
            self.protocol_fee & 4095
        } else {
            self.protocol_fee >> 12
        };
        let lp = self.spec.fee();
        lp + protocol - (lp * protocol / FEE_DENOMINATOR)
    }

    pub fn spec(&self) -> PoolSpec {
        self.spec
    }
    pub fn sqrt_price_x96(&self) -> U256 {
        self.sqrt_price_x96
    }
    pub fn current_tick(&self) -> i32 {
        self.current_tick
    }
    pub fn active_liquidity(&self) -> u128 {
        self.active_liquidity
    }
    pub fn last_block_number(&self) -> Option<u64> {
        self.cursor.map(|c| c.0)
    }
    pub fn last_log_index(&self) -> Option<u64> {
        self.cursor.map(|c| c.1)
    }
    pub fn ticks(&self) -> &BTreeMap<i32, TickLiquidity> {
        &self.ticks
    }

    pub fn apply_log(
        &mut self,
        block: u64,
        index: u64,
        change: PoolUpdate,
    ) -> Result<(), ClmmError> {
        if self.cursor.is_some_and(|c| c >= (block, index)) {
            return Err(ClmmError::Stale);
        }
        match change {
            PoolUpdate::ProtocolFee(value) => {
                if self.spec.protocol() != ClmmProtocol::UniswapV4
                    || value & 4095 > 1000
                    || value >> 12 > 1000
                {
                    return Err(ClmmError::UnsupportedFee);
                }
                self.protocol_fee = value;
            }
            PoolUpdate::Modify {
                lower,
                upper,
                delta,
            } => self.apply_modify_liquidity(lower, upper, delta)?,
            PoolUpdate::Swap {
                sqrt_price_x96,
                liquidity,
                tick,
            } => self.apply_swap(sqrt_price_x96, liquidity, tick)?,
        }
        self.cursor = Some((block, index));
        Ok(())
    }

    pub fn apply_mint(&mut self, lower: i32, upper: i32, amount: u128) -> Result<(), ClmmError> {
        self.apply_modify_liquidity(
            lower,
            upper,
            i128::try_from(amount).map_err(|_| ClmmError::Liquidity)?,
        )
    }
    pub fn apply_burn(&mut self, lower: i32, upper: i32, amount: u128) -> Result<(), ClmmError> {
        self.apply_modify_liquidity(
            lower,
            upper,
            -i128::try_from(amount).map_err(|_| ClmmError::Liquidity)?,
        )
    }
    pub fn apply_modify_liquidity(
        &mut self,
        lower: i32,
        upper: i32,
        delta: i128,
    ) -> Result<(), ClmmError> {
        let spacing = self.spec.spacing();
        if lower >= upper
            || lower < MIN_TICK
            || upper > MAX_TICK
            || lower % spacing != 0
            || upper % spacing != 0
        {
            return Err(ClmmError::InvalidTick);
        }
        let updated = |t, lo| {
            self.ticks
                .get(&t)
                .copied()
                .unwrap_or_default()
                .modified(delta, lo)
        };
        let a = updated(lower, true)?;
        let b = updated(upper, false)?;
        if (lower..upper).contains(&self.current_tick) {
            self.active_liquidity = self
                .active_liquidity
                .checked_add_signed(delta)
                .ok_or(ClmmError::Liquidity)?;
        }
        self.set_tick(lower, a);
        self.set_tick(upper, b);
        Ok(())
    }

    pub fn apply_swap(&mut self, price: U256, liquidity: u128, tick: i32) -> Result<(), ClmmError> {
        if price >= MAX_SQRT_RATIO || !(MIN_TICK..MAX_TICK).contains(&tick) {
            return Err(ClmmError::InvalidTick);
        }
        let canonical = get_tick_at_sqrt_ratio(price)?;
        let spacing = self.spec.spacing();
        let boundary = canonical % spacing == 0 && get_sqrt_ratio_at_tick(canonical)? == price;
        // Only the far edge of a bitmap search can trigger a crossing without
        // an initialized tick: bit 0 going left, bit 255 going right.
        let can_cross = |edge| {
            boundary
                && ((canonical / spacing).rem_euclid(256) == edge
                    || self.ticks.contains_key(&canonical))
        };
        let valid = match price.cmp(&self.sqrt_price_x96) {
            std::cmp::Ordering::Greater => tick == canonical,
            std::cmp::Ordering::Less => tick == canonical - i32::from(can_cross(0)),
            // new() also uses this path to validate the initial snapshot.
            std::cmp::Ordering::Equal if tick == self.current_tick => {
                tick == canonical || (boundary && tick == canonical - 1)
            }
            std::cmp::Ordering::Equal => {
                (self.current_tick == canonical && tick == canonical - 1 && can_cross(0))
                    || (self.current_tick == canonical - 1 && tick == canonical && can_cross(255))
            }
        };
        if !valid {
            return Err(ClmmError::InvalidTick);
        }
        // The event must conserve all liquidity across the crossed boundaries.
        let down = tick < self.current_tick;
        let range = (
            std::ops::Bound::Excluded(self.current_tick.min(tick)),
            std::ops::Bound::Included(self.current_tick.max(tick)),
        );
        let mut crossed = self.ticks.range(range);
        let expected = if down {
            crossed
                .rev()
                .try_fold(self.active_liquidity, |l, (_, t)| t.cross(l, true))?
        } else {
            crossed.try_fold(self.active_liquidity, |l, (_, t)| t.cross(l, false))?
        };
        if expected != liquidity {
            return Err(ClmmError::Liquidity);
        }
        self.sqrt_price_x96 = price;
        self.current_tick = tick;
        self.active_liquidity = liquidity;
        Ok(())
    }

    fn set_tick(&mut self, tick: i32, value: TickLiquidity) {
        let compressed = tick / self.spec.spacing();
        let word = compressed.div_euclid(256);
        let bit = compressed.rem_euclid(256) as usize;
        let bits = self.words.entry(word).or_default();
        let initialized = value.liquidity_gross != 0;
        bits.set_bit(bit, initialized);
        if bits.is_zero() {
            self.words.remove(&word);
        }
        if initialized {
            self.ticks.insert(tick, value);
        } else {
            self.ticks.remove(&tick);
        }
    }

    /// Search at or below the current tick when moving left, strictly above when moving right.
    pub fn next_initialized_tick(&self, tick: i32, down: bool) -> Option<i32> {
        if down {
            self.ticks.range(..=tick).next_back().map(|(&t, _)| t)
        } else {
            use std::ops::Bound::{Excluded, Unbounded};
            self.ticks
                .range((Excluded(tick), Unbounded))
                .next()
                .map(|(&t, _)| t)
        }
    }

    /// Return the closest initialized tick or the far edge of this bitmap word.
    /// Rightward searches start at the next compressed tick, including bit zero.
    pub(crate) fn next_initialized_tick_within_one_word(
        &self,
        tick: i32,
        down: bool,
    ) -> (i32, bool) {
        let spacing = self.spec.spacing();
        let start = tick.div_euclid(spacing) + i32::from(!down);
        let word = start.div_euclid(256);
        let bit = start.rem_euclid(256) as usize;
        let mask = if down {
            U256::MAX >> (255 - bit)
        } else {
            U256::MAX << bit
        };
        let bits = self.words.get(&word).copied().unwrap_or_default() & mask;
        let initialized = !bits.is_zero();
        let offset = if down {
            255usize.saturating_sub(bits.leading_zeros())
        } else {
            bits.trailing_zeros().min(255)
        };
        ((word * 256 + offset as i32) * spacing, initialized)
    }
}
