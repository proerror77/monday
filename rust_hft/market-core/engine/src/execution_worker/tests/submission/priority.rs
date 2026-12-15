use super::*;
use futures::StreamExt;

fn target(id: &str) -> CancelTarget {
    CancelTarget {
        order_id: OrderId(id.into()),
        symbol: Symbol::new("BTCUSDT"),
        venue: Some(VenueId::MOCK),
        account_id: None,
    }
}

#[tokio::test]
async fn emergency_promotes_queued_cancel_and_reports_it_to_both_callers() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut client = ConcurrentMockClient::new(1);
    client.slow_id = Some("A".into());
    client.hold_cancel = true;
    client.release = Some(release.clone());
    let started = client.cancel_started.clone();
    let completed = client.canceled_one.clone();
    let canceled = client.canceled.clone();
    let (_engine, queues) = crate::create_execution_queues(Default::default());
    let (tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig {
            batch_size: 1,
            ..Default::default()
        },
        queues,
        vec![Box::new(client)],
        rx,
    );
    let cancel = worker.dispatch_cancellations(vec![target("A"), target("B")]);
    let emergency = async {
        started.notified().await;
        let (reply, result) = oneshot::channel();
        tx.send(ControlCommand::EnterEmergency {
            targets: vec![target("B")],
            reply,
        })
        .unwrap();
        completed.notified().await;
        assert_eq!(*canceled.lock().unwrap(), [OrderId("B".into())]);
        release.notify_one();
        result.await.unwrap()
    };
    let (ordinary, protective) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(cancel, emergency)
    })
    .await
    .unwrap();
    assert!(ordinary.is_complete() && protective.is_complete());
    assert_eq!(
        ordinary.submitted,
        [OrderId("A".into()), OrderId("B".into())]
    );
    assert_eq!(protective.submitted, [OrderId("B".into())]);
    assert_eq!(canceled.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn saturated_control_fifo_cannot_hide_stop_or_start_admitted_sends() {
    for emergency in [false, true] {
        let client = ConcurrentMockClient::new(1);
        let placed = client.placed.clone();
        let (_engine, queues) = crate::create_execution_queues(Default::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut worker =
            ExecutionWorker::new(Default::default(), queues, vec![Box::new(client)], rx);
        worker.venue_to_client.insert(VenueId::MOCK, 0);
        let envelope = pause_readback_intent("unsent");
        let account = envelope.account_id.clone();
        let admitted = worker
            .admit_resolved_intent(envelope, 0, account, now_micros())
            .await
            .unwrap();
        let mut replies = Vec::new();
        for _ in 0..64 {
            let (reply, response) = oneshot::channel();
            tx.send(ControlCommand::SetIntake {
                enabled: true,
                reply,
            })
            .unwrap();
            replies.push(response);
        }
        let (stop, stopped) = oneshot::channel();
        let (pause, paused) = oneshot::channel();
        if emergency {
            tx.send(ControlCommand::EnterEmergency {
                targets: vec![target("resting")],
                reply: stop,
            })
            .unwrap();
        }
        tx.send(ControlCommand::SetIntake {
            enabled: false,
            reply: pause,
        })
        .unwrap();
        worker
            .drive_dispatch(&mut vec![admitted], Default::default())
            .await;
        assert!(worker.emergency_latched && !worker.accepting_intents);
        assert!(placed.lock().unwrap().is_empty());
        assert_eq!(worker.deferred_controls.len(), 64);
        assert!(
            paused.await.unwrap().is_err(),
            "no false quiescence acknowledgement"
        );
        if emergency {
            let report = stopped.await.unwrap();
            assert!(report.is_complete());
            assert_eq!(report.submitted, [OrderId("resting".into())]);
        }
        for response in replies {
            let command = worker.next_control().unwrap();
            worker.handle_control_command(command).await;
            assert!(response.await.unwrap().is_err());
        }
        assert!(!worker.accepting_intents);
    }
}

#[tokio::test]
async fn unbound_fill_parks_only_its_own_replay_source() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut client = ConcurrentMockClient::new(1);
    client.slow_id = Some("late".into());
    client.release = Some(release.clone());
    let (mut engine, mut queues) = crate::create_execution_queues(Default::default());
    let notify = Arc::new(tokio::sync::Notify::new());
    queues.set_engine_notify(notify.clone());
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        Default::default(),
        queues,
        vec![Box::new(client), Box::new(ConcurrentMockClient::new(1))],
        rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    let envelope = pause_readback_intent("late");
    let quantity = envelope.intent.quantity;
    let account = envelope.account_id.clone();
    let admitted = worker
        .admit_resolved_intent(envelope, 0, account, now_micros())
        .await
        .unwrap();
    let (announced, barrier) = oneshot::channel();
    let (ack, mut acknowledged) = oneshot::channel();
    worker.execution_streams.push(Box::pin(
        futures::stream::once(async move {
            announced.send(()).unwrap();
            IndexedExecutionStreamItem::Event {
                client_idx: 0,
                result: Ok(ExecutionEvent::Fill {
                    order_id: OrderId("late".into()),
                    price: Price(rust_decimal::Decimal::from(60)),
                    quantity,
                    timestamp: now_micros(),
                    fill_id: "private".into(),
                }),
            }
        })
        .chain(futures::stream::once(async move {
            let _ = ack.send(());
            futures::future::pending().await
        })),
    ));
    worker
        .execution_streams
        .push(Box::pin(futures::stream::once(async move {
            barrier.await.unwrap();
            IndexedExecutionStreamItem::Event {
                client_idx: 1,
                result: Ok(ExecutionEvent::ConnectionStatus {
                    connected: false,
                    timestamp: now_micros(),
                }),
            }
        })));
    let mut batch = vec![admitted];
    let dispatch = worker.drive_dispatch(&mut batch, Default::default());
    let observe = async {
        notify.notified().await;
        let mut events = Vec::new();
        engine.receive_events_into(&mut events);
        assert!(matches!(
            events.as_slice(),
            [ExecutionEvent::ConnectionStatus {
                connected: false,
                ..
            }]
        ));
        assert!(matches!(
            acknowledged.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        release.notify_one();
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(dispatch, observe)
    })
    .await
    .unwrap();
    let mut events = Vec::new();
    engine.receive_events_into(&mut events);
    assert!(matches!(
        events.as_slice(),
        [ExecutionEvent::OrderNew { .. }, ExecutionEvent::Fill { .. }]
    ));
    assert!(worker.tracked_orders.is_empty());
    assert!(worker.stream_recovery_pending);
}
