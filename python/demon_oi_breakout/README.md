# Engine 3A: Demon-Coin Spot-Led Multi-Day Coin-OI Breakout (`demon_oi_breakout`)

Standalone pure-stdlib Python runtime for Engine 3A (`E2b`) on Bybit V5 Linear USDT Perpetuals.

## Strategy Contract (`monday.demon_oi_breakout.v1`)

- **Universe**: Dynamic Bybit `Trading` pure-crypto USDT `LinearPerpetual`s excluding `BTCUSDT`, `ETHUSDT`, stables, commodities, and stock perps.
- **Regime Gate**: Closed 4h `BTCUSDT` close above 20-day EMA (`120` closed 4h bars).
- **Eligibility**: Age `>= 7d` (`42` closed 4h bars), trailing 24h turnover `>= $5M`, open interest `>= $1M`.
- **Entry Signal (Long-only, 4h close)**:
  1. 7-day coin-denominated OI expansion `>= +30%`.
  2. Trailing 24h mean Perp-Index Premium `<= 0 bps` (spot-led).
  3. 4h close strictly above prior 14-day (`84`-bar) high.
- **Ranking & Sizing**: Rank candidates by 7d coin-OI expansion descending.
  - `demon_oi_breakout_v1`: up to `4` slots x `12.5%` NAV (`50%` max gross).
  - `demon_oi_breakout_micro_100`: up to `2` slots x `25%` NAV (`50%` max gross).
- **Exits**: `-10%` hard stop, `-20%` trailing stop from post-entry peak, `168h` max hold, `24h` symbol cooldown.
- **Portfolio Risk**: `-5%` daily loss entry halt, `-15%` peak-to-trough DD emergency pause and flatten.

## Usage

```bash
python3 -m python.demon_oi_breakout.runner verify-spec --profile demon_oi_breakout_v1
python3 -m python.demon_oi_breakout.runner scan --mode shadow --profile demon_oi_breakout_v1 --state-dir /var/lib/monday-demon-oi-breakout-shadow/demon_oi_breakout_v1 --nav-usd 5000
python3 -m python.demon_oi_breakout.runner monitor --mode shadow --profile demon_oi_breakout_v1 --state-dir /var/lib/monday-demon-oi-breakout-shadow/demon_oi_breakout_v1
python3 -m python.demon_oi_breakout.runner status --state-dir /var/lib/monday-demon-oi-breakout-shadow/demon_oi_breakout_v1
```
