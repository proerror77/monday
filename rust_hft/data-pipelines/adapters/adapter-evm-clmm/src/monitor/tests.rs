#![forbid(unsafe_code)]

use super::*;
use crate::{support::*, verify_clmm_pool_startup};

#[tokio::test]
async fn every_finality_observation_must_match_the_staged_ring() {
    let cfg = config(true, 1);
    let (rpc, ctl) = mock(cfg.spec).await;
    let mut m = verify_clmm_pool_startup(rpc, cfg).await.unwrap();
    let mut e = Engine::new_deterministic(Default::default(), 1_000_000);
    let key = instrument();
    e.register_feed_symbol(key.venue, key.symbol.clone());
    m.resync(&mut e, 1_000_000).await.unwrap();
    let pool = m.live.pool.clone();
    let old = m.live.processor.reorg_ring().tip().unwrap().clone();
    let anchor = (100, hash(100));
    let conflict = (100, B256::repeat_byte(0xab));
    let advance = (101, hash(101));
    let rollback = (99, hash(99));
    for (head, before, after) in [
        (100, anchor, conflict),
        (100, anchor, advance),
        (101, conflict, anchor),
        (101, anchor, conflict),
        (101, rollback, anchor),
        (101, anchor, rollback),
        (101, advance, anchor),
        (101, (101, B256::ZERO), advance),
        (101, advance, (102, hash(102))),
    ] {
        {
            let mut c = ctl.lock().unwrap();
            c.latest = Some(head);
            c.finality_reads = [anchor, before, after].into();
            c.window_heights.clear();
        }
        assert!(
            m.resync(&mut e, 2_000_000).await.is_err(),
            "{head} {before:?} {after:?}"
        );
        assert!(ctl.lock().unwrap().finality_reads.is_empty());
        assert_eq!(ctl.lock().unwrap().window_heights, [head]);
        assert!(m.state().is_none());
        assert!(e.feed_validity().is_external_fault_latched(&key));
        assert_eq!(m.live.tip, Some(anchor));
        assert_eq!(m.live.finalized, Some(anchor));
        assert_eq!(m.metrics().last_verified_block, 100);
        assert_eq!(m.live.pool, pool);
        let ring = m.live.processor.reorg_ring();
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.tip(), Some(&old));
    }
    // Stage a new block before overflowing the ring. No partial replay may escape.
    let overflow = anchor.0 + m.profile.reorg_ring_capacity as u64;
    ctl.lock().unwrap().latest_reads = [101, overflow].into();
    assert!(matches!(
        m.resync(&mut e, 2_500_000).await,
        Err(Error::Invalid(
            "latest rolled back, forked or exceeds recovery capacity"
        ))
    ));
    assert!(m.latched);
    assert!(e.feed_validity().is_external_fault_latched(&key));
    assert_eq!(m.live.tip, Some(anchor));
    assert_eq!(m.live.finalized, Some(anchor));
    assert_eq!(m.metrics().last_verified_block, 100);
    assert_eq!(m.live.pool, pool);
    assert_eq!(m.live.processor.reorg_ring().len(), 1);
    assert_eq!(m.live.processor.reorg_ring().tip(), Some(&old));

    // Finality can advance within the checked window, even across catch-up rounds.
    {
        let mut c = ctl.lock().unwrap();
        c.latest_reads = [101, 102].into();
        c.latest = Some(102);
        c.finality_reads = [anchor, anchor, advance].into();
    }
    m.resync(&mut e, 3_000_000).await.unwrap();
    assert!(!e.feed_validity().is_external_fault_latched(&key));
    assert_eq!(m.live.finalized, Some(advance));
    assert_eq!(m.metrics().last_verified_block, 102);
    assert_eq!(m.live.tip, Some((102, hash(102))));
    assert_eq!(m.live.processor.reorg_ring().len(), 3);
}
