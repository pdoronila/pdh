//! Boot timings: with `PDH_GUI_BOOT_TIMING=1`, one `boot:` line on stderr
//! per milestone of a cold start (ms since the process started), each at
//! most once.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

/// When the process started: set first thing in `main`.
pub static START: OnceLock<Instant> = OnceLock::new();

static SEEN: AtomicU8 = AtomicU8::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    FirstFrame = 1,
    SidebarPopulated = 2,
    ChatPopulated = 4,
    AttachReply = 8,
}

impl Mark {
    fn label(self) -> &'static str {
        match self {
            Self::FirstFrame => "first frame rendered",
            Self::SidebarPopulated => "sidebar populated",
            Self::ChatPopulated => "current chat populated",
            Self::AttachReply => "attach reply for the current session",
        }
    }
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("PDH_GUI_BOOT_TIMING").is_ok_and(|v| v == "1"))
}

/// Logs `mark` the first time it is reached, when timings are on.
pub fn mark(mark: Mark) {
    if !enabled() {
        return;
    }
    let bit = mark as u8;
    if SEEN.fetch_or(bit, Ordering::SeqCst) & bit != 0 {
        return;
    }
    let ms = START.get_or_init(Instant::now).elapsed().as_millis();
    eprintln!("boot: {ms} ms {}", mark.label());
}
