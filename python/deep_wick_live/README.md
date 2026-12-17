# Monday Deep Wick LiveSmall Runtime

Passive flash-wick execution engine for Bybit V5 Linear USDT perpetuals (`monday.deep_wick_live.v1`).

## Mechanism

- Monitors `BTCUSDT` (read-only systemic crash reference) and 36 liquid Bybit USDT perpetuals over public WebSocket (`tickers` + `kline.1`).
- Keeps zero resting entry orders on Bybit during normal trading.
- Arms a single `PostOnly` Buy limit at `-180 bp` (`deep_wick_180_micro`, `$45` clip) or `-200 bp` (`deep_wick_200_micro`, `$35` clip) only after live price dips past the stage-1 trigger (`-105 bp` / `-120 bp`), bounded strictly by `max_concurrent = 3` across combined open positions and resting entries.
- Immediately places a `PostOnly` `reduceOnly` Sell take-profit at `+180 bp` (`+200 bp`) upon fill, with a `60m` maximum hold timeout and `-800 bp` catastrophic tail stop.
- Halts new entries and cancels resting entry bids when the systemic waterfall breaker (`cb_moderate`) fires or live Bybit UTA daily equity drops by `-$5.00`.
- Enforces signed HMAC-SHA256 `LiveSmallEnvelope` verification, One-Way Mode, and order/slippage limits on every order path.
