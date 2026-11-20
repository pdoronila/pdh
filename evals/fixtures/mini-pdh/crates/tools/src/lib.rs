//! The tool registry. Every call is emitted on the bus as `tool.called`
//! and then `tool.finished` or `tool.failed`.

use kernel::Bus;

pub trait Tool {
    fn name(&self) -> &str;
    fn call(&self, input: &str) -> Result<String, String>;
}

pub struct Echo;

impl Tool for Echo {
    fn name(&self) -> &str {
        "echo"
    }
    fn call(&self, input: &str) -> Result<String, String> {
        Ok(input.to_owned())
    }
}

pub struct Upper;

impl Tool for Upper {
    fn name(&self) -> &str {
        "upper"
    }
    fn call(&self, input: &str) -> Result<String, String> {
        Ok(input.to_uppercase())
    }
}

#[derive(Default)]
pub struct Registry {
    tools: Vec<Box<dyn Tool>>,
}

impl Registry {
    /// The built-in tools.
    pub fn default_tools() -> Self {
        let mut r = Self::default();
        r.register(Box::new(Echo));
        r.register(Box::new(Upper));
        r
    }

    pub fn register(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(tool);
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    pub fn call(&self, bus: &mut Bus, name: &str, input: &str) -> Result<String, String> {
        bus.emit("tool.called", name);
        let result = match self.tools.iter().find(|t| t.name() == name) {
            Some(t) => t.call(input),
            None => Err(format!("no tool named {name}")),
        };
        match &result {
            Ok(_) => bus.emit("tool.finished", name),
            Err(e) => bus.emit("tool.failed", e),
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_are_logged() {
        let mut bus = Bus::default();
        let r = Registry::default_tools();
        assert_eq!(r.call(&mut bus, "upper", "hi"), Ok("HI".into()));
        assert!(r.call(&mut bus, "nope", "").is_err());
        let topics: Vec<&str> = bus.log().events().iter().map(|e| e.topic.as_str()).collect();
        assert_eq!(topics, ["tool.called", "tool.finished", "tool.called", "tool.failed"]);
    }
}
