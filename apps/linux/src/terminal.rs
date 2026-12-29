//! A pane: the terminal of one block, drawn with the shared renderer, and
//! the keyboard, mouse and focus input that goes to its program.
//!
//! The block's terminal lives on the client's thread. Each frame that has
//! something new, the widget copies what a person sees out of it
//! ([`Terminal::styled_screen`]) and draws that.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use baud_client_core::BlockId;
use baud_client_core::client::Client;
use baud_client_core::vt::{
    InputModes, KeyAction, KeyEvent, MouseAction, MouseButton, MouseEvent, StyledScreen,
};
use baud_proto::methods::session::CellSize;
use baud_render::{FontConfig, Renderer, Theme, View};
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene};

use crate::gpu::{self, Gpu};
use crate::keys;

/// Space around the grid, in logical pixels.
const PADDING: f64 = 4.0;

/// How long each half of a blinking cursor's blink lasts.
const BLINK: Duration = Duration::from_millis(600);

/// Lines a wheel notch scrolls the scrollback.
const WHEEL_LINES: usize = 3;

/// The size a pane asks for before it knows better, in cells.
const NATURAL: (u32, u32) = (80, 24);

glib::wrapper! {
    pub struct TerminalView(ObjectSubclass<imp::TerminalView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl TerminalView {
    /// A pane drawn on `gpu`, sending input through `client`. Fails if the
    /// renderer finds no font.
    pub fn new(
        client: Rc<Client>,
        gpu: Rc<Gpu>,
        font: FontConfig,
        theme: Theme,
    ) -> Result<Self, baud_render::Error> {
        let renderer = Renderer::new(&gpu.device, gpu::FORMAT, font.clone(), theme)?;
        let view: Self = glib::Object::new();
        let im = gtk::IMMulticontext::new();
        *view.imp().inner.borrow_mut() = Some(Inner {
            client,
            gpu,
            renderer,
            font,
            scale: 1.0,
            target: None,
            screen: Some(StyledScreen::default()),
            has_screen: false,
            modes: InputModes::default(),
            block: None,
            fetch: false,
            render: true,
            texture: None,
            scroll: 0,
            blink_on: true,
            grid: None,
            pressed: HashSet::new(),
            held: None,
            scroll_left: 0.0,
            pointer: (0.0, 0.0),
            im: im.clone(),
            error: None,
        });
        view.connect_input(&im);
        Ok(view)
    }

    /// Shows `block`, or nothing. Watches it, and stops watching the one
    /// before.
    pub fn set_block(&self, block: Option<BlockId>) {
        let focused = self.has_focus();
        self.with(|i| {
            if i.block == block {
                return;
            }
            if let Some(old) = i.block.take() {
                i.client.unwatch(old);
            }
            if let Some(new) = &block {
                i.client.watch(new.clone());
                if focused {
                    i.client.focus(new.clone(), true);
                }
            }
            i.block = block;
            i.has_screen = false;
            i.scroll = 0;
            i.fetch = true;
            i.render = true;
        });
        self.queue_draw();
    }

    pub fn block(&self) -> Option<BlockId> {
        self.with(|i| i.block.clone())
    }

    /// The block's terminal has something new to draw.
    pub fn changed(&self) {
        self.with(|i| i.fetch = true);
        self.queue_draw();
    }

    pub fn set_theme(&self, theme: Theme) {
        self.with(|i| {
            i.renderer.set_theme(theme);
            i.render = true;
        });
        self.queue_draw();
    }

    /// Switches fonts (at a scale factor of 1; the widget's own is applied).
    pub fn set_font(&self, font: FontConfig) {
        let changed = self.with(|i| {
            i.font = font;
            let config = FontConfig {
                scale: i.scale as f32,
                ..i.font.clone()
            };
            let r = i.renderer.set_font(config).map_err(|e| e.to_string());
            i.render = true;
            i.note(r)
        });
        self.error_changed(changed);
        self.update_grid();
        self.queue_resize();
        self.queue_draw();
    }

    /// Pastes the clipboard into the pane.
    pub fn paste_clipboard(&self) {
        let clipboard = self.clipboard();
        let view = self.downgrade();
        glib::spawn_future_local(async move {
            let Ok(Some(text)) = clipboard.read_text_future().await else {
                return;
            };
            if let Some(view) = view.upgrade() {
                view.with(|i| {
                    if let Some(b) = &i.block {
                        i.client.paste(b.clone(), text.to_string());
                    }
                });
                view.typed();
            }
        });
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.imp().inner.borrow_mut();
        f(inner
            .as_mut()
            .expect("a TerminalView is made with TerminalView::new"))
    }

    /// The scale factor of the screen the widget is on: fractional where
    /// the compositor scales so.
    fn surface_scale(&self) -> f64 {
        self.native()
            .and_then(|n| n.surface())
            .map(|s| s.scale())
            .filter(|s| *s > 0.0)
            .unwrap_or_else(|| f64::from(self.scale_factor().max(1)))
    }

    /// Follows a change of scale factor: glyphs are rasterized for it.
    fn update_scale(&self) {
        let scale = self.surface_scale();
        let changed = self.with(|i| {
            if (i.scale - scale).abs() < f64::EPSILON {
                return None;
            }
            i.scale = scale;
            let config = FontConfig {
                scale: scale as f32,
                ..i.font.clone()
            };
            let r = i.renderer.set_font(config).map_err(|e| e.to_string());
            i.render = true;
            Some(i.note(r))
        });
        if let Some(error_changed) = changed {
            self.error_changed(error_changed);
            self.update_grid();
        }
    }

    /// Tells the server how many cells the pane has room for, when that
    /// changed.
    fn update_grid(&self) {
        let (w, h) = (self.width(), self.height());
        if w <= 0 || h <= 0 {
            return;
        }
        self.with(|i| {
            let pad = 2.0 * (PADDING * i.scale).round();
            let px = |logical: i32| ((f64::from(logical) * i.scale) - pad).max(1.0) as u32;
            let size = i.renderer.grid_size(px(w), px(h));
            let grid = CellSize {
                cols: size.cols,
                rows: size.rows,
            };
            if i.grid != Some(grid) {
                i.grid = Some(grid);
                // The person sized the window: this is the client the
                // server fits windows to.
                i.client.set_viewport(Some(grid), true);
            }
            i.render = true;
        });
    }

    /// Copies what a person sees out of the block's terminal.
    fn fetch(&self) {
        self.with(|i| {
            i.fetch = false;
            i.render = true;
            let Some(block) = i.block.clone() else {
                i.has_screen = false;
                return;
            };
            let mut screen = i.screen.take().unwrap_or_default();
            let scroll = i.scroll;
            let (screen, modes) = i.client.with(move |e| {
                let modes = e.styled_screen(&block, scroll, &mut screen);
                (screen, modes)
            });
            i.has_screen = modes.is_some();
            i.modes = modes.unwrap_or_default();
            // Scrolling back past the oldest line stops there.
            i.scroll = screen.scroll;
            i.screen = Some(screen);
        });
    }

    fn draw(&self, snapshot: &gtk::Snapshot) {
        self.update_scale();
        if self.with(|i| i.fetch) {
            self.fetch();
        }
        let focused = self.has_focus();
        let (w, h) = (self.width(), self.height());
        let mut error_changed = false;
        self.with(|i| {
            if i.render || i.texture.is_none() {
                i.render = false;
                let pad = (PADDING * i.scale).round() as i32;
                let empty = StyledScreen::default();
                let screen = match (&i.screen, i.has_screen) {
                    (Some(s), true) => s,
                    _ => &empty,
                };
                let view = View {
                    screen,
                    target_size: (
                        (f64::from(w) * i.scale).ceil().max(1.0) as u32,
                        (f64::from(h) * i.scale).ceil().max(1.0) as u32,
                    ),
                    origin: (pad, pad),
                    focused,
                    cursor_blink_on: i.blink_on,
                    selection: None,
                };
                let r = gpu::Target::draw(&mut i.target, &i.gpu, &mut i.renderer, &view)
                    .map(|t| i.texture = Some(t));
                error_changed = i.note(r);
            }
            if let Some(t) = &i.texture {
                let rect = graphene::Rect::new(
                    0.0,
                    0.0,
                    (f64::from(t.width()) / i.scale) as f32,
                    (f64::from(t.height()) / i.scale) as f32,
                );
                snapshot.append_texture(t, &rect);
            }
        });
        self.error_changed(error_changed);
    }

    /// Calls `f` (on the main loop, not during drawing) whenever the
    /// pane's drawing failure starts, changes or ends: see [`error`].
    ///
    /// [`error`]: Self::error
    pub fn connect_error_changed(&self, f: impl Fn(&Self) + 'static) {
        self.imp().on_error.replace(Some(Box::new(f)));
    }

    fn error_changed(&self, changed: bool) {
        if !changed {
            return;
        }
        let view = self.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(view) = view.upgrade()
                && let Some(f) = view.imp().on_error.borrow().as_ref()
            {
                f(&view);
            }
        });
    }

    /// Something was typed: the view goes back to the screen and the cursor
    /// shows.
    fn typed(&self) {
        let redraw = self.with(|i| {
            let fetch = i.scroll != 0;
            i.scroll = 0;
            i.fetch |= fetch;
            let render = !i.blink_on;
            i.blink_on = true;
            i.render |= render;
            fetch || render
        });
        if redraw {
            self.queue_draw();
        }
    }

    fn connect_input(&self, im: &gtk::IMMulticontext) {
        im.set_client_widget(Some(self));
        // A commit during a key press belongs to that key; any other (an
        // input method that answers later, an on-screen keyboard) is text
        // on its own.
        let view = self.downgrade();
        im.connect_commit(move |_, text| {
            let Some(view) = view.upgrade() else { return };
            let imp = view.imp();
            if imp.in_filter.get() {
                imp.committed
                    .borrow_mut()
                    .get_or_insert_default()
                    .push_str(text);
                return;
            }
            view.with(|i| {
                if let Some(b) = &i.block {
                    i.client.key(b.clone(), KeyEvent::text(text));
                }
            });
            view.typed();
        });

        let keys = gtk::EventControllerKey::new();
        let view = self.downgrade();
        keys.connect_key_pressed(move |c, keyval, keycode, state| {
            let Some(view) = view.upgrade() else {
                return glib::Propagation::Proceed;
            };
            view.key(c, keyval, keycode, state, true)
        });
        let view = self.downgrade();
        keys.connect_key_released(move |c, keyval, keycode, state| {
            if let Some(view) = view.upgrade() {
                view.key(c, keyval, keycode, state, false);
            }
        });
        self.add_controller(keys);

        let focus = gtk::EventControllerFocus::new();
        let view = self.downgrade();
        focus.connect_enter(move |_| {
            if let Some(view) = view.upgrade() {
                view.focus_changed(true);
            }
        });
        let view = self.downgrade();
        focus.connect_leave(move |_| {
            if let Some(view) = view.upgrade() {
                view.focus_changed(false);
            }
        });
        self.add_controller(focus);

        let click = gtk::GestureClick::new();
        click.set_button(0);
        let view = self.downgrade();
        click.connect_pressed(move |g, _, x, y| {
            if let Some(view) = view.upgrade() {
                view.grab_focus();
                view.button(g, x, y, MouseAction::Press);
            }
        });
        let view = self.downgrade();
        click.connect_released(move |g, _, x, y| {
            if let Some(view) = view.upgrade() {
                view.button(g, x, y, MouseAction::Release);
            }
        });
        self.add_controller(click);

        let motion = gtk::EventControllerMotion::new();
        let view = self.downgrade();
        motion.connect_enter(move |_, x, y| {
            if let Some(view) = view.upgrade() {
                view.with(|i| i.pointer = (x, y));
            }
        });
        let view = self.downgrade();
        motion.connect_motion(move |c, x, y| {
            if let Some(view) = view.upgrade() {
                view.motion(c, x, y);
            }
        });
        self.add_controller(motion);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let view = self.downgrade();
        scroll.connect_scroll(move |c, _, dy| {
            let Some(view) = view.upgrade() else {
                return glib::Propagation::Proceed;
            };
            view.wheel(c, dy);
            glib::Propagation::Stop
        });
        self.add_controller(scroll);
    }

    fn key(
        &self,
        controller: &gtk::EventControllerKey,
        keyval: gdk::Key,
        keycode: u32,
        state: gdk::ModifierType,
        pressed: bool,
    ) -> glib::Propagation {
        let Some(event) = controller
            .current_event()
            .and_then(|e| e.downcast::<gdk::KeyEvent>().ok())
        else {
            return glib::Propagation::Proceed;
        };
        let mods = keys::mods(state, num_lock(&event));
        // A release goes where its press went: not to the program if the
        // app took the press, or it came before the pane had focus.
        if !pressed && !self.with(|i| i.pressed.remove(&keycode)) {
            return glib::Propagation::Stop;
        }
        // The app's own shortcuts, as GNOME's terminals have them.
        if pressed && mods.ctrl && mods.shift && !mods.alt && !mods.logo {
            match keyval.to_lower() {
                gdk::Key::v => {
                    self.paste_clipboard();
                    return glib::Propagation::Stop;
                }
                // Copying needs a selection, which comes later. Taken here
                // so that habit doesn't send Ctrl+C to the program.
                gdk::Key::c => return glib::Propagation::Stop,
                _ => {}
            }
        }
        if pressed
            && mods.shift
            && !mods.ctrl
            && !mods.alt
            && !mods.logo
            && matches!(keyval, gdk::Key::Page_Up | gdk::Key::Page_Down)
        {
            let rows = self.with(|i| i.grid.map_or(1, |g| usize::from(g.rows.max(2)) - 1));
            self.scroll_back(if keyval == gdk::Key::Page_Up {
                rows as isize
            } else {
                -(rows as isize)
            });
            return glib::Propagation::Stop;
        }

        let im = self.with(|i| i.im.clone());
        let imp = self.imp();
        imp.in_filter.set(true);
        imp.committed.take();
        let handled = im.filter_keypress(&event);
        imp.in_filter.set(false);
        let committed = imp.committed.take();

        let mut key = keys::physical_key(keycode);
        key = keys::keypad_navigation(key, keyval);
        let action = self.with(|i| {
            if !pressed {
                KeyAction::Release
            } else if i.pressed.insert(keycode) {
                KeyAction::Press
            } else {
                KeyAction::Repeat
            }
        });
        let display = self.display();
        let unshifted = display
            .translate_key(keycode, gdk::ModifierType::empty(), event.layout() as i32)
            .and_then(|(k, ..)| k.to_unicode())
            .filter(|c| !c.is_control());
        let mut ev = KeyEvent {
            action,
            key,
            mods,
            consumed: keys::mods(event.consumed_modifiers(), false),
            text: keys::text(keyval),
            unshifted,
            composing: false,
        };
        if handled {
            match committed {
                Some(text) => ev.text = text,
                // Part of a composition: the input method commits the text
                // when it's done.
                None => ev.composing = true,
            }
        }
        self.with(|i| {
            if let Some(b) = &i.block {
                i.client.key(b.clone(), ev);
            }
        });
        if pressed && !keys::is_modifier(key) {
            self.typed();
        }
        glib::Propagation::Stop
    }

    fn focus_changed(&self, focused: bool) {
        // Outside the borrow: an input method may commit what it was
        // composing as it loses focus.
        let im = self.with(|i| i.im.clone());
        if focused {
            im.focus_in();
        } else {
            im.focus_out();
        }
        self.with(|i| {
            if !focused {
                i.pressed.clear();
            }
            if let Some(b) = &i.block {
                i.client.focus(b.clone(), focused);
            }
            i.blink_on = true;
            i.render = true;
        });
        let imp = self.imp();
        if let Some(source) = imp.blink.take() {
            source.remove();
        }
        if focused {
            let view = self.downgrade();
            let source = glib::timeout_add_local(BLINK, move || {
                let Some(view) = view.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let blinks = view.with(|i| {
                    let blinking =
                        i.has_screen && i.screen.as_ref().is_some_and(|s| s.cursor.blinking);
                    if blinking {
                        i.blink_on = !i.blink_on;
                        i.render = true;
                    }
                    blinking
                });
                if blinks {
                    view.queue_draw();
                }
                glib::ControlFlow::Continue
            });
            imp.blink.replace(Some(source));
        }
        self.queue_draw();
    }

    /// A mouse event at (`x`, `y`) in the widget, in the terms the
    /// terminal's encoder takes: device pixels from the first cell.
    fn mouse_event(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        state: gdk::ModifierType,
        x: f64,
        y: f64,
    ) -> Option<(BlockId, MouseEvent)> {
        self.with(|i| {
            let block = i.block.clone()?;
            let m = i.renderer.metrics();
            let pad = (PADDING * i.scale).round();
            Some((
                block,
                MouseEvent {
                    action,
                    button,
                    mods: keys::mods(state, false),
                    x: (x * i.scale - pad) as f32,
                    y: (y * i.scale - pad) as f32,
                    cell: (m.width.max(1), m.height.max(1)),
                },
            ))
        })
    }

    fn button(&self, gesture: &gtk::GestureClick, x: f64, y: f64, action: MouseAction) {
        let button = match gesture.current_button() {
            1 => MouseButton::Left,
            2 => MouseButton::Middle,
            3 => MouseButton::Right,
            8 => MouseButton::Back,
            9 => MouseButton::Forward,
            _ => return,
        };
        self.with(|i| {
            i.held = match action {
                MouseAction::Press => Some(button),
                _ => None,
            }
        });
        // Without mouse reporting a click is the app's: selection comes
        // later.
        if !self.with(|i| i.modes.mouse) {
            return;
        }
        if let Some((block, ev)) =
            self.mouse_event(action, Some(button), gesture.current_event_state(), x, y)
        {
            self.with(|i| i.client.mouse(block, ev));
        }
    }

    fn motion(&self, controller: &gtk::EventControllerMotion, x: f64, y: f64) {
        let (mouse, held) = self.with(|i| {
            i.pointer = (x, y);
            (i.modes.mouse, i.held)
        });
        if !mouse {
            return;
        }
        // The terminal's encoder reports only the motions its mode asks
        // for.
        if let Some((block, ev)) = self.mouse_event(
            MouseAction::Motion,
            held,
            controller.current_event_state(),
            x,
            y,
        ) {
            self.with(|i| i.client.mouse(block, ev));
        }
    }

    fn wheel(&self, controller: &gtk::EventControllerScroll, dy: f64) {
        // Touchpads scroll in pixels, wheels in notches.
        let smooth = controller.unit() == gdk::ScrollUnit::Surface;
        let steps = self.with(|i| {
            let cell = f64::from(i.renderer.metrics().height.max(1)) / i.scale;
            i.scroll_left += if smooth { dy / cell } else { dy };
            let steps = i.scroll_left.trunc();
            i.scroll_left -= steps;
            steps as i32
        });
        if steps == 0 {
            return;
        }
        let (mouse, alternate) = self.with(|i| (i.modes.mouse, i.modes.alternate_scroll));
        if mouse || alternate {
            let button = if steps < 0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            // The event's position is the surface's: the pointer's over
            // this widget is the one the motion controller saw last.
            let (x, y) = self.with(|i| i.pointer);
            let state = controller.current_event_state();
            for _ in 0..steps.unsigned_abs() {
                if let Some((block, ev)) =
                    self.mouse_event(MouseAction::Press, Some(button), state, x, y)
                {
                    self.with(|i| i.client.mouse(block, ev));
                }
            }
            return;
        }
        let lines = if smooth { 1 } else { WHEEL_LINES } as isize;
        self.scroll_back(-(steps as isize) * lines);
    }

    /// Scrolls the view `lines` further back (negative: forward).
    fn scroll_back(&self, lines: isize) {
        self.with(|i| {
            i.scroll = i.scroll.saturating_add_signed(lines);
            i.fetch = true;
        });
        self.queue_draw();
    }

    fn natural_size(&self, orientation: gtk::Orientation) -> (i32, i32) {
        self.with(|i| {
            let m = i.renderer.metrics();
            let pad = 2.0 * PADDING;
            let (cells, cell) = match orientation {
                gtk::Orientation::Horizontal => (NATURAL.0, m.width),
                _ => (NATURAL.1, m.height),
            };
            let cell = f64::from(cell) / i.scale;
            (
                (cell + pad).ceil() as i32,
                (cell * f64::from(cells) + pad).ceil() as i32,
            )
        })
    }
}

/// Whether Num Lock is on, as the keyboard that sent `event` says.
fn num_lock(event: &gdk::KeyEvent) -> bool {
    event.device().is_some_and(|d| d.is_num_locked())
}

impl Inner {
    /// Keeps the outcome of drawing or of a font change: the error, or
    /// none once one succeeds. Returns whether that changed.
    fn note(&mut self, r: Result<(), String>) -> bool {
        let error = r.err();
        let changed = self.error != error;
        self.error = error;
        changed
    }
}

/// A pane's state on the main thread.
pub struct Inner {
    client: Rc<Client>,
    gpu: Rc<Gpu>,
    renderer: Renderer,
    /// The font, at a scale factor of 1.
    font: FontConfig,
    scale: f64,
    target: Option<gpu::Target>,
    /// What a person sees. Lent to the client's thread while it is filled.
    screen: Option<StyledScreen>,
    /// The block has a terminal, and `screen` shows it.
    has_screen: bool,
    modes: InputModes,
    block: Option<BlockId>,
    /// The terminal changed since `screen` was copied.
    fetch: bool,
    /// `texture` is out of date.
    render: bool,
    texture: Option<gdk::MemoryTexture>,
    /// Lines the view is scrolled back.
    scroll: usize,
    blink_on: bool,
    /// The size last reported to the server.
    grid: Option<CellSize>,
    /// Keys held down, to tell a repeat from a press.
    pressed: HashSet<u32>,
    /// The mouse button held down, for motion reports.
    held: Option<MouseButton>,
    /// Smooth scrolling not yet a whole step.
    scroll_left: f64,
    /// Where the pointer is over the widget, in logical pixels.
    pointer: (f64, f64),
    im: gtk::IMMulticontext,
    /// The last drawing failure, for the app to show.
    error: Option<String>,
}

mod imp {
    use super::*;

    pub type ErrorHandler = Box<dyn Fn(&super::TerminalView)>;

    #[derive(Default)]
    pub struct TerminalView {
        pub inner: RefCell<Option<Inner>>,
        pub blink: RefCell<Option<glib::SourceId>>,
        /// A key press is being filtered through the input method.
        pub in_filter: Cell<bool>,
        /// What the input method committed while it was.
        pub committed: RefCell<Option<String>>,
        /// Told when the drawing failure changes.
        pub on_error: RefCell<Option<ErrorHandler>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TerminalView {
        const NAME: &'static str = "BaudTerminalView";
        type Type = super::TerminalView;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("baud-terminal");
            klass.set_accessible_role(gtk::AccessibleRole::Terminal);
        }
    }

    impl ObjectImpl for TerminalView {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_focusable(true);
            obj.set_focus_on_click(true);
            obj.set_hexpand(true);
            obj.set_vexpand(true);
            obj.set_overflow(gtk::Overflow::Hidden);
            obj.set_cursor_from_name(Some("text"));
        }

        fn dispose(&self) {
            if let Some(source) = self.blink.take() {
                source.remove();
            }
            if let Some(inner) = self.inner.borrow_mut().as_mut()
                && let Some(b) = inner.block.take()
            {
                inner.client.unwatch(b);
            }
        }
    }

    impl WidgetImpl for TerminalView {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let (min, natural) = self.obj().natural_size(orientation);
            (min, natural, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            let obj = self.obj();
            obj.update_scale();
            obj.update_grid();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.obj().draw(snapshot);
        }

        fn realize(&self) {
            self.parent_realize();
            self.obj().update_scale();
        }
    }
}

impl TerminalView {
    /// The last drawing failure, if any.
    pub fn error(&self) -> Option<String> {
        self.with(|i| i.error.clone())
    }
}
