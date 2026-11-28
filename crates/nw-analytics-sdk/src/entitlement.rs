//! A hosted plugin's check of the portal's ticket: signed by a key the root
//! vouches for, for this plugin and instance, and presented by the recorder
//! it names on this very connection. A self-hosted plugin never uses this.
pub use nw_service_protocol::{Grants, ServiceTicket, Trust};

use nw_analytics_protocol::messages::Entitlement;
use nw_service_protocol::{entitlement_payload, read_ticket, verify_hex, PURPOSE_TICKETS};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// The most often a key list is fetched because a ticket named an unknown key.
pub const MIN_REFRESH_GAP: Duration = Duration::from_secs(60);

/// Fetches the portal's current signed key list (C7: a new ticket-signing
/// key is published at least 10 minutes before it signs anything, so an
/// instance that meets an unknown `kid` is only a refresh behind). The fetch
/// blocks, so call [`EntitlementGate::check_refreshing`] from a blocking
/// context, and it asks at most once per [`MIN_REFRESH_GAP`].
pub struct KeyListRefresher {
    fetch: Box<dyn Fn() -> Option<String> + Send + Sync>,
    gap: Duration,
    last: Mutex<Option<Instant>>,
}

impl KeyListRefresher {
    pub fn new(fetch: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        Self::with_gap(fetch, MIN_REFRESH_GAP)
    }

    pub fn with_gap(
        fetch: impl Fn() -> Option<String> + Send + Sync + 'static,
        gap: Duration,
    ) -> Self {
        Self {
            fetch: Box::new(fetch),
            gap,
            last: Mutex::new(None),
        }
    }

    /// Fetch and take the list now, unless one was fetched within the gap.
    /// Whether the held list changed.
    pub fn refresh(&self, trust: &RwLock<Trust>, now_ms: i64) -> bool {
        {
            let Ok(mut last) = self.last.lock() else {
                return false;
            };
            if last.is_some_and(|at| at.elapsed() < self.gap) {
                return false;
            }
            *last = Some(Instant::now());
        }
        let Some(text) = (self.fetch)() else {
            return false;
        };
        trust
            .write()
            .map(|mut trust| trust.accept_key_list(&text, now_ms).unwrap_or(false))
            .unwrap_or(false)
    }
}

/// Who this daemon is, and what it trusts (kept current by the daemon).
#[derive(Clone)]
pub struct EntitlementGate {
    pub trust: Arc<RwLock<Trust>>,
    /// The plugin's manifest id.
    pub service: String,
    /// This instance's name in the catalog.
    pub audience: String,
}

impl EntitlementGate {
    /// The ticket's claims, or why it is refused. `current`: the session's
    /// ticket when this is a renewal, which must be for the same recorder.
    pub fn check(
        &self,
        message: &Entitlement,
        channel_binding: &str,
        current: Option<&ServiceTicket>,
        now_ms: i64,
    ) -> Result<ServiceTicket, String> {
        let trust = self
            .trust
            .read()
            .map_err(|_| "The plugin's key list is unavailable".to_owned())?;
        let ticket = trust
            .verify_ticket(&message.ticket, &self.service, &self.audience, now_ms)
            .map_err(|error| format!("The service ticket was refused: {error}"))?;
        let payload = entitlement_payload(&message.ticket, channel_binding.as_bytes());
        let key = ticket
            .node_key()
            .ok_or("The ticket names no recorder key")?;
        if !verify_hex(&key, &payload, &message.signature) {
            return Err("The recorder did not prove it holds this ticket".into());
        }
        if current
            .is_some_and(|held| held.org_id != ticket.org_id || held.node_id != ticket.node_id)
        {
            return Err("A renewal must be for the same recorder".into());
        }
        Ok(ticket)
    }

    /// [`Self::check`], first refreshing the key list when the ticket names
    /// a key the held list does not have (at most once a minute): a key
    /// published since the list was fetched must not make a good ticket fail.
    pub fn check_refreshing(
        &self,
        refresher: &KeyListRefresher,
        message: &Entitlement,
        channel_binding: &str,
        current: Option<&ServiceTicket>,
        now_ms: i64,
    ) -> Result<ServiceTicket, String> {
        let unknown = read_ticket(&message.ticket).is_some_and(|ticket| {
            !ticket.kid.is_empty()
                && self
                    .trust
                    .read()
                    .is_ok_and(|trust| !trust.lists_key(&ticket.kid, PURPOSE_TICKETS))
        });
        if unknown {
            refresher.refresh(&self.trust, now_ms);
        }
        self.check(message, channel_binding, current, now_ms)
    }

    /// Whether a recorder holding `ticket` has been revoked since it connected.
    pub fn revoked(&self, ticket: &ServiceTicket) -> bool {
        self.trust
            .read()
            .map_or(true, |trust| trust.is_revoked(&ticket.node_key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use nw_service_protocol::{
        hex, seal, sign_hex, KeyList, ListedKey, KEY_LIST_DOMAIN, PURPOSE_TICKETS,
        SERVICE_TICKET_DOMAIN,
    };

    const NOW: i64 = 1_790_000_000_000;

    fn gate() -> (EntitlementGate, SigningKey) {
        let root = SigningKey::from_bytes(&[1; 32]);
        let tickets = SigningKey::from_bytes(&[2; 32]);
        let mut trust = Trust::new(root.verifying_key());
        let list = KeyList {
            v: 1,
            sequence: 1,
            issued_at_ms: NOW,
            expires_at_ms: NOW + 86_400_000,
            keys: vec![ListedKey {
                kid: "t".into(),
                purpose: PURPOSE_TICKETS.into(),
                public_key: hex(tickets.verifying_key().as_bytes()),
            }],
        };
        trust
            .accept_key_list(&seal(KEY_LIST_DOMAIN, &list, &root), NOW)
            .unwrap();
        (
            EntitlementGate {
                trust: Arc::new(RwLock::new(trust)),
                service: "nw.counter".into(),
                audience: "counter-1".into(),
            },
            tickets,
        )
    }

    fn present(tickets: &SigningKey, node: &SigningKey, channel: &str) -> Entitlement {
        let ticket = seal(
            SERVICE_TICKET_DOMAIN,
            &ServiceTicket {
                v: 1,
                id: "t".into(),
                kid: "t".into(),
                service: "nw.counter".into(),
                audience: "counter-1".into(),
                org_id: "org".into(),
                node_id: "node".into(),
                node_key: hex(node.verifying_key().as_bytes()),
                issued_at_ms: NOW,
                expires_at_ms: NOW + 900_000,
                grants: Grants {
                    cameras: vec!["cam-1".into()],
                    options: serde_json::Value::Null,
                },
            },
            tickets,
        );
        let signature = sign_hex(node, &entitlement_payload(&ticket, channel.as_bytes()));
        Entitlement { ticket, signature }
    }

    #[test]
    fn the_recorder_named_on_this_connection_is_accepted() {
        let (gate, tickets) = gate();
        let node = SigningKey::from_bytes(&[4; 32]);
        let good = present(&tickets, &node, "channel");
        assert_eq!(
            gate.check(&good, "channel", None, NOW)
                .unwrap()
                .grants
                .cameras,
            ["cam-1"]
        );
    }

    #[test]
    fn a_ticket_signed_by_a_key_published_since_the_list_was_fetched_is_accepted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (gate, _old) = gate();
        let root = SigningKey::from_bytes(&[1; 32]);
        let fresh = SigningKey::from_bytes(&[9; 32]);
        let node = SigningKey::from_bytes(&[4; 32]);
        let mut message = present(&fresh, &node, "channel");
        // The ticket names key "t2", which the held list lacks.
        let mut claims = read_ticket(&message.ticket).unwrap();
        claims.kid = "t2".into();
        message.ticket = seal(SERVICE_TICKET_DOMAIN, &claims, &fresh);
        message.signature = sign_hex(
            &node,
            &entitlement_payload(&message.ticket, "channel".as_bytes()),
        );
        assert!(gate.check(&message, "channel", None, NOW).is_err());
        let newer = KeyList {
            v: 1,
            sequence: 2,
            issued_at_ms: NOW,
            expires_at_ms: NOW + 86_400_000,
            keys: vec![
                ListedKey {
                    kid: "t".into(),
                    purpose: PURPOSE_TICKETS.into(),
                    public_key: hex(SigningKey::from_bytes(&[2; 32]).verifying_key().as_bytes()),
                },
                ListedKey {
                    kid: "t2".into(),
                    purpose: PURPOSE_TICKETS.into(),
                    public_key: hex(fresh.verifying_key().as_bytes()),
                },
            ],
        };
        let text = seal(KEY_LIST_DOMAIN, &newer, &root);
        let fetches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&fetches);
        let refresher = KeyListRefresher::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Some(text.clone())
        });
        assert!(gate
            .check_refreshing(&refresher, &message, "channel", None, NOW)
            .is_ok());
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        // A known key never fetches.
        let known = present(&SigningKey::from_bytes(&[2; 32]), &node, "channel");
        assert!(gate
            .check_refreshing(&refresher, &known, "channel", None, NOW)
            .is_ok());
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_unknown_key_is_looked_up_at_most_once_a_minute() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (gate, tickets) = gate();
        let node = SigningKey::from_bytes(&[4; 32]);
        let mut message = present(&tickets, &node, "channel");
        let mut claims = read_ticket(&message.ticket).unwrap();
        claims.kid = "unlisted".into();
        message.ticket = seal(SERVICE_TICKET_DOMAIN, &claims, &tickets);
        let fetches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&fetches);
        let refresher = KeyListRefresher::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            None
        });
        for _ in 0..5 {
            let _ = gate.check_refreshing(&refresher, &message, "channel", None, NOW);
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1, "once a minute at most");
        // After the gap it asks again.
        let quick = KeyListRefresher::with_gap(|| None, Duration::ZERO);
        assert!(!quick.refresh(&gate.trust, NOW));
    }

    #[test]
    fn a_ticket_copied_to_another_connection_is_refused() {
        let (gate, tickets) = gate();
        let node = SigningKey::from_bytes(&[4; 32]);
        let good = present(&tickets, &node, "channel");
        assert!(gate.check(&good, "another", None, NOW).is_err());
    }

    #[test]
    fn someone_elses_ticket_is_refused() {
        let (gate, tickets) = gate();
        let node = SigningKey::from_bytes(&[4; 32]);
        let thief = SigningKey::from_bytes(&[5; 32]);
        let mut stolen = present(&tickets, &node, "channel");
        stolen.signature = sign_hex(
            &thief,
            &entitlement_payload(&stolen.ticket, "channel".as_bytes()),
        );
        assert!(gate.check(&stolen, "channel", None, NOW).is_err());
    }
}
