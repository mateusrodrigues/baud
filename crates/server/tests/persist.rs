//! Persistence: round trips, torn journal writes, compaction, crashes during
//! compaction, format versions and file permissions.

use std::fs;
use std::path::{Path, PathBuf};

use baud_server::model::{
    BlockId, Direction, Label, Model, Scope, SessionId, Size, SizePolicy, WindowId,
};
use baud_server::persist::{
    FORMAT_VERSION, JOURNAL_FILE, Options, PersistError, Recovery, SNAPSHOT_FILE, Store,
};

/// A fresh, empty directory for one test.
fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("persist")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    dir
}

fn label(s: &str) -> Option<Label> {
    Some(Label::new(s).unwrap())
}

fn opts(compact_after_bytes: u64) -> Options {
    Options {
        compact_after_bytes,
    }
}

fn never_compact() -> Options {
    opts(u64::MAX)
}

/// Everything that persists: the model without its clients.
fn state<H>(m: &Model<H>) -> serde_json::Value {
    let mut v = serde_json::to_value(m).unwrap();
    v.as_object_mut().unwrap().remove("clients");
    v
}

fn open(dir: &Path, options: Options) -> (Store, Model) {
    Store::open(dir, options).unwrap()
}

/// A model with two sessions, several windows, splits, a resize and labels.
fn busy_model(m: &mut Model<impl Sized>) {
    let a = m.create_session(label("proj"));
    let b = m.split(a.block, Direction::Right, label("tests")).unwrap();
    m.split(b, Direction::Down, None).unwrap();
    m.resize(b, Direction::Left, 0.2).unwrap();
    let w2 = m.create_window(a.session, label("logs")).unwrap();
    m.split(w2.block, Direction::Up, None).unwrap();
    m.select_window(a.window).unwrap();
    let s2 = m.create_session(None);
    m.set_label(s2.block, label("htop")).unwrap();
}

#[test]
fn round_trip_restores_layouts_and_labels_but_no_processes() {
    let dir = test_dir("round_trip");
    let (mut store, mut m): (Store, Model<String>) = Store::open(&dir, never_compact()).unwrap();
    assert!(store.recovery().created);
    assert!(!store.record(&m).unwrap(), "nothing changed yet");

    busy_model(&mut m);
    for b in m.blocks_in(Scope::Server) {
        m.set_terminal(b, format!("pty for {b}")).unwrap();
    }
    let c = m.connect_client(label("laptop"));
    let s = m.sessions().next().unwrap().id();
    m.attach(c, s).unwrap();
    assert!(store.record(&m).unwrap());
    // Terminal handles and clients are not persisted state.
    let b = m.blocks_in(Scope::Server)[0];
    m.take_terminal(b).unwrap();
    m.disconnect_client(c).unwrap();
    assert!(!store.record(&m).unwrap());
    drop(store);

    let (store, back): (Store, Model<String>) = Store::open(&dir, never_compact()).unwrap();
    assert_eq!(state(&back), state(&m));
    assert_eq!(
        *store.recovery(),
        Recovery {
            records_replayed: 1,
            ..Recovery::default()
        }
    );
    back.check_invariants().unwrap();
    assert_eq!(back.clients().count(), 0);
    for b in back.blocks_in(Scope::Server) {
        assert!(
            back.block(b).unwrap().terminal().is_none(),
            "restored blocks are not running"
        );
    }
    let tests = back.resolve_block("tests", Scope::Server).unwrap();
    assert_eq!(
        back.block(tests).unwrap().label().unwrap().as_str(),
        "tests"
    );
}

#[test]
fn every_change_is_restored_after_each_record() {
    let dir = test_dir("each_record");
    let (mut store, mut m) = open(&dir, never_compact());
    let n = m.create_session(None);
    store.record(&m).unwrap();
    let b = m.split(n.block, Direction::Down, None).unwrap();
    store.record(&m).unwrap();
    m.swap_blocks(n.block, b).unwrap();
    store.record(&m).unwrap();
    m.close_block(n.block).unwrap();
    store.record(&m).unwrap();
    let w = m.create_window(n.session, None).unwrap();
    m.move_block(b, w.block, Direction::Left).unwrap();
    store.record(&m).unwrap();
    drop(store);

    let (store, back) = open(&dir, never_compact());
    assert_eq!(store.recovery().records_replayed, 5);
    assert_eq!(state(&back), state(&m));

    // Closing everything persists an empty model.
    let (mut store, mut m) = (store, back);
    m.close_session(n.session).unwrap();
    store.record(&m).unwrap();
    drop(store);
    let (_, back) = open(&dir, never_compact());
    assert_eq!(back.sessions().count(), 0);
}

/// Records `steps` states, returning each state and the journal length after
/// it was recorded.
fn record_steps(dir: &Path, steps: usize) -> Vec<(serde_json::Value, u64)> {
    let (mut store, mut m) = open(dir, never_compact());
    let n = m.create_session(label("s"));
    let mut target = n.block;
    let mut out = Vec::new();
    for i in 0..steps {
        target = m
            .split(target, Direction::Right, label(&format!("b{i}")))
            .unwrap();
        assert!(store.record(&m).unwrap());
        out.push((state(&m), store.journal_len()));
    }
    out
}

#[test]
fn crash_in_the_middle_of_a_journal_write_loses_only_that_record() {
    let src = test_dir("torn_src");
    let steps = record_steps(&src, 3);
    let snapshot = fs::read(src.join(SNAPSHOT_FILE)).unwrap();
    let journal = fs::read(src.join(JOURNAL_FILE)).unwrap();
    let (before, good_len) = (&steps[1].0, steps[1].1 as usize);
    assert_eq!(journal.len() as u64, steps[2].1);

    // Every cut inside the last record: its frame header, then its payload.
    for cut in good_len + 1..journal.len() {
        let dir = test_dir("torn");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(SNAPSHOT_FILE), &snapshot).unwrap();
        fs::write(dir.join(JOURNAL_FILE), &journal[..cut]).unwrap();

        let (mut store, mut m) = open(&dir, never_compact());
        assert_eq!(&state(&m), before, "cut at {cut}");
        assert_eq!(store.recovery().records_replayed, 2);
        assert_eq!(
            store.recovery().torn_bytes_discarded,
            (cut - good_len) as u64
        );
        // The torn bytes are gone, so new records follow whole ones.
        assert_eq!(
            fs::metadata(dir.join(JOURNAL_FILE)).unwrap().len(),
            good_len as u64
        );
        let b = m.blocks_in(Scope::Server)[0];
        m.set_label(b, label("after")).unwrap();
        store.record(&m).unwrap();
        drop(store);
        let (store, back) = open(&dir, never_compact());
        assert_eq!(state(&back), state(&m));
        assert_eq!(store.recovery().torn_bytes_discarded, 0);
    }
}

#[test]
fn a_bad_checksum_on_the_last_record_drops_it() {
    let dir = test_dir("bad_crc");
    let steps = record_steps(&dir, 2);
    let path = dir.join(JOURNAL_FILE);
    let mut journal = fs::read(&path).unwrap();
    let last = journal.len() - 2;
    journal[last] ^= 0x20;
    fs::write(&path, &journal).unwrap();

    let (store, m) = open(&dir, never_compact());
    assert_eq!(state(&m), steps[0].0);
    assert_eq!(
        store.recovery().torn_bytes_discarded,
        steps[1].1 - steps[0].1
    );
}

#[test]
fn a_checksummed_record_that_does_not_parse_is_corruption() {
    let dir = test_dir("bad_record");
    record_steps(&dir, 1);
    let path = dir.join(JOURNAL_FILE);
    let mut journal = fs::read(&path).unwrap();
    let payload = b"{\"seq\":2,\"ops\":[{\"explode\":1}]}";
    let len = (payload.len() as u32).to_le_bytes();
    journal.extend_from_slice(&len);
    journal.extend_from_slice(&crc32fast::hash(&len).to_le_bytes());
    journal.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    journal.extend_from_slice(payload);
    fs::write(&path, &journal).unwrap();

    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
    // Nothing was overwritten.
    assert_eq!(fs::read(&path).unwrap(), journal);
}

#[test]
fn compaction_writes_a_new_snapshot_and_empties_the_journal() {
    let dir = test_dir("compaction");
    let (mut store, mut m) = open(&dir, opts(600));
    let n = m.create_session(None);
    m.set_session_size_policy(
        n.session,
        Some(SizePolicy::Fixed(Size::new(60_000, 60_000))),
    )
    .unwrap();
    let mut target = n.block;
    let mut generations = vec![store.generation()];
    for i in 0..20 {
        let (d, back) = [
            (Direction::Down, Direction::Up),
            (Direction::Right, Direction::Left),
        ][i % 2];
        target = m.split(target, d, label(&format!("p{i}"))).unwrap();
        m.resize(target, back, 0.01).unwrap();
        store.record(&m).unwrap();
        assert!(
            store.journal_len() <= 600,
            "compacted once past the threshold"
        );
        generations.push(store.generation());
    }
    let last = *generations.last().unwrap();
    assert!(last >= 3, "compacted several times: {generations:?}");
    drop(store);

    let (store, back) = open(&dir, opts(600));
    assert_eq!(state(&back), state(&m));
    assert_eq!(store.generation(), last);

    // An explicit compaction leaves just a header in the journal.
    let (mut store, m) = (store, back);
    store.compact().unwrap();
    assert_eq!(store.generation(), last + 1);
    let header_len = store.journal_len();
    assert_eq!(
        fs::metadata(dir.join(JOURNAL_FILE)).unwrap().len(),
        header_len
    );
    drop(store);
    let (store, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
    assert_eq!(store.recovery().records_replayed, 0);
}

#[test]
fn crash_between_new_snapshot_and_new_journal_discards_the_stale_journal() {
    let dir = test_dir("compaction_crash");
    let (mut store, mut m) = open(&dir, never_compact());
    let n = m.create_session(None);
    m.split(n.block, Direction::Right, label("x")).unwrap();
    store.record(&m).unwrap();
    let old_journal = fs::read(dir.join(JOURNAL_FILE)).unwrap();
    store.compact().unwrap();
    drop(store);
    // As if the crash came after the snapshot's rename, before the journal's.
    fs::write(dir.join(JOURNAL_FILE), &old_journal).unwrap();

    let (store, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
    assert!(store.recovery().stale_journal_discarded);
    assert_eq!(store.recovery().records_replayed, 0);

    // Leftover temporary files from a crash mid-write are ignored and removed.
    drop(store);
    fs::write(dir.join(format!("{SNAPSHOT_FILE}.tmp")), b"{\"half").unwrap();
    let (_, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
    assert!(!dir.join(format!("{SNAPSHOT_FILE}.tmp")).exists());
}

#[test]
fn a_missing_journal_is_recreated() {
    let dir = test_dir("missing_journal");
    let (mut store, mut m) = open(&dir, never_compact());
    m.create_session(None);
    store.record(&m).unwrap();
    store.compact().unwrap();
    drop(store);
    fs::remove_file(dir.join(JOURNAL_FILE)).unwrap();
    let (store, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
    assert!(store.recovery().journal_recreated);
}

#[test]
fn other_format_versions_are_refused_and_left_alone() {
    let dir = test_dir("version");
    record_steps(&dir, 1);
    let snapshot_path = dir.join(SNAPSHOT_FILE);
    let journal_path = dir.join(JOURNAL_FILE);
    let snapshot = fs::read_to_string(&snapshot_path).unwrap();
    let journal = fs::read(&journal_path).unwrap();

    let current = format!("\"version\":{FORMAT_VERSION}");
    assert!(snapshot.contains(&current));
    let newer = snapshot.replace(&current, &format!("\"version\":{}", FORMAT_VERSION + 1));
    fs::write(&snapshot_path, &newer).unwrap();
    match Store::open::<()>(&dir, never_compact()).unwrap_err() {
        PersistError::UnsupportedVersion {
            found, supported, ..
        } => {
            assert_eq!(found, FORMAT_VERSION + 1);
            assert_eq!(supported, FORMAT_VERSION);
        }
        e => panic!("{e}"),
    }
    assert_eq!(fs::read_to_string(&snapshot_path).unwrap(), newer);
    assert_eq!(fs::read(&journal_path).unwrap(), journal);

    // The journal header carries the version too (bytes 8..12).
    fs::write(&snapshot_path, &snapshot).unwrap();
    let mut other = journal.clone();
    other[8..12].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
    fs::write(&journal_path, &other).unwrap();
    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(
        matches!(err, PersistError::UnsupportedVersion { .. }),
        "{err}"
    );
    assert_eq!(fs::read(&journal_path).unwrap(), other);

    // Not a snapshot at all.
    fs::write(&snapshot_path, b"garbage").unwrap();
    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
}

#[test]
fn an_invalid_saved_model_is_refused() {
    let dir = test_dir("invalid");
    record_steps(&dir, 1);
    let (mut store, _) = open(&dir, never_compact());
    store.compact().unwrap();
    drop(store);
    // Drop a block that a layout still holds.
    let path = dir.join(SNAPSHOT_FILE);
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    snapshot["blocks"].as_array_mut().unwrap().pop();
    fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Invalid(_)), "{err}");
}

#[test]
fn the_v1_snapshot_format_still_loads() {
    // A snapshot written by format version 1. If this test fails after a
    // model change, bump FORMAT_VERSION (and migrate) instead of editing it.
    let golden = include_str!("data/snapshot-v1.json");
    let dir = test_dir("golden");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(SNAPSHOT_FILE), golden).unwrap();
    let (mut store, m) = open(&dir, never_compact());
    assert_eq!(store.generation(), 7);
    let s = m.resolve_session("proj").unwrap();
    let session = m.session(s).unwrap();
    assert_eq!(session.windows().len(), 2);
    let w = m.window(session.active_window()).unwrap();
    assert_eq!(w.label().unwrap().as_str(), "edit");
    let blocks = w.layout().blocks();
    assert_eq!(blocks.len(), 2);
    assert_eq!(w.focused(), blocks[1]);
    assert_eq!(
        m.block(blocks[1]).unwrap().label().unwrap().as_str(),
        "tests"
    );
    let rects = w.layout().rects();
    assert!((rects[0].1.width - 0.625).abs() < 1e-12);

    // Writing it back gives the same file, plus fields added since.
    store.compact().unwrap();
    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(SNAPSHOT_FILE)).unwrap()).unwrap();
    let mut expected: serde_json::Value = serde_json::from_str(golden).unwrap();
    expected["generation"] = 8.into();
    // Window sizes came later (#130); older snapshots get the default.
    for w in expected["windows"].as_array_mut().unwrap() {
        w["size"] = serde_json::json!({ "cols": 80, "rows": 24 });
    }
    assert_eq!(written, expected);
}

#[cfg(unix)]
#[test]
fn files_are_0600_and_directories_0700() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

    let base = test_dir("perms");
    let dir = base.join("servers").join("default");
    let (mut store, mut m) = open(&dir, never_compact());
    m.create_session(None);
    store.record(&m).unwrap();
    store.compact().unwrap();
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&base.join("servers")), 0o700, "created parents too");
    assert_eq!(mode(&dir.join(SNAPSHOT_FILE)), 0o600);
    assert_eq!(mode(&dir.join(JOURNAL_FILE)), 0o600);
    drop(store);

    // Loose permissions from elsewhere are tightened on open, without
    // waiting for a compaction.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(dir.join(JOURNAL_FILE), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(dir.join(SNAPSHOT_FILE), fs::Permissions::from_mode(0o644)).unwrap();
    let (mut store, _) = open(&dir, never_compact());
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join(JOURNAL_FILE)), 0o600);
    assert_eq!(mode(&dir.join(SNAPSHOT_FILE)), 0o600);
    fs::set_permissions(dir.join(SNAPSHOT_FILE), fs::Permissions::from_mode(0o644)).unwrap();
    store.compact().unwrap();
    assert_eq!(mode(&dir.join(SNAPSHOT_FILE)), 0o600);
}

/// Small deterministic PRNG, as in the model tests.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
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
}

#[test]
fn random_operations_survive_restarts() {
    let dirs = [
        Direction::Left,
        Direction::Right,
        Direction::Up,
        Direction::Down,
    ];
    for seed in 1..=8u64 {
        let dir = test_dir(&format!("random_{seed}"));
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let options = || opts([2_000, 20_000, u64::MAX][(seed % 3) as usize]);
        let (mut store, mut m) = open(&dir, options());
        for step in 0..200 {
            let blocks: Vec<BlockId> = m.blocks_in(Scope::Server);
            let windows = m.windows_in(Scope::Server);
            let sessions: Vec<_> = m.sessions().map(|s| s.id()).collect();
            let d = dirs[rng.below(4)];
            match rng.below(10) {
                0 => {
                    m.create_session(None);
                }
                1 => {
                    if let Some(s) = rng.pick(&sessions) {
                        m.create_window(s, label(&format!("w{step}"))).unwrap();
                    }
                }
                2 | 3 => {
                    if let Some(b) = rng.pick(&blocks) {
                        // May not fit in the window.
                        let _ = m.split(b, d, None);
                    }
                }
                4 => {
                    if let Some(b) = rng.pick(&blocks) {
                        m.close_block(b).unwrap();
                    }
                }
                5 => {
                    if let Some(b) = rng.pick(&blocks) {
                        let _ = m.resize(b, d, rng.below(60) as f64 / 100.0 - 0.3);
                    }
                }
                6 => {
                    if let (Some(a), Some(b)) = (rng.pick(&blocks), rng.pick(&blocks)) {
                        let _ = m.move_block(a, b, d);
                    }
                }
                7 => {
                    if let (Some(a), Some(b)) = (rng.pick(&blocks), rng.pick(&blocks)) {
                        let _ = m.swap_blocks(a, b);
                    }
                }
                8 => {
                    if let Some(w) = rng.pick(&windows) {
                        m.select_window(w).unwrap();
                        let _ = m.focus_direction(w, d);
                        m.move_window(w, rng.below(4)).unwrap();
                    }
                }
                _ => {
                    if let Some(b) = rng.pick(&blocks) {
                        let l = (rng.below(2) == 0).then(|| format!("l{step}"));
                        m.set_label(b, l.as_deref().and_then(label)).unwrap();
                    }
                }
            }
            store.record(&m).unwrap();
            if rng.below(15) == 0 {
                drop(store);
                let (s, back) = open(&dir, options());
                assert_eq!(state(&back), state(&m), "seed {seed} step {step}");
                (store, m) = (s, back);
            }
        }
        drop(store);
        let (_, back) = open(&dir, options());
        assert_eq!(state(&back), state(&m), "seed {seed}");
    }
}

#[test]
fn duplicate_ids_in_a_snapshot_are_corruption() {
    let dir = test_dir("duplicate");
    record_steps(&dir, 1);
    let (mut store, _) = open(&dir, never_compact());
    store.compact().unwrap();
    drop(store);
    let path = dir.join(SNAPSHOT_FILE);
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let blocks = snapshot["blocks"].as_array_mut().unwrap();
    blocks.push(blocks[0].clone());
    fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
}

#[test]
fn damage_before_the_last_record_is_refused_not_truncated() {
    let dir = test_dir("mid_damage");
    let steps = record_steps(&dir, 3);
    let path = dir.join(JOURNAL_FILE);
    let mut journal = fs::read(&path).unwrap();
    // A byte inside record 2's payload; record 3 is whole after it.
    let inside_second = steps[0].1 as usize + 12;
    journal[inside_second] ^= 0x20;
    fs::write(&path, &journal).unwrap();

    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
    assert_eq!(fs::read(&path).unwrap(), journal);
}

#[test]
fn a_zero_filled_tail_is_a_torn_write() {
    let dir = test_dir("zero_tail");
    let steps = record_steps(&dir, 2);
    let path = dir.join(JOURNAL_FILE);
    let mut journal = fs::read(&path).unwrap();
    journal.extend_from_slice(&[0; 300]);
    fs::write(&path, &journal).unwrap();

    let (store, m) = open(&dir, never_compact());
    assert_eq!(state(&m), steps[1].0);
    assert_eq!(store.recovery().torn_bytes_discarded, 300);
}

#[test]
fn deep_layouts_read_back_from_journal_and_snapshot() {
    let dir = test_dir("deep");
    let (mut store, mut m) = open(&dir, never_compact());
    let n = m.create_session(None);
    let target = n.block;
    // A window big enough for a deep chain: each split leaves the original
    // block 95% of the space and nests it one level deeper.
    m.set_session_size_policy(
        n.session,
        Some(SizePolicy::Fixed(Size::new(60_000, 60_000))),
    )
    .unwrap();
    for i in 0..120 {
        let d = [Direction::Right, Direction::Down][i % 2];
        m.split(target, d, None).unwrap();
        m.set_divider(target, d, 0.95).unwrap();
    }
    let json = serde_json::to_string(&m).unwrap();
    assert!(
        serde_json::from_str::<serde_json::Value>(&json).is_err(),
        "deeper than serde_json's default limit"
    );
    store.record(&m).unwrap();
    drop(store);
    let (mut store, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
    store.compact().unwrap();
    drop(store);
    let (_, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
}

#[test]
fn a_change_too_large_for_the_journal_goes_into_a_snapshot() {
    let dir = test_dir("oversized");
    let (mut store, mut m) = open(&dir, opts(100));
    let header_len = store.journal_len();
    let n = m.create_session(label("big"));
    m.split(n.block, Direction::Right, None).unwrap();
    assert!(store.record(&m).unwrap());
    assert_eq!(store.generation(), 1);
    assert_eq!(store.journal_len(), header_len);
    drop(store);
    let (_, back) = open(&dir, opts(100));
    assert_eq!(state(&back), state(&m));
}

#[test]
fn a_failed_compaction_is_finished_before_the_next_append() {
    let dir = test_dir("failed_compaction");
    let (mut store, mut m) = open(&dir, never_compact());
    let n = m.create_session(None);
    store.record(&m).unwrap();
    // The new snapshot is written, then starting its journal fails.
    let blocker = dir.join(format!("{JOURNAL_FILE}.tmp"));
    fs::create_dir(&blocker).unwrap();
    assert!(store.compact().is_err());
    assert!(m.split(n.block, Direction::Down, label("x")).is_ok());
    assert!(store.record(&m).is_err(), "still blocked");
    fs::remove_dir(&blocker).unwrap();

    m.set_label(n.block, label("y")).unwrap();
    assert!(store.record(&m).unwrap());
    drop(store);
    let (store, back) = open(&dir, never_compact());
    assert_eq!(state(&back), state(&m));
    assert!(!store.recovery().stale_journal_discarded);
}

#[test]
fn refused_state_is_not_repaired() {
    let dir = test_dir("refused");
    record_steps(&dir, 2);
    let snapshot_path = dir.join(SNAPSHOT_FILE);
    let journal_path = dir.join(JOURNAL_FILE);
    // Add a session with no windows to the snapshot, so the restored model
    // is invalid, and tear the journal.
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    snapshot["sessions"] = serde_json::json!([{
        "id": SessionId::new().to_string(),
        "label": null,
        "windows": [],
        "active_window": WindowId::new().to_string(),
    }]);
    fs::write(&snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let mut journal = fs::read(&journal_path).unwrap();
    journal.truncate(journal.len() - 3);
    fs::write(&journal_path, &journal).unwrap();

    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Invalid(_)), "{err}");
    assert_eq!(fs::read(&journal_path).unwrap(), journal, "torn tail kept");

    // Same with a stale journal: it isn't replaced.
    snapshot["generation"] = 5.into();
    fs::write(&snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Invalid(_)), "{err}");
    assert_eq!(
        fs::read(&journal_path).unwrap(),
        journal,
        "stale journal kept"
    );
}

#[test]
fn a_damaged_length_before_the_last_record_is_refused() {
    let dir = test_dir("damaged_length");
    let steps = record_steps(&dir, 3);
    let path = dir.join(JOURNAL_FILE);
    let mut journal = fs::read(&path).unwrap();
    // Bit 16 of record 2's length: it would now run past the end of the file.
    journal[steps[0].1 as usize + 2] ^= 0x01;
    fs::write(&path, &journal).unwrap();

    let err = Store::open::<()>(&dir, never_compact()).unwrap_err();
    assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
    assert_eq!(fs::read(&path).unwrap(), journal);
}

#[test]
fn an_unchanged_model_still_finishes_a_failed_compaction() {
    let dir = test_dir("unchanged_after_failure");
    // Every change is too large for this journal, so it goes to a snapshot.
    let (mut store, mut m) = open(&dir, opts(100));
    let blocker = dir.join(format!("{JOURNAL_FILE}.tmp"));
    fs::create_dir(&blocker).unwrap();
    let n = m.create_session(label("gone"));
    // The new snapshot lands, then starting its journal fails.
    assert!(store.record(&m).is_err());
    // The caller rolls back, so there is nothing new to record.
    m.close_session(n.session).unwrap();
    fs::remove_dir(&blocker).unwrap();
    assert!(!store.record(&m).unwrap());
    drop(store);

    let (_, back) = open(&dir, opts(100));
    assert_eq!(state(&back), state(&m));
    assert_eq!(back.sessions().count(), 0);
}
