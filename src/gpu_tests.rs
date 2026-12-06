// Spec tests for the GPU gate (written by the supervisor; do not modify).
use super::*;
use std::sync::mpsc;
use std::time::Instant;

fn gate(name: &str, slots: usize) -> Gate {
    let d = std::env::temp_dir().join(format!("ldg-gpu-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let mut g = Gate::open(&d, slots).unwrap();
    g.poll = Duration::from_millis(20);
    g.report_every = Duration::from_millis(50);
    g
}

fn none(_: &WaitInfo) {}

const LONG: Duration = Duration::from_secs(10);

#[test]
fn second_waiter_sees_holder_and_gets_slot_after_release() {
    let g = gate("basic", 1);
    let a = g.acquire("A", Kind::Shared, LONG, &mut none).unwrap();
    assert_eq!(g.snapshot().holders.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(), vec!["A"]);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut infos = vec![];
            let b = g.acquire("B", Kind::Shared, LONG, &mut |w: &WaitInfo| infos.push(w.clone())).unwrap();
            tx.send(infos).unwrap();
            drop(b);
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(rx.try_recv().is_err(), "B must wait while A holds the only slot");
        let snap = g.snapshot();
        assert_eq!(snap.queue.len(), 1);
        assert_eq!(snap.queue[0].label, "B");
        assert_eq!(snap.queue[0].pid, std::process::id());
        drop(a);
        let infos = rx.recv_timeout(Duration::from_secs(3)).expect("B gets the slot after A releases it");
        assert!(!infos.is_empty(), "on_wait is called while waiting");
        assert_eq!(infos[0].position, 1);
        assert_eq!(infos[0].holders[0].label, "A");
    });
    let snap = g.snapshot();
    assert!(snap.holders.is_empty() && snap.queue.is_empty(), "{snap:?}");
}

#[test]
fn timeout_returns_error_and_leaves_no_ticket() {
    let g = gate("timeout", 1);
    let _a = g.acquire("A", Kind::Shared, LONG, &mut none).unwrap();
    let t0 = Instant::now();
    match g.acquire("B", Kind::Shared, Duration::from_millis(300), &mut none) {
        Err(GateError::Timeout { holders, .. }) => assert_eq!(holders[0].label, "A"),
        Err(e) => panic!("expected timeout, got {e}"),
        Ok(_) => panic!("expected timeout, got the slot"),
    }
    assert!(t0.elapsed() >= Duration::from_millis(300) && t0.elapsed() < Duration::from_secs(2));
    assert!(g.snapshot().queue.is_empty());
    let msg = GateError::Timeout { waited: Duration::from_secs(5), holders: vec![] }.to_string();
    assert!(msg.contains("GPU"), "{msg}");
}

#[test]
fn waiters_are_served_first_come_first_served() {
    let g = gate("fifo", 1);
    let a = g.acquire("A", Kind::Shared, LONG, &mut none).unwrap();
    let order = std::sync::Mutex::new(vec![]);
    std::thread::scope(|s| {
        for (name, delay) in [("B", 0u64), ("C", 150), ("D", 300)] {
            let (g, order) = (&g, &order);
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(delay));
                let x = g.acquire(name, Kind::Shared, LONG, &mut none).unwrap();
                order.lock().unwrap().push(name);
                std::thread::sleep(Duration::from_millis(50));
                drop(x);
            });
        }
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(g.snapshot().queue.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(), vec!["B", "C", "D"]);
        drop(a);
    });
    assert_eq!(*order.lock().unwrap(), vec!["B", "C", "D"]);
}

#[test]
fn two_slots_admit_two_shared_holders() {
    let g = gate("two", 2);
    let _a = g.acquire("A", Kind::Shared, LONG, &mut none).unwrap();
    let _b = g.acquire("B", Kind::Shared, Duration::from_millis(500), &mut none).unwrap();
    assert_eq!(g.snapshot().holders.len(), 2);
    assert!(matches!(g.acquire("C", Kind::Shared, Duration::from_millis(200), &mut none), Err(GateError::Timeout { .. })));
}

#[test]
fn exclusive_needs_every_slot_and_blocks_shared() {
    let g = gate("excl", 2);
    let a = g.acquire("A", Kind::Shared, LONG, &mut none).unwrap();
    assert!(matches!(g.acquire("E", Kind::Exclusive, Duration::from_millis(200), &mut none), Err(GateError::Timeout { .. })));
    drop(a);
    let e = g.acquire("E", Kind::Exclusive, Duration::from_millis(500), &mut none).unwrap();
    assert_eq!(g.snapshot().holders.len(), 2, "exclusive holds all slots");
    // another thread of the same process holding it exclusively gets a no-op guard (bench calls task_run in-process)
    let t0 = Instant::now();
    let inner = g.acquire("inner", Kind::Shared, Duration::from_millis(200), &mut none).expect("re-entrant acquire");
    assert!(t0.elapsed() < Duration::from_millis(150));
    drop(inner);
    assert_eq!(g.snapshot().holders.len(), 2, "dropping the no-op guard releases nothing");
    drop(e);
    let s = g.acquire("S", Kind::Shared, Duration::from_millis(500), &mut none).unwrap();
    drop(s);
    assert!(g.snapshot().holders.is_empty());
}

#[test]
fn exclusive_on_another_gate_does_not_make_this_one_reentrant() {
    let g1 = gate("reent1", 1);
    let g2 = gate("reent2", 1);
    let _e = g1.acquire("E", Kind::Exclusive, LONG, &mut none).unwrap();
    let _a = g2.acquire("A", Kind::Shared, LONG, &mut none).unwrap();
    assert!(matches!(g2.acquire("B", Kind::Shared, Duration::from_millis(200), &mut none), Err(GateError::Timeout { .. })));
}

#[test]
fn stale_tickets_and_slot_files_are_ignored_and_cleaned() {
    let g = gate("stale", 1);
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    std::fs::create_dir_all(g.dir.join("queue")).unwrap();
    let ticket = g.dir.join("queue").join(format!("{:013}-{dead}-0.json", 1u64));
    std::fs::write(&ticket, format!(r#"{{"pid":{dead},"label":"ghost","since":1}}"#)).unwrap();
    std::fs::write(g.dir.join("slot-0.json"), format!(r#"{{"pid":{dead},"label":"crashed","since":1}}"#)).unwrap();
    let snap = g.snapshot();
    assert!(snap.holders.is_empty() && snap.queue.is_empty(), "{snap:?}");
    assert!(!ticket.exists(), "dead ticket removed");
    let t0 = Instant::now();
    let _a = g.acquire("A", Kind::Shared, Duration::from_millis(500), &mut none).unwrap();
    assert!(t0.elapsed() < Duration::from_millis(300));
}

#[test]
fn describe_shows_holders_and_queue() {
    let g = gate("describe", 1);
    assert!(describe(&g, &g.snapshot()).contains("free"));
    let _a = g.acquire("batch 1 T3", Kind::Shared, LONG, &mut none).unwrap();
    let d = describe(&g, &g.snapshot());
    assert!(d.contains("batch 1 T3") && d.contains(&std::process::id().to_string()), "{d}");
}

#[test]
fn enter_reports_the_holder_on_timeout_and_never_blocks_on_a_broken_gate() {
    let g = gate("enter", 1);
    let _a = g.acquire("batch 7 T3 · fix parser", Kind::Shared, LONG, &mut none).unwrap();
    let dir = g.dir.clone();
    let mut waits = vec![];
    let err = enter(Gate::open(&dir, 1).map(|mut g2| { g2.poll = Duration::from_millis(20); g2.report_every = Duration::from_millis(50); g2 }),
                    "local_task · x", Kind::Shared, Duration::from_millis(300),
                    &mut |w| waits.push(waiting_message(w)), &mut |m| panic!("unexpected warning {m}"))
        .err().expect("times out while A holds the only slot");
    assert!(err.contains("GPU busy") && err.contains("batch 7 T3") && err.contains(&std::process::id().to_string()), "{err}");
    assert!(!waits.is_empty() && waits[0].contains("1 in line") && waits[0].contains("batch 7 T3"), "{waits:?}");

    let mut warned = vec![];
    let broken = Err(std::io::Error::other("disk full"));
    let guard = enter(broken, "x", Kind::Shared, LONG, &mut none, &mut |m| warned.push(m));
    assert!(guard.is_ok() && warned.len() == 1 && warned[0].contains("disk full"), "{warned:?}");
}

#[test]
fn a_zombie_waiter_does_not_block_the_queue() {
    let g = gate("zombie", 1);
    let child = std::process::Command::new("true").spawn().unwrap(); // exits at once; not reaped: a zombie
    let z = child.id();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!pid_alive(z), "a zombie must count as dead");
    std::fs::create_dir_all(g.dir.join("queue")).unwrap();
    std::fs::write(g.dir.join("queue").join(format!("{:013}-{z}-000000.json", 1u64)),
                   format!(r#"{{"pid":{z},"label":"zombie","since":1}}"#)).unwrap();
    let t0 = Instant::now();
    let _a = g.acquire("A", Kind::Shared, Duration::from_millis(500), &mut none).expect("not blocked by the zombie");
    assert!(t0.elapsed() < Duration::from_millis(300));
    drop(child);
}
