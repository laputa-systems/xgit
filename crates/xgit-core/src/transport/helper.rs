//! Generic `<name>::` and `remote.<name>.vcs` remote helpers.
//!
//! Ported from upstream `transport-helper.c`: the capabilities handshake, `list`, options,
//! `fetch` and `import` (fast-import), and `push` and `export` (fast-export). `connect` is
//! refused until xgit drives a helper's raw service stream.

use std::io::Write as _;
use std::path::Path;

use super::{RemoteHelper, warning};
use crate::connect;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::{Refs, Resolution};
use crate::refspec::Refspec;
use crate::remote::FetchRef;
use crate::repository::Repository;
use crate::{Error, Result};

mod push;

pub(crate) use push::{PushCert, PushOptions};

/// Upstream `struct helper_data`.
pub(crate) struct Helper {
    name: Vec<u8>,
    remote_name: Vec<u8>,
    url: Vec<u8>,
    process: Option<RemoteHelper>,
    fetch: bool,
    import: bool,
    bidi_import: bool,
    export: bool,
    option: bool,
    push: bool,
    signed_tags: bool,
    check_connectivity: bool,
    no_private_update: bool,
    object_format: bool,
    get_refs_list_called: bool,
    export_marks: Option<Vec<u8>>,
    import_marks: Option<Vec<u8>>,
    rs: Refspec,
    debug: bool,
    verbose: i32,
    progress: bool,
}

/// What `helper_fetch_refs` passes to the helper as options.
#[derive(Clone, Debug, Default)]
pub(crate) struct FetchOptions {
    pub cloning: bool,
    pub update_shallow: bool,
    pub refetch: bool,
    pub followtags: bool,
    pub filter: Option<Vec<u8>>,
    /// `check_self_contained_and_connected`: only sent with `check-connectivity`.
    pub check_connectivity: bool,
}

/// Upstream `remove_ext_force`: the URL after `<name>::`, or the whole URL.
fn remove_ext_force(url: &[u8]) -> &[u8] {
    if let Some(colon) = url.iter().position(|&byte| byte == b':')
        && url.get(colon + 1) == Some(&b':')
    {
        return &url[colon + 2..];
    }
    url
}

fn attributes_has(attributes: &[u8], wanted: &[u8]) -> bool {
    attributes.split(|&byte| byte == b' ').any(|attribute| attribute == wanted)
}

impl std::fmt::Debug for Helper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Helper")
            .field("name", &String::from_utf8_lossy(&self.name))
            .finish_non_exhaustive()
    }
}

impl Helper {
    pub(crate) fn new(name: Vec<u8>, remote_name: Vec<u8>, url: &[u8]) -> Self {
        Self {
            name,
            remote_name,
            url: remove_ext_force(url).to_vec(),
            process: None,
            fetch: false,
            import: false,
            bidi_import: false,
            export: false,
            option: false,
            push: false,
            signed_tags: false,
            check_connectivity: false,
            no_private_update: false,
            object_format: false,
            get_refs_list_called: false,
            export_marks: None,
            import_marks: None,
            rs: Refspec::new_fetch(HashKind::Sha1),
            debug: false,
            verbose: 0,
            progress: false,
        }
    }

    fn aborted(&self) -> Error {
        Error::fatal(message([&"remote helper '" as _, &self.name as _, &"' aborted session" as _]))
    }

    fn write_line(&mut self, line: &[u8]) -> Result<()> {
        if self.debug {
            let mut shown = b"Debug: Remote helper: -> ".to_vec();
            shown.extend_from_slice(line);
            shown.push(b'\n');
            let _ = std::io::stderr().lock().write_all(&shown);
        }
        let process = self.process.as_mut().ok_or_else(|| Error::fatal("BUG: remote helper not spawned"))?;
        process.write_line(line)
    }

    fn read_line(&mut self) -> Result<Option<Vec<u8>>> {
        if self.debug {
            let _ = std::io::stderr().lock().write_all(b"Debug: Remote helper: Waiting...\n");
        }
        let process = self.process.as_mut().ok_or_else(|| Error::fatal("BUG: remote helper not spawned"))?;
        let line = process.read_line()?;
        if self.debug {
            match &line {
                Some(line) => {
                    let mut shown = b"Debug: Remote helper: <- ".to_vec();
                    shown.extend_from_slice(line);
                    shown.push(b'\n');
                    let _ = std::io::stderr().lock().write_all(&shown);
                }
                None => {
                    let _ = std::io::stderr().lock().write_all(b"Debug: Remote helper: Quit.\n");
                }
            }
        }
        Ok(line)
    }

    /// Upstream `get_helper`: spawns the helper on first use and reads its capabilities.
    pub(crate) fn spawn(
        &mut self,
        environment: &Environment,
        git_dir: Option<&Path>,
        verbose: i32,
        progress: bool,
        family: connect::Family,
    ) -> Result<()> {
        if self.process.is_some() {
            return Ok(());
        }
        self.verbose = verbose;
        self.progress = progress;
        self.debug = environment.get("GIT_TRANSPORT_HELPER_DEBUG").is_some();
        let mut process =
            RemoteHelper::spawn_helper(environment, git_dir, &self.name, &self.remote_name, &self.url)?;
        let capabilities = process.capabilities()?;
        let mut connect_capability = false;
        let mut stateless_connect = false;
        for line in capabilities {
            let (capname, mandatory): (&[u8], bool) = match line.strip_prefix(b"*") {
                Some(rest) => (rest, true),
                None => (line.as_slice(), false),
            };
            if self.debug {
                let mut shown = b"Debug: Got cap ".to_vec();
                shown.extend_from_slice(capname);
                shown.push(b'\n');
                let _ = std::io::stderr().lock().write_all(&shown);
            }
            if capname == b"fetch" {
                self.fetch = true;
            } else if capname == b"option" {
                self.option = true;
            } else if capname == b"push" {
                self.push = true;
            } else if capname == b"import" {
                self.import = true;
            } else if capname == b"bidi-import" {
                self.bidi_import = true;
            } else if capname == b"export" {
                self.export = true;
            } else if capname == b"check-connectivity" {
                self.check_connectivity = true;
            } else if let Some(arg) = capname.strip_prefix(b"refspec ") {
                self.rs.append(arg)?;
            } else if capname == b"connect" {
                connect_capability = true;
            } else if capname == b"stateless-connect" {
                stateless_connect = true;
            } else if capname == b"signed-tags" {
                self.signed_tags = true;
            } else if let Some(arg) = capname.strip_prefix(b"export-marks ") {
                self.export_marks = Some(arg.to_vec());
            } else if let Some(arg) = capname.strip_prefix(b"import-marks ") {
                self.import_marks = Some(arg.to_vec());
            } else if capname.starts_with(b"no-private-update") {
                self.no_private_update = true;
            } else if capname.starts_with(b"object-format") {
                self.object_format = true;
            } else if mandatory {
                return Err(Error::fatal(message([
                    &"unknown mandatory capability " as _,
                    &capname as _,
                    &"; this remote helper probably needs newer version of Git" as _,
                ])));
            }
        }
        if self.rs.is_empty() && (self.import || self.bidi_import || self.export) {
            warning(b"this remote helper should implement refspec capability");
        }
        if connect_capability || stateless_connect {
            return Err(Error::unsupported(message([
                &"the connect capability of remote helper '" as _,
                &self.name as _,
                &"'" as _,
            ])));
        }
        self.process = Some(process);
        if self.debug {
            let _ = std::io::stderr().lock().write_all(b"Debug: Capabilities complete.\n");
        }
        self.standard_options(family)?;
        Ok(())
    }

    /// Upstream `standard_options`.
    fn standard_options(&mut self, family: connect::Family) -> Result<()> {
        let _ = self.set_option(b"progress", if self.progress { b"true" } else { b"false" })?;
        let verbosity = (self.verbose + 1).to_string().into_bytes();
        let _ = self.set_option(b"verbosity", &verbosity)?;
        match family {
            connect::Family::Auto => {}
            connect::Family::Ipv4 => {
                let _ = self.set_option(b"family", b"ipv4")?;
            }
            connect::Family::Ipv6 => {
                let _ = self.set_option(b"family", b"ipv6")?;
            }
        }
        Ok(())
    }

    /// Upstream `set_helper_option`: `true` for `ok`, `false` when unsupported or refused.
    fn set_option(&mut self, name: &[u8], value: &[u8]) -> Result<bool> {
        if !self.option {
            return Ok(false);
        }
        let mut line = b"option ".to_vec();
        line.extend_from_slice(name);
        line.push(b' ');
        crate::quote::quote_c_style(value, false, &mut line);
        self.write_line(&line)?;
        let Some(response) = self.read_line()? else { return Err(self.aborted()) };
        match response.as_slice() {
            b"ok" => Ok(true),
            b"unsupported" => Ok(false),
            response if response.starts_with(b"error") => Ok(false),
            response => {
                warning(&message([
                    &self.name as _,
                    &" unexpectedly said: '" as _,
                    &response as _,
                    &"'" as _,
                ]));
                Ok(false)
            }
        }
    }

    fn resolve_symrefs(refs: &mut [super::RemoteRef]) {
        for index in 0..refs.len() {
            let Some(target) = refs[index].symref.clone() else { continue };
            if target == refs[index].name {
                refs[index].symref = None;
                continue;
            }
            let found = refs.iter().find(|reference| reference.name == target).map(|reference| reference.oid);
            if let Some(oid) = found {
                refs[index].oid = oid;
            }
        }
    }

    /// Upstream `get_refs_list_using_list`.
    pub(crate) fn list(&mut self, for_push: bool) -> Result<super::RefsAdvertisement> {
        self.get_refs_list_called = true;
        if self.object_format {
            let _ = self.set_option(b"object-format", b"true")?;
        }
        let command: &[u8] = if self.push && for_push { b"list for-push" } else { b"list" };
        self.write_line(command)?;
        let mut hash = HashKind::Sha1;
        let mut refs: Vec<super::RemoteRef> = Vec::new();
        loop {
            let Some(line) = self.read_line()? else { return Err(self.aborted()) };
            if line.is_empty() {
                break;
            }
            if line[0] == b':' {
                if let Some(value) = line.strip_prefix(b":object-format ") {
                    let Some(kind) = HashKind::from_name(value) else {
                        return Err(Error::fatal(message([
                            &"unsupported object format '" as _,
                            &value as _,
                            &"'" as _,
                        ])));
                    };
                    hash = kind;
                }
                continue;
            }
            let Some(space) = line.iter().position(|&byte| byte == b' ') else {
                return Err(Error::fatal(message([&"malformed response in ref list: " as _, &line as _])));
            };
            let first = &line[..space];
            let rest = &line[space + 1..];
            let (name, attributes) = match rest.iter().position(|&byte| byte == b' ') {
                Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                None => (rest, None),
            };
            if attributes.is_some_and(|attributes| attributes_has(attributes, b"unchanged")) {
                return Err(Error::unsupported(message([
                    &"the 'unchanged' attribute of remote helper '" as _,
                    &self.name as _,
                    &"'" as _,
                ])));
            }
            if let Some(target) = first.strip_prefix(b"@") {
                refs.push(super::RemoteRef {
                    name: name.to_vec(),
                    oid: Oid::null(hash),
                    symref: Some(target.to_vec()),
                });
            } else if first.first() == Some(&b'?') {
                refs.push(super::RemoteRef { name: name.to_vec(), oid: Oid::null(hash), symref: None });
            } else {
                let Some(oid) = Oid::from_hex(hash, first) else {
                    return Err(Error::fatal(message([
                        &"malformed response in ref list: " as _,
                        &line as _,
                    ])));
                };
                refs.push(super::RemoteRef { name: name.to_vec(), oid, symref: None });
            }
        }
        Self::resolve_symrefs(&mut refs);
        Ok(super::RefsAdvertisement { hash, refs, unborn_head: None })
    }

    /// Upstream `fetch_refs`.
    pub(crate) fn fetch_refs(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &mut [FetchRef],
        heads: &[usize],
        options: &FetchOptions,
    ) -> Result<Vec<Vec<u8>>> {
        if !self.get_refs_list_called {
            let _ = self.list(false)?;
        }
        if heads.is_empty() {
            return Ok(Vec::new());
        }
        if self.check_connectivity && options.check_connectivity {
            let _ = self.set_option(b"check-connectivity", b"true")?;
        }
        if options.cloning {
            let _ = self.set_option(b"cloning", b"true")?;
        }
        if options.update_shallow {
            let _ = self.set_option(b"update-shallow", b"true")?;
        }
        if options.refetch {
            let _ = self.set_option(b"refetch", b"true")?;
        }
        if options.followtags {
            let _ = self.set_option(b"followtags", b"true")?;
        }
        if let Some(filter) = &options.filter {
            let _ = self.set_option(b"filter", filter)?;
        }
        if self.bidi_import && self.import {
            return Err(Error::unsupported("the bidi-import capability of a remote helper"));
        }
        if self.fetch {
            return self.fetch_with_fetch(refs, heads, options);
        }
        if self.import {
            self.fetch_with_import(repository, environment, directory, refs, heads)?;
            return Ok(Vec::new());
        }
        Err(Error::failed(message([
            &"remote helper '" as _,
            &self.name as _,
            &"' supports neither fetch nor import" as _,
        ])))
    }

    /// Upstream `fetch_with_fetch`.
    fn fetch_with_fetch(
        &mut self,
        refs: &[FetchRef],
        heads: &[usize],
        options: &FetchOptions,
    ) -> Result<Vec<Vec<u8>>> {
        for &index in heads {
            let reference = refs
                .get(index)
                .ok_or_else(|| Error::fatal("BUG: fetch head out of range"))?;
            let name = reference.symref.as_deref().unwrap_or(reference.name.as_slice());
            let mut line = b"fetch ".to_vec();
            line.extend_from_slice(reference.old_oid.to_string().as_bytes());
            line.push(b' ');
            line.extend_from_slice(name);
            self.write_line(&line)?;
        }
        self.write_line(b"")?;
        let mut lockfiles: Vec<Vec<u8>> = Vec::new();
        loop {
            let Some(line) = self.read_line()? else { return Err(Error::Status(128)) };
            if let Some(name) = line.strip_prefix(b"lock ") {
                if lockfiles.is_empty() {
                    lockfiles.push(name.to_vec());
                } else {
                    warning(&message([
                        &self.name as _,
                        &" also locked " as _,
                        &name as _,
                    ]));
                }
            } else if line == b"connectivity-ok" {
                let _ = (self.check_connectivity, options.check_connectivity);
            } else if line.is_empty() {
                break;
            } else {
                warning(&message([
                    &self.name as _,
                    &" unexpectedly said: '" as _,
                    &line as _,
                    &"'" as _,
                ]));
            }
        }
        Ok(lockfiles)
    }

    /// Upstream `fetch_with_import`: the helper streams fast-import to us.
    fn fetch_with_import(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &mut [FetchRef],
        heads: &[usize],
    ) -> Result<()> {
        for &index in heads {
            let reference = refs
                .get(index)
                .ok_or_else(|| Error::fatal("BUG: fetch head out of range"))?;
            let name = reference.symref.as_deref().unwrap_or(reference.name.as_slice());
            let mut line = b"import ".to_vec();
            line.extend_from_slice(name);
            self.write_line(&line)?;
        }
        self.write_line(b"")?;

        let refs_handle = Refs::open(repository)?;
        let odb = Odb::open(repository, environment, directory, &refs_handle)?;
        let mut options = crate::fast_import::Options::from_config(&repository.config, &repository.git_dir)?;
        options.set_allow_unsafe(true);
        if self.debug {
            options.option_stats();
        } else {
            options.option_quiet();
        }
        let aborted = self.aborted();
        let process = self.process.as_mut().ok_or(aborted)?;
        let mut output = Vec::new();
        let mut stderr = std::io::stderr().lock();
        let mut parse_arguments = |_options: &mut crate::fast_import::Options| -> Result<()> { Ok(()) };
        let context = crate::fast_import::FastImportContext {
            environment,
            repository,
            refs: &refs_handle,
            odb: &odb,
            directory,
            input: process,
            output: &mut output,
            error_output: &mut stderr,
        };
        let outcome = crate::fast_import::run(context, options, &mut parse_arguments, true);
        drop(stderr);
        let failed = match outcome {
            Ok(0) => false,
            Ok(_) => true,
            Err(error) => {
                render_to_stderr(&error);
                true
            }
        };
        if failed {
            return Err(Error::fatal("error while running fast-import"));
        }
        let refs_handle = Refs::open(repository)?;
        for &index in heads {
            let name = {
                let reference = refs
                    .get(index)
                    .ok_or_else(|| Error::fatal("BUG: fetch head out of range"))?;
                reference.symref.clone().unwrap_or_else(|| reference.name.clone())
            };
            let private = if self.rs.is_empty() { Some(name) } else { self.rs.apply(&name)? };
            if let Some(private) = private {
                match refs_handle.resolve(&private)? {
                    Resolution::Found { oid, .. } => {
                        if let Some(reference) = refs.get_mut(index) {
                            reference.old_oid = oid;
                        }
                    }
                    _ => {
                        return Err(Error::fatal(message([
                            &"could not read ref " as _,
                            &private as _,
                        ])));
                    }
                }
            }
        }
        Ok(())
    }

    /// Upstream `disconnect_helper`: the final blank line, then the child's exit status.
    pub(crate) fn disconnect(&mut self) -> i32 {
        let Some(mut process) = self.process.take() else { return 0 };
        if self.debug {
            let _ = std::io::stderr().lock().write_all(b"Debug: Disconnecting.\n");
        }
        let _ = process.write_line(b"");
        process.finish()
    }
}

/// Renders an error the way the command line would, before a translated fatal message.
fn render_to_stderr(error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
        Error::Usage { text, .. } => (b"", text),
        Error::Status(_) | Error::ClosedOutput => return,
    };
    let mut line = prefix.to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&line);
}
