//! Pairing: the one-time code that lets a new device enroll its key, and
//! the link and words that carry it. Pure; the network side is
//! `baud_transport::pairing`, and what a server does with it is in
//! `baud-server` (`network::pairing`).
//!
//! A server that pairs shows a [`Link`]: its addresses, its host key's
//! fingerprint and a [`Code`] of 128 random bits. A device reads it (as a
//! QR code, or pasted) and connects over TLS, presenting the key it wants
//! trusted, so the handshake itself proves that it holds the key.
//!
//! The code is never sent. Each side proves that it knows it with a MAC
//! ([`Code::proof`]) over a [`Binding`]: a value exported from that TLS
//! connection and both keys' fingerprints. So a proof is worth nothing on
//! another connection, to someone in the middle included, and one that
//! doesn't know the code can't make one. That is why the code works alone
//! too, typed as words ([`Code::to_words`]) next to an address, without the
//! fingerprint: the server's own proof is what tells the device it reached
//! the right one. With 128 random bits in the code, a proof can't be
//! searched for the code offline.
//!
//! Both sides also show the same [`Confirmation`], six digits from the
//! connection, so that a person can tell that the device the server just
//! trusted is the one in their hand.
//!
//! # The link
//!
//! ```text
//! baud://pair?v=1&a=192.168.1.5:19200&a=desk.example:19200&k=<fingerprint>&c=<code>
//! ```
//!
//! `v` is 1. `a` is an address, `host:port`, one to [`MAX_ADDRESSES`]
//! times (an IPv6 address in brackets, percent-encoded). `k` is the SHA-256
//! digest of the host key's OpenSSH blob (what `ssh-keygen -lf` shows) and
//! `c` the code, both unpadded URL-safe base64. Parameters this version
//! doesn't know are ignored.
//!
//! # The words
//!
//! The code as 12 words of the BIP 39 English list: its 128 bits, then the
//! first 4 bits of their SHA-256, in groups of 11 bits. The check bits catch
//! most typing mistakes before anything is sent. Every word is told apart
//! by its first four letters, so those are enough.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::base64;
use crate::fingerprint::Fingerprint;

/// How many words a code is.
pub const WORDS: usize = 12;
/// The most addresses a link carries.
pub const MAX_ADDRESSES: usize = 8;
/// The longest link read.
pub const MAX_LINK_LEN: usize = 4096;

const LINK_PREFIX: &str = "baud://pair?";
const LINK_VERSION: &str = "1";
const CODE_LEN: usize = 16;

/// The BIP 39 English word list, one word a line, sorted.
static WORD_LIST: &str = include_str!("pairing/words.txt");

fn word_list() -> Vec<&'static str> {
    WORD_LIST.lines().collect()
}

/// A single-use pairing code: 128 random bits. Zeroed on drop, and never
/// shown by `Debug`.
#[derive(Clone)]
pub struct Code([u8; CODE_LEN]);

impl Drop for Code {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Code(..)")
    }
}

/// The operating system's random number generator failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoRandomness;

impl fmt::Display for NoRandomness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the system random number generator failed")
    }
}

impl std::error::Error for NoRandomness {}

/// Which side makes a [`Proof`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The device that wants to be trusted.
    Device,
    /// The server it pairs with.
    Server,
}

impl Side {
    fn context(self) -> &'static [u8] {
        match self {
            Self::Device => b"baud pairing v1 device\0",
            Self::Server => b"baud pairing v1 server\0",
        }
    }
}

/// What a proof is good for: one TLS connection between two keys.
#[derive(Clone, Debug)]
pub struct Binding {
    /// Keying material exported from the connection (RFC 8446, section
    /// 7.5), the same on both ends of it and on no other connection.
    pub channel: [u8; 32],
    /// The host key the server presented.
    pub host: Fingerprint,
    /// The key the device presented. TLS's exporter doesn't cover it.
    pub device: Fingerprint,
}

/// A side's proof that it knows the code: HMAC-SHA-256 under the code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof([u8; 32]);

impl Proof {
    /// As canonical padded base64.
    pub fn to_base64(&self) -> String {
        base64::encode(&self.0)
    }

    pub fn from_base64(text: &str) -> Option<Self> {
        Some(Self(base64::decode(text.as_bytes())?.try_into().ok()?))
    }
}

impl Code {
    /// A new random code.
    pub fn generate() -> Result<Self, NoRandomness> {
        let mut code = Self([0; CODE_LEN]);
        getrandom::fill(&mut code.0).map_err(|_| NoRandomness)?;
        Ok(code)
    }

    /// A code from its bytes, for tests and known answers.
    pub fn from_bytes(bytes: [u8; CODE_LEN]) -> Self {
        Self(bytes)
    }

    fn mac(&self, side: Side, binding: &Binding) -> Hmac<Sha256> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes a key of any length");
        // Each part has a fixed length but the context, which ends in NUL.
        mac.update(side.context());
        mac.update(&binding.channel);
        mac.update(binding.host.as_bytes());
        mac.update(binding.device.as_bytes());
        mac
    }

    /// `side`'s proof that it knows this code, on `binding`'s connection.
    pub fn proof(&self, side: Side, binding: &Binding) -> Proof {
        Proof(self.mac(side, binding).finalize().into_bytes().into())
    }

    /// Checks the other side's proof, in constant time.
    pub fn verify(&self, side: Side, binding: &Binding, proof: &Proof) -> bool {
        self.mac(side, binding).verify_slice(&proof.0).is_ok()
    }

    /// The code as [`WORDS`] words, separated by spaces.
    pub fn to_words(&self) -> Zeroizing<String> {
        let list = word_list();
        let bits = Zeroizing::new(self.checked_bits());
        let mut out = Zeroizing::new(String::with_capacity(WORDS * 9));
        for i in 0..WORDS {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(list[bits_at(&bits[..], i)]);
        }
        out
    }

    /// The code's 128 bits, then 4 check bits (and 4 zero ones).
    fn checked_bits(&self) -> [u8; CODE_LEN + 1] {
        let mut bits = [0u8; CODE_LEN + 1];
        bits[..CODE_LEN].copy_from_slice(&self.0);
        bits[CODE_LEN] = Sha256::digest(self.0)[0] & 0xf0;
        bits
    }

    /// Reads the words back: any case, separated by blanks, hyphens or
    /// commas, each in full or cut to its first four letters or more.
    pub fn from_words(text: &str) -> Result<Self, WordsError> {
        let list = word_list();
        let words: Vec<Zeroizing<String>> = text
            .split(between_words)
            .filter(|w| !w.is_empty())
            .map(|w| Zeroizing::new(w.to_ascii_lowercase()))
            .take(WORDS + 1)
            .collect();
        if words.len() != WORDS {
            return Err(WordsError::Count);
        }
        let mut bits = Zeroizing::new([0u8; CODE_LEN + 1]);
        for (i, word) in words.iter().enumerate() {
            let index = match list.binary_search(&word.as_str()) {
                Ok(index) => index,
                Err(next) if word.len() >= 4 => list
                    .get(next)
                    .filter(|w| w.starts_with(word.as_str()))
                    .map(|_| next)
                    .ok_or(WordsError::Unknown { position: i + 1 })?,
                Err(_) => return Err(WordsError::Unknown { position: i + 1 }),
            };
            for b in 0..11 {
                if index >> (10 - b) & 1 == 1 {
                    let at = i * 11 + b;
                    bits[at / 8] |= 0x80 >> (at % 8);
                }
            }
        }
        let mut code = Self([0; CODE_LEN]);
        code.0.copy_from_slice(&bits[..CODE_LEN]);
        if Zeroizing::new(code.checked_bits())[CODE_LEN] != bits[CODE_LEN] {
            return Err(WordsError::Check);
        }
        Ok(code)
    }
}

/// How many words [`Code::from_words`] finds in `text`.
pub fn count_words(text: &str) -> usize {
    text.split(between_words).filter(|w| !w.is_empty()).count()
}

fn between_words(c: char) -> bool {
    c.is_whitespace() || c == '-' || c == ','
}

/// The `i`th group of 11 bits.
fn bits_at(bits: &[u8], i: usize) -> usize {
    (i * 11..(i + 1) * 11).fold(0, |n, at| {
        n << 1 | usize::from(bits[at / 8] >> (7 - at % 8) & 1)
    })
}

/// Why words aren't a pairing code. Never quotes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordsError {
    /// Not [`WORDS`] words.
    Count,
    /// The word at this position (from 1) isn't on the list.
    Unknown { position: usize },
    /// All are words, but not of one code: a word is wrong or out of place.
    Check,
}

impl fmt::Display for WordsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count => write!(f, "a pairing code is {WORDS} words"),
            Self::Unknown { position } => {
                write!(f, "word {position} isn't one a pairing code uses")
            }
            Self::Check => f.write_str("one of the words is wrong, or they are out of order"),
        }
    }
}

impl std::error::Error for WordsError {}

/// Six digits both sides show after pairing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Confirmation(u32);

impl Confirmation {
    /// From 8 bytes exported from the connection.
    pub fn from_exported(bytes: [u8; 8]) -> Self {
        // 2^64 is so much larger than 10^6 that the bias doesn't matter.
        Self((u64::from_be_bytes(bytes) % 1_000_000) as u32)
    }
}

impl fmt::Display for Confirmation {
    /// `042 917`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

/// Where a server can be reached: an IP address or a host name, and a port.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Address {
    host: Host,
    port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Host {
    Ip(IpAddr),
    Name(String),
}

impl Address {
    /// Reads `host`, `host:port`, an IP address, or an IPv6 address in
    /// brackets with a port. Without a port it gets `default_port`.
    pub fn parse(text: &str, default_port: u16) -> Result<Self, AddressError> {
        if let Ok(ip) = text.parse::<IpAddr>() {
            return Self::from_ip(ip, default_port);
        }
        if let Ok(addr) = text.parse::<SocketAddr>() {
            // An IPv6 zone names an interface of the machine it was written
            // on; it means nothing on another one.
            if matches!(addr, SocketAddr::V6(a) if a.scope_id() != 0) {
                return Err(AddressError);
            }
            return Self::from_ip(addr.ip(), addr.port());
        }
        if let Some(ip) = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            let ip: std::net::Ipv6Addr = ip.parse().map_err(|_| AddressError)?;
            return Self::from_ip(ip.into(), default_port);
        }
        let (name, port) = match text.split_once(':') {
            None => (text, default_port),
            Some((name, port)) => {
                // `parse` alone takes a leading `+`.
                if !port.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(AddressError);
                }
                (name, port.parse().map_err(|_| AddressError)?)
            }
        };
        if port == 0 || !is_host_name(name) {
            return Err(AddressError);
        }
        Ok(Self {
            host: Host::Name(name.to_ascii_lowercase()),
            port,
        })
    }

    fn from_ip(ip: IpAddr, port: u16) -> Result<Self, AddressError> {
        if port == 0 || ip.is_unspecified() || ip.is_multicast() {
            return Err(AddressError);
        }
        Ok(Self {
            host: Host::Ip(ip),
            port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The host as a name service or an address parser takes it: no
    /// brackets.
    pub fn host(&self) -> String {
        match &self.host {
            Host::Ip(ip) => ip.to_string(),
            Host::Name(name) => name.clone(),
        }
    }

    /// Whether only the server's own machine can use it.
    pub fn is_loopback(&self) -> bool {
        match &self.host {
            Host::Ip(ip) => ip.is_loopback(),
            Host::Name(name) => name == "localhost",
        }
    }
}

impl TryFrom<SocketAddr> for Address {
    type Error = AddressError;

    fn try_from(a: SocketAddr) -> Result<Self, AddressError> {
        Self::from_ip(a.ip(), a.port())
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Host::Ip(ip) => SocketAddr::new(*ip, self.port).fmt(f),
            Host::Name(name) => write!(f, "{name}:{}", self.port),
        }
    }
}

/// Letters, digits, `-`, `_` and dots between labels, at most 253
/// characters. A name whose last label is all digits is refused: it can
/// only be a mistyped IPv4 address.
fn is_host_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        && name
            .rsplit('.')
            .next()
            .is_some_and(|last| !last.bytes().all(|b| b.is_ascii_digit()))
}

/// The text isn't an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressError;

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not an address (expected a host name or an IP address, with an optional port)")
    }
}

impl std::error::Error for AddressError {}

/// Everything a device needs to pair, as a QR code holds it. It carries the
/// code: whoever reads it can pair until it is used or expires.
#[derive(Clone, Debug)]
pub struct Link {
    /// Where the server may be reached, best first. Never empty.
    pub addresses: Vec<Address>,
    /// The host key the server will present.
    pub host: Fingerprint,
    pub code: Code,
}

/// Why text isn't a pairing link. Never quotes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// It doesn't start with `baud://pair?`.
    NotALink,
    /// A version this build doesn't know.
    Version,
    /// A part is missing, repeated or malformed.
    Malformed(&'static str),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotALink => write!(f, "not a pairing link (it starts with {LINK_PREFIX})"),
            Self::Version => {
                f.write_str("this pairing link is from a newer version of Baud; update this one")
            }
            Self::Malformed(what) => write!(f, "damaged pairing link: {what}"),
        }
    }
}

impl std::error::Error for LinkError {}

impl Link {
    /// Whether `text` looks like a link rather than an address.
    pub fn looks_like(text: &str) -> bool {
        text.trim_start()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("baud://"))
    }

    /// The link's text. Secret: it holds the code.
    pub fn to_text(&self) -> Zeroizing<String> {
        let mut out = Zeroizing::new(String::with_capacity(512));
        out.push_str(LINK_PREFIX);
        out.push_str("v=");
        out.push_str(LINK_VERSION);
        for a in &self.addresses {
            out.push_str("&a=");
            // Brackets, of an IPv6 address, may not stand in a URL's query.
            for c in a.to_string().chars() {
                match c {
                    '[' => out.push_str("%5B"),
                    ']' => out.push_str("%5D"),
                    c => out.push(c),
                }
            }
        }
        out.push_str("&k=");
        out.push_str(&base64::encode_url(self.host.as_bytes()));
        out.push_str("&c=");
        out.push_str(&Zeroizing::new(base64::encode_url(&self.code.0)));
        out
    }
}

impl FromStr for Link {
    type Err = LinkError;

    fn from_str(text: &str) -> Result<Self, LinkError> {
        let text = text.trim();
        // Schemes and hosts have no case, and scanners may change it.
        let query = text
            .get(..LINK_PREFIX.len())
            .filter(|p| p.eq_ignore_ascii_case(LINK_PREFIX))
            .map(|_| &text[LINK_PREFIX.len()..])
            .ok_or(LinkError::NotALink)?;
        if text.len() > MAX_LINK_LEN {
            return Err(LinkError::Malformed("it is too long"));
        }
        let (mut version, mut host, mut code) = (None, None, None);
        let mut addresses = Vec::new();
        for param in query.split('&') {
            let (name, value) = param
                .split_once('=')
                .ok_or(LinkError::Malformed("a parameter has no value"))?;
            let slot = match name {
                "v" => &mut version,
                "k" => &mut host,
                "c" => &mut code,
                "a" => {
                    addresses.push(value);
                    continue;
                }
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(LinkError::Malformed("a parameter is repeated"));
            }
        }
        // First, so that a link from the future says so whatever else
        // changed in it.
        match version {
            Some(LINK_VERSION) => {}
            Some(_) => return Err(LinkError::Version),
            None => return Err(LinkError::Malformed("it has no version")),
        }
        let host = host
            .and_then(base64::decode_url)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(Fingerprint::from_bytes)
            .ok_or(LinkError::Malformed("no valid host key fingerprint"))?;
        let code = code
            .and_then(base64::decode_url)
            .map(Zeroizing::new)
            .and_then(|b| <[u8; CODE_LEN]>::try_from(b.as_slice()).ok())
            .map(Code)
            .ok_or(LinkError::Malformed("no valid code"))?;
        if addresses.is_empty() || addresses.len() > MAX_ADDRESSES {
            return Err(LinkError::Malformed("no address, or too many"));
        }
        let addresses = addresses
            .into_iter()
            .map(|a| {
                let text = percent_decode(a)?;
                // A link always writes the port.
                let address = Address::parse(&text, 0).ok()?;
                Some(address)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(LinkError::Malformed("an address is not valid"))?;
        Ok(Self {
            addresses,
            host,
            code,
        })
    }
}

/// Undoes `%XX`; `None` unless the result is ASCII.
fn percent_decode(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        let b = if b == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            u8::try_from(hi << 4 | lo).ok()?
        } else {
            b
        };
        if !b.is_ascii() {
            return None;
        }
        out.push(char::from(b));
    }
    Some(out)
}

#[cfg(test)]
mod tests;
