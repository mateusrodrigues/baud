//! The application and its windows: each has a sidebar with the server's
//! sessions, a header bar, the connection shown in place, and a tab for
//! each window of the session it is attached to, with its panes and what
//! their programs report.
//!
//! One process has every window: launching the app again opens another
//! there. What the windows share, a server's sessions and notifications
//! above all ([`Host`]), is there once.
//!
//! Which tab is active and which pane has focus are the server's, shared by
//! every client of the session. Going somewhere shows it at once and tells
//! the server; going there from elsewhere shows it here.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use baud_client_core::connection::ConnectionState;
use baud_client_core::engine::{CallError, EngineConfig, Event, Refused};
use baud_client_core::servers::{self, Servers};
use baud_client_core::session::{Block, Session, Window};
use baud_client_core::status::{Summary, sanitize};
use baud_client_core::{BlockId, SessionId, WindowId};
use baud_proto::ErrorCode;
use baud_proto::local;
use baud_proto::methods::client::{Selection, SetClipboardParams};
use baud_proto::methods::session::{
    CellSize, CloseBlock, CloseBlockParams, Direction, FocusBlock, FocusBlockParams, MoveWindow,
    MoveWindowParams, NewSplit, NewSplitParams, NewWindow, NewWindowParams, ResizeBlock,
    ResizeBlockParams, SelectWindow, SelectWindowParams, SessionClose, SessionCloseParams,
    SessionCreate, SessionCreateParams, SessionList, SetLabel, SetLabelParams, SetWindowLabel,
    SetWindowLabelParams,
};
use baud_proto::methods::{Method, NoParams};
use gtk::{gdk, gio, glib};

use crate::badge::Badge;
use crate::canvas::{Canvas, PaneEvent};
use crate::client::{self, Client};
use crate::gpu::Gpu;
use crate::host::{Host, ServerId};
use crate::menus::{self, Action};
use crate::panes::{self, Area, PaneGrid};
use crate::picker::{Choice, Picker};
use crate::search::{self, Target};
use crate::settings::{self, Settings, Store};
use crate::sidebar::{self, Group, Place, Sidebar, SidebarEvent};
use crate::terminal::TerminalView;
use crate::{compose, desktop, dialogs, layout, names, notify, prefs};

/// The sidebar's width, in logical pixels.
const SIDEBAR: (f64, f64) = (180.0, 264.0);

/// A window no wider than this has the sidebar over the panes, while it is
/// wanted, rather than beside them. In `sp`, which grow with the text.
const NARROW: f64 = 640.0;

/// The smallest a window gets, in logical pixels.
const SMALLEST: (i32, i32) = (360, 200);

/// The longest reason for having no connection, in characters.
const MAX_REASON: usize = 300;

/// How long the room for the panes must stay the same, while something
/// slides in or out, before the server hears of it.
const SETTLE: Duration = Duration::from_millis(120);

/// The application ID. Provisional: the reverse-DNS prefix waits on the
/// project's domain (#172).
pub const APP_ID: &str = "io.github.mateusrodrigues.Baud";

pub const USAGE: &str = "\
Usage: baud-gtk [--server NAME | --host NAME] [SESSION]

Opens a window on a session of the Baud server on this computer, or of
another: SESSION (an ID, label or position), or else the first session, or
a new one if there is none. If the app is running already, the window opens
there.

Options:
  --server NAME   The local server to connect to (default: default)
  --host NAME     A server this computer has paired with (see `baud hosts`)
  -h, --help      Print this help
  -V, --version   Print the version
";

/// What the command line asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub server: ServerId,
    pub session: Option<String>,
}

/// Reads the command line (without the program name). `Ok(None)` means
/// help or the version was asked for.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Options>, String> {
    let mut server = None;
    let mut host = None;
    let mut session = None;
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" | "-V" | "--version" => return Ok(None),
            "--server" => {
                server = Some(args.next().ok_or("--server needs a name")?);
            }
            "--host" => host = Some(args.next().ok_or("--host needs a name")?),
            s if s.starts_with("--server=") => server = Some(s["--server=".len()..].to_owned()),
            s if s.starts_with("--host=") => host = Some(s["--host=".len()..].to_owned()),
            s if s.starts_with('-') && s != "-" => return Err(format!("unknown option `{s}`")),
            _ if session.is_some() => return Err(format!("unexpected argument `{a}`")),
            _ => session = Some(a),
        }
    }
    let server = match (server, host) {
        (Some(_), Some(_)) => return Err("--server is for this computer, not with --host".into()),
        (Some(name), None) if !local::is_valid_server_name(&name) => {
            return Err(format!("`{name}` isn't a server name"));
        }
        (None, Some(name)) if !servers::is_valid_name(&name) => {
            return Err(format!("`{name}` isn't a paired server's name"));
        }
        (Some(name), None) => ServerId::Local(name),
        (None, Some(name)) => ServerId::Paired(name),
        (None, None) => ServerId::default(),
    };
    Ok(Some(Options { server, session }))
}

/// Runs the app until its last window closes, or, when it is running
/// already, has that one open the window. The arguments have been checked
/// with [`parse_args`].
pub fn run(args: &[String]) -> glib::ExitCode {
    gio::resources_register_include!("baud.gresource").expect("the resources built in are good");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    let baud = Rc::new(App {
        app: app.clone(),
        windows: RefCell::default(),
        local: RefCell::default(),
        paired: RefCell::default(),
        servers: Servers::of_this_user().ok(),
        servers_changed: RefCell::default(),
        settings: Rc::new(Store::open(settings::path())),
        preferences: glib::WeakRef::new(),
    });
    let b = Rc::downgrade(&baud);
    baud.settings.connect_changed(move |old, new| {
        if let Some(b) = b.upgrade() {
            b.settings_changed(old, new);
        }
    });
    let b = Rc::clone(&baud);
    app.connect_startup(move |app| {
        menus::set_shortcuts(app);
        b.add_actions();
    });
    let b = Rc::downgrade(&baud);
    app.connect_window_removed(move |app, _| {
        if app.windows().is_empty()
            && let Some(b) = b.upgrade()
        {
            b.disconnect();
        }
    });
    let b = Rc::clone(&baud);
    app.connect_command_line(move |_, line| {
        let args = line.arguments().into_iter().skip(1);
        match parse_args(args.map(|a| a.to_string_lossy().into_owned())) {
            Ok(Some(options)) => {
                AppWindow::open(&b, &options);
                glib::ExitCode::SUCCESS
            }
            Ok(None) | Err(_) => glib::ExitCode::FAILURE,
        }
    });
    // From the desktop, which starts no process of ours for it: go to the
    // app, whatever it shows.
    app.connect_activate(move |app| match app.active_window() {
        Some(window) => window.present(),
        None => AppWindow::open(&baud, &Options::default()),
    });
    let code = app.run_with_args(args);
    client::wait_for_hang_ups();
    code
}

/// The application: what its windows share.
struct App {
    app: adw::Application,
    windows: RefCell<Vec<Weak<AppWindow>>>,
    /// The servers on this computer that a window was opened on, and all
    /// those it has paired with. There as long as the app has a window.
    local: RefCell<Vec<Rc<Host>>>,
    paired: RefCell<Vec<Rc<Host>>>,
    /// Those it has paired with, as they are saved.
    servers: Option<Servers>,
    /// Says when they change: the CLI pairs too.
    servers_changed: RefCell<Option<gio::FileMonitor>>,
    settings: Rc<Store>,
    /// The preferences, while they are open: in one window at a time.
    preferences: glib::WeakRef<adw::PreferencesDialog>,
}

impl App {
    fn windows(&self) -> Vec<Rc<AppWindow>> {
        let mut windows = self.windows.borrow_mut();
        windows.retain(|w| w.strong_count() > 0);
        windows.iter().filter_map(Weak::upgrade).collect()
    }

    /// The servers to show, those on this computer first.
    fn hosts(&self) -> Vec<Rc<Host>> {
        let (local, paired) = (self.local.borrow(), self.paired.borrow());
        local.iter().chain(paired.iter()).cloned().collect()
    }

    /// The server, if there is a connection to it. A window may still show
    /// one that was removed, which is the one to go on with if it is paired
    /// with again.
    fn host(&self, server: &ServerId) -> Option<Rc<Host>> {
        let shown = self.windows().into_iter().map(|w| w.host());
        let mut hosts = self.hosts().into_iter().chain(shown);
        hosts.find(|h| h.server() == server)
    }

    /// The server, connected to if it isn't yet.
    fn open_host(self: &Rc<Self>, server: &ServerId) -> Result<Rc<Host>, String> {
        if let Some(host) = self.hosts().into_iter().find(|h| h.server() == server) {
            return Ok(host);
        }
        let host = self.start_host(server)?;
        let hosts = if server.is_local() {
            &self.local
        } else {
            &self.paired
        };
        hosts.borrow_mut().push(Rc::clone(&host));
        Ok(host)
    }

    /// The server, connected to or trying to again.
    fn start_host(self: &Rc<Self>, server: &ServerId) -> Result<Rc<Host>, String> {
        let dialer = server.dialer(self.servers.as_ref())?;
        if let Some(host) = self.host(server) {
            // Pairing again may be what it waited for.
            host.retry_now();
            return Ok(host);
        }
        let settings = self.settings.get();
        let app = Rc::downgrade(self);
        Ok(Host::start(
            &self.app,
            server,
            dialer,
            &settings,
            move |_| {
                if let Some(app) = app.upgrade() {
                    app.update_sidebars();
                }
            },
        ))
    }

    fn update_sidebars(&self) {
        for w in self.windows() {
            w.update_sidebar();
        }
    }

    /// Connects to what there is to show besides the first window's own
    /// server, and keeps up with the servers paired with.
    fn connect(self: &Rc<Self>) {
        if self.local.borrow().is_empty() {
            // Without a place for its socket there is none to show.
            let _ = self.open_host(&ServerId::default());
        }
        self.follow_paired();
        let Some(servers) = &self.servers else { return };
        let file = gio::File::for_path(servers.file());
        let monitor = file.monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE);
        if let Ok(monitor) = monitor {
            let app = Rc::downgrade(self);
            monitor.connect_changed(move |_, _, _, _| {
                if let Some(app) = app.upgrade() {
                    app.follow_paired();
                }
            });
            self.servers_changed.replace(Some(monitor));
        }
    }

    /// Has a host for each server paired with, and no other.
    fn follow_paired(self: &Rc<Self>) {
        let Some(servers) = &self.servers else { return };
        let saved = match servers.list() {
            Ok(saved) => saved,
            Err(e) => {
                if let Some(w) = self.last_window() {
                    w.toast(&format!("Can't read the servers paired with: {e}"));
                }
                return;
            }
        };
        let paired: Vec<Rc<Host>> = saved
            .into_iter()
            // Fails only if it was removed just now.
            .filter_map(|s| self.start_host(&ServerId::Paired(s.name)).ok())
            .collect();
        let gone = self.paired.replace(paired);
        drop(gone);
        for w in self.windows() {
            if !w.host().server().is_local() {
                w.client().retry_now();
            }
        }
        self.update_sidebars();
    }

    /// The last window closed: nothing shows what comes from the servers.
    fn disconnect(&self) {
        self.servers_changed.take();
        let hosts = (self.local.take(), self.paired.take());
        drop(hosts);
    }

    /// The window the person was in last.
    fn last_window(&self) -> Option<Rc<AppWindow>> {
        let active = self.app.active_window()?;
        self.windows()
            .into_iter()
            .find(|w| w.window.upcast_ref::<gtk::Window>() == &active)
    }

    fn add_actions(self: &Rc<Self>) {
        // Behind a notification.
        let kind = <(String, String, String)>::static_variant_type();
        let open = gio::SimpleAction::new(notify::OPEN, Some(&kind));
        let app = Rc::downgrade(self);
        open.connect_activate(move |_, target| {
            let target = target.and_then(<(String, String, String)>::from_variant);
            if let (Some(app), Some((server, session, block))) = (app.upgrade(), target)
                && let Some(server) = ServerId::parse(&server)
            {
                app.open_pane(server, session, &block);
            }
        });
        self.app.add_action(&open);

        let preferences = gio::SimpleAction::new(menus::PREFERENCES, None);
        let app = Rc::downgrade(self);
        preferences.connect_activate(move |_, _| {
            if let Some(app) = app.upgrade() {
                app.show_preferences();
            }
        });
        self.app.add_action(&preferences);
    }

    /// Opens the preferences over the window the person is in, or goes to
    /// where they are open already.
    fn show_preferences(&self) {
        if let Some(open) = self.preferences.upgrade()
            && let Some(window) = open.root().and_downcast::<gtk::Window>()
        {
            return window.present();
        }
        let windows = self.windows();
        let Some(win) = windows
            .iter()
            .find(|w| w.window.is_active())
            .or(windows.first())
        else {
            return;
        };
        // They are about this computer, also in a window on another.
        let host = win.host();
        let server = match host.server() {
            here @ ServerId::Local(_) => here.clone(),
            ServerId::Paired(_) => {
                let local = self.local.borrow();
                local
                    .first()
                    .map_or_else(ServerId::default, |h| h.server().clone())
            }
        };
        let dialer = match server.dialer(self.servers.as_ref()) {
            Ok(dialer) => dialer,
            Err(e) => return win.toast(&format!("Can't open the preferences: {e}")),
        };
        let dialog = prefs::dialog(&self.settings, win.interface.as_ref(), &server, dialer);
        self.preferences.set(Some(&dialog));
        let w = Rc::downgrade(win);
        dialog.connect_closed(move |_| {
            if let Some(win) = w.upgrade() {
                win.focus_pane();
            }
        });
        dialog.present(Some(&win.window));
    }

    /// Shows a pane, in the window its session has or else in the one the
    /// person was in last.
    fn open_pane(self: &Rc<Self>, server: ServerId, session: String, block: &str) {
        // The session goes to the pane, and its windows with it.
        if let Some(host) = self.host(&server) {
            host.go_to(block);
        }
        let place = Place {
            server,
            session: session.into(),
        };
        let there = |w: &Rc<AppWindow>| w.place().as_ref() == Some(&place);
        match self
            .windows()
            .into_iter()
            .find(there)
            .or_else(|| self.last_window())
        {
            Some(w) => {
                w.go_to_place(place);
                w.window.present();
            }
            None => self.open_window(place),
        }
    }

    /// Opens a window on a session.
    fn open_window(self: &Rc<Self>, place: Place) {
        let options = Options {
            server: place.server,
            session: Some(place.session.to_string()),
        };
        AppWindow::open(self, &options);
    }

    fn settings_changed(&self, old: &Settings, new: &Settings) {
        for host in self.hosts() {
            host.set_policy(new);
        }
        for w in self.windows() {
            if old.theme != new.theme {
                w.set_theme();
            }
            if (&old.font, old.ligatures) != (&new.font, new.ligatures) {
                w.set_font();
            }
        }
    }
}

/// What the client's thread and the calls tell the window.
enum Msg {
    Core(Event),
    Listed(Result<Vec<String>, CallError>),
    Created(Result<String, CallError>),
    /// The session the person asked for is there.
    NewSession(SessionId),
    /// The client's thread got to a trip to a session, `there` if it is
    /// attached to it.
    Asked {
        trip: u64,
        there: bool,
    },
    /// Answers to going to a tab, going to a pane, moving a tab and moving
    /// a divider.
    Selected(WindowId, Result<(), CallError>),
    Focused(BlockId, Result<(), CallError>),
    Moved(Vec<WindowId>, Result<(), CallError>),
    Resized(Result<(), CallError>),
    /// Something else the person asked for failed.
    Failed(CallError),
}

/// Why something the person did had no effect.
fn call_error_text(e: &CallError) -> String {
    match e {
        CallError::Disconnected => "There is no connection to the server".to_owned(),
        CallError::Server(e) => match e.code {
            ErrorCode::NoSpace => "There is no room to split this pane".to_owned(),
            ErrorCode::PermissionDenied => "This device may not do that".to_owned(),
            _ => e.message.clone(),
        },
        CallError::BadAnswer(_) => e.to_string(),
    }
}

fn refused_text(why: Refused) -> &'static str {
    match why {
        Refused::Offline => "Not sent: there is no connection to the server",
        Refused::Full => "Not sent: too much is waiting for the connection",
        Refused::ReadOnly => "Not sent: this device may only watch",
        Refused::NoProgram => "Not sent: nothing is running in this pane",
    }
}

struct AppWindow {
    app: Weak<App>,
    window: adw::ApplicationWindow,
    split: adw::OverlaySplitView,
    sidebar: Rc<Sidebar>,
    sidebar_button: SidebarButton,
    /// While it is open.
    picker: RefCell<Option<Rc<Picker>>>,
    title: adw::WindowTitle,
    toasts: adw::ToastOverlay,
    notice: gtk::Label,
    /// Under the notice, while there is a connection to retry.
    retry: gtk::Button,
    tabs: adw::TabView,
    tab_bar: adw::TabBar,
    area: Area,
    canvas: Rc<Canvas>,
    link: RefCell<ServerLink>,
    state: RefCell<State>,
    /// The tabs' badges will be brought up to date.
    badges_due: Cell<bool>,
    /// The tabs are being made to match the session: what they say
    /// meanwhile isn't the person's doing.
    updating: Cell<bool>,
    /// Reports the viewport once it stops changing.
    settling: RefCell<Option<glib::SourceId>>,
    /// The toast on screen, so a burst of refused keys shows one.
    toast: Rc<RefCell<Option<adw::Toast>>>,
    settings: Rc<Store>,
    /// The desktop's settings. Kept, so that its change signal keeps coming.
    interface: Option<gio::Settings>,
}

/// The server a window is on, and the window's own connection to it.
struct ServerLink {
    host: Rc<Host>,
    client: Rc<Client>,
    /// What this connection has to say.
    tx: async_channel::Sender<Msg>,
}

impl ServerLink {
    fn new(app: &App, host: Rc<Host>) -> Result<(Self, async_channel::Receiver<Msg>), String> {
        let dialer = host.server().dialer(app.servers.as_ref())?;
        let mut config = EngineConfig::default();
        if host.server().is_local() {
            // The local socket is fast: a pane's snapshot can bring all
            // the scrollback the terminal keeps.
            config.snapshot_scrollback = u32::try_from(config.scrollback_lines).unwrap_or(u32::MAX);
        }
        let (tx, rx) = async_channel::unbounded();
        let events = tx.clone();
        let client = Client::start(dialer, config, move |e| {
            let _ = events.send_blocking(Msg::Core(e));
        });
        let link = Self {
            host,
            client: Rc::new(client),
            tx,
        };
        Ok((link, rx))
    }
}

#[derive(Default)]
struct State {
    sessions: Arc<[Session]>,
    attached: Option<SessionId>,
    /// Where the attached session is among the sessions.
    at: usize,
    /// The session it is on its way to from the attached one.
    going: Option<SessionId>,
    /// It came from another server, and has shown nothing of this one yet.
    arriving: bool,
    /// How many times the person went to a session, and which of those the
    /// client's thread got to. What it says of a session until it gets to
    /// the last is about one before.
    trips: u64,
    asked: u64,
    /// The session the command line named.
    wanted: Option<String>,
    /// A list or create to pick a session is under way.
    choosing: bool,
    connection: Option<ConnectionState>,
    attach_error: Option<String>,
    /// The session's windows, in tab order.
    pages: Vec<Page>,
    /// The tab and the pane the person went to, until the server says so.
    to_window: Wish<WindowId>,
    to_block: Wish<BlockId>,
    /// The order the person put the tabs in, until the server has it.
    to_order: Wish<Vec<WindowId>>,
    /// The tab whose menu is open.
    menu_tab: Option<WindowId>,
    /// A divider being dragged.
    drag: Drag,
    /// The viewport last reported, and the size the app's window had then.
    viewport: Option<CellSize>,
    window_size: (i32, i32),
}

/// The button that shows and hides the sidebar. While it is hidden, it says
/// if a session in it needs the person.
struct SidebarButton {
    button: gtk::ToggleButton,
    mark: gtk::Image,
}

impl SidebarButton {
    fn new() -> Self {
        let mark = gtk::Image::builder()
            .icon_name("baud-blocked-symbolic")
            .pixel_size(10)
            .css_classes(["mark"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .visible(false)
            .build();
        let icon = gtk::Overlay::builder()
            .child(&gtk::Image::from_icon_name("sidebar-show-symbolic"))
            .build();
        icon.add_overlay(&mark);
        let button = gtk::ToggleButton::builder()
            .child(&icon)
            .css_classes(["image-button", "sidebar-toggle"])
            .focus_on_click(false)
            .build();
        Self { button, mark }
    }

    fn update(&self, shown: bool, needs_you: Option<&str>) {
        let needs_you = needs_you.filter(|_| !shown);
        self.mark.set_visible(needs_you.is_some());
        let mut text = if shown {
            "Hide Sidebar"
        } else {
            "Show Sidebar"
        }
        .to_owned();
        if let Some(name) = needs_you {
            text.push_str(&format!(" ({name} needs you)"));
        }
        if self.button.tooltip_text().as_deref() != Some(&text) {
            self.button.set_tooltip_text(Some(&text));
            self.button
                .update_property(&[gtk::accessible::Property::Label(&text)]);
        }
    }
}

/// What the server refused to attach the window to.
#[derive(Debug, PartialEq)]
enum Refusal {
    /// A session the person has gone on from since.
    Old,
    /// The one it was on its way to, from `back` if that is still there.
    Going {
        there: SessionId,
        back: Option<SessionId>,
    },
    /// One it wasn't sent to by hand: the first, or after a reconnect.
    First,
}

/// A tab.
#[derive(Clone)]
struct Page {
    window: WindowId,
    tab: adw::TabPage,
    grid: PaneGrid,
    /// The program status in it.
    status: Option<Summary>,
}

/// The place of a divider being dragged: one call at a time, then one for
/// where the pointer has got to since.
#[derive(Debug, Default)]
struct Drag {
    asking: bool,
    next: Option<ResizeBlockParams>,
}

impl State {
    fn session(&self) -> Option<&Session> {
        let id = self.attached.as_ref()?;
        self.sessions.iter().find(|s| &s.id == id)
    }

    /// The session with its windows in the order on screen.
    fn arranged(&self) -> Option<Session> {
        let mut session = self.session()?.clone();
        if let Some(order) = self.to_order.get() {
            layout::arrange(&mut session, order);
        }
        Some(session)
    }

    /// The session on screen, or the one it is on its way to.
    fn shown(&self) -> Option<&SessionId> {
        self.going.as_ref().or(self.attached.as_ref())
    }

    /// Sets off for a session: the trip's number.
    fn set_off(&mut self, to: SessionId) -> u64 {
        self.going = Some(to);
        self.trips += 1;
        self.trips
    }

    /// The client's thread got to a trip. `there` if it was attached to
    /// that session still, and so has nothing more to say.
    fn asked(&mut self, trip: u64, there: bool) {
        self.asked = trip;
        if there && trip == self.trips {
            self.going = None;
        }
    }

    /// Nothing says which session to show, so that any will do. One that
    /// couldn't be opened on another server is no reason to show another
    /// there.
    fn may_choose(&self) -> bool {
        self.shown().is_none() && self.wanted.is_none() && !self.choosing && !self.arriving
    }

    fn arrived(&mut self, at: SessionId) {
        // It may have left again since, if this is from an earlier trip.
        if self.asked == self.trips && self.going.as_ref() == Some(&at) {
            self.going = None;
        }
        self.attached = Some(at);
        self.arriving = false;
        self.wanted = None;
        self.attach_error = None;
        // What was asked of the session before is nothing to this one.
        self.to_window = Wish::default();
        self.to_block = Wish::default();
        self.to_order = Wish::default();
        self.drag = Drag::default();
    }

    /// It is attached to nothing now. The session that closed, unless it is
    /// on its way to another anyway.
    fn left(&mut self) -> Option<SessionId> {
        self.attached.take().filter(|_| self.going.is_none())
    }

    /// The server refused to attach it. The session it was going to, unless
    /// the person has gone elsewhere since.
    fn turned_away(&mut self) -> Refusal {
        if self.asked != self.trips {
            return Refusal::Old;
        }
        match self.going.take() {
            Some(there) => Refusal::Going {
                there,
                // It is attached to nothing now, and will say so.
                back: self.attached.clone(),
            },
            None => Refusal::First,
        }
    }

    /// The window on screen: the session's active one, or the one the
    /// person just went to.
    fn window(&self) -> Option<&Window> {
        let session = self.session()?;
        let id = self.to_window.get().unwrap_or(&session.active_window);
        session.windows.iter().find(|w| &w.id == id)
    }

    /// The block to type into in the window on screen.
    fn block(&self) -> Option<&Block> {
        let window = self.window()?;
        let id = self.to_block.get().unwrap_or(&window.focused);
        window
            .blocks
            .iter()
            .find(|b| &b.id == id)
            .or_else(|| window.blocks.iter().find(|b| b.id == window.focused))
    }

    /// Lets go of wishes the server has answered.
    fn settle(&mut self) {
        let (active, focused) = match self.session() {
            None => (None, None),
            Some(s) => {
                let active = s.active_window.clone();
                let focused = self
                    .to_block
                    .get()
                    .and_then(|b| {
                        s.windows
                            .iter()
                            .find(|w| w.blocks.iter().any(|x| &x.id == b))
                    })
                    .map(|w| w.focused.clone());
                let exists = |id: &WindowId| s.windows.iter().any(|w| &w.id == id);
                let gone = self.to_window.get().is_some_and(|w| !exists(w));
                (if gone { None } else { Some(active) }, focused)
            }
        };
        self.to_window.settle(active.as_ref());
        self.to_block.settle(focused.as_ref());

        let order: Option<Vec<WindowId>> = self
            .session()
            .map(|s| s.windows.iter().map(|w| w.id.clone()).collect());
        // One with other tabs in it is no order of these.
        let same = |wish: &Vec<WindowId>, now: &Vec<WindowId>| {
            wish.len() == now.len() && wish.iter().all(|w| now.contains(w))
        };
        let order = order.filter(|now| self.to_order.get().is_none_or(|w| same(w, now)));
        self.to_order.settle(order.as_ref());
    }
}

/// A place the person went to that the server hasn't confirmed: shown at
/// once, and dropped when the server gets there or refuses.
#[derive(Debug)]
struct Wish<T> {
    to: Option<T>,
    answered: bool,
}

impl<T> Default for Wish<T> {
    fn default() -> Self {
        Self {
            to: None,
            answered: false,
        }
    }
}

impl<T: PartialEq> Wish<T> {
    fn get(&self) -> Option<&T> {
        self.to.as_ref()
    }

    fn make(&mut self, to: T) {
        self.to = Some(to);
        self.answered = false;
    }

    /// The server did as asked, or refused. The event that says where it is
    /// now may still be on its way.
    fn answer(&mut self, to: &T, ok: bool) {
        if self.to.as_ref() == Some(to) {
            self.answered = true;
            if !ok {
                self.to = None;
            }
        }
    }

    /// The server is at `now`; `None` if there is no such place any more.
    fn settle(&mut self, now: Option<&T>) {
        if self.answered || now.is_none() || self.to.as_ref() == now {
            self.to = None;
        }
    }
}

impl AppWindow {
    fn open(app: &Rc<App>, options: &Options) {
        let window = adw::ApplicationWindow::builder()
            .application(&app.app)
            .title("Baud")
            .build();
        // GTK keeps what this sets up for the display. Again, it would take
        // the input method from the window that has the focus.
        if app.windows().is_empty() {
            compose::prepare(&window);
        }
        match Self::build(app, &window, options) {
            Ok(win) => {
                let first = app.windows().is_empty();
                app.windows.borrow_mut().push(Rc::downgrade(&win));
                if first {
                    app.connect();
                }
            }
            Err(e) => {
                let page = adw::StatusPage::builder()
                    .icon_name("dialog-error-symbolic")
                    .title("Baud can't start")
                    .description(glib::markup_escape_text(&e).as_str())
                    .build();
                let toolbar = adw::ToolbarView::new();
                toolbar.add_top_bar(&adw::HeaderBar::new());
                toolbar.set_content(Some(&page));
                window.set_content(Some(&toolbar));
                window.set_default_size(640, 480);
            }
        }
        window.present();
    }

    fn build(
        app: &Rc<App>,
        window: &adw::ApplicationWindow,
        options: &Options,
    ) -> Result<Rc<Self>, String> {
        let settings = app.settings.get();
        let gpu = Rc::new(Gpu::new().map_err(|e| e.to_string())?);
        let interface = desktop::interface_settings();
        let style = adw::StyleManager::default();

        let (link, rx) = ServerLink::new(app, app.open_host(&options.server)?)?;
        let canvas = Canvas::new(
            Rc::clone(&link.client),
            options.server.in_a_sentence(),
            gpu,
            desktop::font(interface.as_ref(), &settings),
            desktop::theme(settings.theme, style.is_dark()),
        )
        .map_err(|e| e.to_string())?;
        let canvas = Rc::new(canvas);

        let title = adw::WindowTitle::new("Baud", "Connecting…");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let sidebar_button = SidebarButton::new();
        header.pack_start(&sidebar_button.button);
        header.pack_start(&menus::button("tab-new-symbolic", Action::NewTab));
        let main_menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .menu_model(&menus::main_menu())
            .primary(true)
            .focus_on_click(false)
            .build();
        header.pack_end(&main_menu);
        header.pack_end(&menus::button(
            "view-dual-symbolic",
            Action::Split(Direction::Right),
        ));

        let tabs = adw::TabView::new();
        // Its own shortcuts are Ctrl and Alt ones, which belong to programs.
        tabs.set_shortcuts(adw::TabViewShortcuts::NONE);
        // Nor the focus: the keyboard stays with the pane, and every tab is
        // reached with the window's shortcuts.
        let bar = adw::TabBar::builder().view(&tabs).can_focus(false).build();
        bar.add_controller(tabs_stay_on_the_bar());
        tabs.set_menu_model(Some(&menus::tab_menu()));
        let area = Area::new(Rc::clone(&canvas), &tabs);
        let notice = panes::notice();
        let overlay = gtk::Overlay::builder().child(&area).build();
        let retry = gtk::Button::builder()
            .label("Retry Now")
            .action_name("win.retry")
            .halign(gtk::Align::Center)
            .visible(false)
            .css_classes(["pill"])
            .build();
        let said = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(24)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        said.append(&notice);
        said.append(&retry);
        overlay.add_overlay(&said);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&overlay));
        let toolbar = adw::ToolbarView::builder()
            .content(&toasts)
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&bar);

        // The window comes later.
        let events = Rc::new(RefCell::new(Weak::<Self>::new()));
        let w = Rc::clone(&events);
        let sidebar = Sidebar::new(move |e| {
            let win = w.borrow().upgrade();
            if let Some(win) = win {
                win.sidebar_event(e);
            }
        });
        let shows = app.settings.get().sidebar;
        let split = adw::OverlaySplitView::builder()
            .sidebar(sidebar.widget())
            .content(&toolbar)
            .min_sidebar_width(SIDEBAR.0)
            .max_sidebar_width(SIDEBAR.1)
            .show_sidebar(shows)
            // A narrow window hides it and a wide one shows it again, but
            // not one that a person hid.
            .pin_sidebar(!shows)
            .build();
        split
            .bind_property("show-sidebar", &sidebar_button.button, "active")
            .bidirectional()
            .sync_create()
            .build();
        window.set_size_request(SMALLEST.0, SMALLEST.1);
        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            NARROW,
            adw::LengthUnit::Sp,
        ));
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(narrow);
        window.set_content(Some(&split));
        window.set_help_overlay(menus::shortcuts_window().as_ref());

        let win = Rc::new(AppWindow {
            app: Rc::downgrade(app),
            window: window.clone(),
            split,
            sidebar,
            sidebar_button,
            picker: RefCell::default(),
            title,
            toasts,
            notice,
            retry,
            tabs,
            tab_bar: bar,
            area,
            canvas: Rc::clone(&canvas),
            link: RefCell::new(link),
            state: RefCell::new(State {
                wanted: options.session.clone(),
                ..State::default()
            }),
            badges_due: Cell::new(false),
            updating: Cell::new(false),
            settling: RefCell::default(),
            toast: Rc::default(),
            settings: Rc::clone(&app.settings),
            interface: interface.clone(),
        });
        events.replace(Rc::downgrade(&win));

        if let Some(session) = &options.session {
            win.client().attach(session.clone());
        }

        let w = Rc::downgrade(&win);
        canvas.connect(move |e| {
            if let Some(win) = w.upgrade() {
                win.pane_event(e);
            }
        });
        win.connect_tabs();
        win.connect_sidebar();
        win.add_actions();
        for signal in ["is-active", "suspended"] {
            let w = Rc::downgrade(&win);
            window.connect_notify_local(Some(signal), move |_, _| {
                if let Some(win) = w.upgrade() {
                    win.update_viewing();
                }
            });
        }
        let w = Rc::downgrade(&win);
        window.connect_visible_dialog_notify(move |_| {
            let w = w.clone();
            // The dialog gives it back to what had it before, which may
            // have been a menu.
            glib::idle_add_local_once(move || {
                if let Some(win) = w.upgrade() {
                    win.focus_pane();
                }
            });
        });
        if let Some(menu) = main_menu.popover() {
            let w = Rc::downgrade(&win);
            menu.connect_closed(move |_| {
                let w = w.clone();
                // GTK gives the button the focus as the menu closes.
                glib::idle_add_local_once(move || {
                    if let Some(win) = w.upgrade() {
                        win.focus_pane();
                    }
                });
            });
        }

        // Handlers on the app-wide style and GTK settings hold the window
        // weakly, and go when it does.
        let mut globals: Vec<(glib::Object, glib::SignalHandlerId)> = Vec::new();
        let w = Rc::downgrade(&win);
        let id = style.connect_dark_notify(move |_| {
            if let Some(win) = w.upgrade() {
                win.set_theme();
            }
        });
        globals.push((style.upcast(), id));
        if let Some(settings) = &interface {
            let w = Rc::downgrade(&win);
            desktop::on_font_changed(settings, move |_| {
                if let Some(win) = w.upgrade() {
                    win.set_font();
                }
            });
        }
        if let Some(gtk_settings) = gtk::Settings::default() {
            let w = Rc::downgrade(&win);
            let id = gtk_settings.connect_gtk_xft_dpi_notify(move |_| {
                if let Some(win) = w.upgrade() {
                    win.set_font();
                }
            });
            globals.push((gtk_settings.upcast(), id));
        }

        win.listen(rx);
        // The window owns the controller from here on; closing it drops
        // the client, which sends what was typed and hangs up.
        let keep = RefCell::new(Some((Rc::clone(&win), globals)));
        window.connect_close_request(move |window| {
            if let Some((win, globals)) = keep.take() {
                win.host().set_viewing(window.id(), None);
                if let Some(picker) = win.picker.take() {
                    picker.remove();
                }
                for (object, id) in globals {
                    object.disconnect(id);
                }
            }
            glib::Propagation::Proceed
        });
        win.update_sidebar();
        Ok(win)
    }

    fn client(&self) -> Rc<Client> {
        Rc::clone(&self.link.borrow().client)
    }

    fn host(&self) -> Rc<Host> {
        Rc::clone(&self.link.borrow().host)
    }

    fn tx(&self) -> async_channel::Sender<Msg> {
        self.link.borrow().tx.clone()
    }

    /// Hears what a connection has to say, for as long as it is the
    /// window's.
    fn listen(self: &Rc<Self>, rx: async_channel::Receiver<Msg>) {
        let (w, tx) = (Rc::downgrade(self), self.tx());
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                let Some(win) = w.upgrade() else { break };
                if !win.tx().same_channel(&tx) {
                    break;
                }
                win.handle(msg);
            }
        });
    }

    /// Draws in the font the person or the desktop chose.
    fn set_font(&self) {
        let font = desktop::font(self.interface.as_ref(), &self.settings.get());
        self.canvas.set_font(font);
        self.report_viewport();
        self.refresh();
    }

    fn set_theme(&self) {
        let dark = adw::StyleManager::default().is_dark();
        let theme = desktop::theme(self.settings.get().theme, dark);
        self.canvas.set_theme(theme);
        self.refresh();
    }

    /// Draws every pane again.
    fn refresh(&self) {
        self.area.queue_resize();
        self.area.queue_draw();
        for p in &self.state.borrow().pages {
            p.grid.refresh();
        }
    }

    fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::Core(e) => self.event(e),
            Msg::Listed(Ok(ids)) => match ids.first() {
                Some(id) => {
                    self.state.borrow_mut().choosing = false;
                    self.client().attach(id.clone());
                }
                None => self.create_session(),
            },
            Msg::Created(Ok(id)) => {
                self.state.borrow_mut().choosing = false;
                self.client().attach(id);
            }
            Msg::Listed(Err(e)) | Msg::Created(Err(e)) => {
                self.state.borrow_mut().choosing = false;
                // Lost with the connection: the next one tries again.
                if e != CallError::Disconnected {
                    self.show_attach_error(format!("Can't open a session: {e}"));
                }
            }
            Msg::NewSession(id) => self.go_to_session(id),
            Msg::Asked { trip, there } => {
                self.state.borrow_mut().asked(trip, there);
            }
            Msg::Selected(window, r) => {
                self.state.borrow_mut().to_window.answer(&window, r.is_ok());
                self.refused(r);
            }
            Msg::Focused(block, r) => {
                self.state.borrow_mut().to_block.answer(&block, r.is_ok());
                self.refused(r);
            }
            Msg::Moved(order, r) => {
                self.state.borrow_mut().to_order.answer(&order, r.is_ok());
                self.refused(r);
            }
            Msg::Resized(r) => {
                let next = {
                    let mut s = self.state.borrow_mut();
                    s.drag.asking = false;
                    if r.is_err() {
                        s.drag.next = None;
                    }
                    s.drag.next.take()
                };
                if let Err(e) = r {
                    self.toast(&call_error_text(&e));
                }
                if let Some(p) = next {
                    self.move_divider(p);
                }
            }
            Msg::Failed(e) => self.toast(&call_error_text(&e)),
        }
    }

    /// After a call that moved the view failed: back to where the server
    /// is.
    fn refused(self: &Rc<Self>, r: Result<(), CallError>) {
        if let Err(e) = r {
            self.toast(&call_error_text(&e));
            self.update_session(true);
        }
    }

    fn event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Connection(state) => {
                let connected = state == ConnectionState::Connected;
                self.state.borrow_mut().connection = Some(state);
                self.update_connection();
                if connected {
                    // What works here may do so there again too.
                    self.host().retry_now();
                    self.choose_session();
                }
            }
            Event::Sessions(sessions) => {
                {
                    let mut s = self.state.borrow_mut();
                    s.sessions = sessions;
                    s.settle();
                }
                self.update_session(false);
            }
            Event::Attached(Some(id)) => {
                self.state.borrow_mut().arrived(id);
                self.update_session(true);
                self.update_sidebar();
            }
            Event::Attached(None) => {
                let closed = self.state.borrow_mut().left();
                if let Some(closed) = closed {
                    self.session_closed(&closed);
                }
            }
            Event::AttachFailed(e) => {
                let refusal = self.state.borrow_mut().turned_away();
                let (wanted, attached) = {
                    let s = self.state.borrow();
                    (s.wanted.clone(), s.attached.is_some())
                };
                let arriving = self.state.borrow().arriving;
                match (refusal, wanted) {
                    (Refusal::Old, _) => {}
                    // Nothing says that the person wants another there.
                    (Refusal::Going { back: None, .. }, _) if arriving => {
                        self.show_attach_error(format!("Can't open the session: {}", e.message));
                        self.update_sidebar();
                    }
                    (
                        Refusal::Going {
                            back: Some(back), ..
                        },
                        _,
                    ) => {
                        self.toast(&format!("Can't open the session: {}", e.message));
                        self.set_off(back);
                    }
                    // The one before has gone as well.
                    (Refusal::Going { there, back: None }, _) => self.session_closed(&there),
                    (Refusal::First, Some(wanted)) => {
                        self.show_attach_error(format!("Can't open “{wanted}”: {}", e.message));
                    }
                    // Gone while the connection was lost, or before it
                    // could be opened.
                    (Refusal::First, None) if attached => {}
                    (Refusal::First, None) => {
                        self.show_attach_error(format!("Can't open the session: {}", e.message));
                    }
                }
            }
            Event::Pane { block, state } => {
                for p in &self.state.borrow().pages {
                    p.grid.set_state(&block, &state);
                }
            }
            Event::PaneChanged(block) => {
                if let Some(view) = self.view(&block) {
                    view.changed();
                }
            }
            Event::SetClipboard(p) => {
                if self.settings.get().programs_set_clipboard {
                    self.set_clipboard(&p);
                }
            }
            // The pane's chip says so.
            Event::InputRefused {
                block,
                why: Refused::Offline,
            } => {
                for p in &self.state.borrow().pages {
                    p.grid.refuse(&block);
                }
            }
            Event::InputRefused { why, .. } => self.toast(refused_text(why)),
            Event::InputDiscarded { count, .. } => self.toast(&format!(
                "{count} {} typed while disconnected weren't sent",
                if count == 1 { "input" } else { "inputs" }
            )),
            Event::ServerError(e) => self.toast(&e.message),
            Event::Status(update) => {
                let ours = {
                    let s = self.state.borrow();
                    let from = update.moved_from.as_ref().map(|(s, _)| s);
                    s.attached.is_some()
                        && (s.attached.as_ref() == Some(&update.session)
                            || s.attached.as_ref() == from)
                };
                if ours {
                    self.badges_soon();
                }
            }
            // Notifications and pairings have clients of their own (`host`,
            // `hosts`); host keys come with remote servers.
            Event::Notify(_)
            | Event::PairingEnded(_)
            | Event::Exited { .. }
            | Event::HostKeyRotated(_) => {}
        }
    }

    /// Closes the window, with any dialog over it: asked to close, a
    /// window with a dialog closes only that.
    fn close(&self) {
        let dialogs: Vec<adw::Dialog> = self.window.dialogs().iter().flatten().collect();
        for dialog in dialogs {
            dialog.force_close();
        }
        self.window.close();
    }

    /// With no session named, shows the first there is, or a new one.
    fn choose_session(&self) {
        {
            let mut s = self.state.borrow_mut();
            if !s.may_choose() {
                return;
            }
            s.choosing = true;
        }
        let tx = self.tx();
        self.client().call::<SessionList>(NoParams {}, move |r| {
            let ids = r.map(|l| l.sessions.into_iter().map(|s| s.id).collect());
            let _ = tx.send_blocking(Msg::Listed(ids));
        });
    }

    fn create_session(&self) {
        let tx = self.tx();
        self.client()
            .call::<SessionCreate>(SessionCreateParams::default(), move |r| {
                let _ = tx.send_blocking(Msg::Created(r.map(|c| c.session)));
            });
    }

    // ---- Sessions ----

    /// The session it shows, or is on its way to.
    fn place(&self) -> Option<Place> {
        Some(Place {
            server: self.host().server().clone(),
            session: self.state.borrow().shown()?.clone(),
        })
    }

    /// Shows a session in this window, on whichever server it is.
    fn go_to_place(self: &Rc<Self>, place: Place) {
        if *self.host().server() == place.server {
            return self.go_to_session(place.session);
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        // Gone from the list as the person chose it.
        let Some(host) = app.host(&place.server) else {
            return;
        };
        match ServerLink::new(&app, host) {
            Ok((link, rx)) => self.move_to(link, rx, place.session),
            Err(e) => self.toast(&format!("Can't connect to {}: {e}", place.server.name())),
        }
    }

    /// Leaves the server for another, and shows a session there.
    fn move_to(
        self: &Rc<Self>,
        link: ServerLink,
        rx: async_channel::Receiver<Msg>,
        session: SessionId,
    ) {
        self.host().set_viewing(self.window.id(), None);
        if let Some(settling) = self.settling.take() {
            settling.remove();
        }
        // While what the input method commits still goes to the old client.
        let pages = self.state.borrow().pages.clone();
        for page in &pages {
            page.grid.reset_im();
        }
        // Before the panes go, so that they take nothing back from the
        // client they were typed into.
        self.canvas
            .set_client(Rc::clone(&link.client), link.host.server().in_a_sentence());
        let before = self.link.replace(link);
        let before_state = self.state.replace(State {
            arriving: true,
            connection: Some(ConnectionState::Connecting),
            ..State::default()
        });
        self.updating.set(true);
        for page in before_state.pages {
            page.grid.clear();
            self.tabs.close_page(&page.tab);
        }
        self.updating.set(false);
        // Hangs up, once it has sent what was typed.
        drop(before);
        self.listen(rx);

        self.set_off(session.clone());
        let sessions = self.host().sessions();
        let name = sessions
            .iter()
            .position(|s| s.id == session)
            .map_or_else(|| "Baud".to_owned(), |at| names::session(&sessions[at], at));
        self.title.set_title(&name);
        self.window.set_title(Some(&name));
        self.report_viewport();
        self.update_connection();
        self.update_notice();
        self.update_sidebar();
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
    }

    /// Shows another session of the server in this window.
    fn go_to_session(self: &Rc<Self>, id: SessionId) {
        let moves = self.state.borrow().shown() != Some(&id);
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
        if moves {
            self.set_off(id);
        }
        self.focus_pane();
    }

    fn set_off(self: &Rc<Self>, to: SessionId) {
        let trip = self.state.borrow_mut().set_off(to.clone());
        let tx = self.tx();
        // What the client said until now comes before this.
        self.client().post(move |e| {
            let _ = tx.send_blocking(Msg::Asked {
                trip,
                there: e.attached() == Some(&to),
            });
            e.attach(to.to_string());
        });
        self.update_sidebar();
    }

    /// The session on screen closed: its last program exited, or someone
    /// closed it. Without one to show in its place the window closes, as a
    /// terminal's does with its shell.
    fn session_closed(self: &Rc<Self>, closed: &SessionId) {
        let host = self.host();
        let elsewhere: Vec<SessionId> = self
            .app
            .upgrade()
            .iter()
            .flat_map(|app| app.windows())
            .filter(|w| !Rc::ptr_eq(w, self) && Rc::ptr_eq(&w.host(), &host))
            .filter_map(|w| w.state.borrow().shown().cloned())
            .collect();
        let next = {
            let s = self.state.borrow();
            sidebar::session_after(&s.sessions, closed, s.at, &elsewhere)
        };
        match next {
            Some(id) => self.go_to_session(id),
            None => self.close(),
        }
    }

    fn new_session(&self) {
        let tx = self.tx();
        self.client()
            .call::<SessionCreate>(SessionCreateParams::default(), move |r| {
                let _ = tx.send_blocking(match r {
                    Ok(c) => Msg::NewSession(c.session.into()),
                    Err(e) => Msg::Failed(e),
                });
            });
    }

    /// Asks for the session's name.
    fn rename_session(self: &Rc<Self>, place: &Place) {
        let Some(host) = self.host_of(&place.server) else {
            return;
        };
        let (sessions, id) = (host.sessions(), &place.session);
        let Some(at) = sessions.iter().position(|s| &s.id == id) else {
            return;
        };
        let session = &sessions[at];
        let body = format!(
            "Commands can use the name too. Without one it is “Session {}”.",
            at + 1
        );
        let (w, id) = (Rc::downgrade(self), id.to_string());
        dialogs::rename(
            &self.window,
            "Rename Session",
            &body,
            session.label.as_deref(),
            move |label| {
                if let Some(win) = w.upgrade() {
                    win.call_on::<SetLabel>(
                        &host,
                        SetLabelParams {
                            session: id.clone(),
                            label,
                        },
                    );
                }
            },
        );
    }

    /// Closes a session. If it has several panes, asks first, unless the
    /// person doesn't want that.
    fn close_session(self: &Rc<Self>, place: &Place) {
        let Some(host) = self.host_of(&place.server) else {
            return;
        };
        let (sessions, id) = (host.sessions(), &place.session);
        let Some(at) = sessions.iter().position(|s| &s.id == id) else {
            return;
        };
        let session = &sessions[at];
        let tabs = session.windows.len();
        let panes: usize = session.windows.iter().map(|w| w.blocks.len()).sum();
        let (w, id) = (Rc::downgrade(self), id.to_string());
        let close = move || {
            if let Some(win) = w.upgrade() {
                win.call_on::<SessionClose>(
                    &host,
                    SessionCloseParams {
                        session: id.clone(),
                    },
                );
            }
        };
        if panes <= 1 || !self.settings.get().confirm_close {
            return close();
        }
        let has = if tabs > 1 {
            format!("{tabs} tabs")
        } else {
            format!("{panes} panes")
        };
        dialogs::confirm_stop(
            &self.window,
            &format!("Close “{}”?", names::session(session, at)),
            &format!("It has {has}. The programs in them will stop."),
            "_Close Session",
            close,
        );
    }

    /// The server, if it is one the app shows.
    fn host_of(&self, server: &ServerId) -> Option<Rc<Host>> {
        let own = self.host();
        if own.server() == server {
            return Some(own);
        }
        self.app.upgrade()?.host(server)
    }

    /// Makes a call to any of the servers, whose effect comes as events, and
    /// says if it fails.
    fn call_on<M: Method>(self: &Rc<Self>, host: &Rc<Host>, params: M::Params)
    where
        M::Params: Send + 'static,
        M::Result: Send + 'static,
    {
        let (w, host) = (Rc::downgrade(self), Rc::clone(host));
        glib::spawn_future_local(async move {
            if let Err(e) = host.call::<M>(params).await
                && let Some(win) = w.upgrade()
            {
                win.toast(&call_error_text(&e));
            }
        });
    }

    /// Makes a session on a server, and goes there.
    fn new_session_on(self: &Rc<Self>, server: ServerId) {
        let Some(host) = self.host_of(&server) else {
            return;
        };
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let r = host
                .call::<SessionCreate>(SessionCreateParams::default())
                .await;
            let Some(win) = w.upgrade() else { return };
            match r {
                Ok(c) => win.go_to_place(Place {
                    server,
                    session: c.session.into(),
                }),
                Err(e) => win.toast(&call_error_text(&e)),
            }
        });
    }

    fn sidebar_event(self: &Rc<Self>, event: SidebarEvent) {
        match event {
            SidebarEvent::Go(place) => self.go_to_place(place),
            SidebarEvent::OpenWindow(place) => {
                if let Some(app) = self.app.upgrade() {
                    app.open_window(place);
                }
            }
            SidebarEvent::Rename(place) => self.rename_session(&place),
            SidebarEvent::Close(place) => self.close_session(&place),
            SidebarEvent::New(server) => self.new_session_on(server),
            SidebarEvent::Leave => self.focus_pane(),
        }
    }

    fn connect_sidebar(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.split.connect_show_sidebar_notify(move |split| {
            let Some(win) = w.upgrade() else { return };
            let shows = split.shows_sidebar();
            // Over the panes it is there for the moment, and a window that
            // gets narrow hides it itself: neither is a choice.
            if !split.is_collapsed() {
                split.set_pin_sidebar(!shows);
                if let Some(app) = win.app.upgrade() {
                    let kept = app.settings.change(|s| s.sidebar = shows);
                    if let Err(e) = kept {
                        win.toast(&format!("Can't save your choice: {e}"));
                    }
                }
            }
            if !shows && win.sidebar.has_focus() {
                win.focus_pane();
            }
            win.update_sidebar();
        });
        // One a person hid, and then asked for in a narrow window, was
        // there for that moment only.
        self.split.connect_collapsed_notify(|split| {
            if !split.is_collapsed() && split.is_pin_sidebar() {
                split.set_show_sidebar(false);
            }
        });
    }

    /// The servers to show: the app's, and the window's own if it isn't one
    /// of them any more.
    fn hosts(&self) -> Vec<Rc<Host>> {
        let mut hosts = self.app.upgrade().map(|a| a.hosts()).unwrap_or_default();
        let own = self.host();
        if !hosts.iter().any(|h| h.server() == own.server()) {
            hosts.push(own);
        }
        hosts
    }

    fn update_sidebar(self: &Rc<Self>) {
        let groups: Vec<Group> = self
            .hosts()
            .iter()
            .map(|h| {
                let sessions = h.sessions();
                let status = h.status(&sessions);
                let name = h.server().name();
                Group::new(h.server(), name, &h.connection(), &sessions, &status)
            })
            .collect();
        let here = self.place();
        // The one on screen says so itself.
        let on_screen = |g: &Group, r: &sidebar::Row| {
            here.as_ref()
                .is_some_and(|h| h.server == g.server && h.session == r.session)
        };
        let needs_you = groups
            .iter()
            .flat_map(|g| g.rows.iter().map(move |r| (g, r)))
            .find(|(g, r)| r.needs_you() && !on_screen(g, r))
            .map(|(_, r)| r.name.clone());
        self.sidebar_button
            .update(self.split.shows_sidebar(), needs_you.as_deref());
        self.sidebar.update(groups, here);
        let picker = self.picker.borrow().clone();
        if let Some(picker) = picker {
            picker.update(self.searchable());
        }
    }

    // ---- The session picker ----

    /// What the picker searches.
    fn searchable(&self) -> Vec<search::Server> {
        let here = self.place();
        let server = |h: &Rc<Host>| {
            let sessions = h.sessions();
            let status = h.tab_status(&sessions);
            let name = h.server().name();
            search::Server::new(h.server(), name, &sessions, status, here.as_ref())
        };
        self.hosts().iter().map(server).collect()
    }

    /// Opens the picker, or closes it if it is open.
    fn toggle_picker(self: &Rc<Self>) {
        let open = self.picker.borrow().clone();
        if let Some(picker) = open {
            return picker.close();
        }
        let (w, on_close) = (Rc::downgrade(self), Rc::downgrade(self));
        let picker = Picker::open(
            &self.split,
            self.window.height() - self.area.height(),
            self.searchable(),
            menus::searchable(),
            move |choice| {
                if let Some(win) = w.upgrade() {
                    win.go_to(choice);
                }
            },
            move || {
                let w = on_close.clone();
                if let Some(win) = w.upgrade() {
                    win.picker.take();
                }
                // GTK gives the focus back to what had it, which may have
                // been a button.
                glib::idle_add_local_once(move || {
                    if let Some(win) = w.upgrade() {
                        win.focus_pane();
                    }
                });
            },
        );
        self.picker.replace(Some(picker));
    }

    /// Goes where the person chose to in the picker.
    fn go_to(self: &Rc<Self>, choice: Choice) {
        let place = match choice.target {
            Target::Action(name) => {
                // Every one of them is the window's.
                let _ = WidgetExt::activate_action(&self.window, &name, None);
                return;
            }
            Target::Session(place, block) => {
                if let Some(block) = block
                    && let Some(host) = self.host_of(&place.server)
                {
                    host.go_to(block.as_str());
                }
                place
            }
            Target::Tab(place, window) => {
                if !choice.new_window && self.place().as_ref() == Some(&place) {
                    self.go_to_session(place.session);
                    return self.go_to_window(window);
                }
                if let Some(host) = self.host_of(&place.server) {
                    host.go_to_tab(&window);
                }
                place
            }
        };
        if !choice.new_window {
            self.go_to_place(place);
        } else if let Some(app) = self.app.upgrade() {
            app.open_window(place);
        }
    }

    // ---- Tabs and panes ----

    /// Makes the tabs and the panes what the session has. `take_focus` puts
    /// the keyboard in the focused pane wherever it is now; otherwise only
    /// if it is in a pane already, or nowhere.
    fn update_session(self: &Rc<Self>, take_focus: bool) {
        let (session, shown) = {
            let s = self.state.borrow();
            let Some(session) = s.arranged() else {
                return;
            };
            (session, s.window().map(|w| w.id.clone()))
        };
        {
            let mut s = self.state.borrow_mut();
            let at = s.sessions.iter().position(|x| x.id == session.id);
            s.at = at.unwrap_or_default();
        }
        let focus = GtkWindowExt::focus(&self.window);
        let take_focus = take_focus || focus.is_none_or(|f| f.is::<TerminalView>());

        self.updating.set(true);
        let mut pages = std::mem::take(&mut self.state.borrow_mut().pages);
        pages.retain(|p| {
            let kept = session.windows.iter().any(|w| w.id == p.window);
            if !kept {
                self.tabs.close_page(&p.tab);
            }
            kept
        });
        for (i, w) in session.windows.iter().enumerate() {
            let at = pages.iter().position(|p| p.window == w.id);
            let page = match at {
                Some(at) => pages.remove(at),
                None => {
                    self.badges_soon();
                    let grid = PaneGrid::new(Rc::clone(&self.canvas));
                    Page {
                        window: w.id.clone(),
                        tab: self.tabs.append(&grid),
                        grid,
                        status: None,
                    }
                }
            };
            self.tabs.reorder_page(&page.tab, i as i32);
            // A tab's panes are watched from the first time it is shown,
            // and stay watched: going back to it is instant, and keeps
            // where it was scrolled to.
            if shown.as_ref() == Some(&w.id) || page.grid.is_populated() {
                page.grid.update(w);
            }
            if shown.as_ref() == Some(&w.id)
                && self.tabs.selected_page().as_ref() != Some(&page.tab)
            {
                self.tabs.set_selected_page(&page.tab);
            }
            pages.insert(i, page);
        }
        for (page, w) in pages.iter().zip(&session.windows) {
            Badge::new(page.status.as_ref()).show(&page.tab, &names::window(w));
        }
        self.state.borrow_mut().pages = pages;
        self.updating.set(false);

        {
            let s = self.state.borrow();
            self.title
                .set_title(&names::heading(&session, s.at, s.block()));
            self.window
                .set_title(Some(&names::title(s.session(), s.block())));
        }
        self.report_viewport();
        self.update_notice();
        self.update_viewing();
        if take_focus {
            self.focus_pane();
        }
    }

    /// Brings the tabs' badges up to date, once for the many changes that
    /// may come together.
    fn badges_soon(self: &Rc<Self>) {
        if self.badges_due.replace(true) {
            return;
        }
        let w = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(win) = w.upgrade() {
                win.badges_due.set(false);
                win.update_badges();
            }
        });
    }

    fn update_badges(&self) {
        let shown: Vec<WindowId> = {
            let s = self.state.borrow();
            s.pages.iter().map(|p| p.window.clone()).collect()
        };
        let status: Vec<Option<Summary>> = self
            .client()
            .with(move |e| shown.iter().map(|w| e.status().window_summary(w)).collect());
        let mut s = self.state.borrow_mut();
        let sessions = Arc::clone(&s.sessions);
        let windows = || sessions.iter().flat_map(|s| &s.windows);
        for (page, status) in s.pages.iter_mut().zip(status) {
            page.status = status;
            if let Some(w) = windows().find(|w| w.id == page.window) {
                Badge::new(page.status.as_ref()).show(&page.tab, &names::window(w));
            }
        }
    }

    /// Says which pane the person looks at: the one with the focus, while
    /// the window is active and can be seen. Its programs needn't notify,
    /// and what they finished has been seen.
    fn update_viewing(&self) {
        let looking = self.window.is_active() && !self.window.is_suspended();
        let block = {
            let s = self.state.borrow();
            s.block().filter(|_| looking).map(|b| b.id.clone())
        };
        self.host().set_viewing(self.window.id(), block);
    }

    /// Puts the keyboard in the pane that has the window's focus, unless a
    /// dialog or the picker has it: the pane gets it after that.
    fn focus_pane(&self) {
        if self.window.visible_dialog().is_some() || self.picker.borrow().is_some() {
            return;
        }
        let block = self.state.borrow().block().map(|b| b.id.clone());
        if let Some(view) = block.and_then(|b| self.view(&b))
            && !view.is_focus()
        {
            view.grab_focus();
        }
    }

    fn view(&self, block: &BlockId) -> Option<TerminalView> {
        let s = self.state.borrow();
        s.pages.iter().find_map(|p| p.grid.view(block))
    }

    fn focused_view(&self) -> Option<TerminalView> {
        let block = self.state.borrow().block()?.id.clone();
        self.view(&block)
    }

    fn connect_tabs(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.tabs.connect_selected_page_notify(move |tabs| {
            let (Some(win), Some(tab)) = (w.upgrade(), tabs.selected_page()) else {
                return;
            };
            if win.updating.get() {
                return;
            }
            if let Some(window) = win.window_of(&tab) {
                win.go_to_window(window);
            }
        });
        let w = Rc::downgrade(self);
        self.tabs.connect_close_page(move |tabs, tab| {
            let Some(win) = w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            // The tab goes when the server says the window did.
            let gone = win.updating.get();
            tabs.close_page_finish(tab, gone);
            if !gone && let Some(window) = win.window_of(tab) {
                win.close_window(&window);
            }
            glib::Propagation::Stop
        });
        let w = Rc::downgrade(self);
        self.tabs.connect_page_reordered(move |_, tab, to| {
            let Some(win) = w.upgrade() else { return };
            if win.updating.get() {
                return;
            }
            // Dragged there.
            if let (Some(window), Ok(to)) = (win.window_of(tab), usize::try_from(to)) {
                win.move_window(&window, to);
            }
        });
        let w = Rc::downgrade(self);
        self.tabs.connect_setup_menu(move |tabs, tab| {
            let Some(win) = w.upgrade() else { return };
            let window = tab.and_then(|t| win.window_of(t));
            win.state.borrow_mut().menu_tab = window;
            // Only while the menu is open: a shortcut that is off goes to
            // the program in the pane instead.
            let at = tab.map(|t| tabs.page_position(t));
            win.enable(Action::MoveTabLeft, at != Some(0));
            win.enable(Action::MoveTabRight, at != Some(tabs.n_pages() - 1));
            if tab.is_none() {
                let_go(win.tab_bar.upcast_ref());
            }
        });
    }

    fn window_of(&self, tab: &adw::TabPage) -> Option<WindowId> {
        let s = self.state.borrow();
        let page = s.pages.iter().find(|p| &p.tab == tab)?;
        Some(page.window.clone())
    }

    /// Turns an action on or off.
    fn enable(&self, action: Action, on: bool) {
        let name = menus::entries().find(|e| e.action == action);
        let action = name.and_then(|e| self.window.lookup_action(e.name));
        if let Some(action) = action.and_downcast::<gio::SimpleAction>() {
            action.set_enabled(on);
        }
    }

    /// Shows a tab, for every client of the session.
    fn go_to_window(self: &Rc<Self>, window: WindowId) {
        {
            let mut s = self.state.borrow_mut();
            if s.window().is_some_and(|w| w.id == window) {
                return;
            }
            s.to_window.make(window.clone());
            s.to_block = Wish::default();
        }
        self.update_session(true);
        let tx = self.tx();
        let params = SelectWindowParams {
            window: window.to_string(),
        };
        self.client().call::<SelectWindow>(params, move |r| {
            let _ = tx.send_blocking(Msg::Selected(window, r.map(drop)));
        });
    }

    /// Focuses a pane of the window on screen, for every client of the
    /// session.
    fn go_to_block(self: &Rc<Self>, block: BlockId) {
        {
            let mut s = self.state.borrow_mut();
            let here = s
                .window()
                .is_some_and(|w| w.blocks.iter().any(|b| b.id == block));
            if !here || s.block().is_some_and(|b| b.id == block) {
                return;
            }
            s.to_block.make(block.clone());
        }
        self.update_session(true);
        let tx = self.tx();
        let params = FocusBlockParams {
            block: block.to_string(),
        };
        self.client().call::<FocusBlock>(params, move |r| {
            let _ = tx.send_blocking(Msg::Focused(block, r.map(drop)));
        });
    }

    fn pane_event(self: &Rc<Self>, event: PaneEvent) {
        match event {
            PaneEvent::Focused(block) => {
                if !self.updating.get() {
                    self.go_to_block(block);
                }
            }
            PaneEvent::Menu(view, x, y) => {
                menus::popup(&view, &menus::pane_menu(), x, y);
            }
            PaneEvent::Dragged { block, side, to } => self.move_divider(ResizeBlockParams {
                block: block.to_string(),
                direction: side,
                delta: None,
                to: Some(to),
            }),
            PaneEvent::Room => {
                let size = (self.window.width(), self.window.height());
                if self.state.borrow().window_size != size {
                    self.report_viewport();
                } else {
                    // The sidebar or the tab bar is sliding in or out.
                    self.settle_viewport();
                }
            }
            PaneEvent::Error => self.update_notice(),
        }
    }

    fn move_divider(&self, params: ResizeBlockParams) {
        {
            let mut s = self.state.borrow_mut();
            if s.drag.asking {
                s.drag.next = Some(params);
                return;
            }
            s.drag.asking = true;
        }
        let tx = self.tx();
        self.client().call::<ResizeBlock>(params, move |r| {
            let _ = tx.send_blocking(Msg::Resized(r.map(drop)));
        });
    }

    fn settle_viewport(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(SETTLE, move || {
            if let Some(win) = w.upgrade() {
                win.settling.take();
                win.report_viewport();
            }
        });
        if let Some(old) = self.settling.replace(Some(source)) {
            old.remove();
        }
    }

    /// Tells the server how many cells there is room for, when that
    /// changed.
    fn report_viewport(&self) {
        let room = (self.area.width(), self.area.height());
        if room.0 <= 0 || room.1 <= 0 {
            return;
        }
        let mut s = self.state.borrow_mut();
        let (cols, rows) = layout::viewport(s.session(), self.canvas.cell(), room);
        let viewport = CellSize { cols, rows };
        let window_size = (self.window.width(), self.window.height());
        // Only a person sizing the window makes this the client the server
        // fits windows to: not a split, nor a sidebar or a tab bar that
        // takes room.
        let person = std::mem::replace(&mut s.window_size, window_size) != window_size;
        if s.viewport != Some(viewport) {
            s.viewport = Some(viewport);
            self.client().set_viewport(Some(viewport), person);
        }
    }

    // ---- What the person can do ----

    fn add_actions(self: &Rc<Self>) {
        for e in menus::entries() {
            let action = gio::SimpleAction::new(e.name, None);
            let w = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(win) = w.upgrade() {
                    win.act(e.action);
                }
            });
            self.window.add_action(&action);
        }
    }

    fn act(self: &Rc<Self>, action: Action) {
        let (session, window, block) = {
            let s = self.state.borrow();
            (
                s.arranged(),
                s.window().cloned(),
                s.block().map(|b| b.id.clone()),
            )
        };
        match action {
            Action::About => return self.about(),
            Action::GoToSession => return self.toggle_picker(),
            Action::NewSession => return self.new_session(),
            Action::ToggleSidebar => {
                let shows = self.split.shows_sidebar();
                return self.split.set_show_sidebar(!shows);
            }
            Action::FocusSidebar => {
                self.split.set_show_sidebar(true);
                return self.sidebar.focus();
            }
            Action::Retry => {
                self.client().retry_now();
                self.host().retry_now();
                return;
            }
            _ => {}
        }
        let (Some(session), Some(window), Some(block)) = (session, window, block) else {
            return;
        };
        let session_along = |by| {
            let s = self.state.borrow();
            sidebar::session_along(&s.sessions, s.shown()?, by)
        };
        let along = |by| layout::window_along(&session, &window.id, by);
        let here = |session| Place {
            server: self.host().server().clone(),
            session,
        };
        // The one with the menu, else the one on screen.
        let tab = {
            let s = self.state.borrow();
            s.menu_tab.clone().unwrap_or_else(|| window.id.clone())
        };
        let move_tab = |by: isize| {
            let at = session.windows.iter().position(|w| w.id == tab);
            if let Some(to) = at.and_then(|at| at.checked_add_signed(by)) {
                self.move_window(&tab, to);
            }
        };
        match action {
            Action::NewTab => self.call::<NewWindow>(NewWindowParams {
                session: session.id.to_string(),
                label: None,
                command: None,
            }),
            Action::CloseTab => self.close_window(&tab),
            Action::RenameTab => self.rename_window(&tab),
            Action::MoveTabLeft => move_tab(-1),
            Action::MoveTabRight => move_tab(1),
            Action::NextTab => along(1).into_iter().for_each(|w| self.go_to_window(w)),
            Action::PreviousTab => along(-1).into_iter().for_each(|w| self.go_to_window(w)),
            Action::Split(direction) => self.call::<NewSplit>(NewSplitParams {
                block: block.to_string(),
                direction,
                label: None,
                command: None,
            }),
            Action::ClosePane => self.close_block(&block),
            Action::Focus(towards) => {
                if let Some(b) = layout::neighbor(&window.blocks, &block, towards) {
                    self.go_to_block(b.clone());
                }
            }
            Action::Resize(towards) => {
                let found = layout::divider_to_move(&window.blocks, &block, towards);
                if let Some((direction, at, by)) = found {
                    self.move_divider(ResizeBlockParams {
                        block: block.to_string(),
                        direction,
                        delta: None,
                        to: Some(at.saturating_add_signed(by as i16)),
                    });
                }
            }
            Action::Copy => {
                if let Some(v) = self.focused_view() {
                    v.copy_clipboard();
                }
            }
            Action::Paste => {
                if let Some(v) = self.focused_view() {
                    v.paste_clipboard();
                }
            }
            Action::CloseSession => self.close_session(&here(session.id.clone())),
            Action::RenameSession => self.rename_session(&here(session.id.clone())),
            Action::NextSession => {
                if let Some(id) = session_along(1) {
                    self.go_to_session(id);
                }
            }
            Action::PreviousSession => {
                if let Some(id) = session_along(-1) {
                    self.go_to_session(id);
                }
            }
            // Above.
            Action::About
            | Action::GoToSession
            | Action::NewSession
            | Action::ToggleSidebar
            | Action::FocusSidebar
            | Action::Retry => {}
        }
    }

    /// Makes a call whose effect comes as events, and says if it fails.
    fn call<M: Method>(&self, params: M::Params)
    where
        M::Params: Send + 'static,
    {
        let tx = self.tx();
        self.client().call::<M>(params, move |r| {
            if let Err(e) = r {
                let _ = tx.send_blocking(Msg::Failed(e));
            }
        });
    }

    fn close_block(&self, block: &BlockId) {
        self.call::<CloseBlock>(CloseBlockParams {
            block: block.to_string(),
        });
    }

    /// Closes a tab: every pane in it. If it has several, which a tab
    /// doesn't show, asks first, unless the person doesn't want that.
    fn close_window(&self, window: &WindowId) {
        let blocks: Vec<BlockId> = {
            let s = self.state.borrow();
            let windows = s.session().into_iter().flat_map(|s| &s.windows);
            windows
                .filter(|w| &w.id == window)
                .flat_map(|w| w.blocks.iter().map(|b| b.id.clone()))
                .collect()
        };
        match blocks.as_slice() {
            // It is gone already.
            [] => return,
            [block] => return self.close_block(block),
            _ if !self.settings.get().confirm_close => {
                return close_blocks(&self.client(), &self.tx(), &blocks);
            }
            _ => {}
        }
        let client = Rc::downgrade(&self.client());
        let tx = self.tx();
        let body = format!(
            "It has {} panes. The programs in them will stop.",
            blocks.len()
        );
        dialogs::confirm_stop(&self.window, "Close Tab?", &body, "_Close Tab", move || {
            if let Some(client) = client.upgrade() {
                close_blocks(&client, &tx, &blocks);
            }
        });
    }

    /// Asks for a tab's name.
    fn rename_window(self: &Rc<Self>, window: &WindowId) {
        let label = {
            let s = self.state.borrow();
            let mut windows = s.session().into_iter().flat_map(|s| &s.windows);
            let Some(w) = windows.find(|w| &w.id == window) else {
                return;
            };
            w.label.clone()
        };
        let (w, id) = (Rc::downgrade(self), window.to_string());
        // The window may be on another by the time there is a name.
        let host = self.host();
        dialogs::rename(
            &self.window,
            "Rename Tab",
            "Commands can use the name too. Without one it is what its program calls itself.",
            label.as_deref(),
            move |label| {
                if let Some(win) = w.upgrade() {
                    win.call_on::<SetWindowLabel>(
                        &host,
                        SetWindowLabelParams {
                            window: id.clone(),
                            label,
                        },
                    );
                }
            },
        );
    }

    /// Moves a tab to a place counted from 0, for every client of the
    /// session.
    fn move_window(self: &Rc<Self>, window: &WindowId, to: usize) {
        let order: Vec<WindowId> = {
            let mut s = self.state.borrow_mut();
            let Some(session) = s.arranged() else { return };
            let mut order: Vec<_> = session.windows.into_iter().map(|w| w.id).collect();
            let at = order.iter().position(|w| w == window);
            let Some(at) = at.filter(|at| *at != to && to < order.len()) else {
                return;
            };
            let id = order.remove(at);
            order.insert(to, id);
            s.to_order.make(order.clone());
            order
        };
        self.update_session(false);
        let tx = self.tx();
        let params = MoveWindowParams {
            window: window.to_string(),
            to: u32::try_from(to + 1).unwrap_or(u32::MAX),
        };
        self.client().call::<MoveWindow>(params, move |r| {
            let _ = tx.send_blocking(Msg::Moved(order, r.map(drop)));
        });
    }

    fn about(&self) {
        adw::AboutDialog::builder()
            .application_name("Baud")
            .application_icon(APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .website(env!("CARGO_PKG_REPOSITORY"))
            .license_type(gtk::License::MitX11)
            .build()
            .present(Some(&self.window));
    }

    // ---- What the window says ----

    /// Shows how the connection is where it matters: in each pane, or in
    /// the middle of a window that has none yet.
    fn update_connection(&self) {
        let Some(state) = self.state.borrow().connection.clone() else {
            return;
        };
        self.title.set_subtitle(&match state {
            ConnectionState::Connecting => "Connecting…".to_owned(),
            _ => self.host().server().name(),
        });
        let read_only = self.client().with(|e| e.read_only());
        self.canvas.set_connection(state, read_only);
        for p in &self.state.borrow().pages {
            p.grid.connection_changed();
        }
        self.update_notice();
    }

    /// Says over the panes why there are none, or why they aren't drawn. A
    /// pane says itself what is wrong with it alone.
    fn update_notice(&self) {
        let (error, connection, offline) = {
            let host = self.host().server().in_a_sentence();
            let s = self.state.borrow();
            // Panes say it themselves.
            let (text, offline) = match s.connection.as_ref().filter(|_| s.pages.is_empty()) {
                Some(ConnectionState::Reconnecting { .. }) => {
                    (Some(format!("Reconnecting to {host}")), false)
                }
                Some(ConnectionState::Offline { reason, .. }) => {
                    let why = sanitize(reason, MAX_REASON);
                    (Some(format!("Can't connect to {host}: {why}")), true)
                }
                _ => (None, false),
            };
            (s.attach_error.clone(), text, offline)
        };
        self.retry.set_visible(offline);
        let text = connection.or(error).or_else(|| {
            let e = self.canvas.error()?;
            Some(format!("Can't draw the terminal: {e}"))
        });
        self.notice.set_text(text.as_deref().unwrap_or_default());
        self.notice.set_visible(text.is_some());
    }

    fn show_attach_error(&self, text: String) {
        self.state.borrow_mut().attach_error = Some(text);
        self.update_notice();
    }

    fn toast(&self, text: &str) {
        if let Some(t) = self.toast.borrow().as_ref()
            && t.title().as_deref() == Some(text)
        {
            return;
        }
        let toast = adw::Toast::builder().title(text).use_markup(false).build();
        let shown = Rc::clone(&self.toast);
        toast.connect_dismissed(move |t| {
            let mut shown = shown.borrow_mut();
            if shown.as_ref() == Some(t) {
                *shown = None;
            }
        });
        self.toast.replace(Some(toast.clone()));
        self.toasts.add_toast(toast);
    }

    /// A program wrote to the clipboard (OSC 52), and the server chose this
    /// client to put it there.
    fn set_clipboard(&self, p: &SetClipboardParams) {
        let data = glib::base64_decode(&p.data);
        // GTK's clipboard holds text here: other bytes are dropped.
        let Ok(text) = String::from_utf8(data) else {
            return;
        };
        // Nor can it hold a NUL: GLib would cut the text there.
        if text.contains('\0') {
            return;
        }
        let display = WidgetExt::display(&self.window);
        for selection in &p.selections {
            let clipboard = match selection {
                Selection::Clipboard => display.clipboard(),
                Selection::Primary => display.primary_clipboard(),
            };
            if text.is_empty() {
                let _ = clipboard.set_content(None::<&gdk::ContentProvider>);
            } else {
                clipboard.set_text(&text);
            }
        }
    }
}

/// Closes all of a tab's panes, and says if that fails.
fn close_blocks(client: &Client, tx: &async_channel::Sender<Msg>, blocks: &[BlockId]) {
    for b in blocks {
        let tx = tx.clone();
        let params = CloseBlockParams {
            block: b.to_string(),
        };
        client.call::<CloseBlock>(params, move |r| {
            // One that exited meanwhile is closed already.
            if let Err(e) = r
                && !matches!(&e, CallError::Server(e) if e.code == ErrorCode::NotFound)
            {
                let _ = tx.send_blocking(Msg::Failed(e));
            }
        });
    }
}

/// Ends the pressed look of a widget and those in it. On X11, a menu takes
/// the release of the button that opened it, and GTK leaves what was
/// clicked looking pressed for good.
fn let_go(widget: &gtk::Widget) {
    widget.unset_state_flags(gtk::StateFlags::ACTIVE);
    let mut child = widget.first_child();
    while let Some(c) = child {
        let_go(&c);
        child = c.next_sibling();
    }
}

/// Lets a tab be dragged along the bar but not off it, where it is let go
/// of: it can't leave its session. (On X11, one dragged off would be
/// lost as well: libadwaita 1.5 waits for a drop that the window manager
/// took.)
fn tabs_stay_on_the_bar() -> gtk::GestureDrag {
    /// Less than what libadwaita takes for leaving, which is 32.
    const SLACK: f64 = 16.0;
    let drag = gtk::GestureDrag::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    drag.connect_drag_update(|drag, x, y| {
        let (Some(bar), Some((x0, y0))) = (drag.widget(), drag.start_point()) else {
            return;
        };
        let on = |at: f64, size: i32| (-SLACK..=f64::from(size) + SLACK).contains(&at);
        if !on(x0 + x, bar.width()) || !on(y0 + y, bar.height()) {
            drag.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    drag
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::tests::{a_block, a_window};

    fn args(a: &[&str]) -> Result<Option<Options>, String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn command_line() {
        assert_eq!(
            args(&[]),
            Ok(Some(Options {
                server: ServerId::Local("default".into()),
                session: None
            }))
        );
        assert_eq!(
            args(&["--server", "work", "api"]),
            Ok(Some(Options {
                server: ServerId::Local("work".into()),
                session: Some("api".into())
            }))
        );
        assert_eq!(
            args(&["--server=work"]).unwrap().unwrap().server,
            ServerId::Local("work".into())
        );
        for desk in [&["--host", "desk"][..], &["--host=desk"]] {
            assert_eq!(
                args(desk).unwrap().unwrap().server,
                ServerId::Paired("desk".into())
            );
        }
        assert_eq!(args(&["--help"]), Ok(None));
        assert!(args(&["--server"]).is_err());
        assert!(args(&["--bogus"]).is_err());
        assert!(args(&["a", "b"]).is_err());
        assert!(args(&["--server", "../x"]).is_err());
        assert!(args(&["--host"]).is_err());
        assert!(args(&["--host", "me@desk"]).is_err());
        assert!(args(&["--host", "desk", "--server", "work"]).is_err());
    }

    /// Tabs `1` (panes `a` and `b`) and `2` (pane `c`), on the first.
    fn state() -> State {
        let session = Session {
            id: "s".into(),
            label: None,
            active_window: "1".into(),
            windows: vec![
                a_window("1", vec![a_block("a", None), a_block("b", None)]),
                a_window("2", vec![a_block("c", None)]),
            ],
        };
        State {
            sessions: vec![session].into(),
            attached: Some("s".into()),
            ..State::default()
        }
    }

    fn change(s: &mut State, f: impl FnOnce(&mut Session)) {
        let mut session = s.session().unwrap().clone();
        f(&mut session);
        s.sessions = vec![session].into();
        s.settle();
    }

    fn at(s: &State) -> (String, String) {
        (
            s.window().unwrap().id.to_string(),
            s.block().unwrap().id.to_string(),
        )
    }

    #[test]
    fn a_refused_session_goes_back_to_the_one_before() {
        let mut s = state();
        let trip = s.set_off("b".into());
        assert_eq!(s.shown(), Some(&"b".into()));
        s.asked(trip, false);
        let refusal = Refusal::Going {
            there: "b".into(),
            back: Some("s".into()),
        };
        assert_eq!(s.turned_away(), refusal);
        let back = s.set_off("s".into());
        assert_eq!(s.left(), None);
        s.asked(back, false);
        s.arrived("s".into());
        assert_eq!(
            (s.attached.clone(), s.going.clone()),
            (Some("s".into()), None)
        );
        // And when that closes, it has closed.
        assert_eq!(s.left(), Some("s".into()));
    }

    #[test]
    fn a_window_that_could_not_open_a_session_elsewhere_chooses_none() {
        let mut s = State {
            arriving: true,
            ..State::default()
        };
        for to in ["b", "c"] {
            let trip = s.set_off(to.into());
            s.asked(trip, false);
            let refusal = Refusal::Going {
                there: to.into(),
                back: None,
            };
            assert_eq!(s.turned_away(), refusal);
            assert!(s.arriving);
            assert!(!s.may_choose(), "as on connecting again");
        }
        let trip = s.set_off("d".into());
        s.asked(trip, false);
        s.arrived("d".into());
        assert!(!s.arriving);
        s.left();
        assert!(s.may_choose());
    }

    #[test]
    fn a_refusal_from_before_the_last_trip_changes_nothing() {
        // To `b` and back before the news of `b`, which was refused.
        let mut s = state();
        let there = s.set_off("b".into());
        let back = s.set_off("s".into());
        s.asked(there, false);
        assert_eq!(s.turned_away(), Refusal::Old);
        assert_eq!(s.left(), None, "it didn't close");
        s.asked(back, false);
        assert_eq!(s.shown(), Some(&"s".into()));
        s.arrived("s".into());
        assert_eq!(s.going, None);

        // To `b` and on to `c`: not back to where it was.
        let mut s = state();
        let first = s.set_off("b".into());
        let second = s.set_off("c".into());
        s.asked(first, false);
        assert_eq!(s.turned_away(), Refusal::Old);
        assert_eq!(s.left(), None);
        s.asked(second, false);
        assert_eq!(s.shown(), Some(&"c".into()));
    }

    #[test]
    fn arriving_on_an_earlier_trip_does_not_end_the_last() {
        // To `b`, to `c`, which was refused, and to `b` again.
        let mut s = state();
        let trips = ["b", "c", "b"].map(|to| s.set_off(to.into()));
        s.asked(trips[0], false);
        s.arrived("b".into());
        s.asked(trips[1], false);
        assert_eq!(s.turned_away(), Refusal::Old);
        assert_eq!(s.left(), None, "it didn't close");
        s.asked(trips[2], false);
        s.arrived("b".into());
        assert_eq!((s.shown(), &s.going), (Some(&"b".into()), &None));
    }

    #[test]
    fn going_back_before_leaving_is_being_there() {
        let mut s = state();
        let there = s.set_off("b".into());
        let back = s.set_off("s".into());
        s.asked(there, false);
        assert_eq!(s.shown(), Some(&"s".into()));
        // The client never left, and will not say it arrived.
        s.asked(back, true);
        assert_eq!(s.going, None);
        assert_eq!(s.left(), Some("s".into()));
    }

    #[test]
    fn going_to_a_tab_shows_before_the_server_answers() {
        let mut s = state();
        s.to_window.make("2".into());
        assert_eq!(at(&s), ("2".into(), "c".into()));
        // Something else changed: still on the way there.
        change(&mut s, |x| x.windows[0].label = Some("x".into()));
        assert_eq!(at(&s).0, "2");
        // The answer can come before the event.
        s.to_window.answer(&"2".into(), true);
        assert_eq!(at(&s).0, "2");
        change(&mut s, |x| x.active_window = "2".into());
        assert_eq!(at(&s).0, "2");
        // From then on the server's, whoever moves it.
        change(&mut s, |x| x.active_window = "1".into());
        assert_eq!(at(&s).0, "1");
    }

    #[test]
    fn a_moved_tab_stays_until_the_server_says_otherwise() {
        let order = |s: &State| -> Vec<String> {
            let windows = s.arranged().unwrap().windows;
            windows.iter().map(|w| w.id.to_string()).collect()
        };
        let swapped: Vec<WindowId> = vec!["2".into(), "1".into()];
        let mut s = state();
        s.to_order.make(swapped.clone());
        assert_eq!(order(&s), ["2", "1"]);
        // Something else changed: it stays moved.
        change(&mut s, |x| x.windows[0].label = Some("x".into()));
        assert_eq!(order(&s), ["2", "1"]);
        // The server has it: from then on the order is the server's.
        change(&mut s, |x| x.windows.reverse());
        change(&mut s, |x| x.windows.reverse());
        assert_eq!(order(&s), ["1", "2"]);

        // Refused, it goes back.
        s.to_order.make(swapped.clone());
        s.to_order.answer(&swapped, false);
        assert_eq!(order(&s), ["1", "2"]);

        // And another client's new tab makes it an order of the past.
        s.to_order.make(swapped);
        change(&mut s, |x| {
            x.windows.push(a_window("3", vec![a_block("d", None)]));
        });
        assert_eq!(order(&s), ["1", "2", "3"]);
    }

    #[test]
    fn a_refused_or_closed_tab_goes_back() {
        let mut s = state();
        s.to_window.make("2".into());
        s.to_window.answer(&"2".into(), false);
        assert_eq!(at(&s).0, "1");

        s.to_window.make("2".into());
        // An answer about an earlier wish says nothing about this one.
        s.to_window.answer(&"1".into(), false);
        assert_eq!(at(&s).0, "2");
        change(&mut s, |x| {
            x.windows.pop();
        });
        assert_eq!(at(&s).0, "1");
    }

    #[test]
    fn going_to_a_pane_shows_before_the_server_answers() {
        let mut s = state();
        s.to_block.make("b".into());
        assert_eq!(at(&s).1, "b");
        change(&mut s, |x| x.windows[0].focused = "b".into());
        change(&mut s, |x| x.windows[0].focused = "a".into());
        assert_eq!(at(&s).1, "a");
        // It closed on the way.
        s.to_block.make("b".into());
        change(&mut s, |x| {
            x.windows[0].blocks.pop();
        });
        assert_eq!(at(&s).1, "a");
    }
}
