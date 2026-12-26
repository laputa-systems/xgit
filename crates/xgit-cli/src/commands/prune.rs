//! `git prune`: remove unreachable loose objects that are old enough.
//!
//! Ported from upstream `builtin/prune.c`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use xgit_core::date;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::object_name::{Answer, ObjectNames, Options as NameOptions};
use xgit_core::odb::{Notice, Notices, Odb};
use xgit_core::progress::Progress;
use xgit_core::reachable::{prune_shallow, ProgressSink, Reachability, Settings};
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    DryRun,
    Verbose,
    Progress,
    Expire,
    ExcludePromisor,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git prune [-n] [-v] [--progress] [--expire <time>] [--] [<head>...]"],
    options: &[
        Opt::new(Id::DryRun, "n", "dry-run", "do not remove, show only"),
        Opt::new(Id::Verbose, "v", "verbose", "report pruned objects"),
        Opt::new(Id::Progress, "", "progress", "show progress"),
        Opt::new(Id::Expire, "", "expire", "expire objects older than <time>").takes("expiry-date"),
        Opt::new(
            Id::ExcludePromisor,
            "",
            "exclude-promisor-objects",
            "limit traversal to objects outside promisor packfiles",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    show_only: bool,
    verbose: bool,
    show_progress: bool,
    expire: u64,
    exclude_promisor: bool,
}

impl Options {
    fn fold(environment: &Environment, events: &[Event<Id>]) -> Result<Self> {
        let mut options = Self {
            show_only: false,
            verbose: false,
            show_progress: io::stderr().is_terminal(),
            expire: u64::MAX,
            exclude_promisor: false,
        };
        for event in events {
            match event.id {
                Id::DryRun => options.show_only = !event.negated,
                Id::Verbose => options.verbose = !event.negated,
                Id::Progress => options.show_progress = !event.negated,
                Id::ExcludePromisor => options.exclude_promisor = !event.negated,
                Id::Expire => {
                    let text: &[u8] = if event.negated {
                        b"never"
                    } else {
                        event.value.as_deref().map_or(&b"never"[..], |value| value.as_bytes())
                    };
                    let Some(expire) = date::parse_expiry_date(text, date::now(environment)) else {
                        return Err(Error::Fatal(message([
                            &"malformed expiration date '" as _,
                            &text as _,
                            &"'" as _,
                        ])));
                    };
                    options.expire = expire;
                }
            }
        }
        Ok(options)
    }
}

struct Connectivity {
    environment: Environment,
    progress: Option<Progress>,
}

impl ProgressSink for Connectivity {
    fn start(&mut self) -> Result<()> {
        if self.progress.is_none() {
            self.progress = Some(Progress::start_delayed(
                &self.environment,
                "Checking connectivity",
                None,
            )?);
        }
        Ok(())
    }

    fn update(&mut self, value: u64) {
        if let Some(progress) = &mut self.progress {
            progress.update(&mut io::stderr().lock(), value);
        }
    }

    fn stop(&mut self) {
        if let Some(progress) = self.progress.take() {
            progress.stop(&mut io::stderr().lock());
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = Options::fold(&context.environment, &parsed.events)?;
    let repository = context.repository()?;
    if repository.format.precious_objects {
        return Err(Error::Fatal(b"cannot prune in a precious-objects repo".to_vec()));
    }
    let environment = context.environment.clone();
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let mut odb = Odb::open(&repository, &environment, &directory, &refs)?.without_replacements();
    if options.exclude_promisor {
        odb = odb.without_lazy_fetch();
    }
    let outcome = prune(context, &environment, &repository, &refs, &odb, &directory, &options, &parsed.arguments);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    outcome?;
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn prune(
    context: &mut Context<'_>,
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    options: &Options,
    arguments: &[OsString],
) -> Result<()> {
    let progress: Option<Box<dyn ProgressSink>> = if options.show_progress {
        Some(Box::new(Connectivity { environment: environment.clone(), progress: None }) as Box<dyn ProgressSink>)
    } else {
        None
    };
    let settings = Settings {
        mark_reflogs: true,
        mark_recent: Some(options.expire),
        exclude_promisor_objects: options.exclude_promisor,
    };
    let mut reachable = Reachability::new(
        odb,
        repository,
        environment,
        directory,
        refs,
        &repository.config,
        settings,
        progress,
    );
    {
        let names = ObjectNames::new(repository, environment, directory, refs, odb);
        for argument in arguments {
            let name = argument.as_bytes();
            let oid = match names.resolve(name, &NameOptions::default())? {
                Answer::Found(found) => found.oid,
                _ => {
                    return Err(Error::Fatal(message([
                        &"unrecognized argument: " as _,
                        &name as _,
                    ])));
                }
            };
            reachable.add_root(oid, name)?;
        }
    }

    let mut loose = Vec::new();
    odb.loose_files(&mut |file| loose.push(file.clone()));
    for file in &loose {
        match &file.oid {
            Some(oid) => {
                if reachable.contains(oid)? {
                    continue;
                }
                let metadata = match fs::symlink_metadata(&file.path) {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        could_not_stat(odb.notices(), &file.display);
                        continue;
                    }
                };
                if metadata.mtime() as u64 > options.expire {
                    continue;
                }
                if options.show_only || options.verbose {
                    let kind = match odb.info(oid) {
                        Ok(Some(info)) => info.kind.name(),
                        Ok(None) | Err(_) => "unknown",
                    };
                    let mut line = format!("{oid} ").into_bytes();
                    line.extend_from_slice(kind.as_bytes());
                    line.push(b'\n');
                    context.write(&line)?;
                }
                if !options.show_only {
                    unlink_or_warn(&file.path, &file.display, odb.notices());
                }
            }
            None => {
                let basename = file.path.file_name().map_or(&[][..], |name| name.as_bytes());
                if basename.starts_with(b"tmp_obj_") {
                    prune_tmp_file(context, odb.notices(), &file.path, &file.display, options)?;
                } else {
                    odb.notices().push(Notice::Plain(message([
                        &"bad sha1 file: " as _,
                        &file.display.as_path() as _,
                    ])));
                }
            }
        }
    }
    if !options.show_only {
        let (objects_dir, _) = odb.directory();
        for shard in 0..=u8::MAX {
            let _ = fs::remove_dir(objects_dir.join(format!("{shard:02x}")));
        }
    }

    let packed_arguments: Vec<OsString> = if options.show_only {
        vec![OsString::from("-n"), OsString::from("-q")]
    } else {
        vec![OsString::from("-q")]
    };
    super::prune_packed::run(context, &packed_arguments)?;

    let (objects_dir, objects_display) = odb.directory();
    let objects_dir = objects_dir.to_path_buf();
    let objects_display = objects_display.to_path_buf();
    remove_temporary_files(context, odb.notices(), &objects_dir, &objects_display, options)?;
    let pack_dir = objects_dir.join("pack");
    let pack_display = objects_display.join("pack");
    remove_temporary_files(context, odb.notices(), &pack_dir, &pack_display, options)?;

    prune_shallow(
        repository,
        environment,
        directory,
        options.show_only,
        &mut reachable,
        &mut *context.out,
    )?;
    Ok(())
}

fn could_not_stat(notices: &Notices, display: &Path) {
    notices.error(message([&"Could not stat '" as _, &display as _, &"'" as _]));
}

fn unlink_or_warn(path: &Path, display: &Path, notices: &Notices) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            notices.warning(message([
                &"unable to unlink '" as _,
                &display as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]));
        }
    }
}

fn prune_tmp_file(
    context: &mut Context<'_>,
    notices: &Notices,
    path: &Path,
    display: &Path,
    options: &Options,
) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => {
            could_not_stat(notices, display);
            return Ok(());
        }
    };
    if metadata.mtime() as u64 > options.expire {
        return Ok(());
    }
    if metadata.is_dir() {
        if options.show_only || options.verbose {
            let mut line = b"Removing stale temporary directory ".to_vec();
            line.extend_from_slice(display.as_os_str().as_bytes());
            line.push(b'\n');
            context.write(&line)?;
        }
        if !options.show_only {
            let _ = fs::remove_dir_all(path);
        }
    } else {
        if options.show_only || options.verbose {
            let mut line = b"Removing stale temporary file ".to_vec();
            line.extend_from_slice(display.as_os_str().as_bytes());
            line.push(b'\n');
            context.write(&line)?;
        }
        if !options.show_only {
            unlink_or_warn(path, display, notices);
        }
    }
    Ok(())
}

fn remove_temporary_files(
    context: &mut Context<'_>,
    notices: &Notices,
    directory: &Path,
    display: &Path,
    options: &Options,
) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            notices.push(Notice::Plain(message([
                &"Unable to open directory " as _,
                &display as _,
                &": " as _,
                &errno_text(&error) as _,
            ])));
            return Ok(());
        }
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if !name.as_bytes().starts_with(b"tmp_") {
            continue;
        }
        let mut shown = display.to_path_buf();
        shown.push(&name);
        prune_tmp_file(context, notices, &entry.path(), &shown, options)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn expire_negates_to_never_and_folds_in_order() {
        let environment = Environment::default();
        let events = [
            Event { id: Id::Expire, negated: true, value: None },
            Event { id: Id::DryRun, negated: false, value: None },
            Event { id: Id::DryRun, negated: true, value: None },
        ];
        let options = Options::fold(&environment, &events).expect("options");
        assert_eq!(options.expire, 0);
        assert!(!options.show_only);
        let events = [Event { id: Id::Expire, negated: false, value: Some(OsString::from("now")) }];
        assert_eq!(Options::fold(&environment, &events).expect("options").expire, u64::MAX);
    }
}
