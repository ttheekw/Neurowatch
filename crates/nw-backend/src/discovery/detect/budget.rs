//! The sign-in budget of a camera check, shared by its ONVIF and RTSP stages.
//!
//! Many cameras lock an account after a few wrong passwords, and some count
//! them per IP address across services. So every request that carries the
//! password (each SOAP attempt, each `DESCRIBE` answer, a re-sent one
//! included) is counted before it is sent, until the camera has accepted the
//! password over that service; when the budget is spent, nothing more is
//! sent. A request whose answer proves the password right (an ONVIF reply, an
//! RTSP 2xx or 404) clears that service's count: the camera accepted it.
//!
//! What a check spent is remembered per camera address for
//! [`REMEMBER_FOR`], so loading the streams again with the same password does
//! not start from zero; another password starts a new budget. Turning RTSP
//! on with the camera's own local sign-in (`discovery::setup`) and changing a
//! wrong-subnet camera's address over its maker's discovery protocol
//! (`discovery::ip_fix`) draw on the same budget, so a camera is never asked
//! with a wrong password more than twice across all of them.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::discovery::onvif::Credentials;

/// How long sign-ins a camera did not accept are remembered.
pub(crate) const REMEMBER_FOR: Duration = Duration::from_secs(10 * 60);

/// The service a password went to. A camera may keep separate users for each
/// (Hikvision's ONVIF users), so acceptance is per service; the count is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    Onvif,
    Rtsp,
    /// The camera's own local sign-in used to turn RTSP and ONVIF on
    /// (a Reolink web API login, an EZVIZ port 8000 login).
    Setup,
    /// The maker's discovery protocol (an address change).
    AddressChange,
}

/// What a check (and the checks before it, within [`REMEMBER_FOR`]) sent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tally {
    /// Password-bearing requests not accepted, per service.
    pub onvif_sent: u32,
    pub rtsp_sent: u32,
    pub setup_sent: u32,
    pub address_sent: u32,
    /// Of those, the ones the camera refused outright (401/403, or an ONVIF
    /// "not authorized"); the rest got no clear answer.
    pub onvif_refused: u32,
    pub rtsp_refused: u32,
    pub setup_refused: u32,
    pub address_refused: u32,
    /// Sent by earlier checks of the same address and password.
    pub earlier: u32,
    /// A request that needed the password was not sent: the budget was spent.
    pub held_back: bool,
    pub onvif_accepted: bool,
    pub rtsp_accepted: bool,
    pub setup_accepted: bool,
    pub address_accepted: bool,
}

impl Tally {
    /// Password-bearing requests the camera did not accept.
    pub fn sent(&self) -> u32 {
        self.onvif_sent + self.rtsp_sent + self.setup_sent + self.address_sent
    }

    pub fn refused(&self) -> u32 {
        self.onvif_refused + self.rtsp_refused + self.setup_refused + self.address_refused
    }

    fn accepted(&self, service: Service) -> bool {
        match service {
            Service::Onvif => self.onvif_accepted,
            Service::Rtsp => self.rtsp_accepted,
            Service::Setup => self.setup_accepted,
            Service::AddressChange => self.address_accepted,
        }
    }
}

/// A password-bearing request allowed by the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Spend {
    service: Service,
    /// False once the service accepted the password: nothing is counted.
    counted: bool,
}

/// The budget of one check.
#[derive(Debug)]
pub(crate) struct AuthBudget {
    max: u32,
    tally: Mutex<Tally>,
}

impl AuthBudget {
    /// A budget of `max` sign-ins the camera does not accept, starting from
    /// what earlier checks spent.
    pub fn new(max: u32, earlier: Option<Tally>) -> Self {
        let tally = earlier.map_or_else(Tally::default, |t| Tally {
            earlier: t.sent(),
            held_back: false,
            onvif_accepted: false,
            rtsp_accepted: false,
            setup_accepted: false,
            address_accepted: false,
            ..t
        });
        Self {
            max,
            tally: Mutex::new(tally),
        }
    }

    pub fn max(&self) -> u32 {
        self.max
    }

    fn with<T>(&self, change: impl FnOnce(&mut Tally) -> T) -> T {
        match self.tally.lock() {
            Ok(mut tally) => change(&mut tally),
            Err(poisoned) => change(&mut poisoned.into_inner()),
        }
    }

    pub fn tally(&self) -> Tally {
        self.with(|t| *t)
    }

    /// May one more request carry the password to `service`? `stage_limit`
    /// caps what may be spent so far (the ONVIF stage leaves room for RTSP).
    /// `None`: do not send it (recorded as held back).
    pub fn spend(&self, service: Service, stage_limit: u32) -> Option<Spend> {
        let max = self.max;
        self.with(|t| {
            if t.accepted(service) {
                return Some(Spend {
                    service,
                    counted: false,
                });
            }
            if t.sent() >= max.min(stage_limit) {
                t.held_back = true;
                return None;
            }
            match service {
                Service::Onvif => t.onvif_sent += 1,
                Service::Rtsp => t.rtsp_sent += 1,
                Service::Setup => t.setup_sent += 1,
                Service::AddressChange => t.address_sent += 1,
            }
            Some(Spend {
                service,
                counted: true,
            })
        })
    }

    /// The camera accepted the password over this service: what that
    /// service spent is no longer a risk.
    pub fn accepted(&self, spend: Spend) {
        self.with(|t| match spend.service {
            Service::Onvif => {
                t.onvif_accepted = true;
                t.onvif_sent = 0;
                t.onvif_refused = 0;
            }
            Service::Rtsp => {
                t.rtsp_accepted = true;
                t.rtsp_sent = 0;
                t.rtsp_refused = 0;
            }
            Service::Setup => {
                t.setup_accepted = true;
                t.setup_sent = 0;
                t.setup_refused = 0;
            }
            Service::AddressChange => {
                t.address_accepted = true;
                t.address_sent = 0;
                t.address_refused = 0;
            }
        });
    }

    /// The camera refused the password outright (it stays counted).
    pub fn refused(&self, spend: Spend) {
        if !spend.counted {
            return;
        }
        self.with(|t| match spend.service {
            Service::Onvif => t.onvif_refused += 1,
            Service::Rtsp => t.rtsp_refused += 1,
            Service::Setup => t.setup_refused += 1,
            Service::AddressChange => t.address_refused += 1,
        });
    }

    pub fn is_accepted(&self, service: Service) -> bool {
        self.with(|t| t.accepted(service))
    }

    /// Nothing more may carry the password to `service`.
    pub fn is_spent(&self, service: Service) -> bool {
        let max = self.max;
        self.with(|t| !t.accepted(service) && t.sent() >= max)
    }
}

/// What a check of one address left unaccepted, kept for [`REMEMBER_FOR`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Remembered {
    /// A keyed hash of the username and password (never the password).
    key: u64,
    pub tally: Tally,
    /// When a password was last sent and not accepted.
    pub at: Instant,
}

/// Unaccepted sign-ins per camera address.
#[derive(Default)]
pub(crate) struct SignIns {
    /// Random keys for this process: the hashes mean nothing elsewhere.
    keys: std::collections::hash_map::RandomState,
    by_address: HashMap<Ipv4Addr, Remembered>,
}

impl SignIns {
    pub fn key(&self, credentials: Option<&Credentials>) -> Option<u64> {
        let credentials = credentials?;
        let mut hasher = self.keys.build_hasher();
        credentials.username.hash(&mut hasher);
        credentials.password.hash(&mut hasher);
        Some(hasher.finish())
    }

    fn prune(&mut self, now: Instant) {
        self.by_address
            .retain(|_, r| now.duration_since(r.at) < REMEMBER_FOR);
    }

    /// What earlier checks of `address` with the same credentials spent.
    /// Other credentials forget it.
    pub fn recall(&mut self, address: Ipv4Addr, key: Option<u64>) -> Option<Remembered> {
        self.prune(Instant::now());
        let remembered = *self.by_address.get(&address)?;
        if Some(remembered.key) == key {
            Some(remembered)
        } else {
            self.by_address.remove(&address);
            None
        }
    }

    /// Keep what a finished check left unaccepted (`found`: forget it).
    pub fn record(
        &mut self,
        address: Ipv4Addr,
        key: Option<u64>,
        tally: Tally,
        earlier_at: Option<Instant>,
        found: bool,
    ) {
        let Some(key) = key.filter(|_| !found && tally.sent() > 0) else {
            self.by_address.remove(&address);
            return;
        };
        // The window runs from the last password sent, not from a check
        // that sent none.
        let at = match earlier_at {
            Some(at) if tally.sent() <= tally.earlier => at,
            _ => Instant::now(),
        };
        self.by_address
            .insert(address, Remembered { key, tally, at });
    }

    #[cfg(test)]
    pub fn age_for_test(&mut self, address: Ipv4Addr, by: Duration) {
        if let Some(r) = self.by_address.get_mut(&address) {
            r.at = r.at.checked_sub(by).unwrap_or(r.at);
        }
    }
}

/// "once", "twice", "3 times".
pub(crate) fn times(n: u32) -> String {
    match n {
        1 => "once".into(),
        2 => "twice".into(),
        n => format!("{n} times"),
    }
}

/// The plain words for a check that stopped on the password.
pub(crate) fn refused_message(tally: &Tally, max: u32) -> String {
    let mut over = Vec::new();
    if tally.onvif_refused > 0 {
        over.push("over ONVIF");
    }
    if tally.rtsp_refused > 0 {
        over.push("over RTSP");
    }
    if tally.setup_refused > 0 {
        over.push("at its local sign-in");
    }
    if tally.address_refused > 0 {
        over.push("over its maker's discovery protocol");
    }
    let first = if over.is_empty() {
        "The camera did not accept that username and password (it gave no clear answer after the password was sent)".to_owned()
    } else {
        format!(
            "The camera refused that username and password {}",
            over.join(" and ")
        )
    };
    let sent = tally.sent();
    let window = if tally.earlier > 0 {
        " in the last 10 minutes"
    } else {
        ""
    };
    let stopped = sent >= max || tally.held_back;
    if sent == 0 {
        return format!("{first}.");
    }
    if stopped {
        format!(
            "{first}. NeuroWatch has sent it {}{window} and stops there so the camera does not lock the account. Check the username and password.",
            times(sent)
        )
    } else {
        format!(
            "{first}. NeuroWatch sent it {}{window}. Check the username and password.",
            times(sent)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(password: &str) -> Credentials {
        Credentials {
            username: "admin".into(),
            password: password.into(),
            allow_password_text: false,
        }
    }

    #[test]
    fn the_budget_is_shared_and_held_back_once_spent() {
        let budget = AuthBudget::new(2, None);
        // The ONVIF stage leaves one for RTSP.
        let onvif = budget.spend(Service::Onvif, 1).expect("first");
        budget.refused(onvif);
        assert_eq!(budget.spend(Service::Onvif, 1), None);
        let rtsp = budget.spend(Service::Rtsp, u32::MAX).expect("second");
        budget.refused(rtsp);
        assert!(budget.is_spent(Service::Rtsp));
        assert_eq!(budget.spend(Service::Rtsp, u32::MAX), None);
        let tally = budget.tally();
        assert_eq!((tally.sent(), tally.refused()), (2, 2));
        assert!(tally.held_back);
    }

    #[test]
    fn acceptance_is_per_service_and_clears_that_service() {
        let budget = AuthBudget::new(2, None);
        let first = budget.spend(Service::Rtsp, u32::MAX).expect("first");
        let second = budget.spend(Service::Rtsp, u32::MAX).expect("second");
        budget.accepted(second);
        let _ = first;
        assert_eq!(budget.tally().sent(), 0);
        assert!(budget.is_accepted(Service::Rtsp));
        // Accepted: no longer counted.
        for _ in 0..5 {
            assert!(budget.spend(Service::Rtsp, u32::MAX).is_some());
        }
        assert_eq!(budget.tally().sent(), 0);
        // ONVIF may keep other users: still counted.
        assert!(!budget.is_accepted(Service::Onvif));
        assert!(budget.spend(Service::Onvif, 2).is_some());
        assert_eq!(budget.tally().sent(), 1);
    }

    #[test]
    fn sign_ins_are_remembered_per_address_and_password() {
        let mut sign_ins = SignIns::default();
        let address = Ipv4Addr::new(192, 0, 2, 10);
        let wrong = sign_ins.key(Some(&creds("wrong")));
        let budget = AuthBudget::new(2, None);
        let spend = budget.spend(Service::Rtsp, u32::MAX).unwrap();
        budget.refused(spend);
        sign_ins.record(address, wrong, budget.tally(), None, false);
        let recalled = sign_ins.recall(address, wrong).expect("remembered");
        assert_eq!(recalled.tally.sent(), 1);
        let next = AuthBudget::new(2, Some(recalled.tally));
        assert_eq!(next.tally().earlier, 1);
        assert!(next.spend(Service::Rtsp, u32::MAX).is_some());
        assert_eq!(next.spend(Service::Rtsp, u32::MAX), None);
        // Another password starts again.
        let other = sign_ins.key(Some(&creds("other")));
        assert_ne!(wrong, other);
        assert!(sign_ins.recall(address, other).is_none());
        assert!(sign_ins.recall(address, wrong).is_none(), "forgotten");
        // A found camera, or ten minutes, forget it too.
        sign_ins.record(address, wrong, budget.tally(), None, true);
        assert!(sign_ins.recall(address, wrong).is_none());
        sign_ins.record(address, wrong, budget.tally(), None, false);
        sign_ins.age_for_test(address, REMEMBER_FOR);
        assert!(sign_ins.recall(address, wrong).is_none());
    }

    #[test]
    fn an_address_change_spends_the_same_budget_as_a_camera_check() {
        let mut sign_ins = SignIns::default();
        let address = Ipv4Addr::new(192, 0, 0, 64);
        let wrong = sign_ins.key(Some(&creds("wrong")));
        // A camera check of the address refused the password once…
        let check = AuthBudget::new(2, None);
        let spend = check.spend(Service::Onvif, u32::MAX).unwrap();
        check.refused(spend);
        sign_ins.record(address, wrong, check.tally(), None, false);
        // …so an address change with it may send it once more, then stops.
        let earlier = sign_ins.recall(address, wrong).expect("remembered");
        let change = AuthBudget::new(2, Some(earlier.tally));
        let spend = change
            .spend(Service::AddressChange, u32::MAX)
            .expect("one left");
        change.refused(spend);
        assert_eq!(change.spend(Service::AddressChange, u32::MAX), None);
        let tally = change.tally();
        assert_eq!((tally.sent(), tally.address_refused), (2, 1));
        assert!(tally.held_back);
        let text = refused_message(&tally, 2);
        assert!(
            text.contains("over its maker's discovery protocol"),
            "{text}"
        );
        assert!(text.contains("stops there"), "{text}");
        // And what the change spent is remembered for the next check.
        sign_ins.record(address, wrong, tally, Some(earlier.at), false);
        let next = sign_ins.recall(address, wrong).expect("remembered");
        assert_eq!(
            AuthBudget::new(2, Some(next.tally)).spend(Service::Rtsp, u32::MAX),
            None
        );
        // Accepted over the discovery protocol: no longer counted there.
        let ok = AuthBudget::new(2, None);
        let spend = ok.spend(Service::AddressChange, u32::MAX).unwrap();
        ok.accepted(spend);
        assert_eq!(ok.tally().sent(), 0);
        assert!(ok.is_accepted(Service::AddressChange));
    }

    #[test]
    fn messages_say_where_the_password_was_refused_and_how_often() {
        let tally = Tally {
            onvif_sent: 1,
            onvif_refused: 1,
            rtsp_sent: 1,
            rtsp_refused: 1,
            ..Tally::default()
        };
        let text = refused_message(&tally, 2);
        assert!(text.contains("over ONVIF and over RTSP"), "{text}");
        assert!(text.contains("sent it twice"), "{text}");
        assert!(text.contains("stops there"), "{text}");
        let onvif_only = Tally {
            onvif_sent: 1,
            onvif_refused: 1,
            ..Tally::default()
        };
        let text = refused_message(&onvif_only, 2);
        assert!(
            text.contains("over ONVIF.") && text.contains("sent it once."),
            "{text}"
        );
        assert!(!text.contains("stops"), "{text}");
    }

    #[test]
    fn the_local_sign_in_shares_the_budget_with_onvif_and_rtsp() {
        // ONVIF refused once: turning RTSP on may send the password once more.
        let budget = AuthBudget::new(2, None);
        let onvif = budget.spend(Service::Onvif, 1).expect("onvif");
        budget.refused(onvif);
        let setup = budget.spend(Service::Setup, u32::MAX).expect("setup");
        budget.refused(setup);
        assert!(budget.is_spent(Service::Setup));
        assert_eq!(budget.spend(Service::Setup, u32::MAX), None);
        assert_eq!(budget.spend(Service::Rtsp, u32::MAX), None);
        let tally = budget.tally();
        assert_eq!((tally.sent(), tally.refused()), (2, 2));
        let text = refused_message(&tally, 2);
        assert!(
            text.contains("over ONVIF and at its local sign-in"),
            "{text}"
        );
        // A later check of the same address starts from what this one spent.
        let next = AuthBudget::new(2, Some(tally));
        assert_eq!(next.spend(Service::Setup, u32::MAX), None);
        // Accepted: the local sign-in no longer counts, ONVIF still does.
        let budget = AuthBudget::new(2, None);
        let setup = budget.spend(Service::Setup, u32::MAX).expect("setup");
        budget.accepted(setup);
        assert!(budget.is_accepted(Service::Setup));
        assert!(!budget.is_accepted(Service::Rtsp));
        assert_eq!(budget.tally().sent(), 0);
    }
}
