//! The preferences' two pages for pairing: the code that lets a new device
//! connect to the server on this computer ([`Offer`], as `baud pair` does),
//! and this computer as the new device of another server ([`AddHost`], as
//! `baud pair join` does).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use baud_client_core::pairing::{self, Address, Code, Invitation, Joined, Link};
use baud_client_core::servers::Servers;
use baud_client_core::status::sanitize;
use baud_proto::methods::client::{PairingEndedParams, PairingOutcome};
use baud_proto::methods::devices::DevicesPairResult;
use gtk::{gio, glib};
use qrcodegen::{QrCode, QrCodeEcc};

use crate::hosts::{button, scope_text};
use crate::prefs;

/// The side of a QR code's module, in logical pixels.
const MODULE: i32 = 5;

/// The longest text from another machine shown, in characters.
const MAX_TEXT: usize = 300;

/// What a new device may do: its title, its scope and what that means.
const ACCESS: [(&str, &str, &str); 3] = [
    ("Full Access", "full", "Everything you can do here"),
    (
        "Read and Input",
        "input",
        "See every session and type in it, but not open or close any",
    ),
    ("Read Only", "read-only", "See every session"),
];

/// The page that shows a pairing code.
pub struct Offer {
    page: adw::NavigationPage,
    access: adw::ComboRow,
    /// What `access` is in.
    group: adw::PreferencesGroup,
    body: adw::Bin,
    stage: Cell<Stage>,
    /// Says how long the code still works.
    left: RefCell<Option<(gtk::Label, Instant)>>,
    open: Box<dyn Fn(&str)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Waiting for the server's code.
    Asking,
    Showing,
    /// A device paired, or the code is no good any more.
    Over,
}

impl Offer {
    /// `open` asks the server for a pairing with a scope; the answer goes to
    /// [`show`](Self::show) or [`failed`](Self::failed).
    pub fn new(open: impl Fn(&str) + 'static) -> Rc<Self> {
        let access = adw::ComboRow::builder()
            .title("Access")
            .model(&gtk::StringList::new(&ACCESS.map(|a| a.0)))
            .build();
        let group = adw::PreferencesGroup::new();
        group.add(&access);
        let body = adw::Bin::new();
        let content = column(24);
        content.append(&group);
        content.append(&body);
        let this = Rc::new(Self {
            page: subpage("Pair a Device", &content),
            access,
            group,
            body,
            stage: Cell::new(Stage::Over),
            left: RefCell::default(),
            open: Box::new(open),
        });
        let weak = Rc::downgrade(&this);
        this.access.connect_selected_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.ask();
            }
        });
        let weak = Rc::downgrade(&this);
        glib::timeout_add_seconds_local(1, move || match weak.upgrade() {
            Some(this) => {
                this.update_left();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        this
    }

    pub fn page(&self) -> &adw::NavigationPage {
        &self.page
    }

    /// Asks for a code for the access chosen, in place of the one shown.
    pub fn ask(&self) {
        let (_, scope, about) = ACCESS[(self.access.selected() as usize).min(ACCESS.len() - 1)];
        self.access.set_subtitle(about);
        self.set(Stage::Asking, &spinner());
        (self.open)(scope);
    }

    fn set(&self, stage: Stage, body: &impl IsA<gtk::Widget>) {
        self.stage.set(stage);
        self.left.take();
        self.group.set_visible(true);
        self.body.set_child(Some(body));
    }

    /// Shows the code. False if it isn't wanted any more.
    pub fn show(self: &Rc<Self>, offered: &DevicesPairResult) -> bool {
        if self.stage.get() != Stage::Asking {
            return false;
        }
        let content = column(18);
        if let Ok(code) = QrCode::encode_text(&offered.link, QrCodeEcc::Low) {
            content.append(&qr(code));
        }
        let left = text("");
        content.append(&left);
        if only_loopback(&offered.addresses) {
            let warning = text(
                "The server only listens on this computer, so no other device can reach it. \
                 Start it with baud-server --quic-listen 0.0.0.0",
            );
            warning.add_css_class("warning");
            content.append(&warning);
        }

        let other = prefs::group("Without a Camera");
        let link = adw::ActionRow::builder()
            .title("Pairing Link")
            .subtitle("Paste it on the device, in Add Host or in baud pair join")
            .use_markup(false)
            .build();
        let copy = button("Copy");
        let (copied, weak) = (offered.link.clone(), Rc::downgrade(self));
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&copied);
            if let Some(this) = weak.upgrade() {
                this.toast("Pairing link copied");
            }
        });
        link.add_suffix(&copy);
        other.add(&link);
        let address = offered.addresses.first().map_or("", String::as_str);
        let words = adw::ActionRow::builder()
            .title(format!("Words, with the Address {address}"))
            .subtitle(&offered.words)
            .subtitle_selectable(true)
            .use_markup(false)
            .build();
        other.add(&words);
        content.append(&other);

        self.set(Stage::Showing, &content);
        let until = Instant::now() + Duration::from_secs(offered.expires_in.into());
        self.left.replace(Some((left, until)));
        self.update_left();
        true
    }

    fn update_left(&self) {
        if let Some((label, until)) = self.left.borrow().as_ref() {
            let text = left_text(until.saturating_duration_since(Instant::now()));
            if label.text() != text {
                label.set_text(&text);
            }
        }
    }

    /// The pairing is over.
    pub fn ended(self: &Rc<Self>, ended: &PairingEndedParams) {
        match (ended.outcome, &ended.device) {
            (PairingOutcome::Paired, Some(device)) => {
                let digits = ended.confirmation.as_deref().unwrap_or("no digits");
                let label = sanitize(&device.label, MAX_TEXT);
                let page = status(
                    "object-select-symbolic",
                    &format!("Paired with {label}"),
                    &format!(
                        "Access: {}. The device should show {digits}. If it shows something \
                         else, another device got in: go back and revoke it.",
                        scope_text(&device.scope, None)
                    ),
                );
                self.set(Stage::Over, &page);
                // It has its access.
                self.group.set_visible(false);
            }
            // The one before the code being asked for: cancelled to make room
            // for it, or over just before that.
            _ if self.stage.get() == Stage::Asking => {}
            _ => self.failed(&why_ended(ended)),
        }
    }

    /// There is no code, or it is no good any more.
    pub fn failed(self: &Rc<Self>, why: &str) {
        // A device that has paired stays.
        if self.stage.get() == Stage::Over {
            return;
        }
        let page = status("dialog-warning-symbolic", "No Code", why);
        let again = gtk::Button::builder()
            .label("New Code")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let weak = Rc::downgrade(self);
        again.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.ask();
            }
        });
        page.set_child(Some(&again));
        self.set(Stage::Over, &page);
    }

    fn toast(&self, text: &str) {
        let dialog = self
            .page
            .ancestor(adw::PreferencesDialog::static_type())
            .and_downcast::<adw::PreferencesDialog>();
        if let Some(dialog) = dialog {
            prefs::toast(&dialog, text);
        }
    }
}

fn why_ended(ended: &PairingEndedParams) -> String {
    let why = match ended.outcome {
        PairingOutcome::Expired => "No device used the code in time.",
        PairingOutcome::TooManyFailures => "Too many devices tried a wrong code.",
        PairingOutcome::Cancelled => "The server ended the pairing.",
        PairingOutcome::Failed | PairingOutcome::Paired => "The device couldn't be paired.",
    };
    match &ended.message {
        Some(m) => format!("{why} {}", sanitize(m, MAX_TEXT)),
        None => why.to_owned(),
    }
}

fn left_text(left: Duration) -> String {
    let minutes = left.as_secs().div_ceil(60);
    let time = match minutes {
        0 | 1 => "one more minute".to_owned(),
        n => format!("{n} minutes"),
    };
    format!("Scan this with Baud on the other device. It works once, for {time}.")
}

fn only_loopback(addresses: &[String]) -> bool {
    addresses
        .iter()
        .all(|a| Address::parse(a, pairing::DEFAULT_PORT).is_ok_and(|a| a.is_loopback()))
}

/// The code, black on white with the white edge the standard asks for.
fn qr(code: QrCode) -> gtk::Widget {
    /// In modules. The frame's padding is the rest of the four.
    const QUIET: i32 = 1;
    let side = (code.size() + 2 * QUIET) * MODULE;
    let area = gtk::DrawingArea::builder()
        .content_width(side)
        .content_height(side)
        .accessible_role(gtk::AccessibleRole::Img)
        .build();
    area.update_property(&[gtk::accessible::Property::Label(
        "QR code of the pairing link",
    )]);
    area.set_draw_func(move |_, cr, _, _| {
        cr.set_source_rgb(0.0, 0.0, 0.0);
        for y in 0..code.size() {
            for x in 0..code.size() {
                if code.get_module(x, y) {
                    let at = |n: i32| f64::from((n + QUIET) * MODULE);
                    cr.rectangle(at(x), at(y), MODULE.into(), MODULE.into());
                }
            }
        }
        // Fails only if the surface has.
        let _ = cr.fill();
    });
    let frame = adw::Bin::builder()
        .child(&area)
        .halign(gtk::Align::Center)
        .css_classes(["qr"])
        .build();
    frame.upcast()
}

/// The page that pairs this computer with a server.
pub struct AddHost {
    body: adw::Bin,
    link: adw::EntryRow,
    address: adw::EntryRow,
    error: gtk::Label,
    pair: gtk::Button,
    /// Called once a server is saved, though the page may have gone.
    joined: Rc<dyn Fn()>,
}

impl AddHost {
    pub fn page(joined: impl Fn() + 'static) -> adw::NavigationPage {
        let link = adw::EntryRow::builder()
            .title("Pairing Link or Words")
            .build();
        let address = adw::EntryRow::builder()
            .title("The Host's Address")
            .visible(false)
            .build();
        let group = adw::PreferencesGroup::builder()
            .description(
                "Run <tt>baud pair</tt> on the host, or open Pair a Device in its preferences, \
                 and paste the link it shows. The twelve words work too, with the host's \
                 address.",
            )
            .build();
        group.add(&link);
        group.add(&address);
        let error = text("");
        error.add_css_class("error");
        error.set_visible(false);
        let pair = gtk::Button::builder()
            .label("Pair")
            .halign(gtk::Align::Center)
            .sensitive(false)
            .css_classes(["suggested-action"])
            .build();
        let form = column(18);
        form.append(&group);
        form.append(&error);
        form.append(&pair);
        let body = adw::Bin::builder().child(&form).build();
        let page = subpage("Add Host", &body);

        let this = Rc::new(Self {
            body,
            link,
            address,
            error,
            pair,
            joined: Rc::new(joined),
        });
        for entry in [&this.link, &this.address] {
            let weak = Rc::downgrade(&this);
            entry.connect_changed(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.typed();
                }
            });
            let weak = Rc::downgrade(&this);
            entry.connect_entry_activated(move |_| {
                if let Some(this) = weak.upgrade()
                    && this.pair.is_sensitive()
                {
                    this.join();
                }
            });
        }
        // The page keeps it.
        let button = this.pair.clone();
        let keep = Rc::clone(&this);
        page.connect_destroy(move |_| {
            let _ = &keep;
        });
        let weak = Rc::downgrade(&this);
        button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.join();
            }
        });
        page
    }

    fn typed(&self) {
        let link = self.link.text();
        let words = !link.trim().is_empty() && !may_be_link(&link);
        self.address.set_visible(words);
        self.error.set_visible(false);
        let ready = !link.trim().is_empty() && (!words || !self.address.text().trim().is_empty());
        self.pair.set_sensitive(ready);
    }

    fn join(self: &Rc<Self>) {
        let invitation = match invitation(&self.link.text(), &self.address.text()) {
            Ok(i) => i,
            Err(e) => return self.failed(&e),
        };
        self.busy(true);
        let (weak, saved) = (Rc::downgrade(self), Rc::clone(&self.joined));
        glib::spawn_future_local(async move {
            let joined = gio::spawn_blocking(move || {
                let servers = Servers::of_this_user().map_err(|e| e.to_string())?;
                pairing::join(&servers, &invitation, &pairing::this_device(), None)
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|_| Err("something went wrong in Baud".to_owned()));
            if joined.is_ok() {
                saved();
            }
            let Some(this) = weak.upgrade() else { return };
            this.busy(false);
            match joined {
                Ok(joined) => this.done(&joined),
                Err(e) => this.failed(&format!("Can't pair: {}", sanitize(&e, MAX_TEXT))),
            }
        });
    }

    fn busy(&self, busy: bool) {
        for w in [
            self.link.upcast_ref::<gtk::Widget>(),
            self.address.upcast_ref(),
            self.pair.upcast_ref(),
        ] {
            w.set_sensitive(!busy);
        }
        self.pair.set_label(if busy { "Pairing…" } else { "Pair" });
        if busy {
            self.error.set_visible(false);
        }
    }

    fn failed(&self, why: &str) {
        self.error.set_text(why);
        self.error.set_visible(true);
    }

    fn done(&self, joined: &Joined) {
        let page = status(
            "object-select-symbolic",
            &format!("Paired with {}", joined.server.name),
            &format!(
                "Access: {}. The host should show {}. If it shows something else, revoke this \
                 device there.",
                scope_text(&joined.paired.scope.to_string(), None),
                joined.paired.confirmation
            ),
        );
        self.body.set_child(Some(&page));
    }
}

/// Whether this is a link, or the start of one being typed.
fn may_be_link(text: &str) -> bool {
    let text = text.trim_start();
    Link::looks_like(text) || "baud://".starts_with(&text.to_ascii_lowercase())
}

/// The link, or the words with the address to use them at.
fn invitation(text: &str, address: &str) -> Result<Invitation, String> {
    if may_be_link(text) {
        let link: Link = text.trim().parse().map_err(|_| {
            "That isn't a whole pairing link. It starts with baud://pair?".to_owned()
        })?;
        return Ok(link.into());
    }
    let code = Code::from_words(text).map_err(|e| format!("Those aren't the words: {e}"))?;
    let address = Address::parse(address.trim(), pairing::DEFAULT_PORT)
        .map_err(|e| format!("That isn't an address: {e}"))?;
    Ok(Invitation {
        addresses: vec![address],
        host: None,
        code,
    })
}

// ---- Widgets ----

fn subpage(title: &str, content: &impl IsA<gtk::Widget>) -> adw::NavigationPage {
    let clamp = adw::Clamp::builder()
        .child(content)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(12)
        .margin_end(12)
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scrolled));
    adw::NavigationPage::new(&toolbar, title)
}

fn column(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn text(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build()
}

fn spinner() -> gtk::Spinner {
    gtk::Spinner::builder()
        .spinning(true)
        .width_request(32)
        .height_request(32)
        .halign(gtk::Align::Center)
        .build()
}

fn status(icon: &str, title: &str, about: &str) -> adw::StatusPage {
    adw::StatusPage::builder()
        .icon_name(icon)
        // Only the description is markup.
        .title(title)
        .description(glib::markup_escape_text(about))
        .css_classes(["compact"])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "baud://pair?v=1&a=192.168.1.5:19200\
                        &k=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&c=AAAAAAAAAAAAAAAAAAAAAA";
    const TWELVE: &str = "legal winner thank year wave sausage worth useful legal winner thank \
                          yellow";

    #[test]
    fn a_link_is_enough_and_words_need_an_address() {
        let i = invitation(&format!(" {LINK}\n"), "").unwrap();
        assert!(i.host.is_some());
        let i = invitation(TWELVE, " desk ").unwrap();
        assert!(i.host.is_none());
        assert_eq!(i.addresses[0].to_string(), "desk:19200");
        for (text, address) in [
            (&LINK[..60], ""),
            (TWELVE, ""),
            ("legal winner", "desk"),
            (TWELVE, "desk:x"),
        ] {
            // The code isn't repeated.
            let e = invitation(text, address).unwrap_err();
            assert!(!e.contains("AAAA") && !e.contains("legal"), "{e}");
        }
    }

    #[test]
    fn a_link_being_typed_isnt_taken_for_words() {
        assert!(may_be_link("ba") && may_be_link("baud:/") && may_be_link(LINK));
        assert!(!may_be_link("bacon") && !may_be_link("legal"));
    }

    #[test]
    fn says_how_long_a_code_works() {
        let text = |s| left_text(Duration::from_secs(s));
        assert!(text(300).ends_with("for 5 minutes."));
        assert!(text(61).ends_with("for 2 minutes."));
        assert!(text(59).ends_with("for one more minute."));
        assert!(text(0).ends_with("for one more minute."));
    }

    #[test]
    fn why_a_pairing_ended_is_said_safely() {
        let ended = PairingEndedParams {
            outcome: PairingOutcome::Failed,
            device: None,
            confirmation: None,
            message: Some("no\u{1b}[31m".into()),
        };
        let why = why_ended(&ended);
        assert!(why.starts_with("The device couldn't be paired. no"));
        assert!(!why.contains('\u{1b}'));
    }
}
