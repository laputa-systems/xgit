//! File changes (`M`, `D`, `C`, `R`, `deleteall`, `N`), `ls`, `cat-blob` and `get-mark`.

use crate::error::message;
use crate::index::{Settings, verify_path};
use crate::object::{self, ObjectKind};
use crate::oid::Oid;
use crate::quote;
use crate::{Error, Result};

use super::tree::{
    Content, Entry, Leaf, S_IFDIR, S_IFGITLINK, S_IFLNK, S_IFREG, construct_path_with_fanout,
    convert_num_notes_to_fanout, is_dir, is_gitlink,
};
use super::{Branch, Engine};

impl Engine<'_> {
    pub(super) fn file_change_m(&mut self, v: &[u8], b: &mut Branch) -> Result<()> {
        let Some((mut mode, consumed)) = Engine::parse_mode_prefix(v) else {
            return Err(self.command_error(&[b"corrupt mode: "]));
        };
        match mode {
            0o644 | 0o755 => mode |= S_IFREG,
            0o100644 | 0o100755 | S_IFLNK | S_IFDIR | S_IFGITLINK => {}
            _ => return Err(self.command_error(&[b"corrupt mode: "])),
        }
        let mut p = &v[consumed..];
        let mut inline_data = false;
        let mut oid: Option<Oid> = None;
        let mut record_kind: Option<Option<ObjectKind>> = None;
        if p.first() == Some(&b':') {
            let (mark, rest) = self.parse_mark_ref_space(p)?;
            let found = self.find_mark(mark)?;
            oid = Some(found);
            record_kind = Some(self.objects.get(&found).map(|record| record.kind));
            p = rest;
        } else if let Some(rest) = p.strip_prefix(b"inline ") {
            inline_data = true;
            p = rest;
        } else {
            let Some((found, rest)) = self.parse_mapped_oid_hex(p) else {
                return Err(self.command_error(&[b"invalid dataref: "]));
            };
            oid = Some(found);
            record_kind = Some(self.objects.get(&found).map(|record| record.kind));
            p = rest;
            if p.first() != Some(&b' ') {
                return Err(self.command_error(&[b"missing space after SHA1: "]));
            }
            p = &p[1..];
        }
        let path = self.parse_path_eol(p, "path")?;
        let empty_tree = object::hash_object(self.hash, ObjectKind::Tree, b"")?;
        if is_dir(mode) && oid == Some(empty_tree) && !path.is_empty() {
            self.tree_content_remove(&mut b.tree, &path, None, false)?;
            return Ok(());
        }
        if is_gitlink(mode) {
            if inline_data {
                return Err(self.command_error(&[b"Git links cannot be specified 'inline': "]));
            }
            if let Some(Some(kind)) = record_kind
                && kind != ObjectKind::Commit
            {
                return Err(self.command_error(&[
                    b"not a commit (actually a ",
                    kind.name().as_bytes(),
                    b"): ",
                ]));
            }
        } else if inline_data {
            if is_dir(mode) {
                return Err(self.command_error(&[b"directories cannot be specified 'inline': "]));
            }
            let mut stored: Option<Oid> = None;
            while self.read_next_command()? {
                if let Some(rest) = self.command_buf.strip_prefix(b"cat-blob ").map(|r| r.to_vec()) {
                    self.parse_cat_blob(rest)?;
                } else {
                    stored = Some(self.parse_and_store_blob(0)?);
                    break;
                }
            }
            let Some(stored) = stored else { return Err(Error::fatal("EOF in data")); };
            oid = Some(stored);
        } else {
            let expected = if is_dir(mode) { ObjectKind::Tree } else { ObjectKind::Blob };
            let actual = match record_kind {
                Some(Some(kind)) => Some(kind),
                _ => match oid {
                    Some(found) => self.object_kind(&found)?,
                    None => None,
                },
            };
            let Some(actual) = actual else {
                let what: &[u8] = if is_dir(mode) { b"tree" } else { b"blob" };
                return Err(self.command_error(&[what, b" not found: "]));
            };
            if actual != expected {
                return Err(self.command_error(&[
                    b"not a ",
                    expected.name().as_bytes(),
                    b" (actually a ",
                    actual.name().as_bytes(),
                    b"): ",
                ]));
            }
        }
        if path.is_empty() {
            self.tree_content_replace(&mut b.tree, oid, mode, None)?;
            return Ok(());
        }
        let settings = Settings::from_config(&self.repository.config)?;
        if !verify_path(&path, u32::from(mode), &settings) {
            return Err(Error::fatal(message([&"invalid path '" as _, &path as _, &"'" as _])));
        }
        self.tree_content_set(&mut b.tree, &path, oid, mode, None)?;
        Ok(())
    }

    pub(super) fn file_change_d(&mut self, v: &[u8], b: &mut Branch) -> Result<()> {
        let path = self.parse_path_eol(v, "path")?;
        self.tree_content_remove(&mut b.tree, &path, None, true)?;
        Ok(())
    }

    pub(super) fn file_change_cr(&mut self, v: &[u8], b: &mut Branch, rename: bool) -> Result<()> {
        let (source, after) = self.parse_path_space(v, "source")?;
        let dest = self.parse_path_eol(&v[after..], "dest")?;
        let mut leaf = Leaf::default();
        if rename {
            self.tree_content_remove(&mut b.tree, &source, Some(&mut leaf), true)?;
        } else {
            self.tree_content_get(&mut b.tree, &source, &mut leaf, true)?;
        }
        if leaf.mode == 0 {
            return Err(Error::fatal(message([
                &"path " as _,
                &source as _,
                &" not in branch" as _,
            ])));
        }
        if dest.is_empty() {
            self.tree_content_replace(&mut b.tree, leaf.oid, leaf.mode, leaf.tree)?;
            return Ok(());
        }
        let settings = Settings::from_config(&self.repository.config)?;
        if !verify_path(&dest, u32::from(leaf.mode), &settings) {
            return Err(Error::fatal(message([&"invalid path '" as _, &dest as _, &"'" as _])));
        }
        self.tree_content_set(&mut b.tree, &dest, leaf.oid, leaf.mode, leaf.tree)?;
        Ok(())
    }

    pub(super) fn note_change_n(&mut self, v: &[u8], b: &mut Branch, old_fanout: &mut u8) -> Result<()> {
        if b.num_notes == 0 && *old_fanout == 0 {
            b.num_notes = self.change_note_fanout(&mut b.tree, 0xff)?;
            *old_fanout = convert_num_notes_to_fanout(b.num_notes);
        }
        let mut p = v;
        let mut oid: Option<Oid> = None;
        let mut inline_data = false;
        let mut oe_kind: Option<Option<ObjectKind>> = None;
        if p.first() == Some(&b':') {
            let (mark, rest) = self.parse_mark_ref_space(p)?;
            let found = self.find_mark(mark)?;
            oid = Some(found);
            oe_kind = Some(self.objects.get(&found).map(|record| record.kind));
            p = rest;
        } else if let Some(rest) = p.strip_prefix(b"inline ") {
            inline_data = true;
            p = rest;
        } else {
            let Some((found, rest)) = self.parse_mapped_oid_hex(p) else {
                return Err(self.command_error(&[b"invalid dataref: "]));
            };
            oid = Some(found);
            oe_kind = Some(self.objects.get(&found).map(|record| record.kind));
            p = rest;
            if p.first() != Some(&b' ') {
                return Err(self.command_error(&[b"missing space after SHA1: "]));
            }
            p = &p[1..];
        }
        let commit_oid = if let Some(branch) = self.branches.get(p) {
            let Some(found) = branch.oid else {
                return Err(Error::fatal("can't add a note on empty branch."));
            };
            found
        } else if p.first() == Some(&b':') {
            let mark = self.parse_mark_ref_eol(p)?;
            let found = self.find_mark(mark)?;
            let kind = self.objects.get(&found).map(|record| record.kind);
            if kind != Some(ObjectKind::Commit) {
                return Err(Error::fatal(format!("mark :{mark} not a commit")));
            }
            found
        } else if let Some(found) = self.resolve_objectish(p)? {
            match self.read_peeled_commit(&found)? {
                Some((commit_oid, data)) if data.len() >= self.hash.hex_len() + 6 => commit_oid,
                _ => {
                    return Err(Error::fatal(message([&"not a valid commit: " as _, &p as _])));
                }
            }
        } else {
            return Err(Error::fatal(message([
                &"invalid ref name or SHA1 expression: " as _,
                &p as _,
            ])));
        };
        let oid = if inline_data {
            self.read_next_command()?;
            Some(self.parse_and_store_blob(0)?)
        } else {
            oid
        };
        if inline_data {
        } else if let Some(Some(kind)) = oe_kind {
            if kind != ObjectKind::Blob {
                return Err(self.command_error(&[
                    b"not a blob (actually a ",
                    kind.name().as_bytes(),
                    b"): ",
                ]));
            }
        } else if let Some(found) = oid
            && !found.is_null()
        {
            match self.object_kind(&found)? {
                None => return Err(self.command_error(&[b"blob not found: "])),
                Some(kind) if kind != ObjectKind::Blob => {
                    return Err(self.command_error(&[
                        b"not a blob (actually a ",
                        kind.name().as_bytes(),
                        b"): ",
                    ]));
                }
                _ => {}
            }
        }
        let hex = commit_oid.to_string().into_bytes();
        let old_path = construct_path_with_fanout(&hex, *old_fanout, self.hash)?;
        if self.tree_content_remove(&mut b.tree, &old_path, None, false)? && b.num_notes > 0 {
            b.num_notes -= 1;
        }
        let Some(note_oid) = oid else { return Ok(()) };
        if note_oid.is_null() {
            return Ok(());
        }
        b.num_notes += 1;
        let new_fanout = convert_num_notes_to_fanout(b.num_notes);
        let new_path = construct_path_with_fanout(&hex, new_fanout, self.hash)?;
        self.tree_content_set(&mut b.tree, &new_path, Some(note_oid), S_IFREG | 0o644, None)?;
        Ok(())
    }

    pub(super) fn file_change_deleteall(&mut self, b: &mut Branch) {
        b.tree = Entry {
            name: Vec::new(),
            mode: S_IFDIR,
            oid: None,
            tree: Some(Box::new(Content::default())),
            previous: None,
        };
        b.num_notes = 0;
    }

    fn dereference_treeish(&self, oid: Oid) -> Result<Oid> {
        let mut current = oid;
        for _ in 0..64 {
            let kind = self
                .object_kind(&current)?
                .ok_or_else(|| Error::fatal(format!("object not found: {current}")))?;
            match kind {
                ObjectKind::Tree => return Ok(current),
                ObjectKind::Blob => return Err(self.command_error(&[b"not a tree-ish: "])),
                ObjectKind::Tag | ObjectKind::Commit => {
                    let Some((_, data)) = self.read_object_any(&current)? else {
                        return Err(Error::fatal(format!("can't load object {current}")));
                    };
                    let key: &[u8] = if kind == ObjectKind::Tag { b"object " } else { b"tree " };
                    let invalid = || {
                        self.command_error(&[
                            b"invalid SHA1 in ",
                            kind.name().as_bytes(),
                            b": ",
                        ])
                    };
                    let hex = data.strip_prefix(key).and_then(|rest| rest.get(..self.hash.hex_len()));
                    let Some(next) = hex.and_then(|hex| Oid::from_hex(self.hash, hex)) else {
                        return Err(invalid());
                    };
                    current = next;
                }
            }
        }
        Err(Error::fatal("tag chain too long"))
    }

    fn parse_treeish_dataref(&mut self, p: &mut &[u8]) -> Result<Oid> {
        if p.first() == Some(&b':') {
            let (mark, rest) = self.parse_mark_ref_space(p)?;
            let oid = self.find_mark(mark)?;
            *p = rest;
            return self.dereference_treeish(oid);
        }
        let Some((oid, rest)) = self.parse_mapped_oid_hex(p) else {
            return Err(self.command_error(&[b"invalid dataref: "]));
        };
        *p = rest;
        if p.first() != Some(&b' ') {
            return Err(self.command_error(&[b"missing space after tree-ish: "]));
        }
        *p = &p[1..];
        self.dereference_treeish(oid)
    }

    fn ls_common(&mut self, root: &mut Entry, p: &[u8]) -> Result<()> {
        let path = self.parse_path_eol(p, "path")?;
        let mut leaf = Leaf::default();
        self.tree_content_get(root, &path, &mut leaf, true)?;
        let mut entry =
            Entry { name: leaf.name, mode: leaf.mode, oid: leaf.oid, tree: leaf.tree, previous: None };
        if is_dir(entry.mode) {
            self.store_tree(&mut entry)?;
        }
        self.print_ls(entry.mode, entry.oid, &path)
    }

    pub(super) fn parse_ls_top(&mut self, v: Vec<u8>) -> Result<()> {
        let mut p = v.as_slice();
        if p.first() == Some(&b'"') {
            return Err(self.command_error(&[b"not in a commit: "]));
        }
        let oid = self.parse_treeish_dataref(&mut p)?;
        let mut root = Entry {
            name: Vec::new(),
            mode: S_IFDIR,
            oid: if oid.is_null() { None } else { Some(oid) },
            tree: None,
            previous: None,
        };
        self.load_tree(&mut root)?;
        self.ls_common(&mut root, p)
    }

    pub(super) fn parse_ls_in_branch(&mut self, v: &[u8], b: &mut Branch) -> Result<()> {
        if v.first() == Some(&b'"') {
            return self.ls_common(&mut b.tree, v);
        }
        let mut p = v;
        let oid = self.parse_treeish_dataref(&mut p)?;
        let mut root = Entry {
            name: Vec::new(),
            mode: S_IFDIR,
            oid: if oid.is_null() { None } else { Some(oid) },
            tree: None,
            previous: None,
        };
        self.load_tree(&mut root)?;
        self.ls_common(&mut root, p)
    }

    fn print_ls(&mut self, mode: u16, oid: Option<Oid>, path: &[u8]) -> Result<()> {
        let mut line = Vec::new();
        if mode == 0 {
            line.extend_from_slice(b"missing ");
            quote::quote_c_style(path, false, &mut line);
            line.push(b'\n');
        } else {
            let kind: &[u8] = if is_gitlink(mode) {
                b"commit"
            } else if is_dir(mode) {
                b"tree"
            } else {
                b"blob"
            };
            let oid = oid.unwrap_or_else(|| Oid::null(self.hash));
            line.extend_from_slice(format!("{:06o} ", mode & !0o4000).as_bytes());
            line.extend_from_slice(kind);
            line.push(b' ');
            line.extend_from_slice(oid.to_string().as_bytes());
            line.push(b'\t');
            quote::quote_c_style(path, false, &mut line);
            line.push(b'\n');
        }
        self.query_write(&line)
    }

    pub(super) fn parse_cat_blob(&mut self, v: Vec<u8>) -> Result<()> {
        if v.first() == Some(&b':') {
            let mark = self.parse_mark_ref_eol(&v)?;
            let oid = self.find_mark(mark)?;
            self.cat_blob(&oid)
        } else {
            let Some((oid, rest)) = self.parse_mapped_oid_hex(&v) else {
                return Err(self.command_error(&[b"invalid dataref: "]));
            };
            if !rest.is_empty() {
                return Err(self.command_error(&[b"garbage after SHA1: "]));
            }
            self.cat_blob(&oid)
        }
    }

    fn cat_blob(&mut self, oid: &Oid) -> Result<()> {
        match self.read_object_any(oid)? {
            None => {
                let line = format!("{oid} missing\n").into_bytes();
                self.query_write(&line)
            }
            Some((kind, data)) => {
                if kind != ObjectKind::Blob {
                    return Err(Error::fatal(format!(
                        "object {oid} is a {} but a blob was expected.",
                        kind.name()
                    )));
                }
                let mut out = format!("{oid} blob {}\n", data.len()).into_bytes();
                out.extend_from_slice(&data);
                out.push(b'\n');
                self.query_write(&out)
            }
        }
    }

    pub(super) fn parse_get_mark(&mut self, v: Vec<u8>) -> Result<()> {
        if v.first() != Some(&b':') {
            return Err(self.command_error(&[b"not a mark: ", &v]));
        }
        let mark = self.parse_mark_ref_eol(&v)?;
        let oid = self.find_mark(mark)?;
        let line = format!("{oid}\n").into_bytes();
        self.query_write(&line)
    }
}
