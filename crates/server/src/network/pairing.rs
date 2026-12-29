//! The open pairing, if there is one: the single-use code that lets one
//! new device enroll its key (`devices.pair`, `baud pair`). What the code,
//! its proofs and the link are is in `baud_auth::pairing`, the connection
//! that carries them in `baud_transport::pairing`; this is what the server
//! allows, with the clock passed in and no I/O.
//!
//! - One pairing at a time.
//! - It lasts [`LIFETIME`], and ends when the connection that opened it
//!   does, so walking away or closing `baud pair` closes it.
//! - The code works once. It is used up as soon as a right proof comes,
//!   before the key is written to authorized_devices, so two devices can't
//!   both get in with it, whatever happens to the write.
//! - [`MAX_FAILURES`] wrong proofs end it. (Guessing 128 random bits is
//!   hopeless anyway; this is so that someone trying is noticed.)
//! - Whoever opened it must still be allowed to: a device revoked meanwhile
//!   can't bring another one in.
//!
//! Proofs are compared in constant time (`Code::verify`).

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use baud_auth::Scope;
use baud_auth::authorized_devices::Label;
use baud_auth::pairing::{Address, Binding, Code, Proof, Side};
use baud_proto::methods::client::{PairingEndedParams, PairingOutcome};

use crate::model::ClientId;

/// How long a pairing stays open.
pub const LIFETIME: Duration = Duration::from_secs(5 * 60);

/// How many wrong proofs end it.
pub const MAX_FAILURES: u32 = 5;

/// The most addresses the server finds for a link by itself: more would
/// only make the QR code harder to scan.
const MAX_FOUND: usize = 4;

/// Tells the connection that opened the pairing how it ended.
pub(crate) type Report = Box<dyn FnOnce(PairingEndedParams) + Send>;

/// What a pairing gives, and to whom it belongs.
pub(crate) struct Offer {
    pub(crate) code: Code,
    pub(crate) scope: Scope,
    /// The new device's label; `None` leaves it to the device.
    pub(crate) label: Option<Label>,
    /// The connection that opened it.
    pub(crate) owner: ClientId,
    /// Whether that connection may still pair devices.
    pub(crate) allowed: Box<dyn Fn() -> bool + Send>,
    pub(crate) report: Report,
}

struct Open {
    id: u64,
    offer: Offer,
    expires: Instant,
    failures: u32,
}

/// Where the server keeps its open pairing.
#[derive(Default)]
pub struct Pairing {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    open: Option<Open>,
    last_id: u64,
}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("open", &self.lock().open.is_some())
            .finish()
    }
}

/// What came of a device's proof.
pub(crate) enum Attempt {
    /// Right: the code is used up, and the device is to be trusted.
    Right(Grant),
    /// Wrong. `closed` if it was one too many, and ended the pairing.
    Wrong { closed: bool },
    /// No pairing is open.
    Closed,
}

/// What the device with the right code gets. Whoever holds it owes the
/// owner a [`Report`].
pub(crate) struct Grant {
    pub(crate) scope: Scope,
    pub(crate) label: Option<Label>,
    /// The server's own proof, for the device.
    pub(crate) proof: Proof,
    pub(crate) report: Report,
}

/// An `outcome` with nothing else to say.
pub(crate) fn ended(outcome: PairingOutcome, message: Option<&str>) -> PairingEndedParams {
    PairingEndedParams {
        outcome,
        device: None,
        confirmation: None,
        message: message.map(str::to_owned),
    }
}

impl Pairing {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens a pairing until `expires`. Returns its number, for
    /// [`expire`](Self::expire), or `None` if one is open already.
    pub(crate) fn open(&self, offer: Offer, expires: Instant, now: Instant) -> Option<u64> {
        // One that is past its time, but whose timer hasn't run yet, is
        // over, and so is one whose owner may no longer pair, but hasn't
        // disconnected yet.
        self.expire_if(|open| open.expires <= now);
        self.end_if(
            |open| !(open.offer.allowed)(),
            PairingOutcome::Cancelled,
            None,
        );
        let mut state = self.lock();
        if state.open.is_some() {
            return None;
        }
        state.last_id += 1;
        let id = state.last_id;
        state.open = Some(Open {
            id,
            offer,
            expires,
            failures: 0,
        });
        Some(id)
    }

    /// Whether a device could pair now.
    pub(crate) fn is_open(&self, now: Instant) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| now < open.expires && (open.offer.allowed)())
    }

    /// Checks a device's `proof` (`None`: it wasn't even one).
    pub(crate) fn attempt(
        &self,
        binding: &Binding,
        proof: Option<&Proof>,
        now: Instant,
    ) -> Attempt {
        let mut state = self.lock();
        let Some(open) = state.open.as_mut() else {
            return Attempt::Closed;
        };
        if now >= open.expires || !(open.offer.allowed)() {
            // The timer, or the owner's disconnect, ends it.
            return Attempt::Closed;
        }
        let right = proof.is_some_and(|p| open.offer.code.verify(Side::Device, binding, p));
        if right {
            let Open { offer, .. } = state.open.take().expect("checked above");
            return Attempt::Right(Grant {
                proof: offer.code.proof(Side::Server, binding),
                scope: offer.scope,
                label: offer.label,
                report: offer.report,
            });
        }
        open.failures += 1;
        if open.failures < MAX_FAILURES {
            return Attempt::Wrong { closed: false };
        }
        let open = state.open.take();
        drop(state);
        finish(open, PairingOutcome::TooManyFailures, None);
        Attempt::Wrong { closed: true }
    }

    /// Ends pairing `id`, whose time is up. Nothing if it is over already.
    pub(crate) fn expire(&self, id: u64) -> bool {
        self.expire_if(|open| open.id == id)
    }

    fn expire_if(&self, which: impl Fn(&Open) -> bool) -> bool {
        self.end_if(which, PairingOutcome::Expired, None)
    }

    /// Ends the pairing `owner` opened. False if it has none.
    pub(crate) fn cancel(&self, owner: ClientId) -> bool {
        self.end_if(
            |open| open.offer.owner == owner,
            PairingOutcome::Cancelled,
            None,
        )
    }

    /// Ends the pairing, whoever opened it.
    pub(crate) fn cancel_any(&self, why: &str) -> bool {
        self.end_if(|_| true, PairingOutcome::Cancelled, Some(why))
    }

    fn end_if(
        &self,
        which: impl Fn(&Open) -> bool,
        outcome: PairingOutcome,
        message: Option<&str>,
    ) -> bool {
        let open = self.lock().open.take_if(|open| which(open));
        finish(open, outcome, message)
    }
}

/// Reports the end of a pairing, with no lock held.
fn finish(open: Option<Open>, outcome: PairingOutcome, message: Option<&str>) -> bool {
    let Some(open) = open else {
        return false;
    };
    (open.offer.report)(ended(outcome, message));
    true
}

/// The addresses to put in a link for a listener bound to `bound`, when
/// nobody gave any: the bound one, or, if that is every address
/// (`0.0.0.0`, `[::]`), those of `interfaces`, private IPv4 ones first (a
/// phone on the same network is the usual case).
pub(crate) fn reachable(bound: SocketAddr, interfaces: &[(String, IpAddr)]) -> Vec<Address> {
    if !bound.ip().is_unspecified() {
        return Address::try_from(bound).into_iter().collect();
    }
    let mut found: Vec<(u8, IpAddr)> = interfaces
        .iter()
        .filter(|(name, _)| !is_virtual(name))
        .filter_map(|&(_, ip)| match ip {
            IpAddr::V4(v4) if v4.is_loopback() || v4.is_link_local() => None,
            IpAddr::V4(v4) => Some((u8::from(!v4.is_private()), ip)),
            IpAddr::V6(_) if bound.is_ipv4() => None,
            IpAddr::V6(v6) if v6.is_loopback() || v6.is_unicast_link_local() => None,
            IpAddr::V6(_) => Some((2, ip)),
        })
        .collect();
    // Stable: interfaces keep the system's order.
    found.sort_by_key(|(rank, _)| *rank);
    let mut out: Vec<Address> = Vec::new();
    for (_, ip) in found {
        if let Ok(address) = Address::try_from(SocketAddr::new(ip, bound.port()))
            && !out.contains(&address)
        {
            out.push(address);
        }
    }
    out.truncate(MAX_FOUND);
    out
}

/// Bridges and pairs that containers and virtual machines make: no other
/// device reaches this machine through them.
fn is_virtual(interface: &str) -> bool {
    ["docker", "br-", "veth", "virbr", "vmnet", "podman", "cni"]
        .iter()
        .any(|prefix| interface.starts_with(prefix))
}

/// The addresses of this machine's interfaces, with their names.
pub(crate) fn interfaces() -> std::io::Result<Vec<(String, IpAddr)>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .map(|i| {
            let ip = i.ip();
            (i.name, ip)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, channel};

    use baud_auth::{KeyAlgorithm, SigningKey};

    use super::*;

    fn binding(channel: u8) -> Binding {
        let print = || {
            SigningKey::generate(KeyAlgorithm::Ed25519)
                .unwrap()
                .public_key()
                .fingerprint()
        };
        Binding {
            channel: [channel; 32],
            host: print(),
            device: print(),
        }
    }

    struct Opened {
        pairing: Pairing,
        id: u64,
        code: Code,
        owner: ClientId,
        allowed: Arc<AtomicBool>,
        reports: Receiver<PairingEndedParams>,
        start: Instant,
    }

    fn offer(
        code: &Code,
        owner: ClientId,
    ) -> (Offer, Arc<AtomicBool>, Receiver<PairingEndedParams>) {
        let (tx, reports) = channel();
        let allowed = Arc::new(AtomicBool::new(true));
        let offer = Offer {
            code: code.clone(),
            scope: Scope::Input,
            label: None,
            owner,
            allowed: Box::new({
                let allowed = Arc::clone(&allowed);
                move || allowed.load(Ordering::SeqCst)
            }),
            report: Box::new(move |r| tx.send(r).unwrap()),
        };
        (offer, allowed, reports)
    }

    fn open() -> Opened {
        let pairing = Pairing::default();
        let (code, owner, start) = (Code::generate().unwrap(), ClientId::new(), Instant::now());
        let (offer, allowed, reports) = offer(&code, owner);
        let id = pairing.open(offer, start + LIFETIME, start).unwrap();
        Opened {
            pairing,
            id,
            code,
            owner,
            allowed,
            reports,
            start,
        }
    }

    impl Opened {
        fn attempt(&self, code: &Code, now: Instant) -> Attempt {
            let b = binding(1);
            let proof = code.proof(Side::Device, &b);
            self.pairing.attempt(&b, Some(&proof), now)
        }

        fn ended(&self) -> Vec<PairingOutcome> {
            self.reports.try_iter().map(|r| r.outcome).collect()
        }
    }

    #[test]
    fn the_code_works_once() {
        let o = open();
        assert!(o.pairing.is_open(o.start));
        let b = binding(1);
        let proof = o.code.proof(Side::Device, &b);
        let Attempt::Right(grant) = o.pairing.attempt(&b, Some(&proof), o.start) else {
            panic!("the right proof was refused");
        };
        assert_eq!(grant.scope, Scope::Input);
        assert!(o.code.verify(Side::Server, &b, &grant.proof));
        assert!(!o.pairing.is_open(o.start));
        assert!(matches!(
            o.pairing.attempt(&b, Some(&proof), o.start),
            Attempt::Closed
        ));
        // The report is the grant holder's to send, and nobody else sends one.
        assert!(!o.pairing.expire(o.id) && !o.pairing.cancel(o.owner));
        assert_eq!(o.ended(), []);
    }

    #[test]
    fn a_proof_is_for_one_connection_and_one_side() {
        let o = open();
        let (b, other) = (binding(1), binding(2));
        for proof in [
            o.code.proof(Side::Device, &other),
            o.code.proof(Side::Server, &b),
        ] {
            assert!(matches!(
                o.pairing.attempt(&b, Some(&proof), o.start),
                Attempt::Wrong { closed: false }
            ));
        }
    }

    #[test]
    fn five_failures_close_it() {
        let o = open();
        let wrong = Code::generate().unwrap();
        for _ in 1..MAX_FAILURES - 1 {
            assert!(matches!(
                o.attempt(&wrong, o.start),
                Attempt::Wrong { closed: false }
            ));
        }
        // Something that isn't a proof counts too.
        assert!(matches!(
            o.pairing.attempt(&binding(1), None, o.start),
            Attempt::Wrong { closed: false }
        ));
        assert_eq!(o.ended(), []);
        assert!(matches!(
            o.attempt(&wrong, o.start),
            Attempt::Wrong { closed: true }
        ));
        assert_eq!(o.ended(), [PairingOutcome::TooManyFailures]);
        assert!(matches!(o.attempt(&o.code, o.start), Attempt::Closed));
    }

    #[test]
    fn a_right_proof_after_four_failures_still_counts() {
        let o = open();
        let wrong = Code::generate().unwrap();
        for _ in 1..MAX_FAILURES {
            o.attempt(&wrong, o.start);
        }
        assert!(matches!(o.attempt(&o.code, o.start), Attempt::Right(_)));
    }

    #[test]
    fn it_expires() {
        let o = open();
        let late = o.start + LIFETIME;
        assert!(o.pairing.is_open(late - Duration::from_millis(1)));
        assert!(!o.pairing.is_open(late));
        // Even before the timer ran.
        assert!(matches!(o.attempt(&o.code, late), Attempt::Closed));
        assert!(!o.pairing.expire(o.id + 1));
        assert!(o.pairing.expire(o.id));
        assert!(!o.pairing.expire(o.id));
        assert_eq!(o.ended(), [PairingOutcome::Expired]);
    }

    #[test]
    fn one_at_a_time() {
        let o = open();
        let (code, owner) = (Code::generate().unwrap(), ClientId::new());
        let (second, _, reports) = offer(&code, owner);
        assert!(
            o.pairing
                .open(second, o.start + LIFETIME, o.start)
                .is_none()
        );
        assert!(!o.pairing.cancel(owner));
        // Past its time, the first makes way.
        let late = o.start + LIFETIME;
        let (third, _, _) = offer(&code, owner);
        let id = o.pairing.open(third, late + LIFETIME, late).unwrap();
        assert_eq!(o.ended(), [PairingOutcome::Expired]);
        // Its timer comes late, and leaves the new one alone.
        assert!(!o.pairing.expire(o.id) && id != o.id);
        assert!(o.pairing.is_open(late));
        assert!(reports.try_recv().is_err());
    }

    #[test]
    fn an_owner_that_may_no_longer_pair_makes_way() {
        let o = open();
        o.allowed.store(false, Ordering::SeqCst);
        let (next, _, _reports) = offer(&o.code, ClientId::new());
        assert!(o.pairing.open(next, o.start + LIFETIME, o.start).is_some());
        assert_eq!(o.ended(), [PairingOutcome::Cancelled]);
        assert!(o.pairing.is_open(o.start));
    }

    #[test]
    fn it_ends_with_its_owner() {
        let o = open();
        o.allowed.store(false, Ordering::SeqCst);
        assert!(!o.pairing.is_open(o.start));
        assert!(matches!(o.attempt(&o.code, o.start), Attempt::Closed));
        assert!(!o.pairing.cancel(ClientId::new()));
        assert!(o.pairing.cancel(o.owner));
        assert_eq!(o.ended(), [PairingOutcome::Cancelled]);
    }

    #[test]
    fn addresses_for_the_link() {
        let show = |bound: &str, interfaces: &[(&str, &str)]| -> Vec<String> {
            let interfaces: Vec<_> = interfaces
                .iter()
                .map(|(n, ip)| ((*n).to_owned(), ip.parse().unwrap()))
                .collect();
            reachable(bound.parse().unwrap(), &interfaces)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let all = [
            ("lo", "127.0.0.1"),
            ("lo", "::1"),
            ("eth0", "2001:db8::5"),
            ("eth0", "fe80::1"),
            ("eth1", "203.0.113.9"),
            ("docker0", "172.17.0.1"),
            ("wlan0", "192.168.1.5"),
            ("wlan0", "169.254.3.4"),
        ];
        assert_eq!(show("127.0.0.1:19200", &all), ["127.0.0.1:19200"]);
        assert_eq!(show("192.0.2.1:7", &all), ["192.0.2.1:7"]);
        assert_eq!(
            show("0.0.0.0:19200", &all),
            ["192.168.1.5:19200", "203.0.113.9:19200"]
        );
        assert_eq!(
            show("[::]:19200", &all),
            [
                "192.168.1.5:19200",
                "203.0.113.9:19200",
                "[2001:db8::5]:19200"
            ]
        );
        let many = [("a", "10.0.0.1"); 1]
            .into_iter()
            .chain([("b", "10.0.0.1"), ("c", "10.0.0.2"), ("d", "10.0.0.3")])
            .chain([("e", "10.0.0.4"), ("f", "10.0.0.5")])
            .collect::<Vec<_>>();
        assert_eq!(show("0.0.0.0:1", &many).len(), MAX_FOUND);
        assert!(show("0.0.0.0:1", &all[..2]).is_empty());
    }
}
