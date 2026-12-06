use std::sync::Barrier;
use std::thread;

use super::*;
use crate::model::{Direction, Model};

fn title(block: BlockId, n: usize) -> Event {
    Event::TitleChanged {
        block,
        title: format!("t{n}"),
    }
}

fn event(d: Delivery) -> Envelope {
    match d {
        Delivery::Event(e) => e,
        Delivery::Lagged { missed } => panic!("unexpected lag of {missed}"),
    }
}

fn drain(sub: &Subscription) -> Vec<Delivery> {
    std::iter::from_fn(|| sub.try_recv().ok()).collect()
}

#[test]
fn fans_out_to_every_subscriber_in_order() {
    let bus = EventBus::new();
    let subs: Vec<_> = (0..3).map(|_| bus.subscribe(Filter::all())).collect();
    let block = BlockId::new();
    let seqs: Vec<u64> = (0..5).map(|n| bus.publish(title(block, n))).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    for sub in &subs {
        let got: Vec<_> = drain(sub).into_iter().map(event).collect();
        let want: Vec<_> = (0..5)
            .map(|n| Envelope {
                seq: n as u64 + 1,
                event: title(block, n),
            })
            .collect();
        assert_eq!(got, want);
    }
}

#[test]
fn subscribers_see_only_later_events() {
    let bus = EventBus::new();
    let block = BlockId::new();
    bus.publish(title(block, 0));
    let sub = bus.subscribe(Filter::all());
    assert_eq!(sub.try_recv(), Err(TryRecvError::Empty));
    bus.publish(title(block, 1));
    assert_eq!(event(sub.try_recv().unwrap()).seq, 2);
}

#[test]
fn concurrent_publishers_give_one_order() {
    let bus = EventBus::new();
    let a = bus.subscribe(Filter::all());
    let b = bus.subscribe(Filter::all());
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let bus = bus.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let block = BlockId::new();
                barrier.wait();
                for n in 0..200 {
                    bus.publish(title(block, n));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let a: Vec<_> = drain(&a).into_iter().map(event).collect();
    let b: Vec<_> = drain(&b).into_iter().map(event).collect();
    assert_eq!(a.len(), 800);
    assert_eq!(a, b);
    assert!(a.iter().zip(1..).all(|(e, seq)| e.seq == seq));
}

#[test]
fn filters_by_object() {
    let bus = EventBus::new();
    let mut model = Model::<()>::new();
    let one = model.create_session(None);
    let two = model.create_session(None);

    let by_block = bus.subscribe(Filter::all().object(one.block));
    let by_session = bus.subscribe(Filter::all().object(one.session));
    let by_either = bus.subscribe(Filter::all().object(one.block).object(two.block));

    let split = model
        .split(one.block, Direction::Right, None)
        .expect("split");
    let events = [
        title(one.block, 0),
        title(two.block, 1),
        Event::BlockCreated {
            session: one.session,
            window: one.window,
            block: split,
        },
        Event::ClientAttached {
            client: ClientId::new(),
            session: one.session,
        },
        Event::LabelChanged {
            object: two.session.into(),
            label: Some(Label::new("two").unwrap()),
        },
    ];
    for e in events.iter().cloned() {
        bus.publish(e);
    }
    let seqs =
        |s: &Subscription| -> Vec<u64> { drain(s).into_iter().map(|d| event(d).seq).collect() };
    assert_eq!(seqs(&by_block), [1]);
    // Pane events name only their block, so a session filter misses them.
    assert_eq!(seqs(&by_session), [3, 4]);
    assert_eq!(seqs(&by_either), [1, 2]);
}

#[test]
fn a_move_between_sessions_reaches_both_sessions() {
    let bus = EventBus::new();
    let mut model = Model::<()>::new();
    let src = model.create_session(None);
    let dst = model.create_session(None);
    // The source window keeps a block, so the move closes nothing there.
    let moving = model.split(src.block, Direction::Right, None).unwrap();

    let source = bus.subscribe(Filter::all().object(src.session));
    let dest = bus.subscribe(Filter::all().object(dst.session));
    let other = bus.subscribe(Filter::all().object(SessionId::new()));

    let removed = model
        .move_block(moving, dst.block, Direction::Down)
        .unwrap();
    assert!(removed.is_empty());
    let moved = Event::BlockMoved {
        block: moving,
        from_session: src.session,
        from_window: src.window,
        session: dst.session,
        window: dst.window,
    };
    bus.publish(moved.clone());

    assert_eq!(event(source.try_recv().unwrap()).event, moved);
    assert_eq!(event(dest.try_recv().unwrap()).event, moved);
    assert_eq!(other.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn filters_by_kind_and_object_together() {
    let bus = EventBus::new();
    let block = BlockId::new();
    let other = BlockId::new();
    let sub = bus.subscribe(
        Filter::all()
            .kind(EventKind::ProcessExited)
            .kind(EventKind::CwdChanged)
            .object(block),
    );
    let exit = ExitInfo {
        code: Some(0),
        signal: None,
    };
    bus.publish(title(block, 0));
    bus.publish(Event::ProcessExited { block: other, exit });
    bus.publish(Event::CwdChanged {
        block,
        cwd: "/tmp".into(),
    });
    bus.publish(Event::ProcessExited { block, exit });
    let got: Vec<_> = drain(&sub).into_iter().map(|d| event(d).event).collect();
    assert_eq!(
        got,
        [
            Event::CwdChanged {
                block,
                cwd: "/tmp".into()
            },
            Event::ProcessExited { block, exit },
        ]
    );
}

#[test]
fn slow_subscriber_drops_backlog_and_reports_lag() {
    let bus = EventBus::new();
    let slow = bus.subscribe_with_capacity(Filter::all(), 4);
    let fast = bus.subscribe(Filter::all());
    let block = BlockId::new();

    for n in 0..6 {
        bus.publish(title(block, n));
    }
    // Events 1-4 filled the queue; 5 overflowed it, dropping 1-5; 6 queued.
    assert_eq!(slow.len(), 1);
    assert_eq!(slow.try_recv(), Ok(Delivery::Lagged { missed: 5 }));
    assert_eq!(event(slow.try_recv().unwrap()).seq, 6);
    assert_eq!(slow.try_recv(), Err(TryRecvError::Empty));

    // Lag counts accumulate until read, and stay ahead of newer events.
    for n in 6..16 {
        bus.publish(title(block, n));
    }
    // 7-10 queued, 11 dropped them (5 missed), 12-15 queued, 16 dropped
    // them (5 more).
    assert_eq!(slow.try_recv(), Ok(Delivery::Lagged { missed: 10 }));
    assert_eq!(slow.try_recv(), Err(TryRecvError::Empty));

    // The fast subscriber missed nothing.
    let seqs: Vec<_> = drain(&fast).into_iter().map(|d| event(d).seq).collect();
    assert_eq!(seqs, (1..=16).collect::<Vec<_>>());
}

#[test]
fn filtered_events_do_not_fill_a_queue() {
    let bus = EventBus::new();
    let block = BlockId::new();
    let sub = bus.subscribe_with_capacity(Filter::all().object(block), 2);
    for n in 0..100 {
        bus.publish(title(BlockId::new(), n));
    }
    bus.publish(title(block, 100));
    assert_eq!(event(sub.try_recv().unwrap()).seq, 101);
}

#[test]
fn a_stalled_subscriber_never_blocks_publishers() {
    let bus = EventBus::new();
    // Never read from.
    let stalled = bus.subscribe_with_capacity(Filter::all(), 8);
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let bus = bus.clone();
            thread::spawn(move || {
                let block = BlockId::new();
                for n in 0..10_000 {
                    bus.publish(title(block, n));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(stalled.len() <= 8);
    let Ok(Delivery::Lagged { missed }) = stalled.try_recv() else {
        panic!("expected a lag first");
    };
    assert_eq!(missed as usize + stalled.len(), 40_000);
}

#[test]
fn dropped_subscriptions_are_forgotten() {
    let bus = EventBus::new();
    let keep = bus.subscribe(Filter::all());
    let gone = bus.subscribe(Filter::all());
    let also_gone = bus.subscribe(Filter::all().object(BlockId::new()));
    assert_eq!(bus.subscriber_count(), 3);
    drop(gone);
    drop(also_gone);
    assert_eq!(bus.subscriber_count(), 1);
    bus.publish(title(BlockId::new(), 0));
    assert_eq!(bus.inner.state.lock().unwrap().subscribers.len(), 1);
    assert_eq!(event(keep.try_recv().unwrap()).seq, 1);
}

#[test]
fn recv_blocks_until_an_event_arrives() {
    let bus = EventBus::new();
    let sub = bus.subscribe(Filter::all());
    let block = BlockId::new();
    let reader = thread::spawn(move || event(sub.recv().unwrap()));
    thread::sleep(Duration::from_millis(20));
    bus.publish(title(block, 7));
    assert_eq!(reader.join().unwrap().event, title(block, 7));
}

#[test]
fn recv_timeout_times_out() {
    let bus = EventBus::new();
    let sub = bus.subscribe(Filter::all());
    assert_eq!(
        sub.recv_timeout(Duration::from_millis(10)),
        Err(TryRecvError::Empty)
    );
    bus.publish(title(BlockId::new(), 0));
    assert!(sub.recv_timeout(Duration::from_millis(10)).is_ok());
}

#[test]
fn recv_timeout_accepts_any_duration() {
    let bus = EventBus::new();
    let sub = bus.subscribe(Filter::all());
    bus.publish(title(BlockId::new(), 0));
    // Too long to add to an Instant: must not panic.
    assert_eq!(event(sub.recv_timeout(Duration::MAX).unwrap()).seq, 1);

    let reader = thread::spawn(move || sub.recv_timeout(Duration::MAX));
    thread::sleep(Duration::from_millis(20));
    drop(bus);
    assert_eq!(reader.join().unwrap(), Err(TryRecvError::Closed));
}

#[test]
fn dropping_the_bus_drains_then_closes() {
    let bus = EventBus::new();
    let sub = bus.subscribe(Filter::all());
    let waiting = bus.subscribe(Filter::all());
    let clone = bus.clone();
    bus.publish(title(BlockId::new(), 0));
    drop(bus);
    // A clone keeps it open.
    assert!(sub.try_recv().is_ok());
    assert_eq!(sub.try_recv(), Err(TryRecvError::Empty));
    assert!(waiting.try_recv().is_ok());

    let reader = thread::spawn(move || waiting.recv());
    thread::sleep(Duration::from_millis(20));
    clone.publish(title(BlockId::new(), 1));
    assert!(reader.join().unwrap().is_ok());

    clone.publish(title(BlockId::new(), 2));
    drop(clone);
    // What was queued before the close is still delivered.
    assert_eq!(event(sub.recv().unwrap()).seq, 2);
    assert_eq!(event(sub.recv().unwrap()).seq, 3);
    assert_eq!(sub.recv(), Err(RecvError::Closed));
    assert_eq!(sub.try_recv(), Err(TryRecvError::Closed));
    assert_eq!(
        sub.recv_timeout(Duration::from_secs(5)),
        Err(TryRecvError::Closed)
    );
}

#[test]
fn closing_the_bus_wakes_a_blocked_reader() {
    let bus = EventBus::new();
    let sub = bus.subscribe(Filter::all());
    let reader = thread::spawn(move || sub.recv());
    thread::sleep(Duration::from_millis(20));
    drop(bus);
    assert_eq!(reader.join().unwrap(), Err(RecvError::Closed));
}

#[test]
fn model_helpers_cover_creation_and_removal() {
    let mut model = Model::<()>::new();
    let new = model.create_session(None);
    let [s, w, b] = Event::session_created(new);
    assert_eq!(
        s,
        Event::SessionCreated {
            session: new.session
        }
    );
    assert_eq!(s.kind(), EventKind::SessionCreated);
    assert_eq!(w.kind(), EventKind::WindowCreated);
    assert_eq!(
        b.objects().collect::<Vec<_>>(),
        [new.session.into(), new.window.into(), new.block.into()]
    );

    let tab = model.create_window(new.session, None).unwrap();
    let [tw, tb] = Event::window_created(new.session, tab);
    assert_eq!(
        tw,
        Event::WindowCreated {
            session: new.session,
            window: tab.window
        }
    );
    assert_eq!(tb.kind(), EventKind::BlockCreated);

    let client = model.connect_client(None);
    model.attach(client, new.session).unwrap();
    let split = model.split(tab.block, Direction::Down, None).unwrap();

    // Closing one block leaves its window.
    let removed = model.close_block(split).unwrap();
    assert_eq!(
        Event::closed(new.session, &removed),
        [Event::BlockClosed {
            session: new.session,
            window: tab.window,
            block: split
        }]
    );

    // Closing the session reports everything, innermost first.
    let removed = model.close_session(new.session).unwrap();
    let events = Event::closed(new.session, &removed);
    let kinds: Vec<_> = events.iter().map(Event::kind).collect();
    assert_eq!(
        kinds,
        [
            EventKind::ClientDetached,
            EventKind::BlockClosed,
            EventKind::BlockClosed,
            EventKind::WindowClosed,
            EventKind::WindowClosed,
            EventKind::SessionClosed,
        ]
    );
    assert_eq!(
        events[0],
        Event::ClientDetached {
            client,
            session: new.session
        }
    );
}

#[cfg(unix)]
#[test]
fn exit_info_from_status() {
    use std::os::unix::process::ExitStatusExt;
    let ok = ExitInfo::from(ExitStatus::from_raw(0));
    assert_eq!(
        ok,
        ExitInfo {
            code: Some(0),
            signal: None
        }
    );
    // Killed by SIGKILL (9).
    let killed = ExitInfo::from(ExitStatus::from_raw(9));
    assert_eq!(
        killed,
        ExitInfo {
            code: None,
            signal: Some(9)
        }
    );
}
