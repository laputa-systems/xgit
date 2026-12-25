//! Git object types, their names and object ids. Format checks are in [`crate::fsck_object`].

use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl ObjectKind {
    /// Exact lowercase name, as `type_from_string` accepts it.
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"commit" => Some(Self::Commit),
            b"tree" => Some(Self::Tree),
            b"blob" => Some(Self::Blob),
            b"tag" => Some(Self::Tag),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }
}

/// Computes the id of `data` with the loose-object header for `kind`.
pub fn hash_object(kind: HashKind, object: ObjectKind, data: &[u8]) -> Result<Oid> {
    let header = format!("{} {}\0", object.name(), data.len());
    let mut hasher = kind.hasher();
    hasher.update(header.as_bytes());
    hasher.update(data);
    hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_respect_the_object_header_and_algorithm() {
        assert_eq!(
            hash_object(HashKind::Sha1, ObjectKind::Blob, b"").unwrap().to_string(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            hash_object(HashKind::Sha1, ObjectKind::Blob, b"Hello World").unwrap().to_string(),
            "5e1c309dae7f45e0f39b1bf3ac3cd9db12e7d689"
        );
        assert_eq!(
            hash_object(HashKind::Sha256, ObjectKind::Blob, b"Hello World").unwrap().to_string(),
            "1e3b6c04d2eeb2b3e45c8a330445404c0b7cc7b257e2b097167d26f5230090c4"
        );
    }
}
