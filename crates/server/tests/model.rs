//! Object model behaviour through the public API, plus a randomized
//! operation sequence that checks the invariants after every step.

use baud_server::model::{
    BlockId, Direction, Label, LayoutError, MIN_RATIO, Model, ModelError, ObjectId, ResolveError,
    Scope,
};

fn label(s: &str) -> Option<Label> {
    Some(Label::new(s).unwrap())
}

fn ok(m: &Model<impl Sized>) {
    m.check_invariants().unwrap();
}

#[test]
fn new_session_has_one_window_with_one_focused_block() {
    let mut m: Model = Model::new();
    let n = m.create_session(label("proj"));
    let s = m.session(n.session).unwrap();
    assert_eq!(s.windows(), [n.window]);
    assert_eq!(s.active_window(), n.window);
    assert_eq!(s.label().unwrap().as_str(), "proj");
    let w = m.window(n.window).unwrap();
    assert_eq!(w.session(), n.session);
    assert_eq!(w.focused(), n.block);
    assert_eq!(w.layout().blocks(), [n.block]);
    assert_eq!(m.block(n.block).unwrap().window(), n.window);
    ok(&m);
}

#[test]
fn split_focuses_the_new_block() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let b = m.split(n.block, Direction::Down, label("tests")).unwrap();
    let w = m.window(n.window).unwrap();
    assert_eq!(w.layout().blocks(), [n.block, b]);
    assert_eq!(w.focused(), b);
    assert_eq!(m.block(b).unwrap().label().unwrap().as_str(), "tests");
    ok(&m);
}

#[test]
fn background_split_and_move_leave_the_active_window() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let w2 = m.create_window(n.session, None).unwrap();
    m.select_window(n.window).unwrap();

    // Split in background window 2: focused there, window 1 stays active.
    let b = m.split(w2.block, Direction::Right, None).unwrap();
    assert_eq!(m.window(w2.window).unwrap().focused(), b);
    assert_eq!(m.session(n.session).unwrap().active_window(), n.window);

    // Move a block from active window 1 into window 2: same.
    let a = m.split(n.block, Direction::Down, None).unwrap();
    m.move_block(a, b, Direction::Down).unwrap();
    assert_eq!(m.window(w2.window).unwrap().focused(), a);
    assert_eq!(m.window(n.window).unwrap().focused(), n.block);
    assert_eq!(m.session(n.session).unwrap().active_window(), n.window);
    ok(&m);
}

#[test]
fn moving_the_active_windows_last_block_follows_it() {
    // Tabs 1, 2, 3 with 2 active; move 2's only block into 1. Tab 2 closes
    // and tab 1, where the block went, becomes active, not tab 3.
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let w2 = m.create_window(n.session, None).unwrap();
    let w3 = m.create_window(n.session, None).unwrap();
    m.select_window(w2.window).unwrap();
    let r = m.move_block(w2.block, n.block, Direction::Right).unwrap();
    assert_eq!(r.windows, [w2.window]);
    let s = m.session(n.session).unwrap();
    assert_eq!(s.windows(), [n.window, w3.window]);
    assert_eq!(s.active_window(), n.window);
    assert_eq!(m.window(n.window).unwrap().focused(), w2.block);
    ok(&m);

    // Emptying an inactive window leaves the active one alone.
    let w4 = m.create_window(n.session, None).unwrap();
    m.select_window(w3.window).unwrap();
    m.move_block(w4.block, n.block, Direction::Down).unwrap();
    assert_eq!(m.session(n.session).unwrap().active_window(), w3.window);
    ok(&m);

    // Into another session: the source session falls back to a neighbour,
    // and the destination session's active window doesn't change.
    let o = m.create_session(None);
    let o2 = m.create_window(o.session, None).unwrap();
    m.select_window(o2.window).unwrap();
    m.select_window(w3.window).unwrap();
    m.move_block(w3.block, o.block, Direction::Right).unwrap();
    assert_eq!(m.session(n.session).unwrap().windows(), [n.window]);
    assert_eq!(m.session(n.session).unwrap().active_window(), n.window);
    assert_eq!(m.session(o.session).unwrap().active_window(), o2.window);
    assert_eq!(m.window(o.window).unwrap().focused(), w3.block);
    ok(&m);
}

#[test]
fn closing_last_block_cascades_to_window_and_session() {
    let mut m: Model<&'static str> = Model::new();
    let n = m.create_session(None);
    m.set_terminal(n.block, "pty-1").unwrap();
    let c = m.connect_client(None);
    m.attach(c, n.session).unwrap();

    let w2 = m.create_window(n.session, None).unwrap();
    assert_eq!(m.session(n.session).unwrap().active_window(), w2.window);

    // Closing the only block of window 2 closes that window; window 1 becomes
    // active again.
    let r = m.close_block(w2.block).unwrap();
    assert_eq!(r.windows, [w2.window]);
    assert!(r.sessions.is_empty());
    assert_eq!(m.session(n.session).unwrap().active_window(), n.window);
    ok(&m);

    // Closing the last block closes the session and detaches the client; the
    // terminal handle comes back to the caller.
    let r = m.close_block(n.block).unwrap();
    assert_eq!(r.sessions, [n.session]);
    assert_eq!(r.detached_clients, [c]);
    let handles: Vec<_> = r.blocks.into_iter().map(|b| b.into_terminal()).collect();
    assert_eq!(handles, [Some("pty-1")]);
    assert_eq!(m.client(c).unwrap().attached(), None);
    assert_eq!(m.sessions().count(), 0);
    ok(&m);
}

#[test]
fn close_block_moves_focus_to_the_sibling() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let b = m.split(n.block, Direction::Right, None).unwrap();
    let c = m.split(b, Direction::Down, None).unwrap();
    m.focus(b).unwrap();
    m.close_block(b).unwrap();
    assert_eq!(m.window(n.window).unwrap().focused(), c);
    // Closing an unfocused block keeps focus.
    m.close_block(n.block).unwrap();
    assert_eq!(m.window(n.window).unwrap().focused(), c);
    ok(&m);
}

#[test]
fn close_window_picks_the_next_tab() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let w2 = m.create_window(n.session, None).unwrap().window;
    let w3 = m.create_window(n.session, None).unwrap().window;
    m.select_window(w2).unwrap();
    let r = m.close_window(w2).unwrap();
    assert_eq!(r.blocks.len(), 1);
    assert_eq!(m.session(n.session).unwrap().active_window(), w3);
    m.close_window(w3).unwrap();
    assert_eq!(m.session(n.session).unwrap().active_window(), n.window);
    ok(&m);
}

#[test]
fn swap_and_move_across_windows() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let a2 = m.split(n.block, Direction::Right, None).unwrap();
    let w2 = m.create_window(n.session, None).unwrap();

    m.swap_blocks(a2, w2.block).unwrap();
    assert_eq!(
        m.window(n.window).unwrap().layout().blocks(),
        [n.block, w2.block]
    );
    assert_eq!(m.window(w2.window).unwrap().layout().blocks(), [a2]);
    assert_eq!(m.block(a2).unwrap().window(), w2.window);
    // Focus stays with the place.
    assert_eq!(m.window(n.window).unwrap().focused(), w2.block);
    assert_eq!(m.window(w2.window).unwrap().focused(), a2);
    ok(&m);

    // Moving the only block out of window 2 closes it.
    let r = m.move_block(a2, n.block, Direction::Up).unwrap();
    assert_eq!(r.windows, [w2.window]);
    assert!(r.blocks.is_empty());
    let w = m.window(n.window).unwrap();
    assert_eq!(w.layout().blocks(), [a2, n.block, w2.block]);
    assert_eq!(w.focused(), a2);
    ok(&m);

    assert_eq!(
        m.move_block(a2, a2, Direction::Up).unwrap_err(),
        ModelError::Layout(LayoutError::SameBlock(a2))
    );
}

#[test]
fn focus_traversal_by_direction() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let right = m.split(n.block, Direction::Right, None).unwrap();
    let below = m.split(right, Direction::Down, None).unwrap();
    let w = n.window;
    m.focus(n.block).unwrap();
    assert_eq!(m.focus_direction(w, Direction::Right), Ok(Some(right)));
    assert_eq!(m.focus_direction(w, Direction::Down), Ok(Some(below)));
    assert_eq!(m.focus_direction(w, Direction::Down), Ok(None));
    assert_eq!(m.window(w).unwrap().focused(), below);
    assert_eq!(m.focus_direction(w, Direction::Left), Ok(Some(n.block)));
}

#[test]
fn resize_through_the_model() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let b = m.split(n.block, Direction::Right, None).unwrap();
    assert_eq!(m.resize(b, Direction::Left, 0.25), Ok(0.25));
    assert_eq!(m.set_divider(n.block, Direction::Right, 0.0), Ok(MIN_RATIO));
    assert!(matches!(
        m.resize(b, Direction::Right, 0.1),
        Err(ModelError::Layout(LayoutError::NoDivider(..)))
    ));
}

#[test]
fn labels_set_and_clear() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    assert_eq!(m.set_label(n.block, label("x")), Ok(None));
    assert_eq!(m.set_label(n.block, None), Ok(label("x")));
    let gone = BlockId::new();
    assert_eq!(
        m.set_label(gone, None),
        Err(ModelError::NotFound(ObjectId::BlockId(gone)))
    );
}

#[test]
fn resolution_order() {
    let mut m: Model = Model::new();
    let s1 = m.create_session(label("web"));
    let s2 = m.create_session(label("api"));
    let b2 = m.split(s1.block, Direction::Right, label("tests")).unwrap();
    let b3 = m.split(s2.block, Direction::Right, label("tests")).unwrap();

    // Full ID, prefixed or bare, regardless of scope.
    assert_eq!(m.resolve_session(&s2.session.to_string()), Ok(s2.session));
    assert_eq!(
        m.resolve_session(&s2.session.as_uuid().to_string()),
        Ok(s2.session)
    );
    assert_eq!(
        m.resolve_block(&b3.to_string(), Scope::Window(s1.window)),
        Ok(b3)
    );
    // Unknown full ID.
    assert!(matches!(
        m.resolve_block(&BlockId::new().to_string(), Scope::Server),
        Err(ResolveError::NotFound(_))
    ));

    // Label; ambiguous server-wide, unique within a session.
    assert_eq!(m.resolve_session("api"), Ok(s2.session));
    assert_eq!(
        m.resolve_block("tests", Scope::Server),
        Err(ResolveError::Ambiguous {
            target: "tests".into(),
            matches: vec![b2.into(), b3.into()],
        })
    );
    assert_eq!(m.resolve_block("tests", Scope::Session(s2.session)), Ok(b3));

    // Position, 1-based, in scope order.
    assert_eq!(m.resolve_session("1"), Ok(s1.session));
    assert_eq!(m.resolve_block("2", Scope::Server), Ok(b2));
    assert_eq!(m.resolve_block("3", Scope::Server), Ok(s2.block));
    assert_eq!(m.resolve_window("2", Scope::Server), Ok(s2.window));
    assert_eq!(
        m.resolve_window("1", Scope::Window(s2.window)),
        Ok(s2.window)
    );

    // ID suffix.
    let simple = b3.as_uuid().simple().to_string();
    assert_eq!(m.resolve_block(&simple[20..], Scope::Server), Ok(b3));
    let hyph = b3.as_uuid().hyphenated().to_string().to_ascii_uppercase();
    assert_eq!(m.resolve_block(&hyph[20..], Scope::Server), Ok(b3));

    for bad in ["", "nope", "block:zz"] {
        assert!(
            matches!(
                m.resolve_block(bad, Scope::Server),
                Err(ResolveError::NotFound(_))
            ),
            "{bad:?}"
        );
    }
    // An out-of-range position falls through to suffix matching, so check
    // those misses on a model whose one block ID ends in letters.
    let mut one: Model = Model::new();
    let only = one.create_session(None);
    let pinned = "01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8dfa";
    let json = serde_json::to_string(&one)
        .unwrap()
        .replace(&only.block.as_uuid().hyphenated().to_string(), pinned);
    let one: Model = serde_json::from_str(&json).unwrap();
    assert_eq!(one.blocks_in(Scope::Server).len(), 1);
    assert_eq!(
        one.blocks_in(Scope::Server)[0].as_uuid().to_string(),
        pinned
    );
    for bad in ["0", "2", "99"] {
        assert!(
            matches!(
                one.resolve_block(bad, Scope::Server),
                Err(ResolveError::NotFound(_))
            ),
            "{bad:?}"
        );
    }
    // A session ID is not a block.
    assert!(
        m.resolve_block(&s1.session.to_string(), Scope::Server)
            .is_err()
    );
}

#[test]
fn clients_attach_and_detach() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let c = m.connect_client(label("phone"));
    assert_eq!(m.resolve_client("phone"), Ok(c));
    m.attach(c, n.session).unwrap();
    assert_eq!(
        m.clients_of(n.session).map(|c| c.id()).collect::<Vec<_>>(),
        [c]
    );
    assert_eq!(m.detach(c), Ok(Some(n.session)));
    assert_eq!(m.detach(c), Ok(None));
    assert_eq!(m.disconnect_client(c).unwrap().id(), c);
    assert!(m.attach(c, n.session).is_err());
    ok(&m);
}

#[test]
fn serde_round_trip_validates_and_drops_handles() {
    let mut m: Model<String> = Model::new();
    let n = m.create_session(label("proj"));
    let b = m.split(n.block, Direction::Right, None).unwrap();
    m.set_terminal(b, "handle".into()).unwrap();
    m.create_window(n.session, None).unwrap();
    let c = m.connect_client(None);
    m.attach(c, n.session).unwrap();

    let json = serde_json::to_value(&m).unwrap();
    assert!(!json.to_string().contains("handle"));
    let back: Model<String> = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&back).unwrap(), json);
    assert!(back.block(b).unwrap().terminal().is_none());

    // A block missing from every layout is rejected.
    let mut bad = json.clone();
    let key = b.to_string();
    let extra = BlockId::new().to_string();
    let mut orphan = bad["blocks"][&key].clone();
    orphan["id"] = extra.clone().into();
    bad["blocks"][&extra] = orphan;
    assert!(serde_json::from_value::<Model<String>>(bad).is_err());

    // A window listed twice is rejected, even when the counts add up.
    let mut bad = json.clone();
    let sid = n.session.to_string();
    let first = bad["sessions"][&sid]["windows"][0].clone();
    bad["sessions"][&sid]["windows"][1] = first.clone();
    bad["sessions"][&sid]["active_window"] = first;
    assert!(serde_json::from_value::<Model<String>>(bad).is_err());

    // A session with no windows is rejected.
    let mut bad = json;
    bad["sessions"][&n.session.to_string()]["windows"] = serde_json::json!([]);
    assert!(serde_json::from_value::<Model<String>>(bad).is_err());
}

/// Small deterministic PRNG so the randomized test needs no extra crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.below(items.len())])
    }

    fn direction(&mut self) -> Direction {
        [
            Direction::Left,
            Direction::Right,
            Direction::Up,
            Direction::Down,
        ][self.below(4)]
    }
}

/// Layout rects tile the unit square: total area 1, no overlaps.
fn check_tiling(m: &Model) {
    for s in m.sessions() {
        for &w in s.windows() {
            let rects = m.window(w).unwrap().layout().rects();
            let area: f64 = rects.iter().map(|(_, r)| r.width * r.height).sum();
            assert!((area - 1.0).abs() < 1e-9, "area {area}");
            for (i, (_, a)) in rects.iter().enumerate() {
                assert!(a.width > 0.0 && a.height > 0.0);
                assert!(a.x >= -1e-12 && a.y >= -1e-12);
                assert!(a.x + a.width <= 1.0 + 1e-9 && a.y + a.height <= 1.0 + 1e-9);
                for (_, b) in &rects[i + 1..] {
                    let ox = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
                    let oy = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
                    assert!(ox <= 1e-9 || oy <= 1e-9, "overlap {a:?} {b:?}");
                }
            }
        }
    }
}

#[test]
fn random_operations_keep_invariants() {
    for seed in 1..=64u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut m: Model = Model::new();
        let mut clients = Vec::new();
        for _ in 0..300 {
            let blocks = m.blocks_in(Scope::Server);
            let windows = m.windows_in(Scope::Server);
            let sessions: Vec<_> = m.sessions().map(|s| s.id()).collect();
            let dir = rng.direction();
            match rng.below(14) {
                0 => {
                    m.create_session(None);
                }
                1 => {
                    if let Some(s) = rng.pick(&sessions) {
                        m.create_window(s, None).unwrap();
                    }
                }
                2..=4 => {
                    if let Some(b) = rng.pick(&blocks) {
                        m.split(b, dir, None).unwrap();
                    }
                }
                5 | 6 => {
                    if let Some(b) = rng.pick(&blocks) {
                        let r = m.close_block(b).unwrap();
                        assert_eq!(r.blocks.len(), 1);
                        assert!(m.block(b).is_none());
                    }
                }
                7 => {
                    if let Some(w) = rng.pick(&windows) {
                        m.close_window(w).unwrap();
                    }
                }
                8 => {
                    if let Some(b) = rng.pick(&blocks) {
                        let delta = rng.below(100) as f64 / 100.0 - 0.5;
                        match m.resize(b, dir, delta) {
                            Ok(r) => assert!((MIN_RATIO..=1.0 - MIN_RATIO).contains(&r)),
                            Err(ModelError::Layout(LayoutError::NoDivider(..))) => {}
                            Err(e) => panic!("{e}"),
                        }
                    }
                }
                9 => {
                    if let (Some(a), Some(b)) = (rng.pick(&blocks), rng.pick(&blocks)) {
                        let r = m.swap_blocks(a, b);
                        assert!(r.is_ok() || a == b);
                    }
                }
                10 => {
                    if let (Some(a), Some(b)) = (rng.pick(&blocks), rng.pick(&blocks)) {
                        let r = m.move_block(a, b, dir);
                        assert!(r.is_ok() || a == b);
                        if r.is_ok() {
                            assert_eq!(m.block(a).unwrap().window(), m.block(b).unwrap().window());
                        }
                    }
                }
                11 => {
                    if let Some(w) = rng.pick(&windows) {
                        let before = m.window(w).unwrap().focused();
                        let after = m.focus_direction(w, dir).unwrap();
                        if let Some(n) = after {
                            assert_ne!(n, before);
                            // Moving back lands on a block that touches n's
                            // opposite edge; going there and back is not
                            // guaranteed to return to `before`, but it must
                            // find something.
                            let back = match dir {
                                Direction::Left => Direction::Right,
                                Direction::Right => Direction::Left,
                                Direction::Up => Direction::Down,
                                Direction::Down => Direction::Up,
                            };
                            assert!(
                                m.window(w)
                                    .unwrap()
                                    .layout()
                                    .neighbor(n, back)
                                    .unwrap()
                                    .is_some()
                            );
                        }
                    }
                }
                12 => {
                    let c = m.connect_client(None);
                    clients.push(c);
                    if let Some(s) = rng.pick(&sessions) {
                        m.attach(c, s).unwrap();
                    }
                }
                _ => {
                    if let Some(b) = rng.pick(&blocks) {
                        m.focus(b).unwrap();
                        let w = m.block(b).unwrap().window();
                        let s = m.window(w).unwrap().session();
                        assert_eq!(m.session(s).unwrap().active_window(), w);
                    }
                }
            }
            if let Err(e) = m.check_invariants() {
                panic!("seed {seed}: {e}");
            }
            check_tiling(&m);
        }
        // The state survives a serde round trip unchanged.
        let json = serde_json::to_value(&m).unwrap();
        let back: Model = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }
}
