//! The plugin's config (`config.schema.json`), clamped to the schema's
//! bounds so a hand-edited profile can't lift a limit past them.

use std::time::Duration;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The longest a script may work, in seconds (approval waits excluded).
    pub timeout_s: f64,
    /// Tool calls one script may make.
    pub max_calls: usize,
    /// Tool calls in flight at once.
    pub parallel: usize,
    /// Bytes of value plus logs returned to the model.
    pub max_output_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            timeout_s: 120.0,
            max_calls: 50,
            parallel: 8,
            max_output_bytes: 32 * 1024,
        }
    }
}

fn int(v: &Value, lo: u64, hi: u64, default: usize) -> usize {
    v.as_u64().map_or(default, |n| n.clamp(lo, hi) as usize)
}

impl Config {
    pub fn from_json(config: &Value) -> Config {
        let d = Config::default();
        Config {
            timeout_s: config["timeout_s"]
                .as_f64()
                .filter(|t| t.is_finite())
                .map_or(d.timeout_s, |t| t.clamp(1.0, 600.0)),
            max_calls: int(&config["max_calls"], 1, 200, d.max_calls),
            parallel: int(&config["parallel"], 1, 32, d.parallel),
            max_output_bytes: int(
                &config["max_output_bytes"],
                1024,
                262_144,
                d.max_output_bytes,
            ),
        }
    }

    /// The script's deadline: its own `timeout_s` when it asks for one,
    /// never more than the config's.
    pub fn timeout(&self, requested: Option<f64>) -> Duration {
        let secs = requested
            .filter(|t| t.is_finite() && *t > 0.0)
            .map_or(self.timeout_s, |t| t.min(self.timeout_s));
        Duration::from_secs_f64(secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_and_clamps() {
        assert_eq!(Config::from_json(&json!({})), Config::default());
        assert_eq!(Config::from_json(&Value::Null), Config::default());
        let c = Config::from_json(&json!({
            "timeout_s": 9000, "max_calls": 0, "parallel": 99, "max_output_bytes": 10
        }));
        assert_eq!(
            (c.timeout_s, c.max_calls, c.parallel, c.max_output_bytes),
            (600.0, 1, 32, 1024)
        );
        let c = Config::from_json(&json!({ "max_calls": "7", "parallel": 3 }));
        assert_eq!((c.max_calls, c.parallel), (50, 3));
    }

    #[test]
    fn a_script_can_shorten_its_deadline_but_not_extend_it() {
        let c = Config::from_json(&json!({ "timeout_s": 10 }));
        assert_eq!(c.timeout(None), Duration::from_secs(10));
        assert_eq!(c.timeout(Some(1.5)), Duration::from_millis(1500));
        assert_eq!(c.timeout(Some(60.0)), Duration::from_secs(10));
        assert_eq!(c.timeout(Some(0.0)), Duration::from_secs(10));
        assert_eq!(c.timeout(Some(f64::NAN)), Duration::from_secs(10));
    }
}
