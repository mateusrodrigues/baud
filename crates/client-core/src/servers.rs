//! What a client keeps to reach servers over the network: this device's
//! key, and the servers it has paired with, their host keys and addresses.
//!
//! Both are files in one directory, the client's part of this machine's
//! state directory (`<state base>/hosts/<machine key>/client`, see
//! [`baud_proto::local`]), so every client on the machine shares them and
//! two machines with one home directory don't share a key:
//!
//! - `device_key`: a [`baud_auth::key_file`], created on first use. Servers
//!   list its public half in their authorized_devices.
//! - `servers.json`: the paired servers ([`SavedServer`]).
//!
//! The host keys in `servers.json` are the pins that decide which server a
//! client trusts, so it is only read if it belongs to this user and nobody
//! else can write to it. A file that can't be read, or that a newer version
//! wrote, is an error: it is never replaced with an empty one. Both files
//! are 0600 in a 0700 directory. Moving the key into the OS keystore comes
//! later.

use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use baud_auth::key_file::{self, Kind};
use baud_auth::pairing::Address;
use baud_auth::{PublicKey, SigningKey};
use baud_proto::local;
use baud_transport::rotation::Rotation;
use serde::{Deserialize, Serialize};

const DEVICE_KEY: &str = "device_key";
const SERVERS: &str = "servers.json";
/// Held while `servers.json` is changed.
const LOCK: &str = "servers.lock";
const VERSION: u32 = 1;
/// The port an address without one gets.
const DEFAULT_PORT: u16 = baud_transport::DEFAULT_PORT;
/// The most host keys kept for a server. It has more than one only if it
/// rotates its key several times before the client connects again.
const MAX_KEYS: usize = 8;
/// The largest `servers.json` read.
const MAX_LEN: u64 = 1 << 20;

/// A server this device has paired with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedServer {
    /// What this client calls it: a [valid name](is_valid_name), and no
    /// other saved server's.
    pub name: String,
    /// The host keys it may present, the newest last. Never empty. There is
    /// more than one only between a host key's rotation and the first
    /// connection to the server with its new key.
    pub keys: Vec<PublicKey>,
    /// Where it may be reached, the best first. Never empty.
    pub addresses: Vec<Address>,
}

/// Whether `name` can name a saved server: the rule for a server's own name
/// ([`local::is_valid_server_name`]).
pub fn is_valid_name(name: &str) -> bool {
    local::is_valid_server_name(name)
}

/// What to call a server that is being saved.
#[derive(Clone, Copy, Debug)]
pub enum Name<'a> {
    /// This, whatever had the name before: the person chose it.
    Exactly(&'a str),
    /// Something like this, usually what the server calls itself: cleaned
    /// up, and numbered if another server has the name.
    Like(&'a str),
}

/// Why the files couldn't be used.
#[derive(Debug)]
pub enum StoreError {
    /// The environment doesn't say where home is, or the machine has no ID.
    NoDirectory,
    Io(PathBuf, io::Error),
    /// The file is there, but not to be trusted or not understood.
    Bad(PathBuf, String),
    /// Not a name a server can have.
    Name(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDirectory => f.write_str(
                "cannot tell where to keep this device's key: home or the machine ID \
                 can't be found",
            ),
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Bad(path, why) => write!(f, "{}: {why}", path.display()),
            Self::Name(name) => write!(
                f,
                "invalid server name {name:?}: use 1 to 64 letters, digits, '-', '_' and '.', \
                 not starting with '.'"
            ),
        }
    }
}

impl std::error::Error for StoreError {}

/// The files, in one directory.
#[derive(Clone, Debug)]
pub struct Servers {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    version: u32,
    servers: Vec<OnDiskServer>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OnDiskServer {
    name: String,
    keys: Vec<String>,
    addresses: Vec<String>,
}

impl Servers {
    /// This user's, on this machine.
    pub fn of_this_user() -> Result<Self, StoreError> {
        let base =
            local::state_base_from(&|key| std::env::var_os(key)).ok_or(StoreError::NoDirectory)?;
        let machine = local::machine_key().ok_or(StoreError::NoDirectory)?;
        Ok(Self::at(local::host_dir(&base, &machine).join("client")))
    }

    /// Those in `dir`, which is created when something is saved.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The file the servers are in, for an app that follows its changes. It
    /// may not be there yet.
    pub fn file(&self) -> PathBuf {
        self.dir.join(SERVERS)
    }

    /// This device's key, made on first use.
    pub fn device_key(&self) -> Result<SigningKey, StoreError> {
        self.make_dir()?;
        let path = self.dir.join(DEVICE_KEY);
        key_file::load_or_create(&path, Kind::Device).map_err(|e| StoreError::Io(path, e))
    }

    /// Every saved server, in the order they were first saved.
    pub fn list(&self) -> Result<Vec<SavedServer>, StoreError> {
        let path = self.file();
        match read(&path)? {
            Some(text) => parse(&text).map_err(|why| StoreError::Bad(path, why)),
            None => Ok(Vec::new()),
        }
    }

    /// Saves a server with host key `key`, reachable at `addresses`
    /// (best first; not empty). A server saved before with that key is
    /// replaced, and keeps its name unless `name` is another
    /// [`Name::Exactly`].
    pub fn save(
        &self,
        key: PublicKey,
        addresses: Vec<Address>,
        name: Name<'_>,
    ) -> Result<SavedServer, StoreError> {
        if let Name::Exactly(name) = name
            && !is_valid_name(name)
        {
            return Err(StoreError::Name(name.to_owned()));
        }
        let _lock = self.lock()?;
        let mut servers = self.list()?;
        let at = servers.iter().position(|s| s.keys.contains(&key));
        let known = at.map(|i| servers.remove(i));
        let name = match (name, known) {
            (Name::Exactly(name), _) => {
                servers.retain(|s| s.name != name);
                name.to_owned()
            }
            (Name::Like(_), Some(known)) => known.name,
            (Name::Like(name), None) => free_name(name, &servers),
        };
        let saved = SavedServer {
            name,
            keys: vec![key],
            addresses,
        };
        let at = at.unwrap_or(servers.len()).min(servers.len());
        servers.insert(at, saved.clone());
        self.write(&servers)?;
        Ok(saved)
    }

    /// The saved server called `name`.
    pub fn get(&self, name: &str) -> Result<Option<SavedServer>, StoreError> {
        Ok(self.list()?.into_iter().find(|s| s.name == name))
    }

    /// Forgets the server called `name`, and returns what was saved. The
    /// server still trusts this device: only `devices.revoke` there ends
    /// that.
    pub fn remove(&self, name: &str) -> Result<Option<SavedServer>, StoreError> {
        let _lock = self.lock()?;
        let mut servers = self.list()?;
        let Some(at) = servers.iter().position(|s| s.name == name) else {
            return Ok(None);
        };
        let removed = servers.remove(at);
        self.write(&servers)?;
        Ok(Some(removed))
    }

    /// A server said that it replaced its host key. Trusts the new key too,
    /// if a key saved for that server signed the change. False, with
    /// nothing changed, if not. Only the newest [`MAX_KEYS`] are kept, so a
    /// server can't fill the file it shares with the others.
    pub fn rotated(&self, rotation: &Rotation) -> Result<bool, StoreError> {
        let _lock = self.lock()?;
        let mut servers = self.list()?;
        let Some(server) = servers
            .iter_mut()
            .find(|s| rotation.verify(&s.keys).is_ok())
        else {
            return Ok(false);
        };
        if !server.keys.contains(&rotation.key) {
            server.keys.push(rotation.key.clone());
            let old = server.keys.len().saturating_sub(MAX_KEYS);
            server.keys.drain(..old);
            self.write(&servers)?;
        }
        Ok(true)
    }

    /// `server` was reached at `address`, where it proved that it has
    /// `key`. The address goes first from now on, and if the key is the
    /// newest the server has, the ones it replaced aren't trusted any more.
    pub fn reached(
        &self,
        server: &SavedServer,
        key: &PublicKey,
        address: &Address,
    ) -> Result<(), StoreError> {
        let settled = |s: &SavedServer| {
            s.addresses.first() == Some(address)
                && (s.keys.len() == 1 || s.keys.last() != Some(key))
        };
        if settled(server) {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut servers = self.list()?;
        // It may have been removed or paired again meanwhile.
        let Some(s) = servers.iter_mut().find(|s| s.keys.contains(key)) else {
            return Ok(());
        };
        if settled(s) {
            return Ok(());
        }
        if s.keys.last() == Some(key) {
            s.keys = vec![key.clone()];
        }
        if let Some(at) = s.addresses.iter().position(|a| a == address) {
            s.addresses[..=at].rotate_right(1);
        }
        self.write(&servers)
    }

    fn make_dir(&self) -> Result<(), StoreError> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .map_err(|e| StoreError::Io(self.dir.clone(), e))
    }

    /// Waits for whoever else is changing the servers. Released on drop.
    fn lock(&self) -> Result<File, StoreError> {
        self.make_dir()?;
        let path = self.dir.join(LOCK);
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .and_then(|file| file.lock().map(|()| file))
            .map_err(|e| StoreError::Io(path, e))
    }

    /// Replaces the file in one step, so it is never half written.
    fn write(&self, servers: &[SavedServer]) -> Result<(), StoreError> {
        let path = self.dir.join(SERVERS);
        let on_disk = OnDisk {
            version: VERSION,
            servers: servers
                .iter()
                .map(|s| OnDiskServer {
                    name: s.name.clone(),
                    keys: s.keys.iter().map(PublicKey::to_openssh).collect(),
                    addresses: s.addresses.iter().map(ToString::to_string).collect(),
                })
                .collect(),
        };
        let mut text = serde_json::to_string_pretty(&on_disk).expect("servers serialize");
        text.push('\n');
        // Only the holder of the lock writes it, so one name will do; what
        // a crash left is replaced.
        let tmp = self.dir.join(format!("{SERVERS}.tmp"));
        let written = match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut file| {
                    file.write_all(text.as_bytes())?;
                    file.sync_all()
                })
                .and_then(|()| std::fs::rename(&tmp, &path))
                .and_then(|()| File::open(&self.dir)?.sync_all()),
        };
        written.map_err(|e| StoreError::Io(path, e))
    }
}

/// The file's text, or `None` if there is no file.
fn read(path: &Path) -> Result<Option<String>, StoreError> {
    let io_error = |e| StoreError::Io(path.to_owned(), e);
    // Non-blocking, so something else in its place can't hang the open.
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        opened => opened.map_err(io_error)?,
    };
    let meta = file.metadata().map_err(io_error)?;
    let euid = rustix::process::geteuid().as_raw();
    let bad = |why: &str| Err(StoreError::Bad(path.to_owned(), why.to_owned()));
    if !meta.is_file() {
        return bad("not a regular file");
    }
    if meta.uid() != euid {
        return bad("it belongs to another user; not trusting it");
    }
    if meta.mode() & 0o022 != 0 {
        return bad("other users can write to it; run chmod go-w on it");
    }
    if meta.len() > MAX_LEN {
        return bad("too large");
    }
    let mut text = String::new();
    file.take(MAX_LEN)
        .read_to_string(&mut text)
        .map_err(io_error)?;
    Ok(Some(text))
}

fn parse(text: &str) -> Result<Vec<SavedServer>, String> {
    /// Read first, so that a newer file says so whatever else it holds.
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    let damaged = |e: serde_json::Error| format!("damaged: {e}");
    let Versioned { version } = serde_json::from_str(text).map_err(damaged)?;
    if version != VERSION {
        return Err(format!(
            "written by a newer version of Baud (format {version}); update this one"
        ));
    }
    let on_disk: OnDisk = serde_json::from_str(text).map_err(damaged)?;
    let mut servers: Vec<SavedServer> = Vec::new();
    for s in on_disk.servers {
        if !is_valid_name(&s.name) || servers.iter().any(|other| other.name == s.name) {
            return Err(format!("damaged: a bad or repeated name, {:?}", s.name));
        }
        let keys = s
            .keys
            .iter()
            .map(|k| {
                let (kind, b64) = k.split_once(' ')?;
                PublicKey::from_openssh(kind, b64).ok()
            })
            .collect::<Option<Vec<_>>>()
            .filter(|keys| !keys.is_empty())
            .ok_or_else(|| format!("damaged: {} has no valid host key", s.name))?;
        let addresses = s
            .addresses
            .iter()
            .map(|a| Address::parse(a, DEFAULT_PORT).ok())
            .collect::<Option<Vec<_>>>()
            .filter(|addresses| !addresses.is_empty())
            .ok_or_else(|| format!("damaged: {} has no valid address", s.name))?;
        servers.push(SavedServer {
            name: s.name,
            keys,
            addresses,
        });
    }
    Ok(servers)
}

/// A valid name like `wanted` that no server in `servers` has.
fn free_name(wanted: &str, servers: &[SavedServer]) -> String {
    // Room for a number after it.
    const MAX: usize = 56;
    let clean: String = wanted
        .trim()
        .trim_end_matches(".local")
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') => c,
            _ => '-',
        })
        .take(MAX)
        .collect();
    let clean = clean.trim_matches(|c| matches!(c, '-' | '.'));
    let base = if clean.is_empty() { "server" } else { clean };
    let taken = |name: &str| servers.iter().any(|s| s.name == name);
    if !taken(base) {
        return base.to_owned();
    }
    (2u32..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken(name))
        .expect("there are fewer servers than numbers")
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    use baud_auth::KeyAlgorithm;

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("baud-servers-{}-{n}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn servers(&self) -> Servers {
            Servers::at(self.0.join("state/client"))
        }

        fn file(&self) -> PathBuf {
            self.0.join("state/client").join(SERVERS)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn key() -> PublicKey {
        SigningKey::generate(KeyAlgorithm::Ed25519)
            .unwrap()
            .public_key()
            .clone()
    }

    fn at(text: &str) -> Vec<Address> {
        vec![Address::parse(text, DEFAULT_PORT).unwrap()]
    }

    fn names(servers: &Servers) -> Vec<String> {
        servers
            .list()
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn saves_and_lists() {
        let dir = Scratch::new();
        let servers = dir.servers();
        assert_eq!(servers.list().unwrap(), []);
        let (a, b) = (key(), key());
        let desk = servers
            .save(a.clone(), at("192.168.1.5"), Name::Like("desk"))
            .unwrap();
        assert_eq!(desk.name, "desk");
        let addresses = [at("nas.example"), at("[2001:db8::1]:7")].concat();
        servers
            .save(b.clone(), addresses.clone(), Name::Exactly("nas"))
            .unwrap();
        let listed = dir.servers().list().unwrap();
        assert_eq!(listed[0], desk);
        assert_eq!(
            listed[1],
            SavedServer {
                name: "nas".into(),
                keys: vec![b],
                addresses
            }
        );
        for (path, mode) in [(dir.file(), 0o600), (dir.0.join("state/client"), 0o700)] {
            let have = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(have & 0o777, mode);
        }
        // The same device key each time.
        let first = servers.device_key().unwrap();
        assert_eq!(
            first.public_key(),
            dir.servers().device_key().unwrap().public_key()
        );
    }

    #[test]
    fn pairing_again_replaces() {
        let dir = Scratch::new();
        let servers = dir.servers();
        let (a, b, c) = (key(), key(), key());
        let save = |k: &PublicKey, address: &str, name| {
            servers.save(k.clone(), at(address), name).unwrap().name
        };
        assert_eq!(save(&a, "10.0.0.1", Name::Like("desk")), "desk");
        // Another server with the same name doesn't take it.
        assert_eq!(save(&b, "10.0.0.2", Name::Like("desk")), "desk-2");
        assert_eq!(save(&c, "10.0.0.3", Name::Like("desk")), "desk-3");
        // The same server keeps its name and place, and gets the address.
        assert_eq!(save(&a, "10.0.0.9", Name::Like("renamed")), "desk");
        assert_eq!(names(&servers), ["desk", "desk-2", "desk-3"]);
        assert_eq!(servers.list().unwrap()[0].addresses, at("10.0.0.9"));
        // A name the person chose is taken from whoever had it.
        assert_eq!(save(&c, "10.0.0.3", Name::Exactly("desk")), "desk");
        assert_eq!(names(&servers), ["desk-2", "desk"]);
        assert_eq!(servers.list().unwrap()[1].keys, [c]);
        assert!(matches!(
            servers.save(a, at("10.0.0.1"), Name::Exactly("not a name")),
            Err(StoreError::Name(_))
        ));
    }

    #[test]
    fn removes_a_server() {
        let dir = Scratch::new();
        let servers = dir.servers();
        assert_eq!(servers.remove("desk").unwrap(), None);
        for name in ["desk", "nas"] {
            servers
                .save(key(), at("10.0.0.1"), Name::Exactly(name))
                .unwrap();
        }
        let desk = servers.get("desk").unwrap();
        assert!(desk.is_some());
        assert_eq!(servers.remove("desk").unwrap(), desk);
        assert_eq!(servers.get("desk").unwrap(), None);
        assert_eq!(names(&servers), ["nas"]);
    }

    /// A new host key counts only if a saved one signed it, and the old one
    /// goes once the server has shown the new one.
    #[test]
    fn follows_host_key_rotations() {
        let generate = || SigningKey::generate(KeyAlgorithm::Ed25519).unwrap();
        let (a, b, c) = (generate(), generate(), generate());
        let rotation =
            |from: &SigningKey, to: &SigningKey| Rotation::sign(from, to.public_key().clone());
        let dir = Scratch::new();
        let servers = dir.servers();
        servers
            .save(key(), at("10.0.0.1"), Name::Exactly("other"))
            .unwrap();
        servers
            .save(
                a.public_key().clone(),
                at("10.0.0.2"),
                Name::Exactly("desk"),
            )
            .unwrap();
        let desk = || servers.get("desk").unwrap().unwrap();
        let other = servers.get("other").unwrap();

        // Signed by a key nobody saved, and by one with a forged signature.
        assert!(!servers.rotated(&rotation(&b, &c).unwrap()).unwrap());
        let mut forged = rotation(&b, &c).unwrap();
        forged.previous = a.public_key().clone();
        assert!(!servers.rotated(&forged).unwrap());
        assert_eq!(desk().keys, [a.public_key().clone()]);

        // Twice before the client connects again, and heard twice.
        for _ in 0..2 {
            assert!(servers.rotated(&rotation(&a, &b).unwrap()).unwrap());
        }
        assert!(servers.rotated(&rotation(&b, &c).unwrap()).unwrap());
        let all = [&a, &b, &c].map(|k| k.public_key().clone());
        assert_eq!(desk().keys, all);
        let address = &at("10.0.0.2")[0];
        servers.reached(&desk(), &all[0], address).unwrap();
        assert_eq!(desk().keys, all);
        servers.reached(&desk(), &all[2], address).unwrap();
        assert_eq!(desk().keys, all[2..]);
        assert_eq!(servers.get("other").unwrap(), other);

        // A server that rotates on and on only pushes its own keys out.
        let mut newest = c;
        for _ in 0..MAX_KEYS + 3 {
            let next = generate();
            assert!(servers.rotated(&rotation(&newest, &next).unwrap()).unwrap());
            newest = next;
        }
        assert_eq!(desk().keys.len(), MAX_KEYS);
        assert_eq!(desk().keys.last(), Some(newest.public_key()));
        assert_eq!(servers.get("other").unwrap(), other);
    }

    #[test]
    fn the_address_that_worked_goes_first() {
        let dir = Scratch::new();
        let servers = dir.servers();
        let [a, b, c] = ["10.0.0.1", "10.0.0.2", "10.0.0.3"].map(|t| at(t).remove(0));
        let saved = servers
            .save(
                key(),
                vec![a.clone(), b.clone(), c.clone()],
                Name::Exactly("desk"),
            )
            .unwrap();
        servers.reached(&saved, &saved.keys[0], &c).unwrap();
        let now = servers.get("desk").unwrap().unwrap();
        assert_eq!(now.addresses, [c, a, b]);
        assert_eq!(now.keys, saved.keys);
    }

    #[test]
    fn names_from_servers_are_cleaned_up() {
        for (wanted, name) in [
            ("desk", "desk"),
            ("Mats-MacBook.local", "Mats-MacBook"),
            ("build.example.org", "build.example.org"),
            ("a b\x1b[31m", "a-b--31m"),
            (".hidden", "hidden"),
            ("", "server"),
            ("…", "server"),
        ] {
            let got = free_name(wanted, &[]);
            assert_eq!(got, name);
            assert!(is_valid_name(&got));
        }
        assert!(is_valid_name(&free_name(&"x".repeat(300), &[])));
    }

    /// A file that can't be trusted or understood is left alone, and
    /// nothing is saved over it.
    #[test]
    fn a_bad_file_is_an_error() {
        let dir = Scratch::new();
        let servers = dir.servers();
        let save = || servers.save(key(), at("10.0.0.1"), Name::Like("desk"));
        save().unwrap();
        let good = std::fs::read_to_string(dir.file()).unwrap();
        for bad in [
            "",
            "{}",
            r#"{"version": 2, "servers": "in another shape"}"#,
            &good.replace("\"desk\"", "\"../desk\""),
            &good.replace("ssh-ed25519 ", "ssh-rsa "),
            &good.replace("10.0.0.1:19200", "10.0.0.1:0"),
        ] {
            std::fs::write(dir.file(), bad).unwrap();
            assert!(matches!(servers.list(), Err(StoreError::Bad(..))), "{bad}");
            assert!(save().is_err());
            assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), bad);
        }
        std::fs::write(dir.file(), &good).unwrap();
        assert_eq!(names(&servers), ["desk"]);
        let writable = std::fs::Permissions::from_mode(0o620);
        std::fs::set_permissions(dir.file(), writable).unwrap();
        assert!(matches!(servers.list(), Err(StoreError::Bad(..))));
    }

    #[test]
    fn saves_at_the_same_time_all_count() {
        let dir = Scratch::new();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    dir.servers()
                        .save(key(), at("10.0.0.1"), Name::Like("desk"))
                        .unwrap()
                });
            }
        });
        assert_eq!(names(&dir.servers()).len(), 8);
    }
}
