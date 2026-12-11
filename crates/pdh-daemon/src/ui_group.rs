//! Client groups (ADR 0044, decision 3): the panes of one layout follow one
//! session. Coordination between clients, not a session event: kept in
//! memory, never logged, never on the bus.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use pdh_protocol::{Notice, Notification, UiGroup};
use tokio::sync::mpsc;

#[derive(Default)]
struct Group {
    session_id: Option<String>,
    /// Members by connection id.
    members: Vec<(u64, mpsc::Sender<String>)>,
}

#[derive(Default)]
pub struct Hub {
    groups: Mutex<HashMap<String, Group>>,
}

/// The process's hub.
pub fn hub() -> &'static Hub {
    static HUB: OnceLock<Hub> = OnceLock::new();
    HUB.get_or_init(Hub::default)
}

impl Hub {
    /// `conn` joins `group` (created if new); returns its session.
    pub fn join(&self, group: &str, conn: u64, out: mpsc::Sender<String>) -> UiGroup {
        let mut groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
        let g = groups.entry(group.to_owned()).or_default();
        g.members.retain(|(c, _)| *c != conn);
        g.members.push((conn, out));
        UiGroup {
            session_id: g.session_id.clone(),
        }
    }

    /// Sets `group`'s session and tells every member.
    pub fn select(&self, group: &str, session_id: &str) -> UiGroup {
        let members: Vec<mpsc::Sender<String>> = {
            let mut groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
            let g = groups.entry(group.to_owned()).or_default();
            g.session_id = Some(session_id.to_owned());
            g.members.iter().map(|(_, out)| out.clone()).collect()
        };
        let notice = Notification::new(Notice::UiGroupSelected {
            group: group.to_owned(),
            session_id: session_id.to_owned(),
        });
        if let Ok(text) = serde_json::to_string(&notice) {
            for out in members {
                // A member too far behind misses it; its connection is
                // closing as lagged anyway.
                let _ = out.try_send(text.clone());
            }
        }
        UiGroup {
            session_id: Some(session_id.to_owned()),
        }
    }

    /// `group`'s session, if it exists and has one.
    pub fn get(&self, group: &str) -> UiGroup {
        let groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
        UiGroup {
            session_id: groups.get(group).and_then(|g| g.session_id.clone()),
        }
    }

    /// `conn` went away: it leaves every group, and a group it was the last
    /// member of ends.
    pub fn leave_all(&self, conn: u64) {
        let mut groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
        groups.retain(|_, g| {
            let had = g.members.len();
            g.members.retain(|(c, _)| *c != conn);
            !(had > 0 && g.members.is_empty())
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn members_hear_a_selection_and_the_group_ends_with_its_last_member() {
        let hub = Hub::default();
        let (a_tx, mut a_rx) = mpsc::channel(8);
        let (b_tx, mut b_rx) = mpsc::channel(8);
        assert_eq!(hub.join("g", 1, a_tx).session_id, None);
        hub.join("g", 2, b_tx);
        // A script that never joined steers it.
        assert_eq!(hub.select("g", "s1").session_id.as_deref(), Some("s1"));
        for rx in [&mut a_rx, &mut b_rx] {
            let v: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            assert_eq!(v["method"], "ui.group.selected");
            assert_eq!(v["params"]["session_id"], "s1");
        }
        // A late joiner gets the current session.
        let (c_tx, _c_rx) = mpsc::channel(8);
        assert_eq!(hub.join("g", 3, c_tx).session_id.as_deref(), Some("s1"));
        hub.leave_all(1);
        hub.leave_all(2);
        assert_eq!(hub.get("g").session_id.as_deref(), Some("s1"));
        hub.leave_all(3);
        assert_eq!(hub.get("g").session_id, None);
    }

    #[test]
    fn a_group_selected_before_anyone_joins_waits_for_them() {
        let hub = Hub::default();
        hub.select("g", "s1");
        hub.leave_all(9);
        let (tx, _rx) = mpsc::channel(8);
        assert_eq!(hub.join("g", 1, tx).session_id.as_deref(), Some("s1"));
    }
}
