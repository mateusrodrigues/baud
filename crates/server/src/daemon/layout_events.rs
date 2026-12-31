//! Events for how sessions look: each window's layout and focused block,
//! each session's active window and the order of its windows, and labels.
//!
//! Many operations change these, some of them as a side effect: closing a
//! block moves its window's focus and gives its area to its sibling, and
//! closing the active window makes another one active. So no operation
//! publishes them itself. [`Published`] remembers what subscribers were last
//! told, and after every change [`Published::update`] compares the model
//! with it and returns an event for each difference.
//!
//! A new object has nothing published yet, so it gets events for its first
//! layout, focus, active window and label (if it has one) too: a client that
//! read `session.list` once can follow the events from there without a
//! special case for new objects. A closed one is just forgotten; it has its
//! own events ([`Event::closed`]).

use std::collections::HashMap;

use crate::events::Event;
use crate::model::{BlockId, CellRect, Label, Model, ObjectId, SessionId, Size, Window, WindowId};

/// What subscribers were last told about every session, window and block.
#[derive(Default)]
pub(super) struct Published {
    active: HashMap<SessionId, WindowId>,
    /// Each session's windows, in tab order.
    order: HashMap<SessionId, Vec<WindowId>>,
    windows: HashMap<WindowId, WindowView>,
    /// Labels of the objects that have one.
    labels: HashMap<ObjectId, Label>,
}

struct WindowView {
    layout: LayoutView,
    focused: BlockId,
}

#[derive(Clone, PartialEq, Eq)]
struct LayoutView {
    size: Size,
    effective_size: Size,
    cells: Vec<(BlockId, CellRect)>,
}

impl LayoutView {
    fn of(w: &Window) -> Self {
        Self {
            size: w.size(),
            effective_size: w.effective_size(),
            cells: w.cells(),
        }
    }
}

impl Published {
    /// Events for everything in `model` that differs from what was last
    /// published, which from now on is `model`. Session by session, each
    /// window's before the session's active window.
    pub(super) fn update<H>(&mut self, model: &Model<H>) -> Vec<Event> {
        let old = std::mem::take(self);
        let mut events = Vec::new();
        for s in model.sessions() {
            let session = s.id();
            let mut label = |object: ObjectId, label: Option<&Label>, events: &mut Vec<Event>| {
                if old.labels.get(&object) != label {
                    events.push(Event::LabelChanged {
                        session,
                        object,
                        label: label.cloned(),
                    });
                }
                if let Some(label) = label {
                    self.labels.insert(object, label.clone());
                }
            };
            label(session.into(), s.label(), &mut events);
            for &window in s.windows() {
                let w = model.window(window).expect("listed windows exist");
                label(window.into(), w.label(), &mut events);
                let layout = LayoutView::of(w);
                for &(block, _) in &layout.cells {
                    let b = model.block(block).expect("laid out blocks exist");
                    label(block.into(), b.label(), &mut events);
                }
                let was = old.windows.get(&window);
                if was.is_none_or(|v| v.layout != layout) {
                    let LayoutView {
                        size,
                        effective_size,
                        cells,
                    } = layout.clone();
                    events.push(Event::LayoutChanged {
                        session,
                        window,
                        size,
                        effective_size,
                        cells,
                    });
                }
                let focused = w.focused();
                if was.is_none_or(|v| v.focused != focused) {
                    events.push(Event::FocusChanged {
                        session,
                        window,
                        block: focused,
                    });
                }
                self.windows.insert(window, WindowView { layout, focused });
            }
            let active = s.active_window();
            if old.active.get(&session) != Some(&active) {
                events.push(Event::ActiveWindowChanged {
                    session,
                    window: active,
                });
            }
            self.active.insert(session, active);
            // A window that was made is last, and a closed one leaves the
            // others as they were: their own events say so.
            let order = s.windows();
            let was = old.order.get(&session).map_or(&[][..], Vec::as_slice);
            let kept = was.iter().filter(|w| order.contains(w));
            if !kept.eq(order.iter().filter(|w| was.contains(w))) {
                events.push(Event::WindowOrderChanged {
                    session,
                    windows: order.to_vec(),
                });
            }
            self.order.insert(session, order.to_vec());
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Direction, SizeCause};

    /// The model as `events` describe it, applied to a client's view: what
    /// a client that follows them ends up with.
    #[derive(Default)]
    struct Follower(Published);

    impl Follower {
        fn apply(&mut self, events: &[Event]) {
            for e in events.iter().cloned() {
                match e {
                    Event::LayoutChanged {
                        window,
                        size,
                        effective_size,
                        cells,
                        ..
                    } => {
                        let focused = cells[0].0;
                        let layout = LayoutView {
                            size,
                            effective_size,
                            cells,
                        };
                        self.0
                            .windows
                            .entry(window)
                            .and_modify(|v| v.layout = layout.clone())
                            .or_insert(WindowView { layout, focused });
                    }
                    Event::FocusChanged { window, block, .. } => {
                        self.0.windows.get_mut(&window).unwrap().focused = block;
                    }
                    Event::ActiveWindowChanged { session, window } => {
                        self.0.active.insert(session, window);
                    }
                    Event::WindowOrderChanged { session, windows } => {
                        self.0.order.insert(session, windows);
                    }
                    Event::LabelChanged { object, label, .. } => {
                        match label {
                            Some(l) => self.0.labels.insert(object, l),
                            None => self.0.labels.remove(&object),
                        };
                    }
                    other => panic!("{other:?}"),
                }
            }
        }

        /// Fails if the view differs from `model`.
        fn check(&mut self, model: &Model<()>) {
            assert_eq!(self.0.update(model), []);
        }
    }

    fn kinds(events: &[Event]) -> Vec<String> {
        events.iter().map(|e| format!("{:?}", e.kind())).collect()
    }

    fn named(label: &str) -> Option<Label> {
        Some(Label::new(label).unwrap())
    }

    #[test]
    fn a_follower_ends_up_with_the_model() {
        let mut model = Model::<()>::new();
        let mut published = Published::default();
        let mut follower = Follower::default();
        let mut step = |model: &Model<()>, want: &[&str]| {
            let events = published.update(model);
            assert_eq!(kinds(&events), want);
            follower.apply(&events);
            follower.check(model);
            assert_eq!(published.update(model), [], "published twice");
            events
        };

        let s = model.create_session(named("work"));
        step(
            &model,
            &[
                "LabelChanged",
                "LayoutChanged",
                "FocusChanged",
                "ActiveWindowChanged",
            ],
        );
        let side = model
            .split(s.block, Direction::Right, named("side"))
            .unwrap();
        let events = step(&model, &["LabelChanged", "LayoutChanged", "FocusChanged"]);
        assert!(events.contains(&Event::FocusChanged {
            session: s.session,
            window: s.window,
            block: side,
        }));
        model.resize(side, Direction::Left, 0.25).unwrap();
        step(&model, &["LayoutChanged"]);

        // A window made in the back of the list takes over as active.
        let w2 = model.create_window(s.session, None).unwrap();
        step(
            &model,
            &["LayoutChanged", "FocusChanged", "ActiveWindowChanged"],
        );
        model.select_window(s.window).unwrap();
        step(&model, &["ActiveWindowChanged"]);
        model.select_window(s.window).unwrap();
        step(&model, &[]);
        // Focusing a block selects its window.
        model.focus(w2.block).unwrap();
        step(&model, &["ActiveWindowChanged"]);
        model.focus(s.block).unwrap();
        step(&model, &["FocusChanged", "ActiveWindowChanged"]);

        model.set_label(w2.window, named("logs")).unwrap();
        step(&model, &["LabelChanged"]);
        model.set_label(w2.window, named("logs")).unwrap();
        step(&model, &[]);
        model.set_label(w2.window, None).unwrap();
        step(&model, &["LabelChanged"]);

        // Places among the tabs.
        model.move_window(w2.window, 0).unwrap();
        let events = step(&model, &["WindowOrderChanged"]);
        assert_eq!(
            events,
            [Event::WindowOrderChanged {
                session: s.session,
                windows: vec![w2.window, s.window],
            }]
        );
        model.move_window(w2.window, 0).unwrap();
        step(&model, &[]);
        model.move_window(w2.window, 9).unwrap();
        step(&model, &["WindowOrderChanged"]);

        // A resize lays out every window of the session again.
        let c = model.connect_client(None);
        model.attach(c, s.session).unwrap();
        model
            .set_client_size(c, Some(Size::new(100, 30)), SizeCause::User)
            .unwrap();
        step(&model, &["LayoutChanged", "LayoutChanged"]);

        // Moves and swaps, for when a call makes them.
        model.swap_blocks(s.block, side).unwrap();
        step(&model, &["LayoutChanged"]);
        model.move_block(side, w2.block, Direction::Down).unwrap();
        step(&model, &["LayoutChanged", "LayoutChanged", "FocusChanged"]);

        // Closing the focused block hands focus and room to its sibling.
        model.close_block(side).unwrap();
        step(&model, &["LayoutChanged", "FocusChanged"]);
        // Closing the active window makes the other one active.
        model.close_window(s.window).unwrap();
        step(&model, &["ActiveWindowChanged"]);
        model.close_session(s.session).unwrap();
        step(&model, &[]);
        assert!(published.windows.is_empty() && published.active.is_empty());
        assert!(published.order.is_empty());
        assert!(published.labels.is_empty());
    }
}
