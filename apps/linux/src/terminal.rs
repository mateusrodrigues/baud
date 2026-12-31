//! A pane: the terminal of one block, drawn with the shared renderer, and
//! the keyboard, mouse and focus input that goes to its program.
//!
//! The block's terminal lives on the client's thread. Each frame that has
//! something new, the widget copies what a person sees out of it
//! ([`Terminal::styled_screen`]) and draws that, with the text an input
//! method is composing laid over it.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use baud_client_core::BlockId;
use baud_client_core::preedit::Preedit;
use baud_client_core::reading::ScreenText;
use baud_client_core::vt::{
    InputModes, KeyAction, KeyEvent, MouseAction, MouseButton, MouseEvent, SelectBy, StyledScreen,
    Terminal, ViewPoint,
};
use baud_render::View;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene};

use crate::canvas::{Canvas, PaneEvent};
use crate::connection::CALM;
use crate::layout::PADDING;
use crate::reader::{self, Reader};
use crate::{compose, gpu, keys};

/// How long each half of a blinking cursor's blink lasts.
const BLINK: Duration = Duration::from_millis(600);

/// How often the view scrolls while text is selected past its top or
/// bottom edge.
const DRAG_SCROLL: Duration = Duration::from_millis(50);

/// Lines a wheel notch scrolls the scrollback.
const WHEEL_LINES: usize = 3;

/// How much of an old screen the background covers.
const DIMMED: f64 = 0.45;

glib::wrapper! {
    pub struct TerminalView(ObjectSubclass<imp::TerminalView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable, gtk::ConstraintTarget;
}

impl TerminalView {
    /// A pane with nothing in it yet.
    pub fn new(canvas: Rc<Canvas>) -> Self {
        let view: Self = glib::Object::new();
        let im = gtk::IMMulticontext::new();
        *view.imp().inner.borrow_mut() = Some(Inner {
            canvas,
            target: None,
            screen: Some(StyledScreen::default()),
            has_screen: false,
            modes: InputModes::default(),
            block: None,
            fetch: false,
            render: true,
            generation: 0,
            texture: None,
            scroll: 0,
            history: 0,
            blink_on: true,
            pressed: HashSet::new(),
            held: None,
            selecting: false,
            scroll_left: 0.0,
            pointer: (0.0, 0.0),
            im: im.clone(),
            preedit: Preedit::default(),
            im_spot: None,
        });
        view.connect_input(&im);
        view
    }

    /// Shows `block`, or nothing. Watches it, and stops watching the one
    /// before.
    pub fn set_block(&self, block: Option<BlockId>) {
        let focused = self.has_focus();
        if self.block() == block {
            return;
        }
        // What was being composed was for the old one.
        self.reset_im();
        self.with(|i| {
            if let Some(old) = i.block.take() {
                i.canvas.client().unwatch(old);
            }
            if let Some(new) = &block {
                i.canvas.client().watch(new.clone());
                if focused {
                    i.canvas.client().focus(new.clone(), true);
                }
            }
            i.block = block;
            i.has_screen = false;
            i.scroll = 0;
            i.selecting = false;
            i.fetch = true;
            i.render = true;
        });
        self.queue_draw();
        self.read_soon();
    }

    pub fn block(&self) -> Option<BlockId> {
        self.with(|i| i.block.clone())
    }

    /// The block's terminal has something new to draw.
    pub fn changed(&self) {
        self.with(|i| i.fetch = true);
        self.queue_draw();
        self.read_soon();
    }

    /// Tells assistive technology what the pane shows, soon.
    fn read_soon(&self) {
        // One in a tab that isn't shown is read when it is.
        if !self.is_mapped() {
            return;
        }
        let view = self.downgrade();
        self.imp().reader.soon(move || {
            let Some(view) = view.upgrade() else { return };
            if view.with(|i| i.fetch) {
                view.fetch();
            }
            let text = view.with(|i| {
                let screen = i.screen.as_ref().filter(|_| i.has_screen);
                screen.map(ScreenText::new)
            });
            view.imp().reader.update(&view, text);
        });
    }

    /// Copies the selected text to the clipboard. Without any, the
    /// clipboard keeps what it has.
    pub fn copy_clipboard(&self) {
        if let Some(text) = self.selected_text() {
            self.clipboard().set_text(&text);
        }
    }

    fn selected_text(&self) -> Option<String> {
        self.with(|i| {
            let block = i.block.clone()?;
            i.canvas.client().with(move |e| e.selection_text(&block))
        })
        // GLib would cut the text at a NUL; a terminal's cells have none.
        .filter(|t| !t.contains('\0'))
    }

    /// Pastes the clipboard into the pane.
    pub fn paste_clipboard(&self) {
        self.paste_from(&self.clipboard());
    }

    fn paste_from(&self, clipboard: &gdk::Clipboard) {
        let clipboard = clipboard.clone();
        let view = self.downgrade();
        glib::spawn_future_local(async move {
            let Ok(Some(text)) = clipboard.read_text_future().await else {
                return;
            };
            if let Some(view) = view.upgrade() {
                view.with(|i| {
                    if let Some(b) = &i.block {
                        i.canvas.client().paste(b.clone(), text.to_string());
                    }
                });
                view.typed();
            }
        });
    }

    /// Dims the screen, which is old, or brings it back.
    pub fn set_dimmed(&self, dimmed: bool) {
        let imp = self.imp();
        let to = if dimmed { DIMMED } else { 0.0 };
        if imp.dim_to.replace(to) == to {
            return;
        }
        let view = self.downgrade();
        let target = adw::CallbackAnimationTarget::new(move |dim| {
            if let Some(view) = view.upgrade() {
                view.imp().dim.set(dim);
                view.queue_draw();
            }
        });
        // Instant where the desktop turns animations off.
        let fade = adw::TimedAnimation::builder()
            .widget(self)
            .value_from(imp.dim.get())
            .value_to(to)
            .duration(CALM.as_millis() as u32)
            .target(&target)
            .build();
        if let Some(old) = imp.fade.take() {
            old.pause();
        }
        fade.play();
        imp.fade.replace(Some(fade));
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.imp().inner.borrow_mut();
        f(inner
            .as_mut()
            .expect("a TerminalView is made with TerminalView::new"))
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
            let (mut scroll, before) = (i.scroll, i.history);
            let (screen, modes, history) = i.canvas.client().with(move |e| {
                let history = e
                    .pane(&block)
                    .and_then(|p| p.terminal)
                    .map_or(0, Terminal::scrollback_len);
                // Scrolled back, the view stays on what it shows as lines
                // go by below it.
                if scroll > 0 {
                    scroll += history.saturating_sub(before);
                }
                let modes = e.styled_screen(&block, scroll, &mut screen);
                (screen, modes, history)
            });
            i.history = history;
            i.has_screen = modes.is_some();
            i.modes = modes.unwrap_or_default();
            // Scrolling back past the oldest line stops there.
            i.scroll = screen.scroll;
            i.screen = Some(screen);
        });
    }

    fn draw(&self, snapshot: &gtk::Snapshot) {
        if self.with(|i| i.fetch) {
            self.fetch();
        }
        let focused = self.has_focus();
        let (w, h) = (self.width(), self.height());
        let (dx, dy) = self.to_pixels();
        self.with(|i| {
            let (scale, generation) = (i.canvas.scale(), i.canvas.generation());
            if i.render || i.texture.is_none() || i.generation != generation {
                i.render = false;
                i.generation = generation;
                let pad = padding(scale) as i32;
                let empty = StyledScreen::default();
                let screen = match (&i.screen, i.has_screen) {
                    (Some(s), true) => s,
                    _ => &empty,
                };
                let composed = (!i.preedit.is_empty()).then(|| {
                    let mut screen = screen.clone();
                    i.preedit.show_in(&mut screen);
                    screen
                });
                let screen = composed.as_ref().unwrap_or(screen);
                let view = View {
                    screen,
                    target_size: (
                        (f64::from(w) * scale).ceil().max(1.0) as u32,
                        (f64::from(h) * scale).ceil().max(1.0) as u32,
                    ),
                    origin: (pad, pad),
                    focused,
                    cursor_blink_on: i.blink_on,
                    selection: screen.selection,
                };
                if let Some(t) = i.canvas.draw(&mut i.target, &view) {
                    i.texture = Some(t);
                }
            }
            if let Some(t) = &i.texture {
                let rect = graphene::Rect::new(
                    dx as f32,
                    dy as f32,
                    (f64::from(t.width()) / scale) as f32,
                    (f64::from(t.height()) / scale) as f32,
                );
                snapshot.append_texture(t, &rect);
            }
            let dim = self.imp().dim.get();
            if dim > 0.0 {
                let rect = graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
                snapshot.append_color(&i.canvas.background().with_alpha(dim as f32), &rect);
            }
        });
    }

    /// How far the widget's corner is from the nearest of the screen's
    /// pixels: with a fractional scale factor it can lie between two, and
    /// the text would blur.
    fn to_pixels(&self) -> (f64, f64) {
        let Some(native) = self.native() else {
            return (0.0, 0.0);
        };
        let origin = graphene::Point::zero();
        let Some(at) = self.compute_point(&native, &origin) else {
            return (0.0, 0.0);
        };
        // The window's shadow is around it on its surface.
        let shadow = native.surface_transform();
        let scale = self.with(|i| i.canvas.scale());
        let off = |at: f32, shadow: f64| {
            let px = (f64::from(at) + shadow) * scale;
            (px.round() - px) / scale
        };
        (off(at.x(), shadow.0), off(at.y(), shadow.1))
    }

    /// Something was typed: the view goes back to the screen and the cursor
    /// shows.
    fn typed(&self) {
        let (back, redraw) = self.with(|i| {
            let fetch = i.scroll != 0;
            i.scroll = 0;
            i.fetch |= fetch;
            let render = !i.blink_on;
            i.blink_on = true;
            i.render |= render;
            (fetch, fetch || render)
        });
        if redraw {
            self.queue_draw();
        }
        if back {
            // The program may print nothing for it.
            self.read_soon();
        }
    }

    /// Tells the input method where the cursor is, for its list of
    /// candidates to show next to it.
    fn place_im(&self) {
        let moved = self.with(|i| {
            let screen = i.screen.as_ref().filter(|_| i.has_screen)?;
            let cursor = if i.preedit.is_empty() {
                screen.cursor
            } else {
                let mut screen = screen.clone();
                i.preedit.show_in(&mut screen);
                screen.cursor
            };
            if usize::from(cursor.row) >= screen.rows.len() {
                return None;
            }
            let (w, h) = i.canvas.cell();
            let pad = padding(i.canvas.scale()) / i.canvas.scale();
            let spot = gdk::Rectangle::new(
                (pad + f64::from(cursor.col) * w) as i32,
                (pad + f64::from(cursor.row) * h) as i32,
                w.ceil() as i32,
                h.ceil() as i32,
            );
            let moved = i.im_spot.replace(spot) != Some(spot);
            moved.then(|| (i.im.clone(), spot))
        });
        if let Some((im, spot)) = moved {
            im.set_cursor_location(&spot);
        }
    }

    /// The input method is composing other text, or no longer any.
    fn preedit_changed(&self) {
        let im = self.with(|i| i.im.clone());
        let preedit = compose::preedit(&im);
        let composing = !preedit.is_empty();
        if self.with(|i| std::mem::replace(&mut i.preedit, preedit.clone()) == preedit) {
            return;
        }
        self.with(|i| i.render = true);
        if composing {
            self.typed();
        }
        self.queue_draw();
    }

    /// Ends what is being composed: the person went elsewhere. The input
    /// method may commit it.
    pub fn reset_im(&self) {
        let (im, composing) = self.with(|i| (i.im.clone(), !i.preedit.is_empty()));
        if composing {
            im.reset();
            self.with(|i| {
                i.preedit = Preedit::default();
                i.render = true;
            });
            self.queue_draw();
        }
    }

    fn connect_input(&self, im: &gtk::IMMulticontext) {
        // On-screen keyboards show the keys a terminal needs, and nothing
        // corrects what is typed.
        im.set_input_purpose(gtk::InputPurpose::Terminal);
        let view = self.downgrade();
        im.connect_preedit_changed(move |_| {
            if let Some(view) = view.upgrade() {
                view.preedit_changed();
            }
        });
        let view = self.downgrade();
        im.connect_preedit_end(move |_| {
            if let Some(view) = view.upgrade() {
                view.preedit_changed();
            }
        });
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
            view.commit(text);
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
        click.connect_pressed(move |g, clicks, x, y| {
            if let Some(view) = view.upgrade() {
                view.grab_focus();
                view.pressed(g, clicks, x, y);
            }
        });
        let view = self.downgrade();
        click.connect_released(move |g, _, x, y| {
            if let Some(view) = view.upgrade() {
                view.released(g, x, y);
            }
        });
        let view = self.downgrade();
        click.connect_cancel(move |_, _| {
            if let Some(view) = view.upgrade() {
                view.with(|i| (i.held, i.selecting) = (None, false));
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
        // Ctrl+Shift belongs to the app: its shortcuts are the window's
        // actions, which got the key before this did.
        if pressed
            && mods.shift
            && !mods.ctrl
            && !mods.alt
            && !mods.logo
            && matches!(keyval, gdk::Key::Page_Up | gdk::Key::Page_Down)
        {
            let rows = self.with(|i| match &i.screen {
                Some(s) => usize::from(s.size.rows.max(2)) - 1,
                None => 1,
            });
            self.scroll_back(if keyval == gdk::Key::Page_Up {
                rows as isize
            } else {
                -(rows as isize)
            });
            return glib::Propagation::Stop;
        }

        // The input method hears of every key, releases too: some switch
        // modes on a modifier tapped alone.
        let (im, composing) = self.with(|i| (i.im.clone(), !i.preedit.is_empty()));
        let imp = self.imp();
        imp.in_filter.set(true);
        imp.committed.take();
        let handled = im.filter_keypress(&event);
        imp.in_filter.set(false);
        let typed = keys::text(keyval);
        let send = match (handled, imp.committed.take()) {
            // The input method has the key: it composes with it, or gives
            // it back as another event once it knows it has no use for it.
            (true, None) => return glib::Propagation::Stop,
            // The key's own text, as most are without an input method.
            (true, Some(text)) if text == typed && !composing => true,
            // Text that was composed is nobody's key.
            (handled, Some(text)) => {
                self.commit(&text);
                !handled
            }
            (false, None) => true,
        };
        // A release goes where its press went: not to the program if the
        // app or the input method took the press, or it came before the
        // pane had focus.
        if !send || (!pressed && !self.with(|i| i.pressed.remove(&keycode))) {
            return glib::Propagation::Stop;
        }

        let key = keys::key(keycode, keyval);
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
        self.send_key(KeyEvent {
            action,
            key,
            mods,
            consumed: keys::mods(event.consumed_modifiers(), false),
            text: typed,
            unshifted,
            composing: false,
        });
        if pressed && !key.is_modifier() {
            self.typed();
        }
        glib::Propagation::Stop
    }

    /// Types text that no key did.
    fn commit(&self, text: &str) {
        self.send_key(KeyEvent::text(text));
        self.with(|i| {
            // IBus 1.5.29 (Ubuntu 24.04's) doesn't say that what it
            // committed is no longer being composed.
            if i.preedit.text == text {
                i.preedit = Preedit::default();
                i.render = true;
            }
        });
        self.typed();
        self.queue_draw();
    }

    fn send_key(&self, event: KeyEvent) {
        self.with(|i| {
            if let Some(b) = &i.block {
                i.canvas.client().key(b.clone(), event);
            }
        });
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
                // An input method that didn't end what it was composing
                // doesn't go on with it either.
                i.preedit = Preedit::default();
            }
            if let Some(b) = &i.block {
                i.canvas.client().focus(b.clone(), focused);
            }
            i.blink_on = true;
            i.render = true;
        });
        if focused
            && let (Some(block), canvas) = self.with(|i| (i.block.clone(), Rc::clone(&i.canvas)))
        {
            canvas.emit(PaneEvent::Focused(block));
        }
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
            let scale = i.canvas.scale();
            let pad = padding(scale);
            Some((
                block,
                MouseEvent {
                    action,
                    button,
                    mods: keys::mods(state, false),
                    x: (x * scale - pad) as f32,
                    y: (y * scale - pad) as f32,
                    cell: i.canvas.cell_px(),
                },
            ))
        })
    }

    /// A button was pressed for the `clicks`th time in a row.
    fn pressed(&self, gesture: &gtk::GestureClick, clicks: i32, x: f64, y: f64) {
        let Some(button) = mouse_button(gesture.current_button()) else {
            return;
        };
        self.reset_im();
        let state = gesture.current_event_state();
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        // Shift keeps a click from a program that takes the mouse.
        if self.with(|i| i.modes.mouse) && !shift {
            self.with(|i| i.held = Some(button));
            self.report_mouse(MouseAction::Press, Some(button), state, x, y);
            return;
        }
        match button {
            MouseButton::Left => {
                let at = self.view_point(x, y);
                let by = match (clicks - 1) % 3 {
                    0 => SelectBy::Cell,
                    1 => SelectBy::Word,
                    _ => SelectBy::Line,
                };
                self.with(|i| {
                    let Some(block) = i.block.clone() else { return };
                    i.selecting = true;
                    let block_of_cells = state.contains(gdk::ModifierType::CONTROL_MASK);
                    // In a program that takes the mouse, Shift is how to
                    // select at all.
                    if shift && clicks == 1 && !i.modes.mouse {
                        i.canvas
                            .client()
                            .extend_or_select(block, at, block_of_cells);
                    } else {
                        i.canvas.client().select(block, at, by, block_of_cells);
                    }
                });
            }
            MouseButton::Middle if self.settings().is_gtk_enable_primary_paste() => {
                self.paste_from(&self.primary_clipboard());
            }
            MouseButton::Right => {
                let canvas = self.with(|i| Rc::clone(&i.canvas));
                canvas.emit(PaneEvent::Menu(self.clone(), x, y));
            }
            _ => {}
        }
    }

    /// A button was released. It goes where its press went.
    fn released(&self, gesture: &gtk::GestureClick, x: f64, y: f64) {
        let Some(button) = mouse_button(gesture.current_button()) else {
            return;
        };
        if button == MouseButton::Left && self.with(|i| std::mem::take(&mut i.selecting)) {
            // What is selected is what a middle click pastes.
            if let Some(text) = self.selected_text() {
                self.primary_clipboard().set_text(&text);
            }
            return;
        }
        if self.with(|i| i.held.take()).is_some() {
            let state = gesture.current_event_state();
            self.report_mouse(MouseAction::Release, Some(button), state, x, y);
        }
    }

    fn motion(&self, controller: &gtk::EventControllerMotion, x: f64, y: f64) {
        let (mouse, held, selecting) = self.with(|i| {
            i.pointer = (x, y);
            (i.modes.mouse, i.held, i.selecting)
        });
        if selecting {
            self.drag_selection();
        } else if mouse {
            // The terminal's encoder reports only the motions its mode
            // asks for.
            let state = controller.current_event_state();
            self.report_mouse(MouseAction::Motion, held, state, x, y);
        }
    }

    fn report_mouse(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        state: gdk::ModifierType,
        x: f64,
        y: f64,
    ) {
        if let Some((block, ev)) = self.mouse_event(action, button, state, x, y) {
            self.with(|i| i.canvas.client().mouse(block, ev));
        }
    }

    /// The cell the pointer is on at (`x`, `y`) in the widget, for
    /// selecting.
    fn view_point(&self, x: f64, y: f64) -> ViewPoint {
        self.with(|i| {
            let (w, h) = i.canvas.cell_px();
            let cell = (f64::from(w), f64::from(h));
            let scale = i.canvas.scale();
            let pad = padding(scale);
            let at = (x * scale - pad, y * scale - pad);
            ViewPoint {
                scroll: i.scroll,
                ..point_at(at, cell)
            }
        })
    }

    /// Moves the end of the selection to the pointer, and scrolls while it
    /// is held past the top or bottom.
    fn drag_selection(&self) {
        let (x, y) = self.with(|i| i.pointer);
        let to = self.view_point(x, y);
        self.with(|i| {
            if let Some(b) = &i.block {
                i.canvas.client().extend_selection(b.clone(), to);
            }
        });
        let imp = self.imp();
        if past_edge(y, f64::from(self.height())) == 0 || imp.drag_scroll.borrow().is_some() {
            return;
        }
        let view = self.downgrade();
        let source = glib::timeout_add_local(DRAG_SCROLL, move || {
            let Some(view) = view.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let ((_, y), selecting, (_, cell)) =
                view.with(|i| (i.pointer, i.selecting, i.canvas.cell()));
            let past = past_edge(y, f64::from(view.height()));
            if !selecting || past == 0 {
                view.imp().drag_scroll.take();
                return glib::ControlFlow::Break;
            }
            // Faster the further out it is.
            let lines = (past.unsigned_abs() as f64 / cell).ceil().min(10.0) as isize;
            view.scroll_back(if past < 0 { lines } else { -lines });
            view.drag_selection();
            glib::ControlFlow::Continue
        });
        imp.drag_scroll.replace(Some(source));
    }

    fn wheel(&self, controller: &gtk::EventControllerScroll, dy: f64) {
        // Touchpads scroll in pixels, wheels in notches.
        let smooth = controller.unit() == gdk::ScrollUnit::Surface;
        let steps = self.with(|i| {
            let (_, cell) = i.canvas.cell();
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
                    self.with(|i| i.canvas.client().mouse(block, ev));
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
        self.read_soon();
    }
}

/// The space around the text, in device pixels.
fn padding(scale: f64) -> f64 {
    (f64::from(PADDING) * scale).round()
}

fn mouse_button(button: u32) -> Option<MouseButton> {
    Some(match button {
        1 => MouseButton::Left,
        2 => MouseButton::Middle,
        3 => MouseButton::Right,
        8 => MouseButton::Back,
        9 => MouseButton::Forward,
        _ => return None,
    })
}

/// The cell `(x, y)` is in, both in pixels from the first cell of a grid of
/// `cell`-sized ones. Outside the grid it is the nearest: the terminal knows
/// where the grid ends.
fn point_at((x, y): (f64, f64), cell: (f64, f64)) -> ViewPoint {
    let col = (x / cell.0).max(0.0);
    ViewPoint {
        // Casts saturate.
        col: col as u16,
        row: (y / cell.1).max(0.0) as u16,
        right: col.fract() >= 0.5 || col >= f64::from(u16::MAX),
        scroll: 0,
    }
}

/// How far `y` is above (negative) or below a view `height` tall, in whole
/// pixels away from zero.
fn past_edge(y: f64, height: f64) -> i32 {
    if y < 0.0 {
        y.floor() as i32
    } else if y > height {
        (y - height).ceil() as i32
    } else {
        0
    }
}

/// Whether Num Lock is on, as the keyboard that sent `event` says.
fn num_lock(event: &gdk::KeyEvent) -> bool {
    event.device().is_some_and(|d| d.is_num_locked())
}

/// A pane's state on the main thread.
pub struct Inner {
    canvas: Rc<Canvas>,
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
    /// The canvas's when `texture` was drawn.
    generation: u64,
    texture: Option<gdk::MemoryTexture>,
    /// Lines the view is scrolled back.
    scroll: usize,
    /// Lines of scrollback there were when `screen` was copied.
    history: usize,
    blink_on: bool,
    /// Keys held down, to tell a repeat from a press.
    pressed: HashSet<u32>,
    /// The mouse button held down whose press the program got.
    held: Option<MouseButton>,
    /// The left button is held down to select text.
    selecting: bool,
    /// Smooth scrolling not yet a whole step.
    scroll_left: f64,
    /// Where the pointer is over the widget, in logical pixels.
    pointer: (f64, f64),
    im: gtk::IMMulticontext,
    /// What the input method is composing.
    preedit: Preedit,
    /// Where it was last told the cursor is, in the widget.
    im_spot: Option<gdk::Rectangle>,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct TerminalView {
        pub inner: RefCell<Option<Inner>>,
        pub blink: RefCell<Option<glib::SourceId>>,
        /// Scrolls while text is selected past an edge.
        pub drag_scroll: RefCell<Option<glib::SourceId>>,
        /// A key press is being filtered through the input method.
        pub in_filter: Cell<bool>,
        /// What the input method committed while it was.
        pub committed: RefCell<Option<String>>,
        pub reader: Reader,
        /// How dim the screen is, on its way to `dim_to`.
        pub dim: Cell<f64>,
        pub dim_to: Cell<f64>,
        pub fade: RefCell<Option<adw::TimedAnimation>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TerminalView {
        const NAME: &'static str = "BaudTerminalView";
        type Type = super::TerminalView;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::AccessibleText,);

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
            obj.update_property(&[gtk::accessible::Property::MultiLine(true)]);
        }

        fn dispose(&self) {
            for source in [self.blink.take(), self.drag_scroll.take()]
                .into_iter()
                .flatten()
            {
                source.remove();
            }
            self.reader.stop();
            if let Some(inner) = self.inner.borrow_mut().as_mut()
                && let Some(b) = inner.block.take()
            {
                inner.canvas.client().unwatch(b);
            }
            // A menu may still be up.
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for TerminalView {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().with(|i| i.render = true);
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            obj.draw(snapshot);
            obj.place_im();
        }

        fn realize(&self) {
            self.parent_realize();
            let obj = self.obj();
            obj.with(|i| i.im.clone()).set_client_widget(Some(&*obj));
        }

        fn unrealize(&self) {
            let im = self.obj().with(|i| i.im.clone());
            im.set_client_widget(gtk::Widget::NONE);
            self.parent_unrealize();
        }

        fn map(&self) {
            self.parent_map();
            self.obj().read_soon();
        }
    }

    impl AccessibleTextImpl for TerminalView {
        fn contents(&self, start: u32, end: u32) -> Option<glib::Bytes> {
            Some(self.reader.contents(start, end))
        }

        fn contents_at(
            &self,
            offset: u32,
            granularity: gtk::AccessibleTextGranularity,
        ) -> Option<(u32, u32, glib::Bytes)> {
            Some(self.reader.contents_at(offset, granularity))
        }

        fn caret_position(&self) -> u32 {
            self.reader.caret()
        }

        fn selection(&self) -> Vec<gtk::AccessibleTextRange> {
            self.reader.selection()
        }

        fn attributes(
            &self,
            offset: u32,
        ) -> Vec<(gtk::AccessibleTextRange, glib::GString, glib::GString)> {
            let canvas = self.obj().with(|i| Rc::clone(&i.canvas));
            canvas.with_theme(|theme| self.reader.attributes(offset, theme))
        }

        fn default_attributes(&self) -> Vec<(glib::GString, glib::GString)> {
            let canvas = self.obj().with(|i| Rc::clone(&i.canvas));
            let family = canvas.family();
            canvas.with_theme(|theme| reader::default_attributes(&family, theme))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_is_on_a_half_of_a_cell() {
        let at = |x, y| {
            let p = point_at((x, y), (10.0, 20.0));
            (p.col, p.row, p.right)
        };
        assert_eq!(at(0.0, 0.0), (0, 0, false));
        assert_eq!(at(4.9, 19.9), (0, 0, false));
        assert_eq!(at(5.0, 20.0), (0, 1, true));
        assert_eq!(at(31.0, 45.0), (3, 2, false));
        // Left of and above the grid is its edge.
        assert_eq!(at(-7.0, -30.0), (0, 0, false));
        assert_eq!(at(1e9, 1e9), (u16::MAX, u16::MAX, true));
    }

    #[test]
    fn dragging_past_an_edge_scrolls() {
        assert_eq!(past_edge(0.0, 100.0), 0);
        assert_eq!(past_edge(100.0, 100.0), 0);
        assert_eq!(past_edge(-0.5, 100.0), -1);
        assert_eq!(past_edge(112.2, 100.0), 13);
    }
}
