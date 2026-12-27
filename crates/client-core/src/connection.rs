//! When to connect, and what a shell shows about it.
//!
//! [`Connection`] decides when the client dials and what state it is in; it
//! does no I/O and takes the time as a parameter (a [`Duration`] since any
//! fixed origin), so its rules are tested without waiting.
//!
//! - A connection that is lost is dialed again at once, then after 100 ms,
//!   doubling to 5 s. The state is [`Reconnecting`](ConnectionState::Reconnecting),
//!   in which input is held for the program.
//! - After 30 s of that, or if the first dial of all fails, the state is
//!   [`Offline`](ConnectionState::Offline): input is refused, since by the
//!   time it got through it could answer a question nobody remembers. The
//!   client keeps dialing.
//! - An error dialing again can't fix (no common protocol version, another
//!   user's server) stops the dialing until the person asks to try again.

use std::time::Duration;

/// How [`Connection`] retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// The delay before the second dial; each later one waits twice as
    /// long as the one before.
    pub first_delay: Duration,
    pub max_delay: Duration,
    /// How long after a loss it stops holding input.
    pub offline_after: Duration,
    /// How long a connection must last before a loss is dialed at once
    /// again: a server that accepts connections and drops them isn't
    /// dialed in a loop.
    pub stable_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            first_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(5),
            offline_after: Duration::from_secs(30),
            stable_after: Duration::from_secs(5),
        }
    }
}

/// What to show about the connection. Every state but `Connected` leaves
/// the last screens up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// The first dial is under way.
    Connecting,
    Connected,
    /// The connection was lost and is being made again. Input is held and
    /// sent once it is.
    Reconnecting {
        /// Why it was lost, for the person.
        reason: String,
    },
    /// There is no connection and input is refused.
    Offline {
        /// Why the last dial failed, for the person.
        reason: String,
        /// Whether the client keeps dialing by itself. If not, only
        /// `retry_now` does.
        retrying: bool,
    },
}

/// Why a dial failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialError {
    /// For the person.
    pub message: String,
    /// Dialing again won't help until something changes.
    pub fatal: bool,
}

#[derive(Debug)]
enum Dial {
    /// Due at this time.
    At(Duration),
    /// Under way.
    Now,
    /// None: connected, or given up.
    Never,
}

/// The connection's state machine.
#[derive(Debug)]
pub struct Connection {
    policy: RetryPolicy,
    state: ConnectionState,
    dial: Dial,
    /// Dials that didn't lead to a stable connection, in a row.
    failures: u32,
    connected_at: Duration,
    lost_at: Duration,
    /// The last thing that went wrong.
    error: String,
}

impl Connection {
    /// Wants to dial at once.
    pub fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            state: ConnectionState::Connecting,
            dial: Dial::At(Duration::ZERO),
            failures: 0,
            connected_at: Duration::ZERO,
            lost_at: Duration::ZERO,
            error: String::new(),
        }
    }

    pub fn state(&self) -> &ConnectionState {
        &self.state
    }

    pub fn is_connected(&self) -> bool {
        self.state == ConnectionState::Connected
    }

    fn is_reconnecting(&self) -> bool {
        matches!(self.state, ConnectionState::Reconnecting { .. })
    }

    /// Whether input typed now is held for later (or sent), not refused.
    pub fn takes_input(&self) -> bool {
        !matches!(self.state, ConnectionState::Offline { .. })
    }

    /// Whether to dial now. Answers yes once per dial: the caller then
    /// reports how it went.
    pub fn should_dial(&mut self, now: Duration) -> bool {
        match self.dial {
            Dial::At(at) if at <= now => {
                self.dial = Dial::Now;
                true
            }
            _ => false,
        }
    }

    /// The dial worked.
    pub fn connected(&mut self, now: Duration) {
        self.state = ConnectionState::Connected;
        self.dial = Dial::Never;
        self.connected_at = now;
    }

    /// The dial failed.
    pub fn failed(&mut self, now: Duration, e: DialError) {
        self.failures = self.failures.saturating_add(1);
        self.dial = if e.fatal {
            Dial::Never
        } else {
            Dial::At(now + self.delay())
        };
        self.error = e.message;
        let waiting =
            self.is_reconnecting() && now.saturating_sub(self.lost_at) < self.policy.offline_after;
        if e.fatal || !waiting {
            self.state = ConnectionState::Offline {
                reason: self.error.clone(),
                retrying: !e.fatal,
            };
        }
    }

    /// The connection was lost, for this reason.
    pub fn lost(&mut self, now: Duration, reason: String) {
        if now.saturating_sub(self.connected_at) >= self.policy.stable_after {
            self.failures = 0;
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.error.clone_from(&reason);
        self.state = ConnectionState::Reconnecting { reason };
        self.lost_at = now;
        self.dial = Dial::At(now + self.delay());
    }

    /// The person asked, or something changed that makes it worth a try
    /// (the network came back, the app came to the front).
    pub fn retry_now(&mut self, now: Duration) {
        if !self.is_connected() && !matches!(self.dial, Dial::Now) {
            self.failures = 0;
            self.dial = Dial::At(now);
        }
        if let ConnectionState::Offline { retrying, .. } = &mut self.state {
            *retrying = true;
        }
    }

    /// Moves to `Offline` when it is time.
    pub fn tick(&mut self, now: Duration) {
        if self.is_reconnecting() && now >= self.gives_up_at() {
            self.state = ConnectionState::Offline {
                reason: self.error.clone(),
                retrying: true,
            };
        }
    }

    /// When to call [`tick`](Self::tick) and
    /// [`should_dial`](Self::should_dial) next, if nothing else happens.
    pub fn deadline(&self) -> Option<Duration> {
        let dial = match self.dial {
            Dial::At(at) => Some(at),
            Dial::Now | Dial::Never => None,
        };
        let give_up = self.is_reconnecting().then(|| self.gives_up_at());
        dial.into_iter().chain(give_up).min()
    }

    fn gives_up_at(&self) -> Duration {
        self.lost_at + self.policy.offline_after
    }

    fn delay(&self) -> Duration {
        match self.failures {
            0 => Duration::ZERO,
            n => self
                .policy
                .first_delay
                .saturating_mul(1u32.checked_shl(n - 1).unwrap_or(u32::MAX))
                .min(self.policy.max_delay),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn error(fatal: bool) -> DialError {
        DialError {
            message: "no".into(),
            fatal,
        }
    }

    fn connected() -> Connection {
        let mut c = Connection::new(RetryPolicy::default());
        assert!(c.should_dial(ms(0)));
        assert!(!c.should_dial(ms(0)));
        c.connected(ms(0));
        assert_eq!(c.deadline(), None);
        c
    }

    #[test]
    fn a_first_failure_is_offline_at_once_and_retried() {
        let mut c = Connection::new(RetryPolicy::default());
        assert_eq!(c.state(), &ConnectionState::Connecting);
        assert!(c.should_dial(ms(0)));
        c.failed(ms(5), error(false));
        assert_eq!(
            c.state(),
            &ConnectionState::Offline {
                reason: "no".into(),
                retrying: true
            }
        );
        assert!(!c.should_dial(ms(104)));
        assert!(c.should_dial(ms(105)));
        c.connected(ms(106));
        assert!(c.is_connected());
    }

    #[test]
    fn a_lost_connection_is_dialed_at_once_then_backs_off() {
        let mut c = connected();
        let mut now = ms(10_000);
        c.lost(now, "gone".into());
        assert!(c.is_reconnecting());
        let mut waits = Vec::new();
        for _ in 0..8 {
            let at = c.deadline().unwrap();
            waits.push((at - now).as_millis());
            now = at;
            assert!(c.should_dial(now));
            c.failed(now, error(false));
        }
        assert_eq!(waits, [0, 100, 200, 400, 800, 1600, 3200, 5000]);
        assert!(c.is_reconnecting());
    }

    #[test]
    fn it_goes_offline_after_a_while_and_keeps_dialing() {
        let mut c = connected();
        c.lost(ms(10_000), "gone".into());
        // Also while a dial hangs.
        assert!(c.should_dial(ms(10_000)));
        assert_eq!(c.deadline(), Some(ms(40_000)));
        c.tick(ms(39_999));
        assert!(c.takes_input());
        c.tick(ms(40_000));
        assert!(!c.takes_input());
        c.failed(ms(41_000), error(false));
        assert!(c.deadline().is_some());
        // A failure that comes past the limit goes offline by itself.
        let mut c = connected();
        c.lost(ms(10_000), "gone".into());
        assert!(c.should_dial(ms(10_000)));
        c.failed(ms(45_000), error(false));
        assert!(!c.takes_input());
    }

    #[test]
    fn a_fatal_error_waits_for_the_person() {
        let mut c = connected();
        c.lost(ms(10_000), "gone".into());
        assert!(c.should_dial(ms(10_000)));
        c.failed(ms(10_001), error(true));
        assert!(matches!(
            c.state(),
            ConnectionState::Offline {
                retrying: false,
                ..
            }
        ));
        assert_eq!(c.deadline(), None);
        c.retry_now(ms(20_000));
        assert!(c.should_dial(ms(20_000)));
        // Asking again while it dials changes nothing.
        c.retry_now(ms(20_001));
        assert!(!c.should_dial(ms(20_001)));
    }

    #[test]
    fn a_server_that_drops_connections_is_not_dialed_in_a_loop() {
        let mut c = connected();
        let mut now = ms(100);
        let mut waits = Vec::new();
        for _ in 0..4 {
            c.lost(now, "gone".into());
            let at = c.deadline().unwrap();
            waits.push((at - now).as_millis());
            now = at;
            assert!(c.should_dial(now));
            c.connected(now);
        }
        assert_eq!(waits, [100, 200, 400, 800]);
        // One that lasts starts over.
        c.lost(now + ms(5_000), "gone".into());
        assert_eq!(c.deadline(), Some(now + ms(5_000)));
    }

    #[test]
    fn huge_failure_counts_do_not_overflow() {
        let mut c = connected();
        c.lost(ms(10_000), "gone".into());
        c.failures = u32::MAX;
        c.failed(ms(10_000), error(false));
        assert_eq!(c.deadline(), Some(ms(15_000)));
    }
}
