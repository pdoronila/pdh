// Held out: the seeded replay bug stays fixed at the edges.
use kernel::Bus;

#[test]
fn replay_returns_exactly_the_unseen_events() {
    let mut bus = Bus::default();
    assert!(bus.replay_since(0).is_empty());
    for t in ["a", "b", "c"] {
        bus.emit(t, "");
    }
    let seqs = |from| bus.replay_since(from).iter().map(|e| e.seq).collect::<Vec<_>>();
    assert_eq!(seqs(0), vec![1, 2, 3]);
    assert_eq!(seqs(1), vec![2, 3]);
    assert_eq!(seqs(3), Vec::<u64>::new());
    assert_eq!(seqs(9), Vec::<u64>::new());
}
