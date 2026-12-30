//! The application and its windows: each has a header bar, the connection
//! shown in place, and a tab for each window of the session it is attached
//! to, with its panes and what their programs report.
//!
//! One process has every window: launching the app again opens another
//! there. What the windows share, a server's notifications above all, is
//! there once.
//!
//! Which tab is active and which pane has focus are the server's, shared by
//! every client of the session. Going somewhere shows it at once and tells
//! the server; going there from elsewhere shows it here.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use baud_client_core::client::Client;
use baud_client_core::connection::ConnectionState;
use baud_client_core::engine::{CallError, EngineConfig, Event, Refused};
use baud_client_core::link::local::LocalDialer;
use baud_client_core::session::{Block, Session, Window};
use baud_client_core::status::{Summary, sanitize};
use baud_client_core::{BlockId, SessionId, WindowId};
use baud_proto::ErrorCode;
use baud_proto::local;
use baud_proto::methods::client::{Selection, SetClipboardParams};
use baud_proto::methods::session::{
    CellSize, CloseBlock, CloseBlockParams, FocusBlock, FocusBlockParams, NewSplit, NewSplitParams,
    NewWindow, NewWindowParams, ResizeBlock, ResizeBlockParams, SelectWindow, SelectWindowParams,
    SessionCreate, SessionCreateParams, SessionList,
};
use baud_proto::methods::{Method, NoParams, Software};
use gtk::{gdk, gio, glib};

use crate::badge::Badge;
use crate::canvas::{Canvas, PaneEvent};
use crate::gpu::Gpu;
use crate::menus::{self, Action};
use crate::notify::{self, Notifications};
use crate::panes::{self, Area, PaneGrid};
use crate::settings::{self, Settings, Store};
use crate::terminal::TerminalView;
use crate::{desktop, layout, prefs};

/// The longest title shown, in characters.
const MAX_TITLE: usize = 200;

/// The longest reason for having no connection, in characters.
const MAX_REASON: usize = 300;

/// How long the room for the panes must stay the same, while something
/// slides in or out, before the server hears of it.
const SETTLE: Duration = Duration::from_millis(120);

/// The application ID. Provisional: the reverse-DNS prefix waits on the
/// project's domain (#172).
pub const APP_ID: &str = "io.github.mateusrodrigues.Baud";

/// How the app names itself to the server.
const CLIENT_NAME: &str = "baud-gtk";

pub const USAGE: &str = "\
Usage: baud-gtk [--server NAME] [SESSION]

Opens a window on a session of the Baud server on this computer: SESSION
(an ID, label or position), or else the first session, or a new one if
there is none. If the app is running already, the window opens there.

Options:
  --server NAME   The local server to connect to (default: default)
  -h, --help      Print this help
  -V, --version   Print the version
";

/// What the command line asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub server: String,
    pub session: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            server: local::DEFAULT_SERVER.to_owned(),
            session: None,
        }
    }
}

/// Reads the command line (without the program name). `Ok(None)` means
/// help or the version was asked for.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Options>, String> {
    let mut server = local::DEFAULT_SERVER.to_owned();
    let mut session = None;
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" | "-V" | "--version" => return Ok(None),
            "--server" => {
                server = args.next().ok_or("--server needs a name")?;
            }
            s if s.starts_with("--server=") => server = s["--server=".len()..].to_owned(),
            s if s.starts_with('-') && s != "-" => return Err(format!("unknown option `{s}`")),
            _ if session.is_some() => return Err(format!("unexpected argument `{a}`")),
            _ => session = Some(a),
        }
    }
    if !local::is_valid_server_name(&server) {
        return Err(format!("`{server}` isn't a server name"));
    }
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
        notifications: RefCell::default(),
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
    app.run_with_args(args)
}

/// The application: what its windows share.
struct App {
    app: adw::Application,
    windows: RefCell<Vec<Weak<AppWindow>>>,
    /// By server name; each lives as long as a window on that server does.
    notifications: RefCell<HashMap<String, Weak<Notifications>>>,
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

    /// A server's notifications, started with the first window on it.
    fn notifications(&self, server: &str, dialer: LocalDialer) -> Rc<Notifications> {
        let mut all = self.notifications.borrow_mut();
        if let Some(n) = all.get(server).and_then(Weak::upgrade) {
            return n;
        }
        let n = Notifications::start(&self.app, server, dialer, &self.settings.get());
        all.insert(server.to_owned(), Rc::downgrade(&n));
        n
    }

    fn add_actions(self: &Rc<Self>) {
        // Behind a notification.
        let kind = <(String, String, String)>::static_variant_type();
        let open = gio::SimpleAction::new(notify::OPEN, Some(&kind));
        let app = Rc::downgrade(self);
        open.connect_activate(move |_, target| {
            let target = target.and_then(<(String, String, String)>::from_variant);
            if let (Some(app), Some((server, session, block))) = (app.upgrade(), target) {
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
        let server = win.notifications.server();
        let Ok(dialer) = dialer(server) else { return };
        let dialog = prefs::dialog(&self.settings, win.interface.as_ref(), server, dialer);
        self.preferences.set(Some(&dialog));
        let w = Rc::downgrade(win);
        dialog.connect_closed(move |_| {
            if let Some(win) = w.upgrade() {
                win.focus_pane();
            }
        });
        dialog.present(Some(&win.window));
    }

    /// Shows a pane, in the window its session has or else in a new one.
    fn open_pane(self: &Rc<Self>, server: String, session: String, block: &str) {
        let windows = self.windows();
        let there = windows.iter().find(|w| {
            let attached = w.state.borrow().attached.clone();
            w.notifications.server() == server && attached.is_some_and(|s| s.as_str() == session)
        });
        // The session goes to the pane, and its windows with it.
        let live = self.notifications.borrow().get(&server).cloned();
        if let Some(n) = live.and_then(|n| n.upgrade()) {
            n.go_to(block);
        }
        match there {
            Some(w) => w.window.present(),
            None => AppWindow::open(
                self,
                &Options {
                    server,
                    session: Some(session),
                },
            ),
        }
    }

    fn settings_changed(&self, old: &Settings, new: &Settings) {
        for n in self.notifications.borrow().values() {
            if let Some(n) = n.upgrade() {
                n.set_policy(new);
            }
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
    /// Answers to going to a tab, going to a pane and moving a divider.
    Selected(WindowId, Result<(), CallError>),
    Focused(BlockId, Result<(), CallError>),
    Resized(Result<(), CallError>),
    /// Something else the person asked for failed.
    Failed(CallError),
}

/// The app window's title: the program's title, else the block's or the
/// session's label.
pub fn title(session: Option<&Session>, block: Option<&Block>) -> String {
    shown_name(
        [
            block.and_then(|b| b.title.as_deref()),
            block.and_then(|b| b.label.as_deref()),
            session.and_then(|s| s.label.as_deref()),
        ],
        "Baud",
    )
}

/// A tab's title: the label a person gave it, else what its focused pane
/// is called.
pub fn window_title(window: &Window) -> String {
    let block = window.blocks.iter().find(|b| b.id == window.focused);
    shown_name(
        [
            window.label.as_deref(),
            block.and_then(|b| b.title.as_deref()),
            block.and_then(|b| b.label.as_deref()),
        ],
        "Terminal",
    )
}

/// The first of these names that says something, safe to show: a program
/// can put anything in its title.
fn shown_name(names: [Option<&str>; 3], otherwise: &str) -> String {
    names
        .into_iter()
        .flatten()
        .find(|t| !t.trim().is_empty())
        .map_or_else(|| otherwise.to_owned(), |t| sanitize(t, MAX_TITLE))
}

/// What the server is called, under the title and in a sentence.
const HOST: (&str, &str) = ("This computer", "this computer");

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
    window: adw::ApplicationWindow,
    title: adw::WindowTitle,
    toasts: adw::ToastOverlay,
    notice: gtk::Label,
    /// Under the notice, while there is a connection to retry.
    retry: gtk::Button,
    tabs: adw::TabView,
    area: Area,
    canvas: Rc<Canvas>,
    client: Rc<Client>,
    notifications: Rc<Notifications>,
    tx: async_channel::Sender<Msg>,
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

#[derive(Default)]
struct State {
    sessions: Arc<[Session]>,
    attached: Option<SessionId>,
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
    /// A divider being dragged.
    drag: Drag,
    /// The viewport last reported, and the size the app's window had then.
    viewport: Option<CellSize>,
    window_size: (i32, i32),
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
        match Self::build(app, &window, options) {
            Ok(win) => app.windows.borrow_mut().push(Rc::downgrade(&win)),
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
        app: &App,
        window: &adw::ApplicationWindow,
        options: &Options,
    ) -> Result<Rc<Self>, String> {
        let dialer = dialer(&options.server)?;
        let settings = app.settings.get();
        let gpu = Rc::new(Gpu::new().map_err(|e| e.to_string())?);
        let interface = desktop::interface_settings();
        let style = adw::StyleManager::default();

        let (tx, rx) = async_channel::unbounded();
        let events = tx.clone();
        let config = EngineConfig {
            // The local socket is fast: a pane's snapshot can bring all
            // the scrollback the terminal keeps.
            snapshot_scrollback: u32::try_from(EngineConfig::default().scrollback_lines)
                .unwrap_or(u32::MAX),
            ..EngineConfig::default()
        };
        let client = Rc::new(Client::start(dialer.clone(), config, move |e| {
            let _ = events.send_blocking(Msg::Core(e));
        }));
        let canvas = Canvas::new(
            Rc::clone(&client),
            HOST.1.to_owned(),
            gpu,
            desktop::font(interface.as_ref(), &settings),
            desktop::theme(settings.theme, style.is_dark()),
        )
        .map_err(|e| e.to_string())?;
        let canvas = Rc::new(canvas);

        let title = adw::WindowTitle::new("Baud", "Connecting…");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let button = |icon: &str, tip: &str, action: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .action_name(action)
                // The keyboard stays with the pane.
                .focus_on_click(false)
                .build()
        };
        header.pack_start(&button("tab-new-symbolic", "New Tab", "win.new-tab"));
        let main_menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .menu_model(&menus::main_menu())
            .primary(true)
            .focus_on_click(false)
            .build();
        header.pack_end(&main_menu);
        header.pack_end(&button(
            "view-dual-symbolic",
            "Split Pane",
            "win.split-right",
        ));

        let tabs = adw::TabView::new();
        // Its own shortcuts are Ctrl and Alt ones, which belong to programs.
        tabs.set_shortcuts(adw::TabViewShortcuts::NONE);
        // Nor the focus: the keyboard stays with the pane, and every tab is
        // reached with the window's shortcuts.
        let bar = adw::TabBar::builder().view(&tabs).can_focus(false).build();
        bar.add_controller(no_tab_dragging());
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
        window.set_content(Some(&toolbar));
        window.set_help_overlay(menus::shortcuts_window().as_ref());

        let win = Rc::new(AppWindow {
            window: window.clone(),
            title,
            toasts,
            notice,
            retry,
            tabs,
            area,
            canvas: Rc::clone(&canvas),
            client: Rc::clone(&client),
            notifications: app.notifications(&options.server, dialer),
            tx,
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

        if let Some(session) = &options.session {
            client.attach(session.clone());
        }

        let w = Rc::downgrade(&win);
        canvas.connect(move |e| {
            if let Some(win) = w.upgrade() {
                win.pane_event(e);
            }
        });
        win.connect_tabs();
        win.add_actions();
        for signal in ["is-active", "suspended"] {
            let w = Rc::downgrade(&win);
            window.connect_notify_local(Some(signal), move |_, _| {
                if let Some(win) = w.upgrade() {
                    win.update_viewing();
                }
            });
        }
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

        let w = Rc::downgrade(&win);
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                let Some(win) = w.upgrade() else { break };
                win.handle(msg);
            }
        });
        // The window owns the controller from here on; closing it drops
        // the client, which sends what was typed and hangs up.
        let keep = RefCell::new(Some((Rc::clone(&win), globals)));
        window.connect_close_request(move |window| {
            if let Some((win, globals)) = keep.take() {
                win.notifications.set_viewing(window.id(), None);
                for (object, id) in globals {
                    object.disconnect(id);
                }
            }
            glib::Propagation::Proceed
        });
        Ok(win)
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
                    self.client.attach(id.clone());
                }
                None => self.create_session(),
            },
            Msg::Created(Ok(id)) => {
                self.state.borrow_mut().choosing = false;
                self.client.attach(id);
            }
            Msg::Listed(Err(e)) | Msg::Created(Err(e)) => {
                self.state.borrow_mut().choosing = false;
                // Lost with the connection: the next one tries again.
                if e != CallError::Disconnected {
                    self.show_attach_error(format!("Can't open a session: {e}"));
                }
            }
            Msg::Selected(window, r) => {
                self.state.borrow_mut().to_window.answer(&window, r.is_ok());
                self.refused(r);
            }
            Msg::Focused(block, r) => {
                self.state.borrow_mut().to_block.answer(&block, r.is_ok());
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
                    self.notifications.retry_now();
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
                {
                    let mut s = self.state.borrow_mut();
                    s.attached = Some(id);
                    s.attach_error = None;
                }
                self.update_session(true);
            }
            Event::Attached(None) => {
                // The session closed: its last program exited, as when a
                // terminal's shell does.
                let was = self.state.borrow_mut().attached.take();
                if was.is_some() {
                    self.close();
                }
            }
            Event::AttachFailed(e) => {
                let wanted = self.state.borrow().wanted.clone();
                let what = wanted.map_or_else(|| "the session".to_owned(), |w| format!("“{w}”"));
                self.show_attach_error(format!("Can't open {what}: {}", e.message));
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
            // Notifications and pairings have clients of their own
            // (`notify`, `hosts`); host keys come with remote servers.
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
            if s.attached.is_some() || s.wanted.is_some() || s.choosing {
                return;
            }
            s.choosing = true;
        }
        let tx = self.tx.clone();
        self.client.call::<SessionList>(NoParams {}, move |r| {
            let ids = r.map(|l| l.sessions.into_iter().map(|s| s.id).collect());
            let _ = tx.send_blocking(Msg::Listed(ids));
        });
    }

    fn create_session(&self) {
        let tx = self.tx.clone();
        self.client
            .call::<SessionCreate>(SessionCreateParams::default(), move |r| {
                let _ = tx.send_blocking(Msg::Created(r.map(|c| c.session)));
            });
    }

    // ---- Tabs and panes ----

    /// Makes the tabs and the panes what the session has. `take_focus` puts
    /// the keyboard in the focused pane wherever it is now; otherwise only
    /// if it is in a pane already, or nowhere.
    fn update_session(self: &Rc<Self>, take_focus: bool) {
        let (session, shown) = {
            let s = self.state.borrow();
            let Some(session) = s.session() else { return };
            (session.clone(), s.window().map(|w| w.id.clone()))
        };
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
            Badge::new(page.status.as_ref()).show(&page.tab, &window_title(w));
        }
        self.state.borrow_mut().pages = pages;
        self.updating.set(false);

        let title = {
            let s = self.state.borrow();
            title(s.session(), s.block())
        };
        self.title.set_title(&title);
        self.window.set_title(Some(&title));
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
            .client
            .with(move |e| shown.iter().map(|w| e.status().window_summary(w)).collect());
        let mut s = self.state.borrow_mut();
        let sessions = Arc::clone(&s.sessions);
        let windows = || sessions.iter().flat_map(|s| &s.windows);
        for (page, status) in s.pages.iter_mut().zip(status) {
            page.status = status;
            if let Some(w) = windows().find(|w| w.id == page.window) {
                Badge::new(page.status.as_ref()).show(&page.tab, &window_title(w));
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
        self.notifications.set_viewing(self.window.id(), block);
    }

    /// Puts the keyboard in the pane that has the window's focus.
    fn focus_pane(&self) {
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
            let window = {
                let s = win.state.borrow();
                s.pages
                    .iter()
                    .find(|p| p.tab == tab)
                    .map(|p| p.window.clone())
            };
            if let Some(window) = window {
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
            if !gone {
                let window = {
                    let s = win.state.borrow();
                    s.pages
                        .iter()
                        .find(|p| &p.tab == tab)
                        .map(|p| p.window.clone())
                };
                if let Some(window) = window {
                    win.close_window(&window);
                }
            }
            glib::Propagation::Stop
        });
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
        let tx = self.tx.clone();
        let params = SelectWindowParams {
            window: window.to_string(),
        };
        self.client.call::<SelectWindow>(params, move |r| {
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
        let tx = self.tx.clone();
        let params = FocusBlockParams {
            block: block.to_string(),
        };
        self.client.call::<FocusBlock>(params, move |r| {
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
            PaneEvent::Menu(view, x, y) => show_menu(&view, x, y),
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
                    // The tab bar is sliding in or out.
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
        let tx = self.tx.clone();
        self.client.call::<ResizeBlock>(params, move |r| {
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
        // fits windows to: not a split, or a tab bar that takes a row.
        let person = std::mem::replace(&mut s.window_size, window_size) != window_size;
        if s.viewport != Some(viewport) {
            s.viewport = Some(viewport);
            self.client.set_viewport(Some(viewport), person);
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
                s.session().cloned(),
                s.window().cloned(),
                s.block().map(|b| b.id.clone()),
            )
        };
        match action {
            Action::About => return self.about(),
            Action::Retry => {
                self.client.retry_now();
                self.notifications.retry_now();
                return;
            }
            _ => {}
        }
        let (Some(session), Some(window), Some(block)) = (session, window, block) else {
            return;
        };
        let along = |by| layout::window_along(&session, &window.id, by);
        match action {
            Action::NewTab => self.call::<NewWindow>(NewWindowParams {
                session: session.id.to_string(),
                label: None,
                command: None,
            }),
            Action::CloseTab => self.close_window(&window.id),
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
            Action::About | Action::Retry => {}
        }
    }

    /// Makes a call whose effect comes as events, and says if it fails.
    fn call<M: Method>(&self, params: M::Params)
    where
        M::Params: Send + 'static,
    {
        let tx = self.tx.clone();
        self.client.call::<M>(params, move |r| {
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
                return close_blocks(&self.client, &self.tx, &blocks);
            }
            _ => {}
        }
        let dialog = adw::AlertDialog::new(
            Some("Close Tab?"),
            Some(&format!(
                "It has {} panes. The programs in them will stop.",
                blocks.len()
            )),
        );
        dialog.add_responses(&[("cancel", "_Cancel"), ("close", "_Close Tab")]);
        dialog.set_response_appearance("close", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("close"));
        dialog.set_close_response("cancel");
        let client = Rc::downgrade(&self.client);
        let tx = self.tx.clone();
        dialog.connect_response(Some("close"), move |_, _| {
            if let Some(client) = client.upgrade() {
                close_blocks(&client, &tx, &blocks);
            }
        });
        dialog.present(Some(&self.window));
    }

    fn about(&self) {
        adw::AboutDialog::builder()
            .application_name("Baud")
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
        self.title.set_subtitle(match state {
            ConnectionState::Connecting => "Connecting…",
            _ => HOST.0,
        });
        let read_only = self.client.with(|e| e.read_only());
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
            let s = self.state.borrow();
            // Panes say it themselves.
            let (text, offline) = match s.connection.as_ref().filter(|_| s.pages.is_empty()) {
                Some(ConnectionState::Reconnecting { .. }) => {
                    (Some(format!("Reconnecting to {}", HOST.1)), false)
                }
                Some(ConnectionState::Offline { reason, .. }) => {
                    let why = sanitize(reason, MAX_REASON);
                    (Some(format!("Can't connect to {}: {why}", HOST.1)), true)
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

/// Keeps tabs where they are. Their order is the server's and no call
/// changes it yet, and a tab can't leave its session. (On X11, one dragged
/// off the bar would be lost as well: libadwaita 1.5 waits for a drop that
/// the window manager took.)
fn no_tab_dragging() -> gtk::GestureDrag {
    let drag = gtk::GestureDrag::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    drag.connect_drag_update(|drag, x, y| {
        let bar = drag.widget();
        if bar.is_some_and(|b| b.drag_check_threshold(0, 0, x as i32, y as i32)) {
            drag.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    drag
}

/// The menu of a pane, at a point in it.
fn show_menu(view: &TerminalView, x: f64, y: f64) {
    let menu = gtk::PopoverMenu::from_model(Some(&menus::pane_menu()));
    menu.set_parent(view);
    menu.set_has_arrow(false);
    menu.set_halign(gtk::Align::Start);
    menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    // Once the chosen item's action has run: it is found through the menu.
    menu.connect_closed(|m| {
        let m = m.clone();
        glib::idle_add_local_once(move || remove_menu(&m));
    });
    // GTK adds the lines between sections when it is next idle, and doesn't
    // make a menu on screen larger for them.
    glib::idle_add_local_full(glib::Priority::LOW, move || {
        // The pane may have closed since.
        if menu.parent().is_some_and(|p| p.is_mapped()) {
            menu.popup();
        } else {
            remove_menu(&menu);
        }
        glib::ControlFlow::Break
    });
}

/// Takes a menu off its pane, unless the pane went first.
fn remove_menu(menu: &gtk::PopoverMenu) {
    if menu.parent().is_some() {
        menu.unparent();
    }
}

/// How to connect to a server on this computer.
fn dialer(server: &str) -> Result<LocalDialer, String> {
    Ok(LocalDialer {
        path: socket_path(server)?,
        client: Software {
            name: CLIENT_NAME.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
    })
}

/// The local server's socket.
fn socket_path(server: &str) -> Result<PathBuf, String> {
    let dir = local::runtime_dir().ok_or(
        "no runtime directory for the server's socket: XDG_RUNTIME_DIR is unset and /run/user/<uid> isn't usable",
    )?;
    Ok(local::socket_path(&dir.path, server))
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_proto::methods::session::CellArea;

    fn args(a: &[&str]) -> Result<Option<Options>, String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn command_line() {
        assert_eq!(
            args(&[]),
            Ok(Some(Options {
                server: "default".into(),
                session: None
            }))
        );
        assert_eq!(
            args(&["--server", "work", "api"]),
            Ok(Some(Options {
                server: "work".into(),
                session: Some("api".into())
            }))
        );
        assert_eq!(
            args(&["--server=work"]).unwrap().unwrap().server,
            "work".to_owned()
        );
        assert_eq!(args(&["--help"]), Ok(None));
        assert!(args(&["--server"]).is_err());
        assert!(args(&["--bogus"]).is_err());
        assert!(args(&["a", "b"]).is_err());
        assert!(args(&["--server", "../x"]).is_err());
    }

    fn block(id: &str, title: Option<&str>) -> Block {
        Block {
            id: id.into(),
            label: None,
            area: CellArea {
                col: 0,
                row: 0,
                cols: 80,
                rows: 24,
            },
            running: true,
            title: title.map(str::to_owned),
            cwd: None,
        }
    }

    fn window(id: &str, blocks: Vec<Block>) -> Window {
        Window {
            id: id.into(),
            label: None,
            size: CellSize { cols: 80, rows: 24 },
            focused: blocks[0].id.clone(),
            blocks,
        }
    }

    /// Tabs `1` (panes `a` and `b`) and `2` (pane `c`), on the first.
    fn state() -> State {
        let session = Session {
            id: "s".into(),
            label: None,
            active_window: "1".into(),
            windows: vec![
                window("1", vec![block("a", None), block("b", None)]),
                window("2", vec![block("c", None)]),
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

    #[test]
    fn titles_are_shown_safely() {
        let mut w = window("1", vec![block("a", Some("vim \u{202e}x"))]);
        assert_eq!(window_title(&w), "vim <U+202E>x");
        assert_eq!(title(None, w.blocks.first()), "vim <U+202E>x");
        w.label = Some("logs".into());
        assert_eq!(window_title(&w), "logs");
        let w = window("1", vec![block("a", Some("  "))]);
        assert_eq!(window_title(&w), "Terminal");
        assert_eq!(title(None, None), "Baud");
    }
}
