// Held out: the new `count` tool.
use kernel::Bus;
use tools::Registry;

#[test]
fn count_is_a_default_tool_that_counts_words() {
    let mut bus = Bus::default();
    let r = Registry::default_tools();
    assert!(r.names().contains(&"count"), "{:?}", r.names());
    assert!(r.names().contains(&"echo") && r.names().contains(&"upper"));
    assert_eq!(r.call(&mut bus, "count", "a b  c"), Ok("3".into()));
    assert_eq!(r.call(&mut bus, "count", " \n "), Ok("0".into()));
    let topics: Vec<&str> = bus.log().events().iter().map(|e| e.topic.as_str()).collect();
    assert_eq!(topics, ["tool.called", "tool.finished", "tool.called", "tool.finished"]);
}
