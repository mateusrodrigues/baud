//! Object model behaviour through the public API, plus a randomized
//! operation sequence that checks the invariants after every step.

use baud_server::model::{
    BlockId, DEFAULT_WINDOW_SIZE, Direction, Label, LayoutError, MIN_BLOCK, MIN_RATIO, Model,
    ModelError, ObjectId, Orientation, Rect, ResolveError, Scope, Size, SizeCause, SizePolicy,
    WindowId,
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
fn a_moved_window_goes_among_its_sessions_tabs() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let [a, b] = [(); 2].map(|()| m.create_window(n.session, None).unwrap().window);
    m.select_window(a).unwrap();
    let mut moved = |window, to| {
        m.move_window(window, to).unwrap();
        ok(&m);
        let s = m.session(n.session).unwrap();
        assert_eq!(s.active_window(), a);
        s.windows().to_vec()
    };
    assert_eq!(moved(b, 0), [b, n.window, a]);
    assert_eq!(moved(b, 1), [n.window, b, a]);
    assert_eq!(moved(n.window, 2), [b, a, n.window]);
    assert_eq!(moved(b, usize::MAX), [a, n.window, b]);
    m.close_window(b).unwrap();
    assert!(m.move_window(b, 0).is_err());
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

/// Every window's cells tile its effective size with no block under the
/// minimum, and all of a session's windows share one size.
fn check_cells(m: &Model) {
    for s in m.sessions() {
        let size = m.window(s.windows()[0]).unwrap().size();
        for &w in s.windows() {
            let win = m.window(w).unwrap();
            assert_eq!(win.size(), size);
            let eff = win.effective_size();
            assert!(eff.cols >= size.cols && eff.rows >= size.rows);
            let cells = win.cells();
            let area: u32 = cells
                .iter()
                .map(|(_, r)| u32::from(r.cols) * u32::from(r.rows))
                .sum();
            assert_eq!(area, u32::from(eff.cols) * u32::from(eff.rows));
            for (i, (_, a)) in cells.iter().enumerate() {
                assert!(
                    a.cols >= MIN_BLOCK.cols && a.rows >= MIN_BLOCK.rows,
                    "{a:?}"
                );
                assert!(a.col + a.cols <= eff.cols && a.row + a.rows <= eff.rows);
                for (_, b) in &cells[i + 1..] {
                    let ox = (a.col + a.cols).min(b.col + b.cols) as i32 - a.col.max(b.col) as i32;
                    let oy = (a.row + a.rows).min(b.row + b.rows) as i32 - a.row.max(b.row) as i32;
                    assert!(ox <= 0 || oy <= 0, "overlap {a:?} {b:?}");
                }
            }
        }
    }
}

/// The tree-based neighbor lookup agrees with a brute-force search over the
/// layout's rectangles: the block across the edge sharing the longest
/// stretch of it, ties to the first in reading order.
fn check_neighbors(m: &Model) {
    const EPS: f64 = 1e-9;
    for w in m.windows_in(Scope::Server) {
        let layout = m.window(w).unwrap().layout();
        let rects = layout.rects();
        for &(b, r) in &rects {
            for dir in [
                Direction::Left,
                Direction::Right,
                Direction::Up,
                Direction::Down,
            ] {
                // (edge position, span start, span end) of a rect's side.
                let side = |r: &Rect, d: Direction| match d {
                    Direction::Left => (r.x, r.y, r.y + r.height),
                    Direction::Right => (r.x + r.width, r.y, r.y + r.height),
                    Direction::Up => (r.y, r.x, r.x + r.width),
                    Direction::Down => (r.y + r.height, r.x, r.x + r.width),
                };
                let opposite = match dir {
                    Direction::Left => Direction::Right,
                    Direction::Right => Direction::Left,
                    Direction::Up => Direction::Down,
                    Direction::Down => Direction::Up,
                };
                let (edge, start, end) = side(&r, dir);
                let overlaps: Vec<(BlockId, f64)> = rects
                    .iter()
                    .filter(|&&(c, _)| c != b)
                    .filter_map(|(c, cr)| {
                        let (e, s, t) = side(cr, opposite);
                        let o = end.min(t) - start.max(s);
                        ((e - edge).abs() < EPS && o > EPS).then_some((*c, o))
                    })
                    .collect();
                let longest = overlaps.iter().map(|&(_, o)| o).fold(0.0, f64::max);
                let expected = overlaps
                    .iter()
                    .find(|&&(_, o)| o >= longest * (1.0 - 1e-9))
                    .map(|&(c, _)| c);
                assert_eq!(layout.neighbor(b, dir), Ok(expected), "{b} {dir:?}");
            }
        }
    }
}

/// Focus moves agree with a scan of the cells along each block's edge: the
/// block owning the most cells just across it, ties to the first in reading
/// order.
fn check_cell_neighbors(m: &Model) {
    for w in m.windows_in(Scope::Server) {
        let win = m.window(w).unwrap();
        let eff = win.effective_size();
        let cells = win.cells();
        // Which block (by reading-order index) owns each cell.
        let mut owner = vec![usize::MAX; usize::from(eff.cols) * usize::from(eff.rows)];
        for (i, (_, r)) in cells.iter().enumerate() {
            for row in r.row..r.row + r.rows {
                for col in r.col..r.col + r.cols {
                    owner[usize::from(row) * usize::from(eff.cols) + usize::from(col)] = i;
                }
            }
        }
        let at = |col: i32, row: i32| -> Option<usize> {
            let inside =
                (0..i32::from(eff.cols)).contains(&col) && (0..i32::from(eff.rows)).contains(&row);
            inside.then(|| owner[row as usize * usize::from(eff.cols) + col as usize])
        };
        let gap = i32::from(baud_server::model::DIVIDER_CELLS);
        for &(b, r) in &cells {
            let (c0, r0) = (i32::from(r.col), i32::from(r.row));
            let (c1, r1) = (c0 + i32::from(r.cols), r0 + i32::from(r.rows));
            for dir in [
                Direction::Left,
                Direction::Right,
                Direction::Up,
                Direction::Down,
            ] {
                let across: Vec<Option<usize>> = match dir {
                    Direction::Left => (r0..r1).map(|y| at(c0 - 1 - gap, y)).collect(),
                    Direction::Right => (r0..r1).map(|y| at(c1 + gap, y)).collect(),
                    Direction::Up => (c0..c1).map(|x| at(x, r0 - 1 - gap)).collect(),
                    Direction::Down => (c0..c1).map(|x| at(x, r1 + gap)).collect(),
                };
                let mut counts = vec![0; cells.len()];
                for i in across.into_iter().flatten() {
                    counts[i] += 1;
                }
                let most = counts.iter().copied().max().unwrap_or(0);
                let expected =
                    (most > 0).then(|| cells[counts.iter().position(|&n| n == most).unwrap()].0);
                assert_eq!(
                    win.layout().cell_neighbor(b, dir, win.size()),
                    Ok(expected),
                    "{b} {dir:?}"
                );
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
            match rng.below(16) {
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
                        match m.split(b, dir, None) {
                            Ok(_) | Err(ModelError::Layout(LayoutError::NoSpace { .. })) => {}
                            Err(e) => panic!("{e}"),
                        }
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
                        let no_space =
                            matches!(r, Err(ModelError::Layout(LayoutError::NoSpace { .. })));
                        assert!(r.is_ok() || a == b || no_space);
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
                            let win = m.window(w).unwrap();
                            assert!(
                                win.layout()
                                    .cell_neighbor(n, back, win.size())
                                    .unwrap()
                                    .is_some()
                            );
                        }
                    }
                }
                14 => {
                    // A viewport report, sometimes below any layout's minimum.
                    if let Some(c) = rng.pick(&clients) {
                        let size = Size::new(1 + rng.below(200) as u16, 1 + rng.below(60) as u16);
                        let cause = rng.pick(&[SizeCause::User, SizeCause::Automatic]).unwrap();
                        m.set_client_size(c, Some(size), cause).unwrap();
                    }
                }
                15 => {
                    if rng.below(4) == 0 {
                        // Switch a session's policy, or return it to the default.
                        if let Some(s) = rng.pick(&sessions) {
                            let policy = [
                                None,
                                Some(SizePolicy::LatestActive),
                                Some(SizePolicy::Smallest),
                                Some(SizePolicy::Fixed(Size::new(
                                    1 + rng.below(120) as u16,
                                    1 + rng.below(40) as u16,
                                ))),
                            ][rng.below(4)];
                            m.set_session_size_policy(s, policy).unwrap();
                        }
                    } else if let Some(c) = rng.pick(&clients) {
                        m.touch_client(c).unwrap();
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
            check_cells(&m);
            check_neighbors(&m);
            check_cell_neighbors(&m);
        }
        // The state survives a serde round trip unchanged.
        let json = serde_json::to_value(&m).unwrap();
        let back: Model = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }
}

fn window_size(m: &Model, w: WindowId) -> Size {
    m.window(w).unwrap().size()
}

#[test]
fn window_sizes_are_held_to_the_largest_pane() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let c = m.connect_client(None);
    m.attach(c, n.session).unwrap();

    // Each side to 4096, then the rows to what 4M cells leave.
    m.set_client_size(c, Some(Size::new(u16::MAX, u16::MAX)), SizeCause::User)
        .unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(4096, 1024));
    m.set_client_size(c, Some(Size::new(300, u16::MAX)), SizeCause::User)
        .unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(300, 4096));
    m.set_client_size(c, Some(Size::new(3000, 3000)), SizeCause::User)
        .unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(3000, 1398));

    // A fixed size too.
    m.set_session_size_policy(n.session, Some(SizePolicy::Fixed(Size::new(9000, 10))))
        .unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(4096, 10));
    m.check_invariants().unwrap();
}

#[test]
fn latest_active_client_sets_the_size_of_every_window() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let w2 = m.create_window(n.session, None).unwrap().window;
    let other = m.create_session(None);
    assert_eq!(window_size(&m, n.window), DEFAULT_WINDOW_SIZE);

    // Attaching without a size changes nothing.
    let desk = m.connect_client(None);
    m.attach(desk, n.session).unwrap();
    assert_eq!(window_size(&m, n.window), DEFAULT_WINDOW_SIZE);
    assert!(m.take_resized().is_empty());

    let big = Size::new(200, 50);
    m.set_client_size(desk, Some(big), SizeCause::Automatic)
        .unwrap();
    assert_eq!(window_size(&m, n.window), big);
    assert_eq!(window_size(&m, w2), big);
    assert_eq!(window_size(&m, other.window), DEFAULT_WINDOW_SIZE);
    let mut resized = m.take_resized();
    resized.sort();
    let mut want = vec![n.window, w2];
    want.sort();
    assert_eq!(resized, want);

    // A phone attaches: it is now the latest active client.
    let phone = m.connect_client(None);
    let small = Size::new(40, 20);
    m.set_client_size(phone, Some(small), SizeCause::Automatic)
        .unwrap();
    m.attach(phone, n.session).unwrap();
    assert_eq!(window_size(&m, n.window), small);
    assert_eq!(m.latest_active(), Some(phone));
    // New windows take the session's size.
    let w3 = m.create_window(n.session, None).unwrap().window;
    assert_eq!(window_size(&m, w3), small);

    // Typing on the desktop takes the size back; an automatic size report
    // from the phone (say, rotation) doesn't.
    m.touch_client(desk).unwrap();
    assert_eq!(window_size(&m, w3), big);
    m.set_client_size(phone, Some(Size::new(41, 20)), SizeCause::Automatic)
        .unwrap();
    assert_eq!(window_size(&m, w3), big);
    assert_eq!(m.latest_active(), Some(desk));
    // Resizing the phone's window by hand does.
    m.set_client_size(phone, Some(Size::new(42, 20)), SizeCause::User)
        .unwrap();
    assert_eq!(window_size(&m, w3), Size::new(42, 20));
    assert_eq!(m.latest_active(), Some(phone));
    m.set_client_size(phone, Some(Size::new(41, 20)), SizeCause::Automatic)
        .unwrap();
    m.touch_client(desk).unwrap();
    assert_eq!(window_size(&m, w3), big);

    // A client that withdraws its size, or leaves, hands it on.
    m.set_client_size(desk, None, SizeCause::Automatic).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(41, 20));
    m.set_client_size(desk, Some(big), SizeCause::Automatic)
        .unwrap();
    m.touch_client(desk).unwrap();
    m.detach(desk).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(41, 20));
    m.attach(desk, n.session).unwrap();
    m.disconnect_client(desk).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(41, 20));

    // With nobody attached, windows keep their last size.
    m.disconnect_client(phone).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(41, 20));
    ok(&m);
}

#[test]
fn split_fails_rather_than_go_under_the_minimum() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    // Nest towards the left edge as tightly as dividers allow.
    let first = n.block;
    let mut count = 1;
    let err = loop {
        match m.split(first, Direction::Right, None) {
            Ok(_) => count += 1,
            Err(e) => break e,
        }
        m.set_divider(first, Direction::Right, 0.0).unwrap();
    };
    let w = m.window(n.window).unwrap();
    let have = w
        .cells()
        .into_iter()
        .find(|&(b, _)| b == first)
        .unwrap()
        .1
        .cols;
    assert_eq!(
        err,
        ModelError::Layout(LayoutError::NoSpace {
            block: first,
            orientation: Orientation::Horizontal,
            have,
            need: 2 * MIN_BLOCK.cols,
        })
    );
    assert!(count >= 3, "{count}");
    assert_eq!(w.effective_size(), w.size());
    for (_, r) in w.cells() {
        assert!(r.cols >= MIN_BLOCK.cols, "{r:?}");
    }
    // No block is a vanishing share of the window any more.
    for (_, r) in w.layout().rects() {
        assert!(r.width * 80.0 >= 1.5, "{r:?}");
    }

    // The same downwards, where the window has 24 rows.
    let mut count = 1;
    let below = m.create_window(n.session, None).unwrap().block;
    while m.split(below, Direction::Down, None).is_ok() {
        count += 1;
        m.set_divider(below, Direction::Down, 0.0).unwrap();
    }
    let w = m.window(m.block(below).unwrap().window()).unwrap();
    // 24 rows: halves of 12, then 0.05 of 24 rounds to one row.
    assert_eq!(count, 2);
    for (_, r) in w.cells() {
        assert!(r.rows >= MIN_BLOCK.rows, "{r:?}");
    }
    for (_, r) in w.layout().rects() {
        assert!(r.height * 24.0 >= 0.75, "{r:?}");
    }
    ok(&m);
}

#[test]
fn move_block_into_a_full_block_changes_nothing() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let c = m.connect_client(None);
    m.attach(c, n.session).unwrap();
    m.set_client_size(c, Some(Size::new(4, 1)), SizeCause::Automatic)
        .unwrap();
    let b = m.split(n.block, Direction::Right, None).unwrap();
    let other = m.create_window(n.session, None).unwrap();
    let before = serde_json::to_value(&m).unwrap();
    // n.block has two columns: no room for another block beside it.
    assert!(matches!(
        m.move_block(other.block, n.block, Direction::Right),
        Err(ModelError::Layout(LayoutError::NoSpace { have: 2, .. }))
    ));
    // Nor below it, in one row.
    assert!(matches!(
        m.move_block(other.block, n.block, Direction::Down),
        Err(ModelError::Layout(LayoutError::NoSpace { have: 1, .. }))
    ));
    assert_eq!(serde_json::to_value(&m).unwrap(), before);
    // Within a window, the space the moved block leaves counts.
    m.move_block(b, n.block, Direction::Left).unwrap();
    ok(&m);
}

#[test]
fn a_window_smaller_than_its_layout_keeps_its_ratios() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let c = m.connect_client(None);
    m.attach(c, n.session).unwrap();
    m.set_client_size(c, Some(Size::new(80, 24)), SizeCause::Automatic)
        .unwrap();
    let b = m.split(n.block, Direction::Right, None).unwrap();
    m.split(b, Direction::Right, None).unwrap();
    m.split(n.block, Direction::Down, None).unwrap();
    m.set_divider(n.block, Direction::Right, 0.3).unwrap();
    let layout = m.window(n.window).unwrap().layout().clone();
    let cells = m.window(n.window).unwrap().cells();

    m.set_client_size(c, Some(Size::new(3, 1)), SizeCause::Automatic)
        .unwrap();
    let w = m.window(n.window).unwrap();
    assert_eq!(w.size(), Size::new(3, 1));
    assert_eq!(w.effective_size(), Size::new(6, 2));
    assert_eq!(w.layout(), &layout);
    for (_, r) in w.cells() {
        assert!(r.cols >= MIN_BLOCK.cols && r.rows >= MIN_BLOCK.rows);
    }
    // Growing back restores the layout as it was.
    m.set_client_size(c, Some(Size::new(80, 24)), SizeCause::Automatic)
        .unwrap();
    assert_eq!(m.window(n.window).unwrap().cells(), cells);

    // Dragging while small is clamped to what fits at the small size: the
    // right side needs 4 of the 6 columns.
    m.set_client_size(c, Some(Size::new(3, 1)), SizeCause::Automatic)
        .unwrap();
    let r = m.set_divider(n.block, Direction::Right, 0.9).unwrap();
    assert!((r - 2.0 / 6.0).abs() < 1e-12, "{r}");
    ok(&m);
}

#[test]
fn sizes_serialize_and_old_snapshots_get_the_default() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let c = m.connect_client(None);
    m.attach(c, n.session).unwrap();
    m.set_client_size(c, Some(Size::new(120, 40)), SizeCause::Automatic)
        .unwrap();
    let json = serde_json::to_value(&m).unwrap();
    let w = &json["windows"][&n.window.to_string()];
    assert_eq!(w["size"], serde_json::json!({"cols": 120, "rows": 40}));
    assert_eq!(
        json["clients"][&c.to_string()]["size"],
        serde_json::json!({"cols": 120, "rows": 40})
    );
    let back: Model = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(window_size(&back, n.window), Size::new(120, 40));

    // A snapshot from before sizes were tracked.
    let mut old = json;
    old["windows"][&n.window.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("size");
    old["clients"][&c.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("size");
    let back: Model = serde_json::from_value(old).unwrap();
    assert_eq!(window_size(&back, n.window), DEFAULT_WINDOW_SIZE);
    assert_eq!(back.client(c).unwrap().size(), None);
}

#[test]
fn focus_moves_follow_the_cells_not_the_ratios() {
    // From review: a | c over b | d, with the left divider at 0.9 and the
    // right one at 0.2. At 4x2 every block is 2x1, so a only touches c.
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let a = n.block;
    let c = m.split(a, Direction::Right, None).unwrap();
    let b = m.split(a, Direction::Down, None).unwrap();
    let d = m.split(c, Direction::Down, None).unwrap();
    m.set_divider(a, Direction::Down, 0.9).unwrap();
    m.set_divider(c, Direction::Down, 0.2).unwrap();
    let client = m.connect_client(None);
    m.attach(client, n.session).unwrap();
    m.set_client_size(client, Some(Size::new(4, 2)), SizeCause::Automatic)
        .unwrap();

    let w = m.window(n.window).unwrap();
    for (_, r) in w.cells() {
        assert_eq!((r.cols, r.rows), (2, 1));
    }
    // By ratios, d shares 0.7 of a's edge and c only 0.2.
    assert_eq!(w.layout().neighbor(a, Direction::Right), Ok(Some(d)));
    assert_eq!(
        w.layout().cell_neighbor(a, Direction::Right, w.size()),
        Ok(Some(c))
    );
    m.focus(a).unwrap();
    assert_eq!(m.focus_direction(n.window, Direction::Right), Ok(Some(c)));
    m.focus(b).unwrap();
    assert_eq!(m.focus_direction(n.window, Direction::Right), Ok(Some(d)));
    assert_eq!(m.focus_direction(n.window, Direction::Up), Ok(Some(c)));
    assert_eq!(m.focus_direction(n.window, Direction::Right), Ok(None));
}

#[test]
fn smallest_and_fixed_policies_and_session_overrides() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let other = m.create_session(None);
    let (desk, phone, watcher) = (
        m.connect_client(None),
        m.connect_client(None),
        m.connect_client(None),
    );
    for c in [desk, phone] {
        m.attach(c, n.session).unwrap();
    }
    m.attach(watcher, other.session).unwrap();
    m.set_client_size(desk, Some(Size::new(200, 30)), SizeCause::Automatic)
        .unwrap();
    m.set_client_size(phone, Some(Size::new(40, 50)), SizeCause::Automatic)
        .unwrap();
    m.set_client_size(watcher, Some(Size::new(100, 30)), SizeCause::Automatic)
        .unwrap();
    m.touch_client(desk).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(200, 30));
    assert_eq!(m.size_policy_of(n.session), Ok(SizePolicy::LatestActive));

    // Smallest takes each dimension's minimum, whoever is active.
    assert_eq!(
        m.set_session_size_policy(n.session, Some(SizePolicy::Smallest)),
        Ok(None)
    );
    assert_eq!(window_size(&m, n.window), Size::new(40, 30));
    m.touch_client(desk).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(40, 30));
    m.detach(phone).unwrap();
    assert_eq!(window_size(&m, n.window), Size::new(200, 30));
    m.attach(phone, n.session).unwrap();

    // The other session keeps the server default.
    assert_eq!(window_size(&m, other.window), Size::new(100, 30));

    // A fixed size holds whatever clients do.
    let fixed = Size::new(120, 40);
    m.set_session_size_policy(n.session, Some(SizePolicy::Fixed(fixed)))
        .unwrap();
    assert_eq!(window_size(&m, n.window), fixed);
    m.set_client_size(desk, Some(Size::new(10, 10)), SizeCause::User)
        .unwrap();
    assert_eq!(window_size(&m, n.window), fixed);

    // Back to the default: latest active again.
    assert_eq!(
        m.set_session_size_policy(n.session, None),
        Ok(Some(SizePolicy::Fixed(fixed)))
    );
    assert_eq!(window_size(&m, n.window), Size::new(10, 10));

    // A fixed server default applies to new sessions from the start and to
    // sessions without an override, not to those with one.
    m.set_session_size_policy(other.session, Some(SizePolicy::LatestActive))
        .unwrap();
    m.set_default_size_policy(SizePolicy::Fixed(fixed));
    assert_eq!(window_size(&m, n.window), fixed);
    assert_eq!(window_size(&m, other.window), Size::new(100, 30));
    let third = m.create_session(None);
    assert_eq!(window_size(&m, third.window), fixed);
    assert!(!m.take_resized().contains(&third.window));
    ok(&m);
}

#[test]
fn session_size_policy_overrides_are_saved() {
    let mut m: Model = Model::new();
    let n = m.create_session(None);
    let plain = m.create_session(None);
    let fixed = SizePolicy::Fixed(Size::new(120, 40));
    m.set_session_size_policy(n.session, Some(fixed)).unwrap();
    let json = serde_json::to_value(&m).unwrap();
    assert_eq!(
        json["sessions"][&n.session.to_string()]["size_policy"],
        serde_json::json!({"fixed": {"cols": 120, "rows": 40}})
    );
    // No override, no field: older snapshots load unchanged.
    assert!(
        json["sessions"][&plain.session.to_string()]
            .get("size_policy")
            .is_none()
    );
    let back: Model = serde_json::from_value(json).unwrap();
    assert_eq!(back.session(n.session).unwrap().size_policy(), Some(fixed));
    assert_eq!(back.session(plain.session).unwrap().size_policy(), None);
    assert_eq!(
        serde_json::to_value(SizePolicy::Smallest).unwrap(),
        serde_json::json!("smallest")
    );
}
