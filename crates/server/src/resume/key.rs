//! The resume journal's key: 32 random bytes that seal each journal entry
//! with ChaCha20-Poly1305 (see [`super::journal`]), so a copy of the state
//! directory doesn't carry saved commands in the clear.
//!
//! The key lives in the OS keystore, one per server state directory: the
//! Secret Service (GNOME Keyring, KWallet, KeePassXC) over the session bus
//! on Linux and the BSDs, the login keychain on macOS. It is made on first
//! use. Nothing here ever asks the user anything: a keystore that is
//! locked, would prompt, or doesn't answer within [`TIMEOUT`] can't give
//! the key *now*, and program resume waits for it ([`Resolution::Waiting`]).
//!
//! Where there is no keystore at all (no session bus, no Secret Service
//! provider on it, or one with no default collection, which it can't make
//! without a prompt), the key goes in [`KEY_FILE`] next to the journal
//! instead:
//! mode 0600, one line, `baud-resume-key chacha20-poly1305 ` and the key
//! in lowercase hex, checked like the journal on load. That keeps one
//! journal format, but a copy of the whole state directory then holds both
//! the journal and its key; the log says so at every start. A server
//! started with [`KeyChoice::File`] uses the file even when a keystore
//! exists.
//!
//! When a keystore key takes over from a key file (a keystore appeared),
//! the journal is read with the file's key, sealed again under the
//! keystore's, and the file removed. A journal sealed under a keystore key
//! is never given up because the keystore can't be reached on one start:
//! resume waits for it instead.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use zeroize::Zeroizing;

/// The key file's name in the server's state directory, used only where
/// there is no keystore or [`KeyChoice::File`] asks for it.
pub const KEY_FILE: &str = "resume.key";
/// How long a keystore may take to answer before it counts as not ready.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// The key's length in bytes.
pub const KEY_LEN: usize = 32;

const PREFIX: &str = "baud-resume-key chacha20-poly1305 ";
const CHECK_LABEL: &[u8] = b"baud resume journal key check v1";

/// Where a key is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The OS keystore.
    Keystore,
    /// [`KEY_FILE`] in the state directory.
    File,
}

impl Source {
    /// The byte a sealed journal's header records it as.
    pub(super) fn to_byte(self) -> u8 {
        match self {
            Self::Keystore => 1,
            Self::File => 2,
        }
    }

    pub(super) fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Keystore),
            2 => Some(Self::File),
            _ => None,
        }
    }
}

/// A journal key, wiped from memory when dropped. Debug output never shows
/// it.
#[derive(Clone)]
pub struct JournalKey {
    bytes: Zeroizing<[u8; KEY_LEN]>,
    source: Source,
}

impl JournalKey {
    /// A new random key from the OS CSPRNG.
    pub fn generate(source: Source) -> io::Result<Self> {
        let mut bytes = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::fill(&mut bytes[..])
            .map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
        Ok(Self { bytes, source })
    }

    /// A key from its bytes, or `None` if they aren't [`KEY_LEN`] long.
    pub fn from_bytes(bytes: &[u8], source: Source) -> Option<Self> {
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        out.copy_from_slice(bytes.get(..KEY_LEN).filter(|_| bytes.len() == KEY_LEN)?);
        Some(Self { bytes: out, source })
    }

    /// The key's bytes, to hand to a keystore or the cipher.
    pub fn expose(&self) -> &[u8; KEY_LEN] {
        &self.bytes
    }

    /// Where it is kept.
    pub fn source(&self) -> Source {
        self.source
    }

    /// Eight bytes that tell keys apart without saying anything about
    /// them: the start of an HMAC-SHA-256 of a fixed label under the key.
    /// A sealed journal's header carries it, so a journal sealed under
    /// another key is recognised before anything is decrypted.
    pub fn check(&self) -> [u8; 8] {
        let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, &self.bytes[..]);
        let tag = aws_lc_rs::hmac::sign(&key, CHECK_LABEL);
        tag.as_ref()[..8]
            .try_into()
            .expect("a SHA-256 tag has 8 bytes")
    }
}

impl fmt::Debug for JournalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalKey")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// What a keystore answered.
#[derive(Debug)]
pub enum Fetch {
    /// The key, stored or just made and stored.
    Key(JournalKey),
    /// There is a keystore, but it can't give the key now: locked, it
    /// would prompt, it failed or it didn't answer. Says why.
    NotNow(String),
    /// There is no keystore on this system. Says why.
    Absent(String),
}

/// An OS keystore the journal key can live in.
pub trait Keystore: Send + Sync + fmt::Debug {
    /// What to call it in the log.
    fn name(&self) -> &str;

    /// The key stored under `id`, or a new one ([`JournalKey::generate`],
    /// [`Source::Keystore`]) stored there now. Must never prompt the user,
    /// and should give up after about [`TIMEOUT`].
    fn get_or_create(&self, id: &str) -> Fetch;
}

/// Where the server keeps the journal key.
#[derive(Clone, Debug)]
pub enum KeyChoice {
    /// In this keystore, or in [`KEY_FILE`] if the system has none.
    Keystore(Arc<dyn Keystore>),
    /// In [`KEY_FILE`], even if the system has a keystore.
    File,
}

impl KeyChoice {
    /// The platform's keystore: the Secret Service on Linux and the BSDs,
    /// the login keychain on macOS.
    pub fn os() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Keystore(Arc::new(keychain::Keychain))
        }
        #[cfg(all(target_vendor = "apple", not(target_os = "macos")))]
        {
            Self::Keystore(Arc::new(NoKeystore))
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            Self::Keystore(Arc::new(secret_service::SecretService))
        }
    }
}

impl Default for KeyChoice {
    fn default() -> Self {
        Self::os()
    }
}

/// The keys a journal is opened with.
#[derive(Debug)]
pub struct Keys {
    /// The key new entries are sealed under.
    pub seal: JournalKey,
    /// Keys a journal may have been sealed under before, read once and
    /// then replaced by `seal`.
    pub old: Vec<JournalKey>,
    /// Things to log.
    pub notes: Vec<String>,
    /// A key file to remove once the journal is sealed under `seal`.
    pub retire: Option<PathBuf>,
}

/// What looking for the key found.
#[derive(Debug)]
pub enum Resolution {
    /// The journal can be opened.
    Ready(Keys),
    /// Not yet: program resume waits. Says why.
    Waiting(String),
}

/// Where no keystore backend is built (Apple platforms other than macOS,
/// which aren't server targets).
#[cfg(all(target_vendor = "apple", not(target_os = "macos")))]
#[derive(Debug)]
struct NoKeystore;

#[cfg(all(target_vendor = "apple", not(target_os = "macos")))]
impl Keystore for NoKeystore {
    fn name(&self) -> &str {
        "the OS keystore"
    }

    fn get_or_create(&self, _id: &str) -> Fetch {
        Fetch::Absent("no keystore backend on this platform".into())
    }
}

/// Finds the journal key of the server whose state directory is `dir`, as
/// `choice` says, making one if there is none. Only a failure to write a
/// key file is an error.
pub fn resolve(choice: &KeyChoice, dir: &Path, uid: u32) -> io::Result<Resolution> {
    resolve_unless(choice, dir, uid, &|| false)
}

/// As [`resolve`], but writes no key file once `stopped` says so: the
/// server is shutting down, and the keystore may have gone with the
/// session.
pub(super) fn resolve_unless(
    choice: &KeyChoice,
    dir: &Path,
    uid: u32,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Resolution> {
    let path = dir.join(KEY_FILE);
    let store = match choice {
        KeyChoice::File => {
            let mut notes = Vec::new();
            let seal = file_key(&path, uid, &mut notes)?;
            return Ok(Resolution::Ready(Keys {
                seal,
                old: Vec::new(),
                notes,
                retire: None,
            }));
        }
        KeyChoice::Keystore(store) => store,
    };
    match store.get_or_create(&dir.to_string_lossy()) {
        Fetch::Key(mut seal) => {
            seal.source = Source::Keystore;
            let mut notes = Vec::new();
            let (old, retire) = match load_file(&path, uid) {
                Ok(Some(key)) => (vec![key], Some(path)),
                Ok(None) => (Vec::new(), None),
                Err(why) => {
                    notes.push(format!("{} not used: {why}", path.display()));
                    (Vec::new(), None)
                }
            };
            Ok(Resolution::Ready(Keys {
                seal,
                old,
                notes,
                retire,
            }))
        }
        Fetch::NotNow(why) => Ok(Resolution::Waiting(format!(
            "{} can't give the journal key yet: {why}",
            store.name()
        ))),
        Fetch::Absent(why) => {
            if super::journal::sealed_with(dir, uid) == Some(Source::Keystore) {
                return Ok(Resolution::Waiting(format!(
                    "the journal was sealed under a key in the OS keystore, and {} isn't \
                     there now ({why})",
                    store.name()
                )));
            }
            if stopped() {
                return Ok(Resolution::Waiting("the server is stopping".into()));
            }
            let mut notes = vec![format!(
                "no OS keystore ({why}): the resume journal's key is kept in {}, so a copy of \
                 the state directory can unseal the journal",
                path.display()
            )];
            let seal = file_key(&path, uid, &mut notes)?;
            Ok(Resolution::Ready(Keys {
                seal,
                old: Vec::new(),
                notes,
                retire: None,
            }))
        }
    }
}

/// The key in `path`, or a new one written there. A file that can't be
/// trusted is replaced, and the journal sealed under it with it.
fn file_key(path: &Path, uid: u32, notes: &mut Vec<String>) -> io::Result<JournalKey> {
    match load_file(path, uid) {
        Ok(Some(key)) => return Ok(key),
        Ok(None) => {}
        Err(why) => notes.push(format!(
            "{} not used: {why}; it is replaced, and nothing sealed under it resumes",
            path.display()
        )),
    }
    let key = JournalKey::generate(Source::File)?;
    write_file(path, &key)?;
    Ok(key)
}

/// The key in `path`: `None` if there is no file, `Err` saying why if it
/// can't be trusted or read.
fn load_file(path: &Path, uid: u32) -> Result<Option<JournalKey>, String> {
    // Non-blocking, so a FIFO in its place can't hang the start; no links.
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if let Some(why) = untrusted(&file, uid) {
        return Err(why);
    }
    let mut text = Zeroizing::new(String::new());
    file.take(256)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    let hex = text
        .strip_prefix(PREFIX)
        .map(|rest| rest.trim_end_matches('\n'))
        .ok_or("not a Baud resume journal key")?;
    decode_hex(hex)
        .map(|bytes| JournalKey {
            bytes,
            source: Source::File,
        })
        .map(Some)
        .ok_or_else(|| "malformed key".to_owned())
}

/// Why `file` can't be trusted with a secret, if it can't: it must be a
/// regular file the server's user owns that nobody else can open.
pub(super) fn untrusted(file: &File, uid: u32) -> Option<String> {
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return Some(e.to_string()),
    };
    let mode = meta.mode() & 0o7777;
    if !meta.is_file() {
        Some("it isn't a regular file".to_owned())
    } else if meta.uid() != uid {
        Some(format!("it belongs to uid {}", meta.uid()))
    } else if mode & 0o077 != 0 {
        Some(format!("its mode {mode:04o} lets others open it"))
    } else {
        None
    }
}

/// Writes `key` to a new 0600 file and renames it over `path`, fsyncing
/// both.
fn write_file(path: &Path, key: &JournalKey) -> io::Result<()> {
    let mut line = Zeroizing::new(String::with_capacity(PREFIX.len() + 2 * KEY_LEN + 1));
    line.push_str(PREFIX);
    for b in key.bytes.iter() {
        line.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        line.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    line.push('\n');
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
    let tmp = dir.join(format!(
        ".{KEY_FILE}.tmp.{:016x}",
        u64::from_le_bytes(suffix)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let written = file
        .write_all(line.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path))
        .and_then(|()| File::open(dir)?.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

fn decode_hex(hex: &str) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    let b = hex.as_bytes();
    if b.len() != 2 * KEY_LEN {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    for (i, [hi, lo]) in b.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (digit(*hi)? << 4) | digit(*lo)?;
    }
    Some(out)
}

/// The Secret Service (freedesktop.org) over the session bus: GNOME
/// Keyring, KWallet, KeePassXC.
#[cfg(not(target_vendor = "apple"))]
mod secret_service {
    use std::collections::HashMap;

    use ::secret_service::{EncryptionType, Error};
    use zeroize::Zeroizing;

    use super::{Fetch, JournalKey, Source, TIMEOUT};

    /// The key's item: found by these attributes in any collection, made
    /// in the default one.
    const APPLICATION: (&str, &str) = ("application", "baud");
    const KIND: (&str, &str) = ("baud-key", "resume-journal");
    const STATE_DIR: &str = "state-dir";

    #[derive(Debug)]
    pub struct SecretService;

    impl super::Keystore for SecretService {
        fn name(&self) -> &str {
            "the Secret Service"
        }

        fn get_or_create(&self, id: &str) -> Fetch {
            // Its own small runtime: this runs on the daemon's start and on
            // the thread that waits for the key, never inside Tokio.
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => return Fetch::NotNow(format!("no runtime to ask it with: {e}")),
            };
            rt.block_on(async {
                tokio::time::timeout(TIMEOUT, fetch(id))
                    .await
                    .unwrap_or_else(|_| {
                        Fetch::NotNow(format!("it didn't answer in {} s", TIMEOUT.as_secs()))
                    })
            })
        }
    }

    async fn fetch(id: &str) -> Fetch {
        let ss = match ::secret_service::SecretService::connect(EncryptionType::Dh).await {
            Ok(ss) => ss,
            Err(e) => return classify(e),
        };
        let attributes = HashMap::from([APPLICATION, KIND, (STATE_DIR, id)]);
        let found = match ss.search_items(attributes.clone()).await {
            Ok(found) => found,
            Err(e) => return classify(e),
        };
        if let Some(item) = found.unlocked.first() {
            return match item.get_secret().await.map(Zeroizing::new) {
                Ok(secret) => JournalKey::from_bytes(&secret, Source::Keystore)
                    .map_or_else(|| Fetch::NotNow("its key is malformed".into()), Fetch::Key),
                Err(e) => classify(e),
            };
        }
        // Unlocking would prompt: wait until the user unlocks it.
        if !found.locked.is_empty() {
            return Fetch::NotNow("the key's collection is locked".into());
        }
        // A provider with no default collection (GNOME Keyring on a host
        // nobody ever logged in to graphically) can't make one without a
        // prompt, so nothing will unlock: as good as no keystore.
        let collection = match ss.get_default_collection().await {
            Ok(c) => c,
            Err(Error::NoResult) => return Fetch::Absent("it has no default collection".into()),
            Err(e) => return classify(e),
        };
        match collection.is_locked().await {
            Ok(false) => {}
            Ok(true) => return Fetch::NotNow("its default collection is locked".into()),
            Err(e) => return classify(e),
        }
        let key = match JournalKey::generate(Source::Keystore) {
            Ok(k) => k,
            Err(e) => return Fetch::NotNow(e.to_string()),
        };
        let label = format!("Baud resume journal key ({id})");
        match collection
            .create_item(
                &label,
                attributes,
                key.expose(),
                false,
                "application/octet-stream",
            )
            .await
        {
            Ok(_) => Fetch::Key(key),
            Err(e) => classify(e),
        }
    }

    /// No bus, or no provider on it, is no keystore; anything else is one
    /// that can't answer now.
    fn classify(e: Error) -> Fetch {
        use zbus::fdo;
        let absent = match &e {
            Error::Unavailable => true,
            Error::Zbus(zbus::Error::Connection(..) | zbus::Error::Address(_)) => true,
            Error::Zbus(zbus::Error::InputOutput(_)) => true,
            Error::Zbus(zbus::Error::FDO(e)) => is_absent(e),
            Error::ZbusFdo(e) => is_absent(e),
            Error::Zbus(zbus::Error::MethodError(name, ..)) => {
                name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown"
            }
            _ => false,
        };
        fn is_absent(e: &fdo::Error) -> bool {
            matches!(
                e,
                fdo::Error::ServiceUnknown(_) | fdo::Error::NameHasNoOwner(_)
            )
        }
        if absent {
            Fetch::Absent(e.to_string())
        } else {
            Fetch::NotNow(e.to_string())
        }
    }
}

/// The login keychain on macOS.
#[cfg(target_os = "macos")]
mod keychain {
    use std::collections::BTreeMap;
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::sync::{Mutex, Once, PoisonError};
    use std::thread;

    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::passwords::{get_generic_password, set_generic_password};
    use zeroize::Zeroizing;

    use super::{Fetch, JournalKey, Source, TIMEOUT};

    const SERVICE: &str = "Baud resume journal key";
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const ERR_SEC_NO_SUCH_KEYCHAIN: i32 = -25294;
    const ERR_SEC_NO_DEFAULT_KEYCHAIN: i32 = -25307;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

    /// Lookups still waiting for the keychain, by state directory, so a
    /// retry waits on its own instead of starting another.
    static PENDING: Mutex<BTreeMap<String, Receiver<Fetch>>> = Mutex::new(BTreeMap::new());
    static NO_UI: Once = Once::new();

    #[derive(Debug)]
    pub struct Keychain;

    impl super::Keystore for Keychain {
        fn name(&self) -> &str {
            "the login keychain"
        }

        fn get_or_create(&self, id: &str) -> Fetch {
            let pending = PENDING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(id);
            let rx = pending.unwrap_or_else(|| {
                let (tx, rx) = mpsc::channel();
                let id = id.to_owned();
                // The Security framework can block for a long time, so it
                // runs on its own thread.
                let _ = thread::Builder::new()
                    .name("baud-keychain".into())
                    .spawn(move || {
                        let _ = tx.send(fetch(&id));
                    });
                rx
            });
            // Not holding the lock: lookups of other servers go on.
            match rx.recv_timeout(TIMEOUT) {
                Ok(fetched) => fetched,
                Err(RecvTimeoutError::Timeout) => {
                    PENDING
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id.to_owned(), rx);
                    Fetch::NotNow(format!("it didn't answer in {} s", TIMEOUT.as_secs()))
                }
                Err(RecvTimeoutError::Disconnected) => Fetch::NotNow("the lookup failed".into()),
            }
        }
    }

    fn fetch(id: &str) -> Fetch {
        // Never a dialog: a locked keychain, or an item whose access list
        // doesn't trust this binary (a rebuilt one, say), fails at once
        // with errSecInteractionNotAllowed instead. Process-wide, and left
        // off: the server never wants keychain UI.
        NO_UI.call_once(|| {
            if let Ok(lock) = SecKeychain::disable_user_interaction() {
                std::mem::forget(lock);
            }
        });
        match get_generic_password(SERVICE, id).map(Zeroizing::new) {
            Ok(secret) => JournalKey::from_bytes(&secret, Source::Keystore)
                .map_or_else(|| Fetch::NotNow("its key is malformed".into()), Fetch::Key),
            Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => {
                let key = match JournalKey::generate(Source::Keystore) {
                    Ok(k) => k,
                    Err(e) => return Fetch::NotNow(e.to_string()),
                };
                match set_generic_password(SERVICE, id, key.expose()) {
                    Ok(()) => Fetch::Key(key),
                    Err(e) => classify(e),
                }
            }
            Err(e) => classify(e),
        }
    }

    fn classify(e: security_framework::base::Error) -> Fetch {
        match e.code() {
            ERR_SEC_NO_SUCH_KEYCHAIN | ERR_SEC_NO_DEFAULT_KEYCHAIN => Fetch::Absent(e.to_string()),
            ERR_SEC_INTERACTION_NOT_ALLOWED => Fetch::NotNow(format!(
                "it is locked, or would ask before giving the key ({e})"
            )),
            _ => Fetch::NotNow(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("baud-key-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            Self(p)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn uid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    /// A keystore that answers what it is told to.
    #[derive(Debug, Default)]
    struct Fake {
        answer: Mutex<Option<Fetch>>,
        asked: Mutex<Vec<String>>,
    }

    impl Fake {
        fn answering(f: Fetch) -> Arc<Self> {
            Arc::new(Self {
                answer: Mutex::new(Some(f)),
                ..Self::default()
            })
        }
    }

    impl Keystore for Fake {
        fn name(&self) -> &str {
            "the fake keystore"
        }

        fn get_or_create(&self, id: &str) -> Fetch {
            self.asked.lock().unwrap().push(id.to_owned());
            self.answer
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Fetch::NotNow("asked twice".into()))
        }
    }

    fn ready(r: Resolution) -> Keys {
        match r {
            Resolution::Ready(k) => k,
            Resolution::Waiting(why) => panic!("waiting: {why}"),
        }
    }

    #[test]
    fn keys_are_random_redacted_and_checked() {
        let a = JournalKey::generate(Source::File).unwrap();
        let b = JournalKey::generate(Source::File).unwrap();
        assert_ne!(a.expose(), b.expose());
        assert_ne!(a.check(), b.check());
        let again = JournalKey::from_bytes(a.expose(), Source::Keystore).unwrap();
        assert_eq!(again.check(), a.check());
        assert!(JournalKey::from_bytes(&[0; 31], Source::File).is_none());
        assert!(JournalKey::from_bytes(&[0; 33], Source::File).is_none());
        let shown = format!("{a:?}");
        let hex: String = a.expose()[..4].iter().map(|b| format!("{b:02x}")).collect();
        assert!(!shown.contains(&hex) && !shown.contains(&format!("{}", a.expose()[0])));
    }

    #[test]
    fn the_file_key_is_made_once_and_kept_private() {
        let d = Dir::new("file");
        let first = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap());
        assert_eq!(first.seal.source(), Source::File);
        assert!(first.notes.is_empty() && first.old.is_empty() && first.retire.is_none());
        let path = d.0.join(KEY_FILE);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(PREFIX) && text.ends_with('\n'));
        let second = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap());
        assert_eq!(second.seal.expose(), first.seal.expose());
        // No temporary file left behind.
        assert_eq!(fs::read_dir(&d.0).unwrap().count(), 1);
    }

    #[test]
    fn an_untrusted_or_malformed_key_file_is_replaced() {
        let d = Dir::new("untrusted");
        let path = d.0.join(KEY_FILE);
        let first = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let second = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap());
        assert_ne!(second.seal.expose(), first.seal.expose());
        assert!(second.notes[0].contains("0640"), "{:?}", second.notes);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::write(&path, "baud-resume-key chacha20-poly1305 zz\n").unwrap();
        let third = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap());
        assert!(third.notes[0].contains("malformed"), "{:?}", third.notes);

        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        let fourth = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap());
        assert!(!fourth.notes.is_empty());
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());

        // Another user's file, as far as the check knows.
        let other = resolve(&KeyChoice::File, &d.0, uid().wrapping_add(1)).unwrap();
        assert!(ready(other).notes[0].contains("belongs to uid"));
    }

    #[test]
    fn a_keystore_key_is_used_by_state_directory() {
        let d = Dir::new("keystore");
        let key = JournalKey::generate(Source::Keystore).unwrap();
        let store = Fake::answering(Fetch::Key(key.clone()));
        let keys = ready(resolve(&KeyChoice::Keystore(store.clone()), &d.0, uid()).unwrap());
        assert_eq!(keys.seal.expose(), key.expose());
        assert_eq!(keys.seal.source(), Source::Keystore);
        assert!(keys.old.is_empty() && keys.retire.is_none() && keys.notes.is_empty());
        assert_eq!(*store.asked.lock().unwrap(), [d.0.to_string_lossy()]);
        // No key file is made.
        assert!(!d.0.join(KEY_FILE).exists());
    }

    #[test]
    fn a_keystore_key_takes_over_from_a_key_file() {
        let d = Dir::new("takeover");
        let file = ready(resolve(&KeyChoice::File, &d.0, uid()).unwrap()).seal;
        let key = JournalKey::generate(Source::Keystore).unwrap();
        let store = Fake::answering(Fetch::Key(key.clone()));
        let keys = ready(resolve(&KeyChoice::Keystore(store), &d.0, uid()).unwrap());
        assert_eq!(keys.seal.expose(), key.expose());
        assert_eq!(keys.old.len(), 1);
        assert_eq!(keys.old[0].expose(), file.expose());
        assert_eq!(keys.retire, Some(d.0.join(KEY_FILE)));
    }

    #[test]
    fn a_locked_keystore_waits() {
        let d = Dir::new("locked");
        let store = Fake::answering(Fetch::NotNow("its default collection is locked".into()));
        match resolve(&KeyChoice::Keystore(store), &d.0, uid()).unwrap() {
            Resolution::Waiting(why) => {
                assert!(
                    why.contains("fake keystore") && why.contains("locked"),
                    "{why}"
                );
            }
            Resolution::Ready(_) => panic!("ready while locked"),
        }
        assert!(!d.0.join(KEY_FILE).exists());
    }

    #[test]
    fn a_keystore_sealed_journal_waits_for_an_absent_keystore() {
        let d = Dir::new("absent-sealed");
        let key = JournalKey::generate(Source::Keystore).unwrap();
        let keys = Keys {
            seal: key,
            old: Vec::new(),
            notes: Vec::new(),
            retire: None,
        };
        drop(super::super::journal::Journal::open(&d.0, uid(), &keys).unwrap());
        let store = Fake::answering(Fetch::Absent("no session bus".into()));
        match resolve(&KeyChoice::Keystore(store), &d.0, uid()).unwrap() {
            Resolution::Waiting(why) => assert!(
                why.contains("sealed under a key in the OS keystore"),
                "{why}"
            ),
            Resolution::Ready(_) => panic!("gave up a keystore-sealed journal"),
        }
        assert!(!d.0.join(KEY_FILE).exists());
        // Nor does a server that is stopping write one.
        let e = Dir::new("absent-stopping");
        let store = Fake::answering(Fetch::Absent("no session bus".into()));
        let r = resolve_unless(&KeyChoice::Keystore(store), &e.0, uid(), &|| true).unwrap();
        assert!(matches!(r, Resolution::Waiting(_)));
        assert!(!e.0.join(KEY_FILE).exists());
    }

    #[test]
    fn no_keystore_falls_back_to_the_file_and_says_so() {
        let d = Dir::new("absent");
        let store = Fake::answering(Fetch::Absent("no session bus".into()));
        let keys = ready(resolve(&KeyChoice::Keystore(store), &d.0, uid()).unwrap());
        assert_eq!(keys.seal.source(), Source::File);
        assert!(keys.notes[0].contains("no OS keystore (no session bus)"));
        assert!(d.0.join(KEY_FILE).exists());
    }
}
