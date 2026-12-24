//! Mapping author names and addresses by `.mailmap`, `mailmap.blob` and `mailmap.file`.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use rustix::fs::OFlags;

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::ident::split_ident_line;
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options};
use crate::odb::{Notices, Odb};
use crate::repository::Repository;
use crate::Result;

/// The longest piece of a line in a file that upstream reads at once; the rest of a longer line
/// counts as a line of its own.
const MAX_LINE: usize = 1023;

/// What replaces a name and an address. `None` keeps the original.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Identity {
    name: Option<Vec<u8>>,
    email: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Rules {
    /// Applies to any name.
    any: Identity,
    /// Keyed by the old name in lower case.
    by_name: HashMap<Vec<u8>, Identity>,
}

/// Rules keyed by the old address in lower case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mailmap(HashMap<Vec<u8>, Rules>);

impl Mailmap {
    /// Reads every source that applies to the repository; later ones win. A source that exists
    /// but cannot be read is reported to the notices, and the rest still count. `directory` is
    /// the current directory.
    pub fn load(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        odb: &Odb,
        names: &ObjectNames<'_>,
    ) -> Result<Self> {
        let mut map = Self::default();
        let root = repository.work_tree.as_deref().unwrap_or(directory);
        if !repository.is_bare() {
            map.read_file(root, Path::new(".mailmap"), OFlags::NOFOLLOW, odb.notices());
        }
        let blob = match repository.config.string("mailmap.blob")? {
            None if repository.is_bare() => Some(&b"HEAD:.mailmap"[..]),
            configured => configured,
        };
        if let Some(name) = blob {
            map.read_blob(name, odb, names)?;
        }
        if let Some(entry) = repository.config.get("mailmap.file")
            && let Some(path) = entry.path(environment)?
        {
            map.read_file(root, &path, OFlags::empty(), odb.notices());
        }
        Ok(map)
    }

    /// Adds the rules in the mailmap file `path`, relative to `directory`. A missing file adds
    /// nothing; another failure to read it goes to `notices`. A symbolic link at `path` is
    /// followed.
    pub fn load_file(&mut self, directory: &Path, path: &Path, notices: &Notices) {
        self.read_file(directory, path, OFlags::empty(), notices);
    }

    /// Adds the rules in the blob that `name` resolves to; nothing when it names no object.
    pub fn load_blob(&mut self, name: &[u8], odb: &Odb, names: &ObjectNames<'_>) -> Result<()> {
        self.read_blob(name, odb, names)
    }

    fn read_file(&mut self, root: &Path, path: &Path, flags: OFlags, notices: &Notices) {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(flags.bits().cast_signed());
        let mut text = Vec::new();
        match options.open(root.join(path)).and_then(|mut file| file.read_to_end(&mut text)) {
            Ok(_) => {
                for line in text.split_inclusive(|&byte| byte == b'\n') {
                    line.chunks(MAX_LINE).for_each(|piece| self.add_line(piece));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                let reason = format!(": {}", errno_text(&e));
                notices.error(message([&"unable to open mailmap at " as _, &path as _, &reason as _]));
            }
        }
    }

    fn read_blob(&mut self, name: &[u8], odb: &Odb, names: &ObjectNames<'_>) -> Result<()> {
        let Answer::Found(found) = names.resolve(name, &Options::default())? else { return Ok(()) };
        match odb.read(&found.oid)? {
            Some(object) if object.kind == ObjectKind::Blob => self.add(&object.data),
            Some(_) => odb.notices().error(message([&"mailmap is not a blob: " as _, &name as _])),
            None => odb.notices().error(message([&"unable to read mailmap object at " as _, &name as _])),
        }
        Ok(())
    }

    /// Adds every rule in `text`, up to a NUL byte.
    pub fn add(&mut self, text: &[u8]) {
        let text = text.split(|&byte| byte == 0).next().unwrap_or_default();
        text.split(|&byte| byte == b'\n').for_each(|line| self.add_line(line));
    }

    /// `[new name] <address> [[old name] <old address>]`.
    fn add_line(&mut self, line: &[u8]) {
        let line = line.split(|&byte| byte == 0).next().unwrap_or_default();
        if line.starts_with(b"#") {
            return;
        }
        let Some(Person { name, email, rest }) = Person::parse(line).filter(|new| !new.email.is_empty()) else {
            return;
        };
        let (new_email, old_name, old_email) = match Person::parse(rest) {
            Some(old) => (Some(email), old.name, old.email),
            None => (None, None, email),
        };
        let rules = self.0.entry(old_email.to_ascii_lowercase()).or_default();
        let (name, email) = (name.map(<[u8]>::to_vec), new_email.map(<[u8]>::to_vec));
        match old_name {
            Some(old_name) => {
                rules.by_name.insert(old_name.to_ascii_lowercase(), Identity { name, email });
            }
            None => {
                rules.any.name = name.or(rules.any.name.take());
                rules.any.email = email.or(rules.any.email.take());
            }
        }
    }

    /// The name and address to show for `name` and `email`, or `None` if no rule applies.
    pub fn map<'a>(&'a self, name: &'a [u8], email: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
        let rules = self.0.get(&email.to_ascii_lowercase())?;
        let new = rules.by_name.get(&name.to_ascii_lowercase()).unwrap_or(&rules.any);
        if new.name.is_none() && new.email.is_none() {
            return None;
        }
        Some((new.name.as_deref().unwrap_or(name), new.email.as_deref().unwrap_or(email)))
    }

    /// The name and address to show for one contact: `Name <address>`, `<address>`, or an
    /// address alone, which is the whole contact.
    pub fn map_contact<'a>(&'a self, contact: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        let (name, email) = match split_ident_line(contact) {
            Some(ident) => (ident.name, ident.mail),
            None => (&b""[..], contact),
        };
        self.map(name, email).unwrap_or((name, email))
    }

    /// One contact as `git check-mailmap` prints it, without its newline.
    pub fn format_contact(&self, contact: &[u8]) -> Vec<u8> {
        let (name, email) = self.map_contact(contact);
        let mut line = Vec::with_capacity(name.len() + email.len() + 4);
        if !name.is_empty() {
            line.extend_from_slice(name);
            line.push(b' ');
        }
        line.push(b'<');
        line.extend_from_slice(email);
        line.push(b'>');
        line
    }

    /// Maps the identities in the headers of a commit or tag that start with one of `keys`, such
    /// as `author `. The rest of the object stays as it is.
    pub fn rewrite_headers(&self, object: &[u8], keys: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::with_capacity(object.len());
        let mut rest = object;
        while !rest.is_empty() && !rest.starts_with(b"\n") {
            let end = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |at| at + 1);
            let (line, tail) = rest.split_at(end);
            rest = tail;
            let key = keys.iter().find(|key| line.starts_with(key));
            match key.and_then(|key| self.rewrite_person(&line[key.len()..]).map(|new| (key, new))) {
                Some((key, person)) => {
                    out.extend_from_slice(key);
                    out.extend(person);
                }
                None => out.extend_from_slice(line),
            }
        }
        out.extend_from_slice(rest);
        out
    }

    fn rewrite_person(&self, person: &[u8]) -> Option<Vec<u8>> {
        let start = person.iter().position(|&byte| byte == b'<')?;
        let end = start + person[start..].iter().position(|&byte| byte == b'>')?;
        let (name, email) = self.map(trim_space_end(&person[..start]), &person[start + 1..end])?;
        Some([name, b" <", email, &person[end..]].concat())
    }
}

/// Upstream `isspace`: ASCII whitespace, including vertical tab, which `[u8]::trim_ascii`
/// does not treat as space.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn trim_space_start(mut text: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = text
        && is_space(*first)
    {
        text = rest;
    }
    text
}

fn trim_space_end(mut text: &[u8]) -> &[u8] {
    while let [rest @ .., last] = text
        && is_space(*last)
    {
        text = rest;
    }
    text
}

fn trim_space(text: &[u8]) -> &[u8] {
    trim_space_end(trim_space_start(text))
}

/// `name <address> rest`, where the name may be missing.
struct Person<'a> {
    name: Option<&'a [u8]>,
    email: &'a [u8],
    rest: &'a [u8],
}

impl<'a> Person<'a> {
    fn parse(text: &'a [u8]) -> Option<Self> {
        let start = text.iter().position(|&byte| byte == b'<')?;
        let end = start + text[start..].iter().position(|&byte| byte == b'>')?;
        let name = Some(trim_space(&text[..start])).filter(|name| !name.is_empty());
        Some(Self { name, email: &text[start + 1..end], rest: &text[end + 1..] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailmap(text: &str) -> Mailmap {
        let mut map = Mailmap::default();
        map.add(text.as_bytes());
        map
    }

    #[test]
    fn the_four_forms_map_names_and_addresses() {
        let map = mailmap(
            "# comment <x@x>\n\
             Proper <a@x>\n\
             <new@x> <b@x>\n\
             Proper C <c@x> <old-c@x>\n\
             Proper D <d@x> Nick <shared@x>\n\
             Other <shared@x>\n\
             no address\n\
             Empty <> <a@x>\n",
        );
        let check = |name: &str, email: &str, expected: Option<(&str, &str)>| {
            let expected = expected.map(|(name, email)| (name.as_bytes(), email.as_bytes()));
            assert_eq!(map.map(name.as_bytes(), email.as_bytes()), expected);
        };
        check("x", "A@X", Some(("Proper", "A@X")));
        check("x", "b@x", Some(("x", "new@x")));
        check("x", "old-c@x", Some(("Proper C", "c@x")));
        check("nick", "shared@x", Some(("Proper D", "d@x")));
        check("someone", "shared@x", Some(("Other", "shared@x")));
        check("x", "c@x", None);
    }

    #[test]
    fn only_the_named_headers_change() {
        let map = mailmap("New <new@x> <old@x>");
        let commit = b"tree 1\nauthor Old <old@x> 1 +0000\ncommitter <old@x> 2 +0000\nauthor broken <old@x\n\nauthor Old <old@x>\n";
        let expected = b"tree 1\nauthor New <new@x> 1 +0000\ncommitter New <new@x> 2 +0000\nauthor broken <old@x\n\nauthor Old <old@x>\n";
        assert_eq!(map.rewrite_headers(commit, &[b"author ", b"committer "]), expected);
        assert_eq!(map.rewrite_headers(b"author Old <old@x>", &[b"committer "]), b"author Old <old@x>");
    }

    #[test]
    fn a_contact_formats_the_name_when_known() {
        let map = mailmap(
            "Proper <a@x>\n\
             <new@x> <b@x>\n\
             Bug Reports <bugs-new@company.xx> Bugs <bugs@company.xx>\n",
        );
        let check = |contact: &str, expected: &str| {
            assert_eq!(map.format_contact(contact.as_bytes()), expected.as_bytes());
        };
        check("Other <a@x>", "Proper <a@x>");
        check("a@x", "Proper <a@x>");
        check("x <b@x>", "x <new@x>");
        check("x@y", "<x@y>");
        check("bugs@company.xx", "<bugs@company.xx>");
        check("Bugs <bugs@company.xx>", "Bug Reports <bugs-new@company.xx>");
        check("Other <bugs@company.xx>", "Other <bugs@company.xx>");
        check("", "<>");
        check("broken <a@x", "<broken <a@x>");
    }

    #[test]
    fn spaces_and_empty_pairs_follow_the_grammar() {
        let map = mailmap("Bee <bee@x> <>\nCee <> <c@x>\nDee <dee@x>  D  <d@x>\n");
        assert_eq!(map.format_contact(b"A <>"), b"Bee <bee@x>");
        assert_eq!(map.format_contact(b"C <c@x>"), b"C <c@x>");
        assert_eq!(map.format_contact(b"D <d@x>"), b"Dee <dee@x>");
        assert_eq!(map.format_contact(b"  D  <d@x>"), b"  D <d@x>");
        assert_eq!(map.format_contact(b"E < e@x >"), b"E < e@x >");
    }
}
