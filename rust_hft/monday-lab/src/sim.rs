//! Shared Pure-Rust Tick-by-Tick L2 Queue Simulator & 7-Gate Ledger Emitter (`sim`).
//!
//! Used identically by both `monday_lab_gate` (36F Bybit archive) and `monday_lab_gate_v35`
//! (46F live 7-stream collector), ensuring zero fill-physics or gate-accounting drift.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use chrono::Utc;

use crate::{
    evaluate_seven_gates, CalCfg, ExitCalCfg, ExitNet44, ExperimentSpec, LedgerEntry, ModelBundle,
    TradeEv, NUM_F, UNSIGNED_MASK,
};

pub fn walk_taker_vwap(
    is_buy: bool,
    qty_needed: f64,
    bids: &BTreeMap<i64, f64>,
    asks: &BTreeMap<i64, f64>,
    tick: f64,
) -> f64 {
    let mut rem = qty_needed;
    let mut cost = 0.0;
    let mut last_px = 0.0;
    if is_buy {
        for (&pt, &q) in asks.iter() {
            let px = pt as f64 * tick;
            last_px = px;
            let take = rem.min(q);
            cost += take * px;
            rem -= take;
            if rem <= 1e-12 {
                break;
            }
        }
    } else {
        for (&pt, &q) in bids.iter().rev() {
            let px = pt as f64 * tick;
            last_px = px;
            let take = rem.min(q);
            cost += take * px;
            rem -= take;
            if rem <= 1e-12 {
                break;
            }
        }
    }
    if rem > 1e-12 && last_px > 0.0 {
        cost += rem * last_px;
    }
    cost / qty_needed.max(1e-12)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitMode {
    BreakoutFlowExit,
    HardSLFlowTrail,
    MakerTrailTP,
    BellmanHybrid,
}

impl ExitMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "HardSLFlowTrail" => ExitMode::HardSLFlowTrail,
            "MakerTrailTP" => ExitMode::MakerTrailTP,
            "BellmanHybrid" => ExitMode::BellmanHybrid,
            _ => ExitMode::BreakoutFlowExit,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingOrder {
    is_entry: bool,
    is_taker: bool,
    is_buy: bool,
    qty: f64,
    arrive_ts_ms: u64,
    placed: bool,
    limit_tick: i64,
    limit_px: f64,
    queue_ahead: f64,
    signal_mid: f64,
    start_ts_ms: u64,
    last_repeg_ms: u64,
}

#[derive(Debug, Clone)]
struct Position {
    side: f64,
    qty: f64,
    entry_px: f64,
    entry_ts_ms: u64,
    entry_fee_usd: f64,
    peak_upnl_bps: f64,
}

#[derive(Debug, Clone)]
pub struct SimOutcome {
    pub day: String,
    pub symbol: String,
    pub latency_ms: u64,
    pub is_taker_only: bool,
    pub net_pnl_usd: f64,
    pub gross_pnl_usd: f64,
    pub total_volume_usd: f64,
    pub trades: u64,
    pub wins: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub missed_entries: u64,
    pub hold_sum_secs: f64,
}

pub struct SimArm {
    exit_mode: ExitMode,
    taker_only: bool,
    latency_ms: u64,
    clip_usd: f64,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    pos: Option<Position>,
    pending: Option<PendingOrder>,
    cooldown_until_ms: u64,
    net_pnl_usd: f64,
    gross_pnl_usd: f64,
    total_volume_usd: f64,
    trades: u64,
    wins: u64,
    maker_fills: u64,
    taker_fills: u64,
    missed_entries: u64,
    hold_sum_secs: f64,
    last_spread_bps: f64,
}

impl SimArm {
    pub fn new(
        exit_mode: ExitMode,
        taker_only: bool,
        latency_ms: u64,
        clip_usd: f64,
        mf: f64,
        tf: f64,
    ) -> Self {
        Self {
            exit_mode,
            taker_only,
            latency_ms,
            clip_usd,
            maker_fee_bps: mf,
            taker_fee_bps: tf,
            pos: None,
            pending: None,
            cooldown_until_ms: 0,
            net_pnl_usd: 0.0,
            gross_pnl_usd: 0.0,
            total_volume_usd: 0.0,
            trades: 0,
            wins: 0,
            maker_fills: 0,
            taker_fills: 0,
            missed_entries: 0,
            hold_sum_secs: 0.0,
            last_spread_bps: 0.0,
        }
    }

    fn complete_fill(&mut self, ord: &PendingOrder, fill_px: f64, ts_ms: u64) {
        let notional = ord.qty * fill_px;
        let fee_bps = if ord.is_taker {
            self.taker_fee_bps
        } else {
            self.maker_fee_bps
        };
        let fee_usd = notional * fee_bps / 10_000.0;
        self.total_volume_usd += notional;
        if ord.is_taker {
            self.taker_fills += 1;
        } else {
            self.maker_fills += 1;
        }
        if ord.is_entry {
            self.pos = Some(Position {
                side: if ord.is_buy { 1.0 } else { -1.0 },
                qty: ord.qty,
                entry_px: fill_px,
                entry_ts_ms: ts_ms,
                entry_fee_usd: fee_usd,
                peak_upnl_bps: 0.0,
            });
        } else if let Some(p) = self.pos.take() {
            let gross = p.side * (fill_px - p.entry_px) * p.qty;
            let net = gross - (p.entry_fee_usd + fee_usd);
            self.gross_pnl_usd += gross;
            self.net_pnl_usd += net;
            self.trades += 1;
            if net > 0.0 {
                self.wins += 1;
            }
            self.hold_sum_secs += ts_ms.saturating_sub(p.entry_ts_ms) as f64 / 1000.0;
            self.cooldown_until_ms = ts_ms + 30_000;
        }
    }

    pub fn on_trade(&mut self, tr: &TradeEv, tick: f64) {
        let mut filled = None;
        if let Some(ref mut ord) = self.pending {
            if !ord.is_taker && ord.placed && tr.ts_ms >= ord.arrive_ts_ms {
                let tr_tick = (tr.price / tick).round() as i64;
                if ord.is_buy {
                    if tr_tick < ord.limit_tick {
                        filled = Some(ord.limit_px);
                    } else if tr_tick == ord.limit_tick && !tr.is_buy {
                        ord.queue_ahead -= tr.qty;
                        if ord.queue_ahead <= 0.0 {
                            filled = Some(ord.limit_px);
                        }
                    }
                } else if tr_tick > ord.limit_tick {
                    filled = Some(ord.limit_px);
                } else if tr_tick == ord.limit_tick && tr.is_buy {
                    ord.queue_ahead -= tr.qty;
                    if ord.queue_ahead <= 0.0 {
                        filled = Some(ord.limit_px);
                    }
                }
            }
        }
        if let Some(px) = filled {
            let ord = self.pending.take().unwrap();
            self.complete_fill(&ord, px, tr.ts_ms);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_book(
        &mut self,
        ts_ms: u64,
        bt: i64,
        bq: f64,
        at: i64,
        aq: f64,
        bids: &BTreeMap<i64, f64>,
        asks: &BTreeMap<i64, f64>,
        tick: f64,
    ) {
        let mid = 0.5 * (bt + at) as f64 * tick;
        if mid > 0.0 {
            self.last_spread_bps = ((at - bt) as f64 * tick / mid) * 10_000.0;
        }
        let mut fill_px = None;
        let mut cancel_missed = false;
        if let Some(ref mut ord) = self.pending {
            if ts_ms >= ord.arrive_ts_ms {
                if ord.is_taker {
                    fill_px = Some(walk_taker_vwap(ord.is_buy, ord.qty, bids, asks, tick));
                } else if !ord.placed {
                    if ord.is_buy {
                        ord.limit_tick = bt.min(at - 1);
                        ord.limit_px = ord.limit_tick as f64 * tick;
                        ord.queue_ahead = *bids.get(&ord.limit_tick).unwrap_or(&bq);
                    } else {
                        ord.limit_tick = at.max(bt + 1);
                        ord.limit_px = ord.limit_tick as f64 * tick;
                        ord.queue_ahead = *asks.get(&ord.limit_tick).unwrap_or(&aq);
                    }
                    ord.placed = true;
                    ord.last_repeg_ms = ts_ms;
                } else if (ord.is_buy && at <= ord.limit_tick)
                    || (!ord.is_buy && bt >= ord.limit_tick)
                {
                    fill_px = Some(ord.limit_px);
                } else {
                    let cur_lvl_q = if ord.is_buy {
                        *bids.get(&ord.limit_tick).unwrap_or(&0.0)
                    } else {
                        *asks.get(&ord.limit_tick).unwrap_or(&0.0)
                    };
                    if cur_lvl_q < ord.queue_ahead {
                        ord.queue_ahead = 0.5 * ord.queue_ahead + 0.5 * cur_lvl_q;
                    }
                    if ord.is_entry {
                        let chase_bps = (if ord.is_buy { 1.0 } else { -1.0 })
                            * (mid / ord.signal_mid - 1.0)
                            * 10_000.0;
                        if chase_bps > 4.0 || ts_ms.saturating_sub(ord.start_ts_ms) >= 12_000 {
                            cancel_missed = true;
                        } else if ts_ms.saturating_sub(ord.last_repeg_ms) >= 2_000 {
                            let desired = if ord.is_buy {
                                bt.min(at - 1)
                            } else {
                                at.max(bt + 1)
                            };
                            if desired != ord.limit_tick {
                                ord.placed = false;
                                ord.arrive_ts_ms = ts_ms + self.latency_ms;
                            }
                        }
                    } else if ts_ms.saturating_sub(ord.start_ts_ms) >= 15_000 {
                        ord.is_taker = true;
                        ord.arrive_ts_ms = ts_ms + self.latency_ms;
                    } else if ts_ms.saturating_sub(ord.last_repeg_ms) >= 2_000 {
                        let desired = if ord.is_buy {
                            bt.min(at - 1)
                        } else {
                            at.max(bt + 1)
                        };
                        if desired != ord.limit_tick {
                            ord.placed = false;
                            ord.arrive_ts_ms = ts_ms + self.latency_ms;
                        }
                    }
                }
            }
        }
        if cancel_missed {
            self.pending = None;
            self.missed_entries += 1;
        } else if let Some(px) = fill_px {
            let ord = self.pending.take().unwrap();
            self.complete_fill(&ord, px, ts_ms);
        }
    }

    /// Exact zero-loss check for whether `on_signal` will inspect `(u, pl, ps)` on this tick.
    #[inline]
    pub fn needs_signal(&self, ts_ms: u64, vol_1m: f64, vol_burst: f32, cal: &CalCfg) -> bool {
        if self.pos.is_some() {
            return true;
        }
        if self.pending.is_some() || ts_ms < self.cooldown_until_ms {
            return false;
        }
        if cal.max_spread_bps > 0.0 && self.last_spread_bps > cal.max_spread_bps {
            return false;
        }
        if cal.min_vol_1m_bps > 0.0 && vol_1m < cal.min_vol_1m_bps {
            return false;
        }
        (vol_burst as f64) >= cal.min_vol_burst_z
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_signal(
        &mut self,
        ts_ms: u64,
        mid: f64,
        vol_1m: f64,
        z36: &[f32; NUM_F],
        u: f64,
        pl: f64,
        ps: f64,
        cal: &CalCfg,
        exit_net: Option<&ExitNet44>,
        exit_cal: Option<&ExitCalCfg>,
    ) {
        let vn = vol_1m.clamp(4.0, 60.0);
        if let Some(ref mut p) = self.pos {
            let up = p.side * (mid / p.entry_px - 1.0) * 10_000.0;
            if up > p.peak_upnl_bps {
                p.peak_upnl_bps = up;
            }
            let pk = p.peak_upnl_bps;
            let hold_s = ts_ms.saturating_sub(p.entry_ts_ms) as f64 / 1000.0;
            let side = p.side;
            let qty = p.qty;
            let (mut want_exit, mut urgent_taker) = (false, false);

            match self.exit_mode {
                ExitMode::BreakoutFlowExit => {
                    let black_swan = (5.5 * vn).clamp(55.0, 130.0);
                    let fast_flow =
                        0.5 * side * (z36[0] as f64) + 0.5 * side * (z36[10] as f64);
                    if up <= -black_swan || hold_s >= 1200.0 {
                        want_exit = true;
                        urgent_taker = up <= -black_swan;
                    } else if (hold_s >= 16.0 && side * u <= -0.15 && fast_flow <= -0.45)
                        || (pk >= 2.2 * vn
                            && (pk - up) >= (0.40 * pk).max(8.0)
                            && fast_flow <= -0.20)
                    {
                        want_exit = true;
                    }
                }
                ExitMode::HardSLFlowTrail => {
                    let hsl = (2.8 * vn).clamp(24.0, 65.0);
                    let tarm = (3.0 * vn).clamp(24.0, 75.0);
                    if up <= -hsl || (pk >= tarm && up <= pk - (0.35 * pk).max(10.0)) {
                        want_exit = true;
                        urgent_taker = true;
                    } else if (hold_s >= 60.0 && side * u <= -0.80) || hold_s >= 1200.0 {
                        want_exit = true;
                    }
                }
                ExitMode::MakerTrailTP => {
                    // Matches our live-deployed Crypto upgrade:
                    //   - HardSL -> immediate IOC Taker
                    //   - Trailing-TP (> +5bp) -> PostOnly Maker Chase (escalates to IOC after 15s)
                    //   - Trailing-TP (<= +5bp floor) -> immediate IOC safety net
                    let hsl = (2.2 * vn).clamp(22.0, 65.0);
                    let tarm = (2.2 * vn).clamp(25.0, 75.0);
                    let giveback = (0.35 * pk).max(10.0);
                    if up <= -hsl {
                        want_exit = true;
                        urgent_taker = true;
                    } else if pk >= tarm && up <= pk - giveback {
                        want_exit = true;
                        urgent_taker = up <= 5.0;
                    } else if (hold_s >= 60.0 && side * u <= -0.80) || hold_s >= 600.0 {
                        want_exit = true;
                    }
                }
                ExitMode::BellmanHybrid => {
                    let hsl = (2.8 * vn).clamp(24.0, 65.0);
                    if up <= -hsl {
                        want_exit = true;
                        urgent_taker = true;
                    } else if hold_s >= 1200.0 {
                        want_exit = true;
                    } else if let (Some(enet), Some(ecal)) = (exit_net, exit_cal) {
                        if hold_s >= ecal.min_hold_secs {
                            let (p_dir, p_opp) = if side > 0.0 { (pl, ps) } else { (ps, pl) };
                            let mut phi = [0.0f32; 44];
                            for c in 0..NUM_F {
                                phi[c] = if UNSIGNED_MASK[c] {
                                    z36[c]
                                } else {
                                    (side as f32) * z36[c]
                                };
                            }
                            phi[36] = (side * u) as f32;
                            phi[37] = (p_dir - p_opp) as f32;
                            phi[38] = p_opp as f32;
                            phi[39] = (up / vn).clamp(-6.0, 8.0) as f32;
                            phi[40] = ((pk - up) / vn).clamp(0.0, 6.0) as f32;
                            phi[41] = (pk / vn).clamp(0.0, 8.0) as f32;
                            phi[42] = (1.0 + hold_s / 60.0).ln().clamp(0.0, 4.0) as f32;
                            phi[43] = (vn / 15.0).ln().clamp(-2.0, 2.0) as f32;
                            let (pm, _) = enet.predict(&phi);
                            if pm >= ecal.maker_thresh {
                                want_exit = true;
                            }
                        }
                    }
                }
            }
            if self.taker_only && want_exit {
                urgent_taker = true;
            }
            if want_exit {
                let need_rep = match &self.pending {
                    None => true,
                    Some(ord) => urgent_taker && !ord.is_taker,
                };
                if need_rep {
                    self.pending = Some(PendingOrder {
                        is_entry: false,
                        is_taker: urgent_taker,
                        is_buy: side < 0.0,
                        qty,
                        arrive_ts_ms: ts_ms + self.latency_ms,
                        placed: false,
                        limit_tick: 0,
                        limit_px: 0.0,
                        queue_ahead: 0.0,
                        signal_mid: mid,
                        start_ts_ms: ts_ms,
                        last_repeg_ms: ts_ms,
                    });
                }
            }
            return;
        }

        if self.pending.is_some() || ts_ms < self.cooldown_until_ms {
            return;
        }
        if cal.max_spread_bps > 0.0 && self.last_spread_bps > cal.max_spread_bps {
            return;
        }
        if cal.min_vol_1m_bps > 0.0 && vol_1m < cal.min_vol_1m_bps {
            return;
        }
        let scaled = (u * vn * cal.pred_bps_mult).abs().min(120.0);
        let vol_burst = z36[32] as f64;
        let side = if vol_burst >= cal.min_vol_burst_z
            && u >= cal.u_thresh
            && scaled >= cal.bps_hurdle
            && pl >= cal.prob_floor
            && (pl - ps) >= cal.prob_edge
        {
            1.0
        } else if vol_burst >= cal.min_vol_burst_z
            && u <= -cal.u_thresh
            && scaled >= cal.bps_hurdle
            && ps >= cal.prob_floor
            && (ps - pl) >= cal.prob_edge
        {
            -1.0
        } else {
            0.0
        };
        if side != 0.0 {
            self.pending = Some(PendingOrder {
                is_entry: true,
                is_taker: self.taker_only,
                is_buy: side > 0.0,
                qty: self.clip_usd / mid.max(1e-9),
                arrive_ts_ms: ts_ms + self.latency_ms,
                placed: false,
                limit_tick: 0,
                limit_px: 0.0,
                queue_ahead: 0.0,
                signal_mid: mid,
                start_ts_ms: ts_ms,
                last_repeg_ms: ts_ms,
            });
        }
    }

    pub fn force_eod_close(
        &mut self,
        ts_ms: u64,
        bids: &BTreeMap<i64, f64>,
        asks: &BTreeMap<i64, f64>,
        tick: f64,
    ) {
        self.pending = None;
        if let Some(p) = self.pos.clone() {
            let is_buy = p.side < 0.0;
            let vwap = walk_taker_vwap(is_buy, p.qty, bids, asks, tick);
            let ord = PendingOrder {
                is_entry: false,
                is_taker: true,
                is_buy,
                qty: p.qty,
                arrive_ts_ms: ts_ms,
                placed: true,
                limit_tick: 0,
                limit_px: vwap,
                queue_ahead: 0.0,
                signal_mid: vwap,
                start_ts_ms: ts_ms,
                last_repeg_ms: ts_ms,
            };
            self.complete_fill(&ord, vwap, ts_ms);
        }
    }

    pub fn into_outcome(self, day: &str, symbol: &str) -> SimOutcome {
        SimOutcome {
            day: day.to_string(),
            symbol: symbol.to_string(),
            latency_ms: self.latency_ms,
            is_taker_only: self.taker_only,
            net_pnl_usd: self.net_pnl_usd,
            gross_pnl_usd: self.gross_pnl_usd,
            total_volume_usd: self.total_volume_usd,
            trades: self.trades,
            wins: self.wins,
            maker_fills: self.maker_fills,
            taker_fills: self.taker_fills,
            missed_entries: self.missed_entries,
            hold_sum_secs: self.hold_sum_secs,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_and_emit_verdict(
    outcomes: &[SimOutcome],
    spec: &ExperimentSpec,
    bundle: &ModelBundle,
    model_sha256: String,
    ensemble_size: usize,
    holdout_labels: Vec<String>,
    ledger_path: &Path,
    report_out: Option<&Path>,
    banner_version: &str,
) -> Result<LedgerEntry, Box<dyn std::error::Error>> {
    let agg = |lat: u64, taker_only: bool| -> (f64, f64, f64, u64, u64, u64, u64, f64) {
        let (mut net, mut grs, mut vol) = (0.0, 0.0, 0.0);
        let (mut tr, mut w, mut mkr, mut tkr, mut hs) = (0, 0, 0, 0, 0.0);
        for o in outcomes
            .iter()
            .filter(|o| o.latency_ms == lat && o.is_taker_only == taker_only)
        {
            net += o.net_pnl_usd;
            grs += o.gross_pnl_usd;
            vol += o.total_volume_usd;
            tr += o.trades;
            w += o.wins;
            mkr += o.maker_fills;
            tkr += o.taker_fills;
            hs += o.hold_sum_secs;
        }
        (net, grs, vol, tr, w, mkr, tkr, hs)
    };

    let (n12, _g12, v12, tr12, w12, m12, t12, h12) = agg(12, false);
    let (n25, _, _, _, _, _, _, _) = agg(25, false);
    let (n50, _, _, _, _, _, _, _) = agg(50, false);
    let (ntkr, gtkr, vtkr, _, _, _, _, _) = agg(12, true);

    let mut per_sym: HashMap<String, f64> = HashMap::new();
    let mut per_day: HashMap<String, f64> = HashMap::new();
    for o in outcomes
        .iter()
        .filter(|o| o.latency_ms == 12 && !o.is_taker_only)
    {
        *per_sym.entry(o.symbol.clone()).or_insert(0.0) += o.net_pnl_usd;
        *per_day.entry(o.day.clone()).or_insert(0.0) += o.net_pnl_usd;
    }

    let tot_syms = per_sym.len();
    let pos_syms = per_sym.values().filter(|&&v| v > 1e-9).count();
    let best_sym = per_sym
        .values()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max)
        .max(0.0);
    let worst_sym = per_sym.values().cloned().fold(f64::INFINITY, f64::min);
    let worst_sym = if worst_sym.is_finite() { worst_sym } else { 0.0 };
    let ex_best = n12 - best_sym;

    let n_days = per_day.len();
    let pos_days = per_day.values().filter(|&&v| v > 1e-9).count();

    let net_bps_12 = if v12 > 0.0 { n12 / v12 * 10_000.0 } else { 0.0 };
    let tkr_gross_bps = if vtkr > 0.0 {
        gtkr / vtkr * 10_000.0
    } else {
        0.0
    };
    let tkr_net_bps = if vtkr > 0.0 {
        ntkr / vtkr * 10_000.0
    } else {
        0.0
    };

    let verdict = evaluate_seven_gates(
        &spec.gate,
        n_days,
        pos_days,
        n12,
        n50,
        pos_syms,
        tot_syms,
        ex_best,
        tkr_gross_bps,
        tkr_net_bps,
        worst_sym,
    );

    let entry = LedgerEntry {
        timestamp_utc: Utc::now().to_rfc3339(),
        experiment_id: spec.experiment_id.clone(),
        track: spec.track.clone(),
        model_name: bundle.name.clone(),
        model_sha256,
        arch: bundle.arch.clone(),
        ensemble_size,
        holdout_days: holdout_labels,
        primary_arm: spec.exit_mode.clone(),
        net_pnl_12ms_usd: (n12 * 1000.0).round() / 1000.0,
        net_bps_12ms: (net_bps_12 * 100.0).round() / 100.0,
        net_pnl_25ms_usd: (n25 * 1000.0).round() / 1000.0,
        net_pnl_50ms_usd: (n50 * 1000.0).round() / 1000.0,
        taker_only_net_usd: (ntkr * 1000.0).round() / 1000.0,
        taker_only_gross_bps: (tkr_gross_bps * 100.0).round() / 100.0,
        trades_12ms: tr12,
        win_rate_pct: if tr12 > 0 {
            (w12 as f64 / tr12 as f64 * 1000.0).round() / 10.0
        } else {
            0.0
        },
        maker_ratio_pct: if m12 + t12 > 0 {
            (m12 as f64 / (m12 + t12) as f64 * 1000.0).round() / 10.0
        } else {
            0.0
        },
        avg_hold_secs: if tr12 > 0 {
            (h12 / tr12 as f64).round()
        } else {
            0.0
        },
        pos_symbols: format!("{pos_syms}/{tot_syms}"),
        pos_days: format!("{pos_days}/{n_days}"),
        worst_symbol_usd: (worst_sym * 1000.0).round() / 1000.0,
        ex_best_symbol_usd: (ex_best * 1000.0).round() / 1000.0,
        verdict: verdict.clone(),
    };

    if let Some(parent) = ledger_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut lf = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger_path)?;
    writeln!(lf, "{}", serde_json::to_string(&entry)?)?;

    let mut report = String::new();
    report.push_str(&format!(
        "\n=== MONDAY LITE {banner_version} AUTOMATED GATE VERDICT: [{}] ({}/{}) ===\n",
        verdict.decision, verdict.passed_count, verdict.total_gates
    ));
    report.push_str(&format!(
        "Experiment: {} | Track: {} | Model: {} ({}x ensemble, {}, {}F)\n",
        entry.experiment_id,
        entry.track,
        entry.model_name,
        entry.ensemble_size,
        entry.arch,
        bundle.feature_dim.unwrap_or(NUM_F)
    ));
    report.push_str(&format!(
        "12ms Net: ${:+.3} ({:+.2} bps) | 25ms: ${:+.3} | 50ms: ${:+.3} | 100% Taker: ${:+.3} (gross {:+.2} bps)\n",
        entry.net_pnl_12ms_usd,
        entry.net_bps_12ms,
        entry.net_pnl_25ms_usd,
        entry.net_pnl_50ms_usd,
        entry.taker_only_net_usd,
        entry.taker_only_gross_bps
    ));
    report.push_str(&format!(
        "Trades: {} | WR: {:.1}% | Maker: {:.1}% | Hold: {:.0}s | PosSyms: {} | PosDays: {}\n\n",
        entry.trades_12ms,
        entry.win_rate_pct,
        entry.maker_ratio_pct,
        entry.avg_hold_secs,
        entry.pos_symbols,
        entry.pos_days
    ));
    for c in &verdict.checks {
        report.push_str(&format!(
            "  [{}] Gate {}: {:<36} | obs=({}) | req=({})\n",
            if c.passed { "PASS" } else { "FAIL" },
            c.id,
            c.name,
            c.observed,
            c.threshold
        ));
    }
    report.push_str("\nPer-Day Net PnL (12ms):\n");
    let mut dkeys: Vec<&String> = per_day.keys().collect();
    dkeys.sort();
    for dk in dkeys {
        report.push_str(&format!("  {dk}: ${:+.3}\n", per_day[dk]));
    }
    report.push_str("\nPer-Symbol Net PnL (12ms):\n");
    let mut skeys: Vec<&String> = per_sym.keys().collect();
    skeys.sort();
    for sk in skeys {
        report.push_str(&format!("  {:<12}: ${:+.3}\n", sk, per_sym[sk]));
    }

    println!("{report}");
    if let Some(ro) = report_out {
        if let Some(p) = ro.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(ro, &report)?;
    }
    Ok(entry)
}
