use super::*;
use crate::system_builder::CpuAffinityConfig;

#[test]
fn cpu_affinity_effective_spin_wait_defaults_when_pinned_and_honors_override() {
    assert_eq!(CpuAffinityConfig::default().effective_spin_wait_us(), 0);
    assert_eq!(
        CpuAffinityConfig::default().effective_execution_spin_wait_us(),
        0
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: Some(2),
            execution_core: None,
            spin_wait_us: None,
            execution_spin_wait_us: None,
        }
        .effective_spin_wait_us(),
        100
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: Some(2),
            execution_core: None,
            spin_wait_us: Some(0),
            execution_spin_wait_us: None,
        }
        .effective_spin_wait_us(),
        0
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: None,
            execution_core: None,
            spin_wait_us: Some(250),
            execution_spin_wait_us: None,
        }
        .effective_spin_wait_us(),
        250
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: Some(2),
            execution_core: Some(3),
            spin_wait_us: None,
            execution_spin_wait_us: None,
        }
        .effective_execution_spin_wait_us(),
        100
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: Some(2),
            execution_core: Some(3),
            spin_wait_us: Some(75),
            execution_spin_wait_us: None,
        }
        .effective_execution_spin_wait_us(),
        75
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: None,
            execution_core: Some(3),
            spin_wait_us: Some(75),
            execution_spin_wait_us: Some(0),
        }
        .effective_execution_spin_wait_us(),
        0
    );
    assert_eq!(
        CpuAffinityConfig {
            engine_core: None,
            execution_core: None,
            spin_wait_us: None,
            execution_spin_wait_us: Some(150),
        }
        .effective_execution_spin_wait_us(),
        150
    );
}

#[tokio::test]
async fn adaptive_spin_wakeup_never_misses_signals_across_spin_and_park_boundaries() {
    let notify = Arc::new(Notify::new());
    let flag = Arc::new(AtomicBool::new(false));

    // 1. Pre-signaled flag wakes immediately without parking.
    flag.store(true, Ordering::Release);
    assert!(wait_for_engine_wakeup(&notify, &flag, 200, 50).await);
    assert!(!flag.load(Ordering::Acquire));

    // 2. Concurrent signal arriving inside spin window wakes cleanly with zero lost wakeups.
    for delay_us in [0_u64, 20, 50, 500] {
        let n = Arc::clone(&notify);
        let f = Arc::clone(&flag);
        let producer = tokio::spawn(async move {
            if delay_us > 0 {
                tokio::time::sleep(std::time::Duration::from_micros(delay_us)).await;
            }
            f.store(true, Ordering::Release);
            n.notify_one();
        });
        let woken = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            wait_for_engine_wakeup(&notify, &flag, 150, 50),
        )
        .await
        .expect("wakeup must never hang or drop across spin/park boundary");
        assert!(woken);
        producer.await.unwrap();
    }
}
