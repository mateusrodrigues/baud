//! The connection, shown in the panes it matters to: the design system's
//! ConnectionState.
//!
//! While a pane's screen is old, the screen stays, dimmed, under a small
//! chip in its corner that says why. Nothing here is a dialog, and nothing
//! moves: the chip fades in and out over the pane. Typing that is refused
//! shakes the chip.

use std::cell::{Cell, RefCell};
use std::f64::consts::PI;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use baud_client_core::connection::ConnectionState;
use baud_client_core::engine::PaneState;
use baud_client_core::status::sanitize;
use gtk::glib;

use crate::canvas::Canvas;
use crate::terminal::TerminalView;

/// How long the chip and the dimming take to come and go: the design
/// system's `duration-calm`.
pub const CALM: Duration = Duration::from_millis(240);

/// How long a pane may be behind before it says so.
const BEHIND: Duration = Duration::from_secs(1);

/// How long the chip stands out after it refused something. Without
/// animations that is all it does.
const REFUSED: Duration = Duration::from_millis(600);

/// The chip's distance from the pane's edges, and how far a shake takes it,
/// in logical pixels.
const MARGIN: i32 = 8;
const SHAKE: f64 = 4.0;

/// The longest reason shown, in characters.
const MAX_REASON: usize = 300;

/// The connection of a window, as its panes show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub state: ConnectionState,
    /// What the server is called, in the middle of a sentence.
    pub host: String,
    /// This device may only watch, so none of its typing is held.
    pub read_only: bool,
}

/// What a pane's chip says.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shown {
    CatchingUp,
    Reconnecting {
        host: String,
        /// What is typed now is sent later.
        queued: bool,
    },
    Offline {
        /// The pane would take typing if it weren't for that.
        paused: bool,
        reason: String,
        /// The app keeps trying by itself. If not, the reason is something
        /// for the person to see to.
        retrying: bool,
    },
}

/// The words of a chip, and whether there is a button to try again.
#[derive(Debug, PartialEq, Eq)]
struct Words {
    text: String,
    retry: bool,
}

impl Shown {
    /// What the chip says, then what is left of it in panes too narrow for
    /// that.
    fn words(&self) -> Vec<Words> {
        let words = |retry: bool, texts: &[&str]| {
            let of = |t: &&str| Words {
                text: (*t).to_owned(),
                retry,
            };
            texts.iter().map(of).collect::<Vec<_>>()
        };
        let mut all = match self {
            Shown::CatchingUp => words(false, &["Catching up"]),
            Shown::Reconnecting { host, queued } => {
                let to = format!("Reconnecting to {host}");
                if *queued {
                    let queued = " · input queued";
                    let to = format!("{to}{queued}");
                    words(false, &[&to, &format!("Reconnecting{queued}")])
                } else {
                    words(false, &[&to])
                }
            }
            Shown::Offline { paused: true, .. } => {
                words(true, &["Offline · input paused", "Offline"])
            }
            Shown::Offline { paused: false, .. } => words(true, &["Offline"]),
        };
        match self {
            Shown::CatchingUp => {}
            Shown::Reconnecting { .. } => all.extend(words(false, &["Reconnecting"])),
            Shown::Offline { .. } => all.extend(words(false, &["Offline"])),
        }
        all
    }

    /// What it says where there is room.
    fn text(&self) -> String {
        self.words().swap_remove(0).text
    }
}

/// How far behind a pane is.
#[derive(Debug, Default)]
struct Lag {
    /// The connection was lost, and the pane hasn't had its screen since.
    lost: bool,
    /// Since when the pane has waited for its screen on this connection.
    since: Option<Instant>,
}

impl Lag {
    /// What to show at `now`, and when to look again if nothing happens
    /// before.
    fn show(
        &mut self,
        connection: &Connection,
        pane: &PaneState,
        now: Instant,
    ) -> (Option<Shown>, Option<Duration>) {
        let behind = matches!(pane, PaneState::Opening | PaneState::CatchingUp { .. });
        let types = !connection.read_only && (behind || *pane == PaneState::Live);
        let reconnecting = || Shown::Reconnecting {
            host: connection.host.clone(),
            queued: types,
        };
        match &connection.state {
            ConnectionState::Connecting => (None, None),
            ConnectionState::Reconnecting { .. } => {
                *self = Self {
                    lost: true,
                    since: None,
                };
                (Some(reconnecting()), None)
            }
            ConnectionState::Offline { reason, retrying } => {
                *self = Self {
                    lost: true,
                    since: None,
                };
                let shown = Shown::Offline {
                    paused: types,
                    reason: sanitize(reason, MAX_REASON),
                    retrying: *retrying,
                };
                (Some(shown), None)
            }
            ConnectionState::Connected if !behind => {
                *self = Self::default();
                (None, None)
            }
            ConnectionState::Connected => {
                let waited = now - *self.since.get_or_insert(now);
                if waited >= BEHIND {
                    return (Some(Shown::CatchingUp), None);
                }
                // The pane isn't back before its screen is, and holds what
                // is typed until then. Usually that is a moment: no other
                // words for it.
                (self.lost.then(reconnecting), Some(BEHIND - waited))
            }
        }
    }
}

/// A pane's chip, and the dimming of the pane under it.
#[derive(Clone)]
pub struct Chip(Rc<Inner>);

struct Inner {
    canvas: Rc<Canvas>,
    view: TerminalView,
    pane: RefCell<PaneState>,
    revealer: gtk::Revealer,
    chip: gtk::Box,
    spinner: gtk::Spinner,
    icon: gtk::Image,
    label: gtk::Label,
    reason: gtk::Label,
    retry: gtk::Button,
    shake: adw::TimedAnimation,
    lag: RefCell<Lag>,
    shown: RefCell<Option<Shown>>,
    /// How wide the pane is.
    room: Cell<i32>,
    /// Looks again once the pane has been behind for long enough.
    again: Timer,
    /// Ends the emphasis of a refusal.
    calm: Timer,
}

/// One timeout at a time.
type Timer = Cell<Option<glib::SourceId>>;

impl Chip {
    /// The chip for the pane `view` shows, hidden.
    pub fn new(canvas: Rc<Canvas>, view: &TerminalView) -> Self {
        let spinner = gtk::Spinner::new();
        let icon = gtk::Image::from_icon_name("network-offline-symbolic");
        let label = gtk::Label::builder()
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .build();
        let retry = gtk::Button::builder()
            .label("Retry Now")
            .action_name("win.retry")
            // The keyboard stays with the pane.
            .focus_on_click(false)
            .css_classes(["flat"])
            .build();
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        line.append(&spinner);
        line.append(&icon);
        line.append(&label);
        line.append(&retry);
        let reason = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .natural_wrap_mode(gtk::NaturalWrapMode::Word)
            .max_width_chars(44)
            .lines(5)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .css_classes(["reason"])
            .build();
        let chip = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["connection", "caption"])
            .accessible_role(gtk::AccessibleRole::Status)
            .build();
        chip.append(&line);
        chip.append(&reason);
        let revealer = gtk::Revealer::builder()
            .child(&chip)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(CALM.as_millis() as u32)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(MARGIN)
            .margin_end(MARGIN)
            .margin_start(MARGIN)
            .can_target(false)
            .build();
        let moved = revealer.downgrade();
        let target = adw::CallbackAnimationTarget::new(move |at| {
            if let Some(r) = moved.upgrade() {
                r.set_margin_end(MARGIN + shaken(at));
            }
        });
        let shake = adw::TimedAnimation::builder()
            .widget(&revealer)
            .value_from(0.0)
            .value_to(1.0)
            .duration(CALM.as_millis() as u32)
            .easing(adw::Easing::Linear)
            .target(&target)
            .build();
        let chip = Self(Rc::new(Inner {
            canvas,
            view: view.clone(),
            pane: RefCell::new(PaneState::Opening),
            revealer,
            chip,
            spinner,
            icon,
            label,
            reason,
            retry,
            shake,
            lag: RefCell::default(),
            shown: RefCell::default(),
            room: Cell::new(i32::MAX),
            again: Timer::default(),
            calm: Timer::default(),
        }));
        chip.update();
        chip
    }

    /// To put over the pane.
    pub fn widget(&self) -> &gtk::Widget {
        self.0.revealer.upcast_ref()
    }

    /// Follows the pane.
    pub fn set_pane(&self, pane: &PaneState) {
        self.0.pane.replace(pane.clone());
        self.update();
    }

    /// Follows the connection, which the canvas has.
    pub fn update(&self) {
        self.0.update();
    }

    /// The pane is this wide: says as much as there is room for. Called
    /// while GTK lays out, so what that changes waits.
    pub fn fit(&self, width: i32) {
        if self.0.room.replace(width) != width && self.0.shown.borrow().is_some() {
            let inner = Rc::downgrade(&self.0);
            glib::idle_add_local_once(move || {
                if let Some(inner) = inner.upgrade() {
                    inner.fill();
                }
            });
        }
    }

    /// Something typed went nowhere, as the chip says already: it stands
    /// out for a moment.
    pub fn refuse(&self) {
        let inner = &self.0;
        // A key held down is refused many times over.
        if inner.shake.state() != adw::AnimationState::Playing {
            inner.shake.play();
        }
        // Said once for as long as that goes on.
        if !inner.chip.has_css_class("refused") {
            inner.chip.add_css_class("refused");
            inner.announce();
        }
        inner.after(
            |i| &i.calm,
            REFUSED,
            |inner| {
                inner.chip.remove_css_class("refused");
            },
        );
    }
}

impl Inner {
    fn update(self: &Rc<Self>) {
        let (shown, again) = self.lag.borrow_mut().show(
            &self.canvas.connection(),
            &self.pane.borrow(),
            Instant::now(),
        );
        cancel(&self.again);
        if let Some(after) = again {
            self.after(|i| &i.again, after, |inner| inner.update());
        }
        if *self.shown.borrow() != shown {
            let old = self.shown.replace(shown);
            self.show(old.as_ref());
        }
    }

    fn show(&self, old: Option<&Shown>) {
        let shown = self.shown.borrow();
        self.view.set_dimmed(shown.is_some());
        self.revealer.set_reveal_child(shown.is_some());
        let offline = matches!(*shown, Some(Shown::Offline { .. }));
        // Otherwise the pointer has the pane under it.
        self.revealer.set_can_target(offline);
        // On its way out it says what it said.
        let Some(shown) = shown.as_ref() else {
            self.spinner.stop();
            return;
        };
        self.spinner.set_visible(!offline);
        self.spinner.set_spinning(!offline);
        self.icon.set_visible(offline);
        if let Shown::Offline { reason, .. } = shown {
            self.reason.set_text(reason);
        }
        self.fill();
        if old.is_none_or(|o| o.text() != shown.text()) {
            self.announce();
        }
    }

    /// Fills the chip with as much as the pane has room for.
    fn fill(&self) {
        let shown = self.shown.borrow();
        let Some(shown) = shown.as_ref() else { return };
        // It takes the width there is.
        self.reason.set_visible(false);
        for words in shown.words() {
            self.label.set_text(&words.text);
            self.retry.set_visible(words.retry);
            let (_, natural, ..) = self.chip.measure(gtk::Orientation::Horizontal, -1);
            if natural <= self.room.get().saturating_sub(2 * MARGIN) {
                break;
            }
        }
        // Why it is offline matters most when the app has stopped trying.
        // Elsewhere it is there to look up.
        if let Shown::Offline {
            reason, retrying, ..
        } = shown
        {
            let tell = !retrying && self.retry.is_visible();
            self.reason.set_visible(tell);
            self.chip
                .set_tooltip_text((!tell).then_some(reason.as_str()));
        } else {
            self.chip.set_tooltip_text(None);
        }
    }

    /// Reads the chip to a screen reader, once: from the pane in use.
    fn announce(&self) {
        if let Some(shown) = self
            .shown
            .borrow()
            .as_ref()
            .filter(|_| self.view.has_focus())
        {
            let priority = gtk::AccessibleAnnouncementPriority::Medium;
            self.chip.announce(&shown.text(), priority);
        }
    }

    /// Runs `f` after a while, in place of what `timer` was set for.
    fn after(
        self: &Rc<Self>,
        timer: fn(&Self) -> &Timer,
        delay: Duration,
        f: impl Fn(&Rc<Self>) + 'static,
    ) {
        cancel(timer(self));
        let inner: Weak<Self> = Rc::downgrade(self);
        timer(self).set(Some(glib::timeout_add_local_once(delay, move || {
            if let Some(inner) = inner.upgrade() {
                // It has run: there is nothing left to cancel.
                timer(&inner).take();
                f(&inner);
            }
        })));
    }
}

fn cancel(timer: &Timer) {
    if let Some(source) = timer.take() {
        source.remove();
    }
}

/// How far the chip is from its place at `at` (0 to 1) in a shake: there and
/// back twice, less each time.
fn shaken(at: f64) -> i32 {
    ((at * 4.0 * PI).sin() * (1.0 - at) * SHAKE).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(state: ConnectionState) -> Connection {
        Connection {
            state,
            host: "devbox".into(),
            read_only: false,
        }
    }

    fn reconnecting() -> Connection {
        connection(ConnectionState::Reconnecting {
            reason: "gone".into(),
        })
    }

    fn offline(retrying: bool) -> Connection {
        connection(ConnectionState::Offline {
            reason: "no\u{202e}".into(),
            retrying,
        })
    }

    fn catching_up() -> PaneState {
        PaneState::CatchingUp {
            since: Duration::ZERO,
        }
    }

    /// The chip's words, if there is one.
    fn text(shown: &(Option<Shown>, Option<Duration>)) -> Option<String> {
        shown.0.as_ref().map(Shown::text)
    }

    #[test]
    fn a_pane_that_is_up_to_date_shows_nothing() {
        let mut lag = Lag::default();
        let c = connection(ConnectionState::Connected);
        for pane in [PaneState::Live, PaneState::NotRunning, PaneState::Closed] {
            assert_eq!(lag.show(&c, &pane, Instant::now()), (None, None));
        }
    }

    #[test]
    fn a_pane_says_it_is_behind_after_a_second() {
        let mut lag = Lag::default();
        let c = connection(ConnectionState::Connected);
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        for pane in [PaneState::Opening, catching_up()] {
            assert_eq!(lag.show(&c, &pane, start), (None, Some(BEHIND)));
            let left = Duration::from_millis(1);
            assert_eq!(lag.show(&c, &pane, ms(999)), (None, Some(left)));
            let s = lag.show(&c, &pane, ms(1000));
            assert_eq!(text(&s).as_deref(), Some("Catching up"));
            assert_eq!(s.1, None);
            assert_eq!(lag.show(&c, &PaneState::Live, ms(1001)), (None, None));
        }
    }

    #[test]
    fn a_lost_connection_lasts_until_the_screen_is_back() {
        let mut lag = Lag::default();
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let queued = Some("Reconnecting to devbox · input queued".to_owned());
        assert_eq!(
            text(&lag.show(&reconnecting(), &catching_up(), start)),
            queued
        );
        // Long gone, but only just back.
        let c = connection(ConnectionState::Connected);
        let s = lag.show(&c, &catching_up(), ms(9000));
        assert_eq!((text(&s), s.1), (queued, Some(BEHIND)));
        let s = lag.show(&c, &catching_up(), ms(10_000));
        assert_eq!(text(&s).as_deref(), Some("Catching up"));
        assert_eq!(lag.show(&c, &PaneState::Live, ms(10_001)), (None, None));
        // Falling behind later has nothing to do with it.
        assert_eq!(
            lag.show(&c, &catching_up(), ms(20_000)),
            (None, Some(BEHIND))
        );
    }

    #[test]
    fn offline_says_why_and_whether_it_tries_again() {
        for tries in [true, false] {
            let s = Lag::default().show(&offline(tries), &catching_up(), Instant::now());
            assert_eq!(text(&s).as_deref(), Some("Offline · input paused"));
            let Some(Shown::Offline {
                reason, retrying, ..
            }) = s.0
            else {
                panic!("not offline");
            };
            assert_eq!((reason.as_str(), retrying), ("no<U+202E>", tries));
        }
    }

    #[test]
    fn input_is_not_said_to_wait_where_none_is_taken() {
        let watching = |c: Connection| Connection {
            read_only: true,
            ..c
        };
        let now = Instant::now();
        for (c, pane) in [
            (reconnecting(), PaneState::NotRunning),
            (watching(reconnecting()), catching_up()),
        ] {
            let s = Lag::default().show(&c, &pane, now);
            assert_eq!(text(&s).as_deref(), Some("Reconnecting to devbox"));
        }
        for (c, pane) in [
            (offline(true), PaneState::NotRunning),
            (watching(offline(true)), catching_up()),
        ] {
            let s = Lag::default().show(&c, &pane, now);
            assert_eq!(text(&s).as_deref(), Some("Offline"));
        }
    }

    #[test]
    fn a_narrow_pane_gets_fewer_words() {
        let said = |c: Connection| -> Vec<(String, bool)> {
            let (shown, _) = Lag::default().show(&c, &catching_up(), Instant::now());
            let words = shown.unwrap().words();
            words.into_iter().map(|w| (w.text, w.retry)).collect()
        };
        let all = |words: &[(&str, bool)]| -> Vec<(String, bool)> {
            words.iter().map(|(t, r)| ((*t).to_owned(), *r)).collect()
        };
        assert_eq!(
            said(reconnecting()),
            all(&[
                ("Reconnecting to devbox · input queued", false),
                ("Reconnecting · input queued", false),
                ("Reconnecting", false),
            ])
        );
        assert_eq!(
            said(offline(true)),
            all(&[
                ("Offline · input paused", true),
                ("Offline", true),
                ("Offline", false),
            ])
        );
    }

    #[test]
    fn a_shake_ends_where_it_began() {
        assert_eq!((shaken(0.0), shaken(1.0)), (0, 0));
        let at = |n: i32| shaken(f64::from(n) / 100.0);
        assert!((0..=100).all(|n| at(n).abs() <= MARGIN));
        assert!((0..=100).any(|n| at(n) > 1) && (0..=100).any(|n| at(n) < -1));
    }
}
