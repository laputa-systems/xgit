//! Checking patches against the index and worktree, three-way fallback, and writing results.

use std::ffi::OsStr;
use std::fs::{self, Metadata, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, symlink};
use std::path::Path;

use crate::attributes::Sources;
use crate::convert::CheckoutMetadata;
use crate::error::errno_text;
use crate::index::{
    AddOptions, Entry, Index, Settings, Stage, Storage, Worktree, WritePolicy, is_missing,
    verify_path,
};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::packidx::OidPrefix;
use crate::tree::Mode;
use crate::{Error, Result};

use super::hunk::{Image, apply_fragments};
use super::parse::Patch;
use super::{FnEntry, State};

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFGITLINK: u32 = 0o160_000;

fn fs_path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn lstat(path: &[u8]) -> std::io::Result<Metadata> {
    fs::symlink_metadata(fs_path(path))
}

fn create_ce_mode(mode: u32) -> u32 {
    match mode & S_IFMT {
        S_IFLNK => S_IFLNK,
        S_IFDIR | S_IFGITLINK => S_IFGITLINK,
        _ => S_IFREG | if mode & 0o100 != 0 { 0o755 } else { 0o644 },
    }
}

fn ce_mode_from_stat(settings: &Settings, ce: Option<&Entry>, mode: u32) -> u32 {
    let file_type = mode & S_IFMT;
    if file_type == S_IFREG
        && !settings.symlinks
        && ce.is_some_and(|entry| entry.mode == Mode::SYMLINK)
    {
        return S_IFLNK;
    }
    if file_type == S_IFREG && !settings.trust_executable {
        if let Some(entry) = ce
            && matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE)
        {
            return entry.mode.bits() as u32;
        }
        return S_IFREG | 0o644;
    }
    create_ce_mode(mode)
}

impl<'a> State<'a> {
    fn settings(&self) -> Result<Settings> {
        Settings::from_config(self.config)
    }

    fn index_entry(&mut self, path: &[u8]) -> Result<Option<Entry>> {
        let repository = self.repository;
        let odb = self.odb;
        let environment = self.environment;
        let icase = self.config.flag("core.ignorecase")?.unwrap_or(false);
        let Some(index) = self.index.as_mut() else { return Ok(None) };
        if let (Some(repository), Some(odb)) = (repository, odb) {
            index.expand_to_path(repository, environment, odb, path, icase)?;
        }
        Ok(index.stages(path)?.first().cloned())
    }

    fn has_symlink_leading_path(&self, path: &[u8]) -> bool {
        for at in 1..path.len() {
            if path[at] == b'/' {
                if let Ok(meta) = lstat(&path[..at]) {
                    if meta.file_type().is_symlink() {
                        return true;
                    }
                    if !meta.is_dir() {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
        false
    }

    fn index_symlink(&self, path: &[u8]) -> bool {
        let Some(index) = self.index.as_ref() else { return false };
        let Ok(stages) = index.stages(path) else { return false };
        stages.iter().any(|entry| entry.mode == Mode::SYMLINK)
    }

    fn path_is_beyond_symlink(&self, name: &[u8]) -> bool {
        let mut len = name.len();
        loop {
            loop {
                if len == 0 {
                    break;
                }
                len -= 1;
                if name[len] == b'/' {
                    break;
                }
            }
            if len == 0 {
                break;
            }
            let prefix = &name[..len];
            if self.kept_symlinks.contains(prefix) {
                return true;
            }
            if self.removed_symlinks.contains(prefix) {
                continue;
            }
            if self.check_index {
                if self.index_symlink(prefix) {
                    return true;
                }
            } else if lstat(prefix).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return true;
            }
        }
        false
    }

    fn prepare_symlink_changes(&mut self, patches: &[Patch]) {
        for patch in patches {
            if let Some(old) = patch.old_name.as_deref()
                && patch.old_mode & S_IFMT == S_IFLNK
                && (patch.is_rename || patch.is_delete != 0)
            {
                self.removed_symlinks.insert(old.to_vec());
            }
            if let Some(new) = patch.new_name.as_deref()
                && patch.new_mode & S_IFMT == S_IFLNK
            {
                self.kept_symlinks.insert(new.to_vec());
            }
        }
    }

    fn in_fn_table(&self, name: Option<&[u8]>) -> Option<FnEntry> {
        let name = name?;
        self.fn_table.get(name).copied()
    }

    fn previous_patch(
        &self,
        patch: &Patch,
        patches: &[Patch],
    ) -> (Option<usize>, bool) {
        if patch.is_copy || patch.is_rename {
            return (None, false);
        }
        let Some(previous) = self.in_fn_table(patch.old_name.as_deref()) else {
            return (None, false);
        };
        match previous {
            FnEntry::ToBeDeleted => (None, false),
            FnEntry::WasDeleted => (None, true),
            FnEntry::Patch(index) => {
                let _ = patches;
                (Some(index), false)
            }
        }
    }

    fn add_to_fn_table(&mut self, index: usize, patch: &Patch) {
        if let Some(new) = patch.new_name.as_deref() {
            self.fn_table.insert(new.to_vec(), FnEntry::Patch(index));
        }
        if patch.new_name.is_none() || patch.is_rename {
            if let Some(old) = patch.old_name.as_deref() {
                self.fn_table.insert(old.to_vec(), FnEntry::WasDeleted);
            }
        }
    }

    fn prepare_fn_table(&mut self, patches: &[Patch]) {
        for patch in patches {
            if patch.new_name.is_none() || patch.is_rename {
                if let Some(old) = patch.old_name.as_deref() {
                    self.fn_table.insert(old.to_vec(), FnEntry::ToBeDeleted);
                }
            }
        }
    }

    fn read_blob_object(&self, oid: &Oid, mode: u32) -> Option<Vec<u8>> {
        if mode & S_IFMT == S_IFGITLINK {
            let mut out = b"Subproject commit ".to_vec();
            out.extend_from_slice(oid.to_string().as_bytes());
            out.push(b'\n');
            return Some(out);
        }
        let odb = self.odb?;
        match odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => Some(object.data),
            _ => None,
        }
    }

    fn read_file_or_gitlink(&self, ce: Option<&Entry>) -> Option<Vec<u8>> {
        let ce = ce?;
        self.read_blob_object(&ce.oid, ce.mode.bits() as u32)
    }

    fn has_other_conversion(&self, path: &[u8]) -> Result<bool> {
        let Some(attributes) = self.attributes.as_ref() else { return Ok(false) };
        let sources = Sources { repository: self.repository, odb: self.odb, index: None };
        let values = attributes.get(sources, path)?;
        let filter = matches!(
            values.get(b"filter".as_slice()),
            Some(crate::attributes::Value::Value(value)) if !value.is_empty()
        );
        let encoding = matches!(
            values.get(b"working-tree-encoding".as_slice()),
            Some(crate::attributes::Value::Value(value))
                if !value.is_empty()
                    && !value.eq_ignore_ascii_case(b"utf-8")
                    && !value.eq_ignore_ascii_case(b"utf8")
        );
        let ident = values.get(b"ident".as_slice()) == Some(&crate::attributes::Value::True);
        Ok(filter || encoding || ident)
    }

    fn read_old_data(
        &mut self,
        st: &Metadata,
        patch: &Patch,
        path: &[u8],
    ) -> Result<std::result::Result<Vec<u8>, ()>> {
        if st.file_type().is_symlink() {
            return match fs::read_link(fs_path(path)) {
                Ok(target) => Ok(Ok(target.as_os_str().as_bytes().to_vec())),
                Err(_) => {
                    let msg = super::concat(&[b"unable to read symlink ", path]);
                    self.error(&msg);
                    Ok(Err(()))
                }
            };
        }
        if st.is_file() {
            let data = match fs::read(fs_path(path)) {
                Ok(data) => data,
                Err(_) => {
                    let msg = super::concat(&[b"unable to open or read ", path]);
                    self.error(&msg);
                    return Ok(Err(()));
                }
            };
            if data.len() as u64 != st.len() {
                let msg = super::concat(&[b"unable to open or read ", path]);
                self.error(&msg);
                return Ok(Err(()));
            }
            if patch.crlf_in_old {
                if self.has_other_conversion(path)? {
                    return Err(Error::unsupported(
                        "convert_to_git with CONV_EOL_KEEP_CRLF alongside filters, encodings or ident",
                    ));
                }
                return Ok(Ok(data));
            }
            let converter = self.converter.as_ref().unwrap();
            let sources = Sources { repository: self.repository, odb: self.odb, index: None };
            let converted = converter.convert_to_git(sources, path, data, Storage::HashOnly)?;
            return Ok(Ok(converted));
        }
        Ok(Err(()))
    }


}

fn checkout_target(
    state: &mut State<'_>,
    ce: &Entry,
    st: &mut Option<Metadata>,
) -> Result<i32> {
    let Some(repository) = state.repository else { return Ok(-1) };
    let Some(odb) = state.odb else { return Ok(-1) };
    let mut index = state.index.take().unwrap_or_else(|| Index::empty(state.hash));
    let mut checkout = crate::entry::Checkout::new(repository, state.environment, odb)?;
    let written = checkout.checkout_entry(&mut index, ce, None)?;
    state.index = Some(index);
    if !written {
        let msg = super::concat(&[b"cannot checkout ", &ce.path]);
        state.error(&msg);
        return Ok(-1);
    }
    match lstat(&ce.path) {
        Ok(meta) => {
            *st = Some(meta);
            Ok(0)
        }
        Err(_) => {
            let msg = super::concat(&[b"cannot checkout ", &ce.path]);
            state.error(&msg);
            Ok(-1)
        }
    }
}

fn verify_index_match(state: &State<'_>, ce: &Entry, st: &Metadata) -> Result<bool> {
    if ce.mode == Mode::GITLINK {
        return Ok(st.is_dir());
    }
    let Some(repository) = state.repository else { return Ok(false) };
    let Some(odb) = state.odb else { return Ok(false) };
    let index = state.index.as_ref();
    let Some(index) = index else { return Ok(false) };
    let worktree = Worktree::open(repository, state.environment, odb)?;
    Ok(worktree.matches(index, ce, st, crate::index::Trust::Files)?)
}

impl<'a> State<'a> {
    fn check_preimage(
        &mut self,
        patches: &[Patch],
        patch: &mut Patch,
    ) -> Result<(i32, Option<Entry>, Option<Metadata>)> {
        let old_name = match patch.old_name.clone() {
            Some(name) => name,
            None => return Ok((0, None, None)),
        };
        let (previous, gone) = self.previous_patch(patch, patches);
        if gone {
            let msg = super::concat(&[b"path ", &old_name, b" has been renamed/deleted"]);
            self.error(&msg);
            return Ok((-1, None, None));
        }
        let mut st_mode = 0u32;
        let mut stat_ret = 0i32;
        let mut st: Option<Metadata> = None;
        let mut ce: Option<Entry> = None;
        if let Some(index) = previous {
            if let Some(prev) = patches.get(index) {
                st_mode = prev.new_mode;
            }
        } else if !self.cached {
            match lstat(&old_name) {
                Ok(meta) => st = Some(meta),
                Err(error) => {
                    if is_missing(&error) {
                        stat_ret = -1;
                    } else {
                        let msg = super::concat(&[
                            &old_name,
                            b": ",
                            errno_text(&error).as_bytes(),
                        ]);
                        self.error(&msg);
                        return Ok((-1, None, None));
                    }
                }
            }
        }
        if self.check_index && previous.is_none() {
            let found = self.index_entry(&old_name)?;
            let Some(entry) = found else {
                if patch.is_new < 0 {
                    patch.is_new = 1;
                    patch.is_delete = 0;
                    patch.old_name = None;
                    return Ok((0, None, None));
                }
                let msg = super::concat(&[&old_name, b": does not exist in index"]);
                self.error(&msg);
                return Ok((-1, None, None));
            };
            if stat_ret < 0 {
                let status = checkout_target(self, &entry, &mut st)?;
                if status != 0 {
                    return Ok((-1, None, None));
                }
            }
            if !self.cached {
                let st_ref = st.as_ref().unwrap();
                if !verify_index_match(self, &entry, st_ref)? {
                    let msg = super::concat(&[&old_name, b": does not match index"]);
                    self.error(&msg);
                    return Ok((-1, None, None));
                }
            }
            if self.cached {
                st_mode = entry.mode.bits() as u32;
            }
            ce = Some(entry);
        } else if stat_ret < 0 {
            if patch.is_new < 0 {
                patch.is_new = 1;
                patch.is_delete = 0;
                patch.old_name = None;
                return Ok((0, None, None));
            }
            let msg = super::concat(&[&old_name, b": No such file or directory"]);
            self.error(&msg);
            return Ok((-1, None, None));
        }
        if !self.cached && previous.is_none() {
            let settings = self.settings()?;
            let meta = st.as_ref().unwrap();
            let meta_mode = meta.mode();
            if settings.trust_executable || meta_mode & S_IFMT != S_IFREG {
                st_mode = ce_mode_from_stat(&settings, ce.as_ref(), meta_mode);
            } else if let Some(entry) = ce.as_ref() {
                st_mode = entry.mode.bits() as u32;
            } else {
                st_mode = patch.old_mode;
            }
        }
        if patch.is_new < 0 {
            patch.is_new = 0;
        }
        if patch.old_mode == 0 {
            patch.old_mode = st_mode;
        }
        if (st_mode ^ patch.old_mode) & S_IFMT != 0 {
            let msg = super::concat(&[&old_name, b": wrong type"]);
            self.error(&msg);
            return Ok((-1, None, None));
        }
        if st_mode != patch.old_mode {
            let msg = super::concat(&[
                &old_name,
                format!(" has type {:o}, expected {:o}", st_mode, patch.old_mode).as_bytes(),
            ]);
            self.warning(&msg);
        }
        if patch.new_mode == 0 && patch.is_delete == 0 {
            patch.new_mode = st_mode;
        }
        Ok((0, ce, st))
    }

    fn load_preimage(
        &mut self,
        patches: &[Patch],
        patch: &mut Patch,
        st: Option<&Metadata>,
        ce: Option<&Entry>,
    ) -> Result<Option<Image>> {
        let (previous, gone) = self.previous_patch(patch, patches);
        if gone {
            let msg = super::concat(&[
                b"path ",
                patch.old_name.as_deref().unwrap_or(b""),
                b" has been renamed/deleted",
            ]);
            self.error(&msg);
            return Ok(None);
        }
        let buf = if let Some(index) = previous {
            patches.get(index).map(|prev| prev.result.clone()).unwrap_or_default()
        } else {
            let mut buf = Vec::new();
            if self.cached || self.check_index {
                if let Some(data) = self.read_file_or_gitlink(ce) {
                    buf = data;
                } else if ce.is_some() {
                    let msg = super::concat(&[
                        b"failed to read ",
                        patch.old_name.as_deref().unwrap_or(b""),
                    ]);
                    self.error(&msg);
                    return Ok(None);
                }
            } else if let Some(name) = patch.old_name.as_deref() {
                if patch.old_mode & S_IFMT == S_IFGITLINK {
                    if let Some(data) = self.read_file_or_gitlink(ce) {
                        buf = data;
                    } else {
                        patch.fragments.clear();
                    }
                } else if self.has_symlink_leading_path(name) {
                    let msg = super::concat(&[b"reading from '", name, b"' beyond a symbolic link"]);
                    self.error(&msg);
                    return Ok(None);
                } else if let Some(meta) = st {
                    match self.read_old_data(meta, patch, name)? {
                        Ok(data) => buf = data,
                        Err(()) => {
                            let msg = super::concat(&[b"failed to read ", name]);
                            self.error(&msg);
                            return Ok(None);
                        }
                    }
                } else {
                    let msg = super::concat(&[b"failed to read ", name]);
                    self.error(&msg);
                    return Ok(None);
                }
            }
            buf
        };
        let mut image = Image::default();
        image.prepare(buf, !patch.is_binary);
        Ok(Some(image))
    }
}

impl<'a> State<'a> {
    fn resolve_oid_prefix(&self, prefix: &[u8]) -> Option<Oid> {
        if prefix.is_empty() {
            return None;
        }
        if prefix.len() == self.hash.hex_len() {
            return Oid::from_hex(self.hash, prefix);
        }
        let odb = self.odb?;
        let prefix = OidPrefix::from_hex(self.hash, prefix)?;
        match odb.with_prefix(&prefix) {
            Ok(found) if found.len() == 1 => Some(found[0]),
            _ => None,
        }
    }

    fn get_oid_blob(&self, prefix: &[u8]) -> Option<Oid> {
        if prefix.len() == self.hash.hex_len() {
            let oid = Oid::from_hex(self.hash, prefix)?;
            let odb = self.odb?;
            match odb.read(&oid) {
                Ok(Some(object)) if object.kind == ObjectKind::Blob => Some(oid),
                _ => None,
            }
        } else {
            let odb = self.odb?;
            let prefix = OidPrefix::from_hex(self.hash, prefix)?;
            let found = odb.with_prefix(&prefix).ok()?;
            let mut blobs = found.iter().filter(|oid| {
                matches!(odb.read(oid), Ok(Some(object)) if object.kind == ObjectKind::Blob)
            });
            let first = blobs.next().copied()?;
            if blobs.next().is_some() {
                return None;
            }
            Some(first)
        }
    }

    fn resolve_to(&self, image: &mut Image, oid: &Oid) -> Result<i32> {
        let odb = self.odb.ok_or_else(|| Error::fatal("no object database"))?;
        let object = match odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => object,
            _ => {
                let msg = super::concat(&[
                    b"unable to read blob object ",
                    oid.to_string().as_bytes(),
                ]);
                return Err(Error::Fatal(msg));
            }
        };
        image.buf = object.data;
        image.lines.clear();
        Ok(0)
    }

    fn three_way_merge(
        &mut self,
        image: &mut Image,
        path: &[u8],
        base: &Oid,
        ours: &Oid,
        theirs: &Oid,
    ) -> Result<i32> {
        if base == ours {
            return self.resolve_to(image, theirs);
        }
        if base == theirs || ours == theirs {
            return self.resolve_to(image, ours);
        }
        let odb = self.odb.ok_or_else(|| Error::fatal("no object database"))?;
        let read = |oid: &Oid| -> Result<Vec<u8>> {
            match odb.read(oid) {
                Ok(Some(object)) if object.kind == ObjectKind::Blob => Ok(object.data),
                _ => {
                    let msg = super::concat(&[
                        b"unable to read blob object ",
                        oid.to_string().as_bytes(),
                    ]);
                    Err(Error::Fatal(msg))
                }
            }
        };
        let base_data = read(base)?;
        let our_data = read(ours)?;
        let their_data = read(theirs)?;
        let style = match self.config.get("merge.conflictstyle") {
            Some(entry) => {
                let value = entry.value.as_deref().unwrap_or(b"");
                match crate::xmerge::ConflictStyle::parse(value) {
                    Some(style) => style,
                    None => {
                        let msg = super::concat(&[
                            b"unknown style '",
                            value,
                            b"' given for 'merge.conflictstyle'",
                        ]);
                        return Err(Error::Fatal(msg));
                    }
                }
            }
            None => crate::xmerge::ConflictStyle::Merge,
        };
        let favor = match self.merge_variant {
            1 => crate::xmerge::Favor::Ours,
            2 => crate::xmerge::Favor::Theirs,
            3 => crate::xmerge::Favor::Union,
            _ => crate::xmerge::Favor::None,
        };
        let marker = self.marker_size(path);
        let mut params =
            crate::xmerge::MergeParams::new(b"base", b"ours", b"theirs");
        params.style = style;
        params.favor = favor;
        params.marker_size = marker;
        let result = crate::xmerge::merge(&base_data, &our_data, &their_data, &params);
        if result.conflicts > 0 && is_binary(&base_data) && is_binary(&our_data) && is_binary(&their_data) {
            let msg = super::concat(&[
                b"Cannot merge binary files: ",
                path,
                b" (ours vs. theirs)",
            ]);
            self.warning(&msg);
        }
        image.buf = result.data;
        image.lines.clear();
        Ok(i32::from(result.conflicts > 0))
    }

    fn load_current(&mut self, patch: &mut Patch) -> Result<Option<Image>> {
        let Some(name) = patch.new_name.clone() else { return Ok(None) };
        let entry = self.index_entry(&name)?;
        let Some(entry) = entry else {
            let msg = super::concat(&[&name, b": does not exist in index"]);
            self.error(&msg);
            return Ok(None);
        };
        let st = match lstat(&name) {
            Ok(meta) => Some(meta),
            Err(error) => {
                if !is_missing(&error) {
                    let msg = super::concat(&[&name, b": ", errno_text(&error).as_bytes()]);
                    self.error(&msg);
                    return Ok(None);
                }
                let mut st = None;
                if checkout_target(self, &entry, &mut st)? != 0 {
                    return Ok(None);
                }
                st
            }
        };
        let meta_ref = st.as_ref().unwrap();
        if !verify_index_match(self, &entry, meta_ref)? {
            let msg = super::concat(&[&name, b": does not match index"]);
            self.error(&msg);
            return Ok(None);
        }
        let mut buf = Vec::new();
        if self.cached || self.check_index {
            if let Some(data) = self.read_file_or_gitlink(Some(&entry)) {
                buf = data;
            }
        } else if patch.old_mode & S_IFMT == S_IFGITLINK {
            if let Some(data) = self.read_file_or_gitlink(Some(&entry)) {
                buf = data;
            }
        } else {
            match self.read_old_data(meta_ref, patch, &name)? {
                Ok(data) => buf = data,
                Err(()) => {
                    let msg = super::concat(&[b"failed to read ", &name]);
                    self.error(&msg);
                    return Ok(None);
                }
            }
        }
        let mut image = Image::default();
        image.prepare(buf, !patch.is_binary);
        Ok(Some(image))
    }

    fn try_threeway(
        &mut self,
        patches: &[Patch],
        image: &mut Image,
        patch: &mut Patch,
        st: Option<&Metadata>,
        ce: Option<&Entry>,
    ) -> Result<i32> {
        if patch.is_delete != 0
            || patch.old_mode & S_IFMT == S_IFGITLINK
            || patch.new_mode & S_IFMT == S_IFGITLINK
            || (patch.is_new != 0 && !patch.direct_to_threeway)
            || (patch.is_rename && patch.lines_added == 0 && patch.lines_deleted == 0)
        {
            return Ok(-1);
        }
        let mut buf = Vec::new();
        let pre_oid;
        if patch.is_new != 0 {
            pre_oid = self.write_blob(b"")?;
        } else {
            let Some(oid) = self.resolve_oid_prefix(&patch.old_oid_prefix) else {
                self.error(b"repository lacks the necessary blob to perform 3-way merge.");
                return Ok(-1);
            };
            let Some(data) = self.read_blob_object(&oid, patch.old_mode) else {
                self.error(b"repository lacks the necessary blob to perform 3-way merge.");
                return Ok(-1);
            };
            pre_oid = oid;
            buf = data;
        }
        if self.verbosity > -1 && patch.direct_to_threeway {
            self.plain_err(b"Performing three-way merge...\n");
        }
        let mut tmp_image = Image::default();
        tmp_image.prepare(buf, true);
        if apply_fragments(self, &mut tmp_image, patch) < 0 {
            return Ok(-1);
        }
        let post_oid = self.write_blob(&tmp_image.buf)?;
        let our_image = if patch.is_new != 0 {
            match self.load_current(patch)? {
                Some(image) => image,
                None => {
                    let msg = super::concat(&[
                        b"cannot read the current contents of '",
                        patch.new_name.as_deref().unwrap_or(b""),
                        b"'",
                    ]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        } else {
            match self.load_preimage(patches, patch, st, ce)? {
                Some(image) => image,
                None => {
                    let msg = super::concat(&[
                        b"cannot read the current contents of '",
                        patch.old_name.as_deref().unwrap_or(b""),
                        b"'",
                    ]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        };
        let our_oid = self.write_blob(&our_image.buf)?;
        let status = self.three_way_merge(
            image,
            patch.new_name.as_deref().unwrap_or(b""),
            &pre_oid,
            &our_oid,
            &post_oid,
        )?;
        if status < 0 {
            if self.verbosity > -1 {
                self.plain_err(b"Failed to perform three-way merge...\n");
            }
            return Ok(status);
        }
        if status != 0 {
            patch.conflicted_threeway = true;
            patch.threeway_stage[0] = if patch.is_new != 0 {
                Oid::null(self.hash)
            } else {
                pre_oid
            };
            patch.threeway_stage[1] = our_oid;
            patch.threeway_stage[2] = post_oid;
            if self.verbosity > -1 {
                let msg = super::concat(&[
                    b"Applied patch to '",
                    patch.new_name.as_deref().unwrap_or(b""),
                    b"' with conflicts.\n",
                ]);
                self.plain_err(&msg);
            }
        } else if self.verbosity > -1 {
            let msg = super::concat(&[
                b"Applied patch to '",
                patch.new_name.as_deref().unwrap_or(b""),
                b"' cleanly.\n",
            ]);
            self.plain_err(&msg);
        }
        Ok(0)
    }

    fn apply_data(
        &mut self,
        patches: &[Patch],
        patch: &mut Patch,
        index: usize,
        st: Option<&Metadata>,
        ce: Option<&Entry>,
    ) -> Result<i32> {
        let Some(mut image) = self.load_preimage(patches, patch, st, ce)? else {
            return Ok(-1);
        };
        let threeway = if !self.threeway {
            -1
        } else {
            self.try_threeway(patches, &mut image, patch, st, ce)?
        };
        if !self.threeway || threeway < 0 {
            if self.verbosity > -1 && self.threeway && !patch.direct_to_threeway {
                self.plain_err(b"Falling back to direct application...\n");
            }
            if patch.direct_to_threeway || apply_fragments(self, &mut image, patch) < 0 {
                return Ok(-1);
            }
        }
        patch.result = std::mem::take(&mut image.buf);
        self.add_to_fn_table(index, patch);
        if patch.is_delete > 0 && !patch.result.is_empty() {
            self.error(b"removal patch leaves file contents");
            return Ok(-1);
        }
        Ok(0)
    }

    fn check_to_create(
        &mut self,
        new_name: &[u8],
        ok_if_exists: bool,
    ) -> Result<i32> {
        const EXISTS_IN_INDEX: i32 = 1;
        const EXISTS_IN_WORKTREE: i32 = 2;
        const EXISTS_IN_INDEX_AS_ITA: i32 = 3;
        if self.check_index && (!ok_if_exists || !self.cached) {
            let entry = self.index_entry(new_name)?;
            if let Some(entry) = entry {
                if !ok_if_exists && !entry.intent_to_add {
                    return Ok(EXISTS_IN_INDEX);
                }
                if !self.cached && entry.intent_to_add {
                    return Ok(EXISTS_IN_INDEX_AS_ITA);
                }
            }
        }
        if self.cached {
            return Ok(0);
        }
        match lstat(new_name) {
            Ok(meta) => {
                if meta.is_dir() || ok_if_exists {
                    return Ok(0);
                }
                if self.has_symlink_leading_path(new_name) {
                    return Ok(0);
                }
                return Ok(EXISTS_IN_WORKTREE);
            }
            Err(error) => {
                if !is_missing(&error) {
                    let msg = super::concat(&[
                        new_name,
                        b": ",
                        errno_text(&error).as_bytes(),
                    ]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        }
        Ok(0)
    }

    fn check_unsafe_path(&mut self, patch: &Patch) -> i32 {
        let old_name = if patch.is_delete != 0 {
            patch.old_name.as_deref()
        } else if patch.is_new == 0 && !patch.is_copy {
            patch.old_name.as_deref()
        } else {
            None
        };
        let new_name = if patch.is_delete == 0 {
            patch.new_name.as_deref()
        } else {
            None
        };
        let settings = match self.settings() {
            Ok(settings) => settings,
            Err(error) => return {
                let _ = error;
                -1
            },
        };
        if let Some(old) = old_name
            && !verify_path(old, patch.old_mode, &settings)
        {
            let msg = super::concat(&[b"invalid path '", old, b"'"]);
            self.error(&msg);
            return -1;
        }
        if let Some(new) = new_name
            && !verify_path(new, patch.new_mode, &settings)
        {
            let msg = super::concat(&[b"invalid path '", new, b"'"]);
            self.error(&msg);
            return -1;
        }
        0
    }

    fn check_patch(
        &mut self,
        patches: &[Patch],
        index: usize,
        patch: &mut Patch,
    ) -> Result<i32> {
        patch.rejected = true;
        let old_name_initial = patch.old_name.clone();
        let new_name_initial = patch.new_name.clone();
        let name = old_name_initial
            .clone()
            .or_else(|| new_name_initial.clone())
            .unwrap_or_default();
        let (status, ce, st) = self.check_preimage(patches, patch)?;
        if status != 0 {
            return Ok(status);
        }
        let old_name = patch.old_name.clone();
        let new_name = patch.new_name.clone();
        let ok_if_exists = matches!(
            self.in_fn_table(new_name.as_deref()),
            Some(FnEntry::WasDeleted | FnEntry::ToBeDeleted)
        );
        if let Some(new_name) = new_name.as_deref()
            && (patch.is_new > 0 || patch.is_rename || patch.is_copy)
        {
            let err = self.check_to_create(new_name, ok_if_exists)?;
            if err != 0 && self.threeway {
                patch.direct_to_threeway = true;
            } else {
                match err {
                    0 => {}
                    1 => {
                        let msg = super::concat(&[new_name, b": already exists in index"]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                    2 => {
                        let msg = super::concat(&[
                            new_name,
                            b": already exists in working directory",
                        ]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                    3 => {
                        let msg = super::concat(&[new_name, b": does not match index"]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                    other => return Ok(other),
                }
            }
            if patch.new_mode == 0 {
                patch.new_mode = if patch.is_new > 0 { 0o100_644 } else { patch.old_mode };
            }
        }
        if let (Some(new_name), Some(old_name)) = (new_name.as_deref(), old_name.as_deref()) {
            let same = old_name == new_name;
            if patch.new_mode == 0 {
                patch.new_mode = patch.old_mode;
            }
            if (patch.old_mode ^ patch.new_mode) & S_IFMT != 0 {
                let msg = if same {
                    super::concat(&[
                        format!(
                            "new mode ({:o}) of ",
                            patch.new_mode
                        )
                        .as_bytes(),
                        new_name,
                        format!(
                            " does not match old mode ({:o})",
                            patch.old_mode
                        )
                        .as_bytes(),
                    ])
                } else {
                    super::concat(&[
                        format!(
                            "new mode ({:o}) of ",
                            patch.new_mode
                        )
                        .as_bytes(),
                        new_name,
                        format!(
                            " does not match old mode ({:o}) of ",
                            patch.old_mode
                        )
                        .as_bytes(),
                        old_name,
                    ])
                };
                self.error(&msg);
                return Ok(-1);
            }
        }
        if !self.unsafe_paths && self.check_unsafe_path(patch) != 0 {
            return Ok(-128);
        }
        if patch.is_delete == 0
            && let Some(new_name) = patch.new_name.as_deref()
            && self.path_is_beyond_symlink(new_name)
        {
            let msg = super::concat(&[
                b"affected file '",
                new_name,
                b"' is beyond a symbolic link",
            ]);
            self.error(&msg);
            return Ok(-1);
        }
        if self.apply_data(patches, patch, index, st.as_ref(), ce.as_ref())? < 0 {
            let msg = super::concat(&[&name, b": patch does not apply"]);
            self.error(&msg);
            return Ok(-1);
        }
        patch.rejected = false;
        Ok(0)
    }

    pub(crate) fn check_patch_list(&mut self, list: &mut Vec<Patch>) -> Result<i32> {
        self.prepare_symlink_changes(list);
        self.prepare_fn_table(list);
        let mut errors: i32 = 0;
        for index in 0..list.len() {
            if self.verbosity > 0 {
                let patch = list[index].clone();
                self.say_checking(&patch);
            }
            let mut patch = std::mem::replace(&mut list[index], Patch::empty(self.hash));
            let result = self.check_patch(list, index, &mut patch)?;
            list[index] = patch;
            if result == -128 {
                return Ok(-128);
            }
            errors |= result;
        }
        Ok(errors)
    }
}

fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(8000)].contains(&0)
}

fn remove_or_warn(state: &mut State<'_>, mode: u32, path: &[u8]) -> bool {
    let result = if mode & S_IFMT == S_IFGITLINK {
        fs::remove_dir(fs_path(path))
    } else {
        fs::remove_file(fs_path(path))
    };
    match result {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            let verb = if mode & S_IFMT == S_IFGITLINK { "rmdir" } else { "unlink" };
            let msg = super::concat(&[
                format!("unable to {}", verb).as_bytes(),
                b" '",
                path,
                b"': ",
                errno_text(&error).as_bytes(),
            ]);
            state.warning(&msg);
            false
        }
    }
}

fn remove_path(state: &State<'_>, path: &[u8]) {
    let _ = fs::remove_file(fs_path(path));
    let mut end = path.len();
    loop {
        let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') else { break };
        let dir = &path[..slash];
        if dir.is_empty() {
            break;
        }
        if state.original_cwd.as_deref() == Some(dir) {
            break;
        }
        if fs::remove_dir(fs_path(dir)).is_err() {
            break;
        }
        end = slash;
    }
}

fn remove_file(state: &mut State<'_>, patch: &Patch, rmdir_empty: bool) -> Result<i32> {
    let Some(old_name) = patch.old_name.as_deref() else { return Ok(0) };
    if state.update_index
        && !state.ita_only
        && let Some(index) = state.index.as_mut()
        && index.remove(old_name).is_err()
    {
        let msg = super::concat(&[b"unable to remove ", old_name, b" from index"]);
        state.error(&msg);
        return Ok(-1);
    }
    if !state.cached {
        if remove_or_warn(state, patch.old_mode, old_name) && rmdir_empty {
            remove_path(state, old_name);
        }
    }
    Ok(0)
}

impl<'a> State<'a> {
    fn add_index_file(
        &mut self,
        path: &[u8],
        mode: u32,
        buf: &[u8],
    ) -> Result<i32> {
        let settings = self.settings()?;
        let ce_mode = Mode::from_bits(create_ce_mode(mode) as u16);
        let empty = Oid::null(self.hash);
        let mut entry = Entry::new(path.to_vec(), Stage::Merged, ce_mode, empty);
        if self.ita_only {
            entry.intent_to_add = true;
            match self.write_blob(b"") {
                Ok(oid) => entry.oid = oid,
                Err(_) => {
                    let msg = super::concat(&[b"unable to add cache entry for ", path]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        } else if ce_mode == Mode::GITLINK {
            let Some(rest) = buf.strip_prefix(b"Subproject commit ") else {
                let msg = super::concat(&[b"corrupt patch for submodule ", path]);
                self.error(&msg);
                return Ok(-1);
            };
            if rest.len() < self.hash.hex_len() {
                let msg = super::concat(&[b"corrupt patch for submodule ", path]);
                self.error(&msg);
                return Ok(-1);
            }
            match Oid::from_hex(self.hash, &rest[..self.hash.hex_len()]) {
                Some(oid) => entry.oid = oid,
                None => {
                    let msg = super::concat(&[b"corrupt patch for submodule ", path]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        } else {
            if !self.cached {
                match lstat(path) {
                    Ok(meta) => {
                        entry.stat = crate::index::Stat::from_metadata(&meta);
                        entry.assume_valid = settings.assume_unchanged;
                        entry.uptodate = meta.is_file();
                    }
                    Err(error) => {
                        let msg = super::concat(&[
                            b"unable to stat newly created file '",
                            path,
                            b"': ",
                            errno_text(&error).as_bytes(),
                        ]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                }
            }
            match self.write_blob(buf) {
                Ok(oid) => entry.oid = oid,
                Err(_) => {
                    let msg = super::concat(&[
                        b"unable to create backing store for newly created file ",
                        path,
                    ]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        }
        let added = match self.index.as_mut() {
            Some(index) => index.add(entry, AddOptions { add: true, replace: false }, &settings),
            None => Ok(false),
        };
        match added {
            Ok(true) => Ok(0),
            _ => {
                let msg = super::concat(&[b"unable to add cache entry for ", path]);
                self.error(&msg);
                Ok(-1)
            }
        }
    }

    fn add_conflicted_stages_file(&mut self, patch: &Patch) -> Result<i32> {
        if !self.update_index {
            return Ok(0);
        }
        let Some(path) = patch.new_name.as_deref() else { return Ok(0) };
        let settings = self.settings()?;
        let mode = if patch.new_mode != 0 {
            Mode::from_bits(create_ce_mode(patch.new_mode) as u16)
        } else {
            Mode::FILE
        };
        if let Some(index) = self.index.as_mut() {
            let _ = index.remove(path);
        }
        for stage in 0..3 {
            let oid = patch.threeway_stage[stage];
            if oid.is_null() {
                continue;
            }
            let stage = match stage {
                0 => Stage::Base,
                1 => Stage::Ours,
                _ => Stage::Theirs,
            };
            let entry = Entry::new(path.to_vec(), stage, mode, oid);
            let added = match self.index.as_mut() {
                Some(index) => {
                    index.add(entry, AddOptions { add: true, replace: false }, &settings)
                }
                None => Ok(false),
            };
            match added {
                Ok(true) => {}
                _ => {
                    let msg = super::concat(&[b"unable to add cache entry for ", path]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        }
        Ok(0)
    }
}

enum TryCreate {
    Done,
    Recover(std::io::Error),
    Failed,
}

fn try_create_file(
    state: &mut State<'_>,
    path: &[u8],
    mode: u32,
    buf: &[u8],
) -> Result<TryCreate> {
    if mode & S_IFMT == S_IFGITLINK {
        if lstat(path).is_ok_and(|meta| meta.is_dir()) {
            return Ok(TryCreate::Done);
        }
        return Ok(match fs::create_dir(fs_path(path)) {
            Ok(()) => TryCreate::Done,
            Err(error) => TryCreate::Recover(error),
        });
    }
    let settings = state.settings()?;
    if settings.symlinks && mode & S_IFMT == S_IFLNK {
        return Ok(match symlink(OsStr::from_bytes(buf), fs_path(path)) {
            Ok(()) => TryCreate::Done,
            Err(error) => TryCreate::Recover(error),
        });
    }
    let permissions = if mode & 0o100 != 0 { 0o777 } else { 0o666 };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(permissions)
        .open(fs_path(path));
    let mut file = match file {
        Ok(file) => file,
        Err(error) => return Ok(TryCreate::Recover(error)),
    };
    let converted = {
        let converter = state.converter.as_ref().unwrap();
        let sources = Sources {
            repository: state.repository,
            odb: state.odb,
            index: state.index.as_ref(),
        };
        converter.convert_to_worktree(
            sources,
            path,
            buf.to_vec(),
            &CheckoutMetadata::default(),
        )?
    };
    if let Err(error) = file.write_all(&converted) {
        let msg = super::concat(&[
            b"failed to write to '",
            path,
            b"': ",
            errno_text(&error).as_bytes(),
        ]);
        state.error(&msg);
        return Ok(TryCreate::Failed);
    }
    Ok(TryCreate::Done)
}

fn create_one_file(
    state: &mut State<'_>,
    path: &[u8],
    mode: u32,
    buf: &[u8],
) -> Result<i32> {
    if state.cached {
        return Ok(0);
    }
    if state.path_is_beyond_symlink(path) {
        let msg = super::concat(&[
            b"affected file '",
            path,
            b"' is beyond a symbolic link",
        ]);
        state.error(&msg);
        return Ok(-1);
    }
    let mut last_error;
    match try_create_file(state, path, mode, buf)? {
        TryCreate::Done => return Ok(0),
        TryCreate::Failed => return Ok(-1),
        TryCreate::Recover(error) => last_error = error,
    }
    if last_error.kind() == std::io::ErrorKind::NotFound {
        let _ = crate::repo::create_parents(
            fs_path(path),
            crate::permissions::Sharing::Umask,
        );
        match try_create_file(state, path, mode, buf)? {
            TryCreate::Done => return Ok(0),
            TryCreate::Failed => return Ok(-1),
            TryCreate::Recover(error) => last_error = error,
        }
    }
    if last_error.kind() == std::io::ErrorKind::AlreadyExists
        || last_error.kind() == std::io::ErrorKind::PermissionDenied
    {
        if let Ok(meta) = lstat(path) {
            let removed_dir = meta.is_dir() && fs::remove_dir(fs_path(path)).is_ok();
            if !meta.is_dir() || !removed_dir {
                last_error = std::io::Error::from_raw_os_error(17);
            }
        }
    }
    if last_error.kind() == std::io::ErrorKind::AlreadyExists {
        let mut nr = std::process::id();
        loop {
            let mut newpath = path.to_vec();
            newpath.extend_from_slice(format!("~{}", nr).as_bytes());
            match try_create_file(state, &newpath, mode, buf)? {
                TryCreate::Failed => return Ok(-1),
                TryCreate::Done => {
                    if fs::rename(fs_path(&newpath), fs_path(path)).is_ok() {
                        return Ok(0);
                    }
                    let _ = fs::remove_file(fs_path(&newpath));
                    break;
                }
                TryCreate::Recover(error) => {
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        last_error = error;
                        break;
                    }
                }
            }
            nr += 1;
        }
    }
    let msg = super::concat(&[
        b"unable to write file '",
        path,
        format!("' mode {:o}: ", mode).as_bytes(),
        errno_text(&last_error).as_bytes(),
    ]);
    state.error(&msg);
    Ok(-1)
}

impl<'a> State<'a> {
    fn create_file(&mut self, patch: &Patch) -> Result<i32> {
        let Some(path) = patch.new_name.clone() else { return Ok(0) };
        let mode = if patch.new_mode == 0 { 0o100_644 } else { patch.new_mode };
        if create_one_file(self, &path, mode, &patch.result)? != 0 {
            return Ok(-1);
        }
        if patch.conflicted_threeway {
            return self.add_conflicted_stages_file(patch);
        }
        if self.check_index || (self.ita_only && patch.is_new > 0) {
            return self.add_index_file(&path, mode, &patch.result);
        }
        Ok(0)
    }

    fn write_out_one_result(&mut self, patch: &Patch, phase: i32) -> Result<i32> {
        if patch.is_delete > 0 {
            if phase == 0 {
                return remove_file(self, patch, true);
            }
            return Ok(0);
        }
        if patch.is_new > 0 || patch.is_copy {
            if phase == 1 {
                return self.create_file(patch);
            }
            return Ok(0);
        }
        if phase == 0 {
            return remove_file(self, patch, patch.is_rename);
        }
        if phase == 1 {
            return self.create_file(patch);
        }
        Ok(0)
    }

    fn write_out_one_reject(&mut self, patch: &Patch) -> Result<i32> {
        let mut count = 0usize;
        for fragment in &patch.fragments {
            if fragment.rejected {
                count += 1;
            }
        }
        if count == 0 {
            if self.verbosity > 0 {
                self.say_patch_name(b"Applied patch ", b" cleanly.", patch);
            }
            return Ok(0);
        }
        let Some(new_name) = patch.new_name.clone() else {
            return Err(Error::fatal("internal error"));
        };
        if self.verbosity > -1 {
            let plural = if count == 1 { "" } else { "s" };
            let after = format!(" with {} reject{}...", count, plural);
            self.say_patch_name(b"Applying patch ", after.as_bytes(), patch);
        }
        let mut namebuf = new_name.clone();
        namebuf.extend_from_slice(b".rej");
        let open = || {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o666)
                .open(fs_path(&namebuf))
        };
        let file = match open() {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Err(error) = fs::remove_file(fs_path(&namebuf)) {
                    let msg = super::concat(&[
                        b"cannot unlink '",
                        &namebuf,
                        b"': ",
                        errno_text(&error).as_bytes(),
                    ]);
                    self.error(&msg);
                    return Ok(-1);
                }
                match open() {
                    Ok(file) => file,
                    Err(error) => {
                        let msg = super::concat(&[
                            b"cannot open ",
                            &namebuf,
                            b": ",
                            errno_text(&error).as_bytes(),
                        ]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                }
            }
            Err(error) => {
                let msg = super::concat(&[
                    b"cannot open ",
                    &namebuf,
                    b": ",
                    errno_text(&error).as_bytes(),
                ]);
                self.error(&msg);
                return Ok(-1);
            }
        };
        let mut file = file;
        let header = super::concat(&[
            b"diff a/",
            &new_name,
            b" b/",
            &new_name,
            b"\t(rejected hunks)\n",
        ]);
        if file.write_all(&header).is_err() {
            return Ok(-1);
        }
        for (number, fragment) in patch.fragments.iter().enumerate() {
            let number = number + 1;
            if !fragment.rejected {
                if self.verbosity > -1 {
                    let line = format!("Hunk #{} applied cleanly.\n", number);
                    self.plain_err(line.as_bytes());
                }
                continue;
            }
            if self.verbosity > -1 {
                let line = format!("Rejected hunk #{}.\n", number);
                self.plain_err(line.as_bytes());
            }
            let _ = file.write_all(&fragment.patch);
            if fragment.patch.last() != Some(&b'\n') {
                let _ = file.write_all(b"\n");
            }
        }
        Ok(-1)
    }

    pub(crate) fn write_out_results(&mut self, list: &mut [Patch]) -> Result<i32> {
        let mut errors: i32 = 0;
        let mut conflicted_paths: Vec<Vec<u8>> = Vec::new();
        for phase in 0..2 {
            for index in 0..list.len() {
                if list[index].rejected {
                    errors = 1;
                    continue;
                }
                let result = self.write_out_one_result(&list[index], phase)?;
                if result != 0 {
                    return Ok(-1);
                }
                if phase == 1 {
                    if self.write_out_one_reject(&list[index])? != 0 {
                        errors = 1;
                    }
                    if list[index].conflicted_threeway {
                        if let Some(name) = list[index].new_name.clone() {
                            conflicted_paths.push(name);
                        }
                        errors = 1;
                    }
                }
            }
        }
        if !conflicted_paths.is_empty() {
            conflicted_paths.sort();
            if self.verbosity > -1 {
                for path in &conflicted_paths {
                    let line = super::concat(&[b"U ", path, b"\n"]);
                    self.plain_err(&line);
                }
            }
            if !self.cached {
                let State {
                    repository,
                    odb,
                    index,
                    environment,
                    directory,
                    stderr,
                    config: _,
                    ..
                } = self;
                if let (Some(repository), Some(odb), Some(index)) = (*repository, *odb, index.as_mut()) {
                    let mut err: &mut dyn Write = &mut **stderr;
                    let result = crate::rerere::repo_rerere(
                        repository,
                        *environment,
                        odb,
                        index,
                        *directory,
                        crate::rerere::Flags::default(),
                        &mut err,
                    );
                    let _ = result;
                    let _ = odb.notices().write_to(&mut err);
                }
            }
        }
        Ok(errors)
    }
}

fn preimage_oid_in_gitlink_patch(
    state: &State<'_>,
    patch: &Patch,
) -> Option<Oid> {
    let hexsz = state.hash.hex_len();
    if patch.fragments.len() == 1 {
        let hunk = &patch.fragments[0];
        if hunk.oldpos == 1
            && hunk.oldlines == 1
            && let Some(newline) = hunk.patch.iter().position(|&byte| byte == b'\n')
        {
            let rest = &hunk.patch[newline + 1..];
            const HEADING: &[u8] = b"-Subproject commit ";
            if let Some(after) = rest.strip_prefix(HEADING)
                && after.len() > hexsz
                && after[hexsz] == b'\n'
                && after.starts_with(&patch.old_oid_prefix)
                && let Some(oid) = Oid::from_hex(state.hash, &after[..hexsz])
            {
                return Some(oid);
            }
        }
    }
    if patch.old_oid_prefix.len() == hexsz {
        Oid::from_hex(state.hash, &patch.old_oid_prefix)
    } else {
        None
    }
}

impl<'a> State<'a> {
    fn get_current_oid(&mut self, path: &[u8]) -> Result<Option<Oid>> {
        if self.read_apply_cache()?.is_err() {
            return Ok(None);
        }
        Ok(self.index_entry(path)?.map(|entry| entry.oid))
    }

    pub(crate) fn build_fake_ancestor(&mut self, list: &[Patch]) -> Result<i32> {
        let Some(ancestor) = self.fake_ancestor.clone() else { return Ok(0) };
        let mut result_index = Index::empty(self.hash);
        let settings = self.settings()?;
        for patch in list {
            let name = patch.old_name.clone().or_else(|| patch.new_name.clone());
            let Some(name) = name else { continue };
            if patch.is_new > 0 {
                continue;
            }
            let oid = if patch.old_mode & S_IFMT == S_IFGITLINK {
                match preimage_oid_in_gitlink_patch(self, patch) {
                    Some(oid) => oid,
                    None => {
                        let msg = super::concat(&[
                            b"sha1 information is lacking or useless for submodule ",
                            &name,
                        ]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                }
            } else if let Some(oid) = self.get_oid_blob(&patch.old_oid_prefix) {
                oid
            } else if patch.lines_added == 0 && patch.lines_deleted == 0 {
                match self.get_current_oid(&name)? {
                    Some(oid) => oid,
                    None => {
                        let msg = super::concat(&[
                            b"mode change for ",
                            &name,
                            b", which is not in current HEAD",
                        ]);
                        self.error(&msg);
                        return Ok(-1);
                    }
                }
            } else {
                let msg = super::concat(&[
                    b"sha1 information is lacking or useless (",
                    &name,
                    b").",
                ]);
                self.error(&msg);
                return Ok(-1);
            };
            let mode = Mode::from_bits(create_ce_mode(patch.old_mode) as u16);
            let entry = Entry::new(name.clone(), Stage::Merged, mode, oid);
            match result_index.add(entry, AddOptions { add: true, replace: false }, &settings) {
                Ok(true) => {}
                _ => {
                    let msg = super::concat(&[b"could not add ", &name, b" to temporary index"]);
                    self.error(&msg);
                    return Ok(-1);
                }
            }
        }
        let Some(repository) = self.repository else {
            return Err(Error::fatal("not a git repository"));
        };
        let Some(odb) = self.odb else {
            return Err(Error::fatal("no object database"));
        };
        let prefix_os = std::ffi::OsString::from_vec(self.prefix.clone());
        let notices = odb.notices().clone();
        let policy = WritePolicy::load(repository, self.environment, &prefix_os, &notices)?;
        let lock = crate::lockfile::Lock::acquire(fs_path(&ancestor), policy.lock_options())?;
        let worktree = Worktree::open(repository, self.environment, odb)?;
        policy.prepare(&mut result_index)?;
        match result_index.write(lock, &policy, &worktree, &notices, || {
            Error::fatal(super::concat(&[
                b"could not write temporary index to ",
                &ancestor,
            ]))
        }) {
            Ok(()) => Ok(0),
            Err(_) => {
                let msg = super::concat(&[b"could not write temporary index to ", &ancestor]);
                self.error(&msg);
                Ok(-1)
            }
        }
    }
}

const PLUSES: &[u8] = b"++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++";
const MINUSES: &[u8] = b"----------------------------------------------------------------------";

impl<'a> State<'a> {
    fn show_stats(&mut self, patch: &Patch) -> Result<()> {
        let name = patch.new_name.as_deref().or(patch.old_name.as_deref()).unwrap_or(b"");
        let mut qname = Vec::new();
        crate::quote::quote_c_style(name, false, &mut qname);
        let mut max = self.max_len.min(50);
        if qname.len() > max {
            let start = qname.len() + 3 - max;
            let cp = qname[start..].iter().position(|&byte| byte == b'/').map_or(start, |at| start + at);
            let mut replaced = b"...".to_vec();
            replaced.extend_from_slice(&qname[cp..]);
            qname = replaced;
        }
        let mut line = Vec::new();
        let pad = max.saturating_sub(qname.len());
        if patch.is_binary {
            line.push(b' ');
            line.extend_from_slice(&qname);
            for _ in 0..pad {
                line.push(b' ');
            }
            line.extend_from_slice(b" |  Bin\n");
            self.stdout.write_all(&line).map_err(|e| crate::error::Error::io("write", Path::new(""), &e))?;
            return Ok(());
        }
        line.push(b' ');
        line.extend_from_slice(&qname);
        for _ in 0..pad {
            line.push(b' ');
        }
        line.extend_from_slice(b" |");
        max = if max + self.max_change > 70 { 70 - max } else { self.max_change };
        let mut add = patch.lines_added as i64;
        let mut del = patch.lines_deleted as i64;
        if self.max_change > 0 {
            let max_change = self.max_change as i64;
            let max_i = max as i64;
            let total = ((add + del) * max_i + max_change / 2) / max_change;
            add = (add * max_i + max_change / 2) / max_change;
            del = total - add;
        }
        let add = add.clamp(0, PLUSES.len() as i64) as usize;
        let del = del.clamp(0, MINUSES.len() as i64) as usize;
        line.extend_from_slice(format!("{:5} ", patch.lines_added + patch.lines_deleted).as_bytes());
        line.extend_from_slice(&PLUSES[..add]);
        line.extend_from_slice(&MINUSES[..del]);
        line.push(b'\n');
        self.stdout.write_all(&line).map_err(|e| crate::error::Error::io("write", Path::new(""), &e))?;
        Ok(())
    }

    fn print_stat_summary(&mut self, files: usize, insertions: usize, deletions: usize) -> Result<()> {
        let mut text = Vec::new();
        if files == 0 {
            text.extend_from_slice(b" 0 files changed\n");
        } else {
            text.extend_from_slice(
                format!(" {} file{} changed", files, if files == 1 { "" } else { "s" }).as_bytes(),
            );
            if insertions != 0 || deletions == 0 {
                text.extend_from_slice(
                    format!(
                        ", {} insertion{}(+)",
                        insertions,
                        if insertions == 1 { "" } else { "s" }
                    )
                    .as_bytes(),
                );
            }
            if deletions != 0 || insertions == 0 {
                text.extend_from_slice(
                    format!(
                        ", {} deletion{}(-)",
                        deletions,
                        if deletions == 1 { "" } else { "s" }
                    )
                    .as_bytes(),
                );
            }
            text.push(b'\n');
        }
        self.stdout.write_all(&text).map_err(|e| crate::error::Error::io("write", Path::new(""), &e))?;
        Ok(())
    }

    pub(crate) fn stat_patch_list(&mut self, list: &[Patch]) -> Result<()> {
        let mut adds = 0usize;
        let mut dels = 0usize;
        for patch in list {
            adds += patch.lines_added;
            dels += patch.lines_deleted;
            self.show_stats(patch)?;
        }
        self.print_stat_summary(list.len(), adds, dels)
    }

    pub(crate) fn numstat_patch_list(&mut self, list: &[Patch]) -> Result<()> {
        let term = self.line_termination;
        let mut out = Vec::new();
        for patch in list {
            let name = patch.new_name.as_deref().or(patch.old_name.as_deref()).unwrap_or(b"");
            if patch.is_binary {
                out.extend_from_slice(b"-\t-\t");
            } else {
                out.extend_from_slice(
                    format!("{}\t{}\t", patch.lines_added, patch.lines_deleted).as_bytes(),
                );
            }
            if term != 0 {
                crate::quote::quote_c_style(name, false, &mut out);
            } else {
                out.extend_from_slice(name);
            }
            out.push(term);
        }
        self.stdout.write_all(&out).map_err(|e| crate::error::Error::io("write", Path::new(""), &e))?;
        Ok(())
    }

    pub(crate) fn summary_patch_list(&mut self, list: &[Patch]) -> Result<()> {
        let mut out = Vec::new();
        for patch in list {
            if patch.is_new > 0 {
                show_file_mode_name(&mut out, b"create", patch.new_mode, patch.new_name.as_deref());
            } else if patch.is_delete > 0 {
                show_file_mode_name(&mut out, b"delete", patch.old_mode, patch.old_name.as_deref());
            } else if patch.is_rename || patch.is_copy {
                show_rename_copy(&mut out, patch);
            } else if patch.score != 0 {
                out.extend_from_slice(b" rewrite ");
                out.extend_from_slice(patch.new_name.as_deref().unwrap_or(b""));
                out.extend_from_slice(format!(" ({}%)\n", patch.score).as_bytes());
                show_mode_change(&mut out, patch, false);
            } else {
                show_mode_change(&mut out, patch, true);
            }
        }
        self.stdout.write_all(&out).map_err(|e| crate::error::Error::io("write", Path::new(""), &e))?;
        Ok(())
    }
}

fn show_file_mode_name(out: &mut Vec<u8>, newdelete: &[u8], mode: u32, name: Option<&[u8]>) {
    let name = name.unwrap_or(b"");
    if mode != 0 {
        out.push(b' ');
        out.extend_from_slice(newdelete);
        out.extend_from_slice(format!(" mode {:06o} ", mode).as_bytes());
        out.extend_from_slice(name);
        out.push(b'\n');
    } else {
        out.extend_from_slice(b" ");
        out.extend_from_slice(newdelete);
        out.push(b' ');
        out.extend_from_slice(name);
        out.push(b'\n');
    }
}

fn show_mode_change(out: &mut Vec<u8>, patch: &Patch, show_name: bool) {
    if patch.old_mode != 0 && patch.new_mode != 0 && patch.old_mode != patch.new_mode {
        if show_name {
            out.extend_from_slice(
                format!(
                    " mode change {:06o} => {:06o} ",
                    patch.old_mode, patch.new_mode
                )
                .as_bytes(),
            );
            out.extend_from_slice(patch.new_name.as_deref().unwrap_or(b""));
            out.push(b'\n');
        } else {
            out.extend_from_slice(
                format!(
                    " mode change {:06o} => {:06o}\n",
                    patch.old_mode, patch.new_mode
                )
                .as_bytes(),
            );
        }
    }
}

fn show_rename_copy(out: &mut Vec<u8>, patch: &Patch) {
    let renamecopy: &[u8] = if patch.is_rename { b"rename" } else { b"copy" };
    let old = patch.old_name.as_deref().unwrap_or(b"");
    let new = patch.new_name.as_deref().unwrap_or(b"");
    let mut old_at = 0usize;
    let mut new_at = 0usize;
    loop {
        let old_slash = old[old_at..].iter().position(|&byte| byte == b'/');
        let new_slash = new[new_at..].iter().position(|&byte| byte == b'/');
        let (Some(old_slash), Some(new_slash)) = (old_slash, new_slash) else { break };
        if old_slash != new_slash
            || old[old_at..old_at + old_slash] != new[new_at..new_at + new_slash]
        {
            break;
        }
        old_at += old_slash + 1;
        new_at += new_slash + 1;
    }
    out.push(b' ');
    out.extend_from_slice(renamecopy);
    out.push(b' ');
    if old_at != 0 {
        out.extend_from_slice(&old[..old_at]);
        out.push(b'{');
        out.extend_from_slice(&old[old_at..]);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(&new[new_at..]);
        out.extend_from_slice(
            format!("}} ({}%)\n", patch.score).as_bytes(),
        );
    } else {
        out.extend_from_slice(old);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(new);
        out.extend_from_slice(format!(" ({}%)\n", patch.score).as_bytes());
    }
    show_mode_change(out, patch, false);
}
