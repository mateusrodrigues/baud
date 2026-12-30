//! The preferences' page of hosts and devices: the servers this computer
//! can reach, its key, and the devices that may connect to the server on
//! this computer.
//!
//! It has a connection of its own to that server, attached to no session,
//! for as long as the dialog is open. A pairing lasts as long as the
//! connection that opened it, so closing the dialog ends that too.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use adw::prelude::*;
use baud_client_core::client::Client;
use baud_client_core::connection::ConnectionState;
use baud_client_core::engine::{CallError, EngineConfig, Event};
use baud_client_core::servers::{SavedServer, Servers};
use baud_client_core::session::Session;
use baud_client_core::status::sanitize;
use baud_proto::ErrorCode;
use baud_proto::methods::NoParams;
use baud_proto::methods::client::PairingEndedParams;
use baud_proto::methods::devices::{
    DeviceInfo, DevicesCancelPairing, DevicesList, DevicesPair, DevicesPairParams,
    DevicesPairResult, DevicesRevoke, DevicesRevokeParams,
};
use gtk::{gio, glib};

use crate::host::{Dialer, ServerId};
use crate::pair::{AddHost, Offer};
use crate::prefs;

/// How often the list of devices is read again while it is on screen, in
/// seconds: the server doesn't tell when it changes.
const REFRESH: u32 = 3;

/// The longest label shown, in characters. The server allows 64.
const MAX_LABEL: usize = 80;

/// What the client's thread and the calls tell the page.
enum Msg {
    Connection(ConnectionState),
    Sessions(Arc<[Session]>),
    Listed(Result<Vec<DeviceInfo>, CallError>),
    Revoked(Result<(), CallError>),
    /// The answer to the request for a code with this number.
    Offered(u64, Result<DevicesPairResult, CallError>),
    Ended(PairingEndedParams),
}

/// What there is to say about the devices that may connect.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Devices {
    /// Not known yet, or not any more.
    Unknown,
    /// The server takes no connections from other devices.
    Off,
    Listed(Vec<DeviceInfo>),
    Failed(String),
}

/// What is kept about this computer as a client of other servers.
struct Own {
    /// This device's key: its fingerprint, its kind and the whole of it.
    key: Result<(String, &'static str, String), String>,
    servers: Result<Vec<SavedServer>, String>,
}

pub struct Hosts {
    dialog: glib::WeakRef<adw::PreferencesDialog>,
    page: adw::PreferencesPage,
    client: Client,
    tx: async_channel::Sender<Msg>,
    server: ServerId,
    hosts: Rows,
    key: adw::ActionRow,
    copy: gtk::Button,
    /// The whole key, to copy.
    whole_key: RefCell<String>,
    pair: adw::ActionRow,
    devices: Rows,
    connection: RefCell<ConnectionState>,
    sessions: RefCell<Arc<[Session]>>,
    servers: RefCell<Result<Vec<SavedServer>, String>>,
    listed: RefCell<Devices>,
    /// The page that shows a pairing code, while it is open.
    offer: RefCell<Option<Rc<Offer>>>,
    /// This connection may have a pairing open.
    pairing: Cell<bool>,
    /// The number of the last request for a code. The answers to those
    /// before it are for codes that have been cancelled.
    asked: Cell<u64>,
}

impl Hosts {
    pub fn start(dialog: &adw::PreferencesDialog, server: &ServerId, dialer: Dialer) -> Rc<Self> {
        let page = prefs::page("Hosts & Devices", "network-server-symbolic");
        let hosts = prefs::group("Hosts");
        let add = button("Add Host…");
        hosts.set_header_suffix(Some(&add));
        page.add(&hosts);

        let this = prefs::group("This Device");
        let key = adw::ActionRow::builder()
            .title("Device Key")
            .subtitle_selectable(true)
            .use_markup(false)
            .build();
        let copy = button("Copy");
        copy.set_tooltip_text(Some("Copy the public key, to add it to a server by hand"));
        copy.set_sensitive(false);
        key.add_suffix(&copy);
        this.add(&key);
        let pair = adw::ActionRow::builder()
            .title("Pair a Device")
            .use_markup(false)
            .build();
        let show = button("Show QR Code");
        pair.add_suffix(&show);
        this.add(&pair);
        page.add(&this);

        let devices = prefs::group("Devices Allowed on This Computer");
        page.add(&devices);

        let (tx, rx) = async_channel::unbounded();
        let events = tx.clone();
        let client = Client::start(dialer, EngineConfig::default(), move |e| {
            let msg = match e {
                Event::Connection(c) => Msg::Connection(c),
                Event::Sessions(s) => Msg::Sessions(s),
                Event::PairingEnded(p) => Msg::Ended(p),
                _ => return,
            };
            let _ = events.send_blocking(msg);
        });
        let this = Rc::new(Self {
            dialog: dialog.downgrade(),
            page,
            client,
            tx,
            server: server.clone(),
            hosts: Rows::new(hosts),
            key,
            copy: copy.clone(),
            whole_key: RefCell::default(),
            pair,
            devices: Rows::new(devices),
            connection: RefCell::new(ConnectionState::Connecting),
            sessions: RefCell::default(),
            servers: RefCell::new(Ok(Vec::new())),
            listed: RefCell::new(Devices::Unknown),
            offer: RefCell::default(),
            pairing: Cell::new(false),
            asked: Cell::new(0),
        });
        this.show_hosts();
        this.show_devices();
        this.load();

        let connect = |button: &gtk::Button, f: fn(&Rc<Self>)| {
            let weak = Rc::downgrade(&this);
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    f(&this);
                }
            });
        };
        connect(&add, Self::add_host);
        connect(&show, Self::offer);
        connect(&copy, |this| {
            this.copy.clipboard().set_text(&this.whole_key.borrow());
            this.toast("Public key copied");
        });

        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.handle(msg);
            }
        });
        let weak = Rc::downgrade(&this);
        glib::timeout_add_seconds_local(REFRESH, move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if this.page.is_mapped() {
                this.list();
            }
            glib::ControlFlow::Continue
        });
        this
    }

    pub fn page(&self) -> &adw::PreferencesPage {
        &self.page
    }

    fn toast(&self, text: &str) {
        if let Some(dialog) = self.dialog.upgrade() {
            prefs::toast(&dialog, text);
        }
    }

    fn connected(&self) -> bool {
        *self.connection.borrow() == ConnectionState::Connected
    }

    fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::Connection(state) => {
                self.connection.replace(state);
                self.show_hosts();
                if self.connected() {
                    self.list();
                } else {
                    self.set_devices(Devices::Unknown);
                    // The pairing went with the connection.
                    if self.pairing.replace(false)
                        && let Some(offer) = self.offer.borrow().as_ref()
                    {
                        offer
                            .failed("The connection to the server was lost, and the code with it.");
                    }
                }
            }
            Msg::Sessions(sessions) => {
                self.sessions.replace(sessions);
                self.show_devices();
            }
            Msg::Listed(Ok(devices)) => self.set_devices(Devices::Listed(devices)),
            // The state of the connection says it.
            Msg::Listed(Err(CallError::Disconnected)) => {}
            Msg::Listed(Err(e)) if is_off(&e) => self.set_devices(Devices::Off),
            Msg::Listed(Err(e)) => self.set_devices(Devices::Failed(error_text(&e))),
            Msg::Revoked(r) => {
                if let Err(e) = r {
                    self.toast(&format!("Can't revoke it: {}", error_text(&e)));
                }
                self.list();
            }
            Msg::Offered(asked, r) if asked == self.asked.get() => self.offered(r),
            Msg::Offered(..) => {}
            Msg::Ended(ended) => {
                if let Some(offer) = self.offer.borrow().as_ref() {
                    offer.ended(&ended);
                }
                self.list();
            }
        }
    }

    // ---- This computer as a client ----

    /// Reads this device's key, which is made on first use, and the servers
    /// it has paired with.
    fn load(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let own = gio::spawn_blocking(own).await;
            if let (Some(this), Ok(own)) = (weak.upgrade(), own) {
                this.loaded(own);
            }
        });
    }

    fn loaded(self: &Rc<Self>, own: Own) {
        match own.key {
            Ok((fingerprint, kind, whole)) => {
                self.key.set_subtitle(&format!("{fingerprint} · {kind}"));
                self.whole_key.replace(whole);
                self.copy.set_sensitive(true);
            }
            Err(e) => self.key.set_subtitle(&e),
        }
        *self.servers.borrow_mut() = own.servers;
        self.show_hosts();
    }

    fn show_hosts(self: &Rc<Self>) {
        let mut rows = Vec::new();
        match self.servers.borrow().as_ref() {
            Ok(servers) => {
                for s in servers {
                    let address = s.addresses.first().map(ToString::to_string);
                    let row = host_row(&s.name, &address.unwrap_or_default(), "Paired Key");
                    let remove = button("Remove");
                    remove.add_css_class("revoke");
                    let (weak, name) = (Rc::downgrade(self), s.name.clone());
                    remove.connect_clicked(move |_| {
                        if let Some(this) = weak.upgrade() {
                            this.ask_to_remove(&name);
                        }
                    });
                    row.add_suffix(&remove);
                    rows.push(row.upcast());
                }
            }
            Err(e) => rows.push(note("Can't Read the Paired Hosts", e)),
        }
        let state = connection_text(&self.connection.borrow());
        let about = match &self.server {
            ServerId::Local(name) if self.server != ServerId::default() => {
                format!("Local socket · server {name} · {state}")
            }
            _ => format!("Local socket · {state}"),
        };
        let row = host_row("This Computer", &about, "Local");
        if self.connected() {
            row.add_prefix(&live());
        }
        rows.push(row.upcast());
        self.hosts.set(rows);
    }

    fn add_host(self: &Rc<Self>) {
        let Some(dialog) = self.dialog.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let page = AddHost::page(move || {
            if let Some(this) = weak.upgrade() {
                this.load();
            }
        });
        dialog.push_subpage(&page);
    }

    fn ask_to_remove(self: &Rc<Self>, name: &str) {
        let ask = adw::AlertDialog::new(
            Some("Remove Host?"),
            Some(&format!(
                "This computer forgets “{name}”, and can't connect to it until it is paired \
                 with it again. “{name}” still allows this computer until this device is revoked \
                 there."
            )),
        );
        ask.add_responses(&[("cancel", "_Cancel"), ("remove", "_Remove")]);
        ask.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        ask.set_default_response(Some("cancel"));
        ask.set_close_response("cancel");
        let (weak, name) = (Rc::downgrade(self), name.to_owned());
        ask.connect_response(Some("remove"), move |_, _| {
            let (weak, name) = (weak.clone(), name.clone());
            glib::spawn_future_local(async move {
                let removed = gio::spawn_blocking(move || {
                    Servers::of_this_user().and_then(|s| s.remove(&name))
                })
                .await;
                let Some(this) = weak.upgrade() else { return };
                if let Ok(Err(e)) = removed {
                    this.toast(&format!("Can't remove it: {e}"));
                }
                this.load();
            });
        });
        ask.present(self.dialog.upgrade().as_ref());
    }

    // ---- The devices of the server here ----

    fn list(&self) {
        let tx = self.tx.clone();
        self.client.call::<DevicesList>(NoParams {}, move |r| {
            let _ = tx.send_blocking(Msg::Listed(r.map(|l| l.devices)));
        });
    }

    fn set_devices(self: &Rc<Self>, devices: Devices) {
        if *self.listed.borrow() != devices {
            self.listed.replace(devices);
            self.show_devices();
        }
    }

    fn show_devices(self: &Rc<Self>) {
        let listed = self.listed.borrow().clone();
        self.pair
            .set_sensitive(matches!(listed, Devices::Listed(_)));
        self.pair.set_subtitle(match listed {
            Devices::Off => "Other devices can't connect to this computer yet",
            _ => "Lets another device connect to this computer",
        });
        let rows = match listed {
            Devices::Unknown => vec![note("Not Known", "There is no connection to the server")],
            Devices::Off => vec![note(
                "Network Access Is Off",
                "Start the server with baud-server --quic to let other devices connect",
            )],
            Devices::Failed(e) => vec![note("Can't List the Devices", &e)],
            Devices::Listed(d) if d.is_empty() => {
                vec![note("No Devices", "A device can connect once it is paired")]
            }
            Devices::Listed(devices) => devices.iter().map(|d| self.device_row(d)).collect(),
        };
        self.devices.set(rows);
    }

    fn device_row(self: &Rc<Self>, device: &DeviceInfo) -> gtk::Widget {
        let label = sanitize(&device.label, MAX_LABEL);
        let row = adw::ActionRow::builder()
            .title(&label)
            .subtitle(device_text(device, &self.sessions.borrow()))
            .tooltip_text(&device.fingerprint)
            .use_markup(false)
            .build();
        let revoke = button("Revoke");
        revoke.add_css_class("revoke");
        let (weak, fingerprint) = (Rc::downgrade(self), device.fingerprint.clone());
        revoke.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.ask_to_revoke(&label, &fingerprint);
            }
        });
        row.add_suffix(&revoke);
        row.upcast()
    }

    fn ask_to_revoke(self: &Rc<Self>, label: &str, fingerprint: &str) {
        let ask = adw::AlertDialog::new(
            Some("Revoke Device?"),
            Some(&format!(
                "“{label}” is disconnected at once, and can't connect to this computer again \
                 until it is paired again."
            )),
        );
        ask.add_responses(&[("cancel", "_Cancel"), ("revoke", "_Revoke")]);
        ask.set_response_appearance("revoke", adw::ResponseAppearance::Destructive);
        ask.set_default_response(Some("cancel"));
        ask.set_close_response("cancel");
        let (weak, device) = (Rc::downgrade(self), fingerprint.to_owned());
        ask.connect_response(Some("revoke"), move |_, _| {
            let Some(this) = weak.upgrade() else { return };
            let tx = this.tx.clone();
            let params = DevicesRevokeParams {
                device: device.clone(),
            };
            this.client.call::<DevicesRevoke>(params, move |r| {
                let _ = tx.send_blocking(Msg::Revoked(r.map(drop)));
            });
        });
        ask.present(self.dialog.upgrade().as_ref());
    }

    // ---- Pairing a device with the server here ----

    /// Opens the page with the code for a new device.
    fn offer(self: &Rc<Self>) {
        let Some(dialog) = self.dialog.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let offer = Offer::new(move |scope| {
            if let Some(this) = weak.upgrade() {
                this.open_pairing(scope);
            }
        });
        let (weak, gone) = (Rc::downgrade(self), Rc::downgrade(&offer));
        offer.page().connect_hidden(move |_| {
            // A page is hidden once it has slid away, when another may be
            // open already.
            if let Some(this) = weak.upgrade()
                && this
                    .offer
                    .borrow_mut()
                    .take_if(|o| Weak::ptr_eq(&Rc::downgrade(o), &gone))
                    .is_some()
            {
                this.cancel_pairing();
            }
        });
        dialog.push_subpage(offer.page());
        self.offer.replace(Some(Rc::clone(&offer)));
        offer.ask();
    }

    fn open_pairing(&self, scope: &str) {
        // The server has one pairing at a time.
        self.cancel_pairing();
        self.pairing.set(true);
        let asked = self.asked.get() + 1;
        self.asked.set(asked);
        let tx = self.tx.clone();
        let params = DevicesPairParams {
            scope: scope.to_owned(),
            label: None,
            addresses: Vec::new(),
        };
        self.client.call::<DevicesPair>(params, move |r| {
            let _ = tx.send_blocking(Msg::Offered(asked, r));
        });
    }

    /// Ends the pairing this connection may have open. One that is over
    /// already is none of its business.
    fn cancel_pairing(&self) {
        if self.pairing.replace(false) {
            self.client
                .call::<DevicesCancelPairing>(NoParams {}, |_| {});
        }
    }

    fn offered(&self, r: Result<DevicesPairResult, CallError>) {
        let offer = self.offer.borrow().clone();
        match (r, offer) {
            // The page has gone, and the pairing was ended with it.
            (_, None) => {}
            (Ok(offered), Some(offer)) => {
                if !offer.show(&offered) {
                    // A device used the code before this one.
                    self.cancel_pairing();
                }
            }
            (Err(e), Some(offer)) => offer.failed(&error_text(&e)),
        }
    }
}

fn own() -> Own {
    let servers = match Servers::of_this_user() {
        Ok(s) => s,
        Err(e) => {
            return Own {
                key: Err(e.to_string()),
                servers: Err(e.to_string()),
            };
        }
    };
    Own {
        key: servers.device_key().map_err(|e| e.to_string()).map(|k| {
            let key = k.public_key();
            let kind = match key.type_name() {
                "ssh-ed25519" => "Ed25519",
                _ => "P-256",
            };
            (key.fingerprint().to_string(), kind, key.to_openssh())
        }),
        servers: servers.list().map_err(|e| e.to_string()),
    }
}

/// The server has no network listener, so it knows of no devices.
fn is_off(e: &CallError) -> bool {
    matches!(e, CallError::Server(e) if e.code == ErrorCode::MethodNotFound)
}

fn error_text(e: &CallError) -> String {
    match e {
        CallError::Disconnected => "There is no connection to the server".to_owned(),
        CallError::Server(e) => e.message.clone(),
        CallError::BadAnswer(_) => e.to_string(),
    }
}

fn connection_text(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connecting => "connecting",
        ConnectionState::Connected => "connected",
        ConnectionState::Reconnecting { .. } => "reconnecting",
        ConnectionState::Offline { .. } => "offline",
    }
}

/// What a device may do, and whether it is here now.
fn device_text(device: &DeviceInfo, sessions: &[Session]) -> String {
    let scope = scope_text(&device.scope, Some(sessions));
    if device.connections > 0 {
        format!("{scope} · connected")
    } else {
        format!("{scope} · added {}", device.added)
    }
}

/// A scope in words, with the session it is limited to. `sessions` is every
/// session of the server the scope is for, if they are known.
pub fn scope_text(scope: &str, sessions: Option<&[Session]>) -> String {
    let (session, base) = match scope.strip_prefix("session:") {
        Some(rest) => match rest.rsplit_once(':') {
            Some((id, base)) => (Some(id), base),
            None => return scope.to_owned(),
        },
        None => (None, scope),
    };
    let what = match base {
        "full" => "Full access",
        "input" => "Read and input",
        "read-only" => "Read only",
        _ => return scope.to_owned(),
    };
    let Some(id) = session else {
        return what.to_owned();
    };
    let Some(sessions) = sessions else {
        return format!("{what}, one session");
    };
    let at = sessions.iter().position(|s| {
        s.id.as_str()
            .strip_prefix("session:")
            .unwrap_or(s.id.as_str())
            == id
    });
    match at.map(|i| (i, sessions[i].label.as_deref())) {
        Some((_, Some(label))) => format!("{what}, session {}", sanitize(label, MAX_LABEL)),
        Some((i, None)) => format!("{what}, session {}", i + 1),
        None => format!("{what}, a session that has closed"),
    }
}

/// A button in a row.
pub fn button(label: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .valign(gtk::Align::Center)
        .build()
}

fn host_row(name: &str, about: &str, how: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(name)
        .subtitle(about)
        .use_markup(false)
        .build();
    let how = gtk::Label::builder()
        .label(how)
        .valign(gtk::Align::Center)
        .css_classes(["how"])
        .build();
    row.add_suffix(&how);
    row
}

/// The mark of a host that is connected. The row says it in words.
fn live() -> gtk::Widget {
    gtk::Box::builder()
        .valign(gtk::Align::Center)
        .css_classes(["live"])
        .accessible_role(gtk::AccessibleRole::Presentation)
        .build()
        .upcast()
}

/// A row that says something in place of a list.
fn note(title: &str, text: &str) -> gtk::Widget {
    adw::ActionRow::builder()
        .title(title)
        .subtitle(text)
        .use_markup(false)
        .build()
        .upcast()
}

/// A group whose rows are replaced together.
struct Rows {
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<gtk::Widget>>,
}

impl Rows {
    fn new(group: adw::PreferencesGroup) -> Self {
        Self {
            group,
            rows: RefCell::default(),
        }
    }

    fn set(&self, rows: Vec<gtk::Widget>) {
        for old in self.rows.borrow().iter() {
            self.group.remove(old);
        }
        for new in &rows {
            self.group.add(new);
        }
        self.rows.replace(rows);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_is_described_in_words() {
        let mut d = DeviceInfo {
            fingerprint: "SHA256:x".into(),
            key: "ssh-ed25519 x".into(),
            label: "phone".into(),
            scope: "full".into(),
            added: "2026-12-29".into(),
            connections: 0,
        };
        assert_eq!(device_text(&d, &[]), "Full access · added 2026-12-29");
        d.connections = 2;
        d.scope = "read-only".into();
        assert_eq!(device_text(&d, &[]), "Read only · connected");
    }

    #[test]
    fn a_scope_names_its_session() {
        let session = |id: &str, label: Option<&str>| Session {
            id: id.into(),
            label: label.map(str::to_owned),
            active_window: "w".into(),
            windows: Vec::new(),
        };
        let all = [session("a", Some("api")), session("b", None)];
        let text = |scope| scope_text(scope, Some(&all));
        assert_eq!(text("input"), "Read and input");
        assert_eq!(text("session:a:read-only"), "Read only, session api");
        assert_eq!(text("session:b:input"), "Read and input, session 2");
        assert_eq!(
            text("session:c:input"),
            "Read and input, a session that has closed"
        );
        // Another server's sessions aren't known.
        assert_eq!(
            scope_text("session:c:input", None),
            "Read and input, one session"
        );
        // One this build doesn't know is shown as it is.
        assert_eq!(text("admin"), "admin");
    }
}
