//! `git fast-export --anonymize`: deterministic fake names and contents.
//! Ported from upstream `builtin/fast-export.c`.

use std::collections::{BTreeMap, HashMap};

use crate::oid::{HashKind, Oid};

#[derive(Clone, Copy)]
enum Category {
    Path,
    Ref,
    Ident,
    Object,
    Tag,
}

pub(crate) struct Anonymizer {
    seeds: BTreeMap<Vec<u8>, Vec<u8>>,
    paths: HashMap<Vec<u8>, Vec<u8>>,
    refs: HashMap<Vec<u8>, Vec<u8>>,
    idents: HashMap<Vec<u8>, Vec<u8>>,
    objects: HashMap<Vec<u8>, Vec<u8>>,
    tags: HashMap<Vec<u8>, Vec<u8>>,
    path_counter: u64,
    ref_counter: u64,
    ident_counter: u64,
    tag_counter: u64,
    blob_counter: u64,
    commit_counter: u64,
    oid_counter: u32,
    hash: HashKind,
}

impl Anonymizer {
    pub(super) fn new(hash: HashKind, seeds: &BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        Self {
            seeds: seeds.clone(),
            paths: HashMap::new(),
            refs: HashMap::new(),
            idents: HashMap::new(),
            objects: HashMap::new(),
            tags: HashMap::new(),
            path_counter: 0,
            ref_counter: 0,
            ident_counter: 0,
            tag_counter: 0,
            blob_counter: 0,
            commit_counter: 0,
            oid_counter: 1,
            hash,
        }
    }

    fn map(&self, category: Category) -> &HashMap<Vec<u8>, Vec<u8>> {
        match category {
            Category::Path => &self.paths,
            Category::Ref => &self.refs,
            Category::Ident => &self.idents,
            Category::Object => &self.objects,
            Category::Tag => &self.tags,
        }
    }

    fn map_mut(&mut self, category: Category) -> &mut HashMap<Vec<u8>, Vec<u8>> {
        match category {
            Category::Path => &mut self.paths,
            Category::Ref => &mut self.refs,
            Category::Ident => &mut self.idents,
            Category::Object => &mut self.objects,
            Category::Tag => &mut self.tags,
        }
    }

    fn generate(&mut self, category: Category) -> Vec<u8> {
        match category {
            Category::Path => {
                let value = format!("path{}", self.path_counter).into_bytes();
                self.path_counter += 1;
                value
            }
            Category::Ref => {
                let value = format!("ref{}", self.ref_counter).into_bytes();
                self.ref_counter += 1;
                value
            }
            Category::Ident => {
                let value = format!(
                    "User {} <user{}@example.com>",
                    self.ident_counter, self.ident_counter
                )
                .into_bytes();
                self.ident_counter += 1;
                value
            }
            Category::Object => {
                let mut raw = vec![0u8; self.hash.raw_len()];
                let end = raw.len();
                raw[end - 4..].copy_from_slice(&self.oid_counter.to_be_bytes());
                self.oid_counter = self.oid_counter.wrapping_add(1);
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let mut hex = Vec::with_capacity(raw.len() * 2);
                for byte in raw {
                    hex.push(HEX[(byte >> 4) as usize]);
                    hex.push(HEX[(byte & 0x0f) as usize]);
                }
                hex
            }
            Category::Tag => {
                let value = format!("tag message {}", self.tag_counter).into_bytes();
                self.tag_counter += 1;
                value
            }
        }
    }

    fn anonymize_str(&mut self, category: Category, original: &[u8]) -> Vec<u8> {
        if let Some(seed) = self.seeds.get(original) {
            return seed.clone();
        }
        if let Some(existing) = self.map(category).get(original) {
            return existing.clone();
        }
        let generated = self.generate(category);
        self.map_mut(category).insert(original.to_vec(), generated.clone());
        generated
    }

    fn path_components(&mut self, path: &[u8], category: Category) -> Vec<u8> {
        let mut out = Vec::new();
        let mut rest = path;
        while !rest.is_empty() {
            let (component, next) = match rest.iter().position(|&byte| byte == b'/') {
                Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                None => (rest, None),
            };
            out.extend_from_slice(&self.anonymize_str(category, component));
            match next {
                Some(next) => {
                    out.push(b'/');
                    rest = next;
                }
                None => break,
            }
        }
        out
    }

    pub(super) fn path(&mut self, path: &[u8]) -> Vec<u8> {
        self.path_components(path, Category::Path)
    }

    pub(super) fn refname(&mut self, name: &[u8]) -> Vec<u8> {
        for prefix in [b"refs/heads/".as_slice(), b"refs/tags/", b"refs/remotes/", b"refs/"] {
            if let Some(rest) = name.strip_prefix(prefix) {
                let mut out = prefix.to_vec();
                out.extend_from_slice(&self.path_components(rest, Category::Ref));
                return out;
            }
        }
        self.path_components(name, Category::Ref)
    }

    pub(super) fn ident_line(&mut self, line: &[u8]) -> Vec<u8> {
        let Some(space) = line.iter().position(|&byte| byte == b' ') else {
            return line.to_vec();
        };
        let mut out = line[..=space].to_vec();
        let rest = &line[space + 1..];
        if let Some(split) = crate::ident::split_ident_line(rest)
            && let Some(date) = split.date_time
            && let Some(open) = rest.iter().position(|&byte| byte == b'<')
            && let Some(close) = rest[open + 1..].iter().position(|&byte| byte == b'>')
        {
            let close = open + 1 + close;
            let ident = self.anonymize_str(Category::Ident, &rest[..=close]);
            out.extend_from_slice(&ident);
            out.push(b' ');
            out.extend_from_slice(date);
        } else {
            out.extend_from_slice(b"Malformed Ident <malformed@example.com> 0 -0000");
        }
        out
    }

    pub(super) fn oid(&mut self, oid: &Oid) -> Vec<u8> {
        let hex = oid.to_string();
        self.anonymize_str(Category::Object, hex.as_bytes())
    }

    pub(super) fn tag_message(&mut self, message: &[u8]) -> Vec<u8> {
        self.anonymize_str(Category::Tag, message)
    }

    pub(super) fn blob(&mut self) -> Vec<u8> {
        let value = format!("anonymous blob {}", self.blob_counter).into_bytes();
        self.blob_counter += 1;
        value
    }

    pub(super) fn commit_message(&mut self) -> Vec<u8> {
        let value = format!("subject {}\n\nbody\n", self.commit_counter).into_bytes();
        self.commit_counter += 1;
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_are_deterministic_and_seeded() {
        let mut seeds = BTreeMap::new();
        seeds.insert(b"keep".to_vec(), b"custom".to_vec());
        let mut anonymizer = Anonymizer::new(HashKind::Sha1, &seeds);
        assert_eq!(anonymizer.path(b"a/b/a"), b"path0/path1/path0");
        assert_eq!(anonymizer.path(b"keep/b"), b"custom/path1");
        assert_eq!(anonymizer.refname(b"refs/heads/main"), b"refs/heads/ref0");
        assert_eq!(anonymizer.oid(&Oid::null(HashKind::Sha1)), b"0000000000000000000000000000000000000001");
        assert_eq!(anonymizer.ident_line(b"author A U Thor <a@b> 1 +0000"), b"author User 0 <user0@example.com> 1 +0000");
        assert_eq!(anonymizer.ident_line(b"author broken"), b"author Malformed Ident <malformed@example.com> 0 -0000");
    }
}
