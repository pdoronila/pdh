use std::cell::RefCell;
use std::rc::Rc;

use kernel::Bus;

#[test]
fn every_event_is_logged_before_dispatch() {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut bus = Bus::default();
    let s = Rc::clone(&seen);
    bus.subscribe("tool.*", move |e| s.borrow_mut().push(e.seq));
    bus.emit("tool.called", "echo");
    bus.emit("session.started", "");
    bus.emit("tool.finished", "echo");
    assert_eq!(*seen.borrow(), vec![1, 3]);
    assert_eq!(bus.log().last_seq(), 3);
}

#[test]
fn a_reader_resumes_after_the_last_seq_it_saw() {
    let mut bus = Bus::default();
    for t in ["a", "b", "c", "d"] {
        bus.emit(t, "");
    }
    let missed: Vec<u64> = bus.replay_since(2).iter().map(|e| e.seq).collect();
    assert_eq!(missed, vec![3, 4]);
    assert!(bus.replay_since(4).is_empty());
}
