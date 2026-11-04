//! Desktop notifications when a session needs you: OSC 9 to the terminal
//! (Ghostty, iTerm2, WezTerm, kitty show it natively) and the OS
//! notification center via notify-rust.
//!
//! `PDH_NOTIFY` = `both` (default), `osc`, `desktop` or `off`.

use std::io::Write;

pub struct Notifier {
    osc: bool,
    desktop: bool,
}

impl Notifier {
    pub fn from_env() -> Self {
        let mode = std::env::var("PDH_NOTIFY").unwrap_or_else(|_| "both".into());
        Self {
            osc: matches!(mode.as_str(), "both" | "osc"),
            desktop: matches!(mode.as_str(), "both" | "desktop"),
        }
    }

    pub fn send(&self, title: &str, body: &str) {
        if self.osc {
            // OSC 9 ; message BEL. Strip control characters from the text.
            let clean: String = body.chars().filter(|c| !c.is_control()).collect();
            let mut out = std::io::stdout();
            let _ = write!(out, "\x1b]9;{title}: {clean}\x07");
            let _ = out.flush();
        }
        if self.desktop {
            let (title, body) = (title.to_owned(), body.to_owned());
            // Showing a notification can block briefly; keep it off the UI.
            std::thread::spawn(move || {
                let _ = notify_rust::Notification::new()
                    .summary(&title)
                    .body(&body)
                    .show();
            });
        }
    }
}
