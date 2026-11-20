// Held out: Bus::subscribe_once.
use std::cell::RefCell;
use std::rc::Rc;

use kernel::Bus;

#[test]
fn a_once_handler_sees_only_the_first_matching_event() {
    let once = Rc::new(RefCell::new(Vec::new()));
    let all = Rc::new(RefCell::new(Vec::new()));
    let mut bus = Bus::default();
    let o = Rc::clone(&once);
    bus.subscribe_once("tool.*", move |e| o.borrow_mut().push(e.seq));
    let a = Rc::clone(&all);
    bus.subscribe("*", move |e| a.borrow_mut().push(e.seq));
    bus.emit("session.started", "");
    bus.emit("tool.called", "echo");
    bus.emit("tool.called", "upper");
    assert_eq!(*once.borrow(), vec![2]);
    assert_eq!(*all.borrow(), vec![1, 2, 3]);
    // Still logged before dispatch, with no gaps.
    let seqs: Vec<u64> = bus.log().events().iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3]);
}

#[test]
fn two_once_handlers_each_fire_once() {
    let n = Rc::new(RefCell::new(0));
    let mut bus = Bus::default();
    for _ in 0..2 {
        let n = Rc::clone(&n);
        bus.subscribe_once("x", move |_| *n.borrow_mut() += 1);
    }
    bus.emit("x", "");
    bus.emit("x", "");
    assert_eq!(*n.borrow(), 2);
}
