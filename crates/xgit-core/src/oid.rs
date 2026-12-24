use std::fmt;

use sha1_checked::Digest as _;

/// The object format of a repository. Every id carries its kind, so a SHA-1 id can never
/// be compared with, or written into, a SHA-256 repository by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HashKind {
    Sha1,
    Sha256,
}

impl HashKind {
    pub const fn raw_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    pub const fn hex_len(self) -> usize {
        self.raw_len() * 2
    }

    /// The name used by `extensions.objectFormat` and `--object-format`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"sha1" => Some(Self::Sha1),
            b"sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    pub fn hasher(self) -> Hasher {
        match self {
            Self::Sha1 => Hasher::Sha1(Box::default()),
            Self::Sha256 => Hasher::Sha256(sha2::Sha256::default()),
        }
    }
}

/// An object id. Bytes beyond the kind's length are zero.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid {
    kind: HashKind,
    bytes: [u8; 32],
}

impl Oid {
    pub const fn null(kind: HashKind) -> Self {
        Self { kind, bytes: [0; 32] }
    }

    pub fn is_null(&self) -> bool {
        self.bytes == [0; 32]
    }

    pub const fn kind(&self) -> HashKind {
        self.kind
    }

    /// Returns `None` unless `raw` has exactly the length of `kind`.
    pub fn from_raw(kind: HashKind, raw: &[u8]) -> Option<Self> {
        let mut bytes = [0; 32];
        if raw.len() != kind.raw_len() {
            return None;
        }
        bytes[..raw.len()].copy_from_slice(raw);
        Some(Self { kind, bytes })
    }

    /// Parses exactly one full-length id. Either letter case is accepted, as upstream does.
    pub fn from_hex(kind: HashKind, hex: &[u8]) -> Option<Self> {
        if hex.len() != kind.hex_len() {
            return None;
        }
        let mut bytes = [0; 32];
        for (byte, pair) in bytes.iter_mut().zip(hex.as_chunks::<2>().0) {
            *byte = nibble(pair[0])? << 4 | nibble(pair[1])?;
        }
        Some(Self { kind, bytes })
    }

    pub fn as_raw(&self) -> &[u8] {
        &self.bytes[..self.kind.raw_len()]
    }
}

fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_raw().iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{self}", self.kind.name())
    }
}

/// Input that was crafted to collide under SHA-1. Nothing may be stored under its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Collision;

/// Computes object ids and file trailers. SHA-1 always runs with collision detection.
pub enum Hasher {
    Sha1(Box<sha1_checked::Sha1>),
    Sha256(sha2::Sha256),
}

impl Hasher {
    pub fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hasher) => hasher.update(bytes),
            Self::Sha256(hasher) => sha2::Digest::update(hasher, bytes),
        }
    }

    pub fn finish(self) -> Result<Oid, Collision> {
        let (kind, mut bytes) = (self.kind(), [0; 32]);
        match self {
            Self::Sha1(hasher) => {
                let result = hasher.try_finalize();
                if result.has_collision() {
                    return Err(Collision);
                }
                bytes[..20].copy_from_slice(result.hash());
            }
            Self::Sha256(hasher) => bytes.copy_from_slice(&sha2::Digest::finalize(hasher)),
        }
        Ok(Oid { kind, bytes })
    }

    fn kind(&self) -> HashKind {
        match self {
            Self::Sha1(_) => HashKind::Sha1,
            Self::Sha256(_) => HashKind::Sha256,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(kind: HashKind, content: &[u8]) -> String {
        let mut hasher = kind.hasher();
        hasher.update(content);
        hasher.finish().unwrap().to_string()
    }

    #[test]
    fn empty_blob_ids_match_upstream() {
        assert_eq!(id(HashKind::Sha1, b"blob 0\0"), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            id(HashKind::Sha256, b"blob 0\0"),
            "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"
        );
    }

    #[test]
    fn hex_needs_the_exact_length_and_digits() {
        let hex = b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        let oid = Oid::from_hex(HashKind::Sha1, hex).unwrap();
        assert_eq!(oid.to_string().as_bytes(), hex);
        assert_eq!(Oid::from_hex(HashKind::Sha1, &hex.to_ascii_uppercase()), Some(oid));
        assert_eq!(Oid::from_hex(HashKind::Sha1, &hex[1..]), None);
        assert_eq!(Oid::from_hex(HashKind::Sha256, hex), None);
        assert_eq!(Oid::from_hex(HashKind::Sha1, b"g69de29bb2d1d6434b8b29ae775ad8c2e48c5391"), None);
    }
}
