# Read-only Uniswap pool monitor

Enable `adapter-evm-clmm/evm-clmm` in a market-data consumer. The default feature set is empty.
Neither live binary nor runtime needs a dependency on this crate.

1. Give each pool a dedicated `VenueSymbol` and one monitor. Use the same engine for its lifetime.
2. Supply the chain-specific address allowlist, optional bytecode hashes, pool spec and exact `Initialize` block.
3. Call `verify_clmm_pool_startup` with the feed RPC client. The returned monitor cannot publish yet.
4. Call `resync`. Use an archive endpoint with block receipts from initialization through the latest head.
5. Pass consecutive headers to `process_head` after the verified tip. Feed verification binds receipts to transactions and checks blooms.
6. Run `check_window` at each window boundary. It checks the tip, active liquidity and nearest initialized tick on each side.
7. Use `snapshot` for synthetic depth. Use `append_check` to finalize a cold rollup with the monitor counters.

A fault blocks publication and triggers the engine's scoped protective cancellation.
Recovery waits for finality to reach the prior tip. It replays history and catches up through at most four rounds.
The finalized anchor and all later blocks must fit in the chain's reorg ring.
Recovery checks the latest head's hash before and after the numbered state batch.
Each finalized observation must match the staged ring. A moving tip or conflicting finality blocks publication.
The engine still requires a fresh seed and its normal hold interval.
Replay cost grows with pool age. The window check samples boundaries and cannot certify every distant tick.

Depth limits apply per side. Optional per-level caps use raw input units, including fees.
Bids consume base. Asks consume quote. Levels stop at initialized ticks or the input cap, whichever comes first.
Each bitmap word rounds input, output and fees separately. Empty ranges can lead to reachable depth.
Use `invert_pair` when token1 is the base. Raw totals retain integer units before display rounding.
Use `ProjectedBook::tick_lot` for an instrument grid. Prices round outward and sizes round down. Sub-lot quantities are omitted.

Run the offline examples from the workspace directory.

```sh
cargo test --locked -p hft-clmm-book -p adapter-evm-clmm --features evm-clmm
```
