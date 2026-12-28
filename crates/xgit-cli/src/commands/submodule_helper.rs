//! `git submodule--helper`: the plumbing behind `git submodule`.
//!
//! Ported from upstream `builtin/submodule--helper.c`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::submodule::{
    self as core, AbsorbOptions, AddOptions, CloneHelperOptions, DeinitOptions, ForeachOptions,
    InitOptions, PushCheckOptions, RepoState, SetBranchOptions, SetUrlOptions, StatusOptions,
    SummaryOptions, SyncOptions, UpdateOptions, UpdateStrategy,
};
use xgit_core::Result;

use crate::context::Context;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Flag,
    Required,
    Optional,
}

#[derive(Clone, Copy)]
struct Spec {
    short: Option<char>,
    long: &'static str,
    kind: Kind,
    canonical: &'static str,
    negatable: bool,
}

const fn flag(short: &'static str, long: &'static str) -> Spec {
    Spec {
        short: if short.is_empty() { None } else { Some(short.as_bytes()[0] as char) },
        long,
        kind: Kind::Flag,
        canonical: long,
        negatable: true,
    }
}

const fn no_neg(short: &'static str, long: &'static str) -> Spec {
    Spec {
        short: if short.is_empty() { None } else { Some(short.as_bytes()[0] as char) },
        long,
        kind: Kind::Flag,
        canonical: long,
        negatable: false,
    }
}

const fn value(short: &'static str, long: &'static str) -> Spec {
    Spec {
        short: if short.is_empty() { None } else { Some(short.as_bytes()[0] as char) },
        long,
        kind: Kind::Required,
        canonical: long,
        negatable: false,
    }
}

const fn optional(short: &'static str, long: &'static str) -> Spec {
    Spec {
        short: if short.is_empty() { None } else { Some(short.as_bytes()[0] as char) },
        long,
        kind: Kind::Optional,
        canonical: long,
        negatable: true,
    }
}

const fn alias(short: &'static str, long: &'static str, canonical: &'static str) -> Spec {
    Spec {
        short: if short.is_empty() { None } else { Some(short.as_bytes()[0] as char) },
        long,
        kind: Kind::Required,
        canonical,
        negatable: false,
    }
}

fn specs(subcommand: &str) -> Option<&'static [Spec]> {
    const CLONE: &[Spec] = &[
        value("", "prefix"),
        value("", "path"),
        value("", "name"),
        value("", "url"),
        value("", "reference"),
        value("", "ref-storage-format"),
        alias("", "ref-format", "ref-storage-format"),
        value("", "object-storage-format"),
        flag("", "dissociate"),
        value("", "depth"),
        flag("q", "quiet"),
        flag("", "progress"),
        flag("", "require-init"),
        flag("", "single-branch"),
        value("", "filter"),
    ];
    const ADD: &[Spec] = &[
        value("b", "branch"),
        flag("f", "force"),
        flag("q", "quiet"),
        flag("", "progress"),
        value("", "reference"),
        value("", "ref-storage-format"),
        alias("", "ref-format", "ref-storage-format"),
        value("", "object-storage-format"),
        flag("", "dissociate"),
        value("", "name"),
        value("", "depth"),
    ];
    const UPDATE: &[Spec] = &[
        value("", "super-prefix"),
        flag("f", "force"),
        flag("i", "init"),
        flag("", "remote"),
        flag("", "recursive"),
        no_neg("N", "no-fetch"),
        no_neg("", "checkout"),
        no_neg("m", "merge"),
        no_neg("r", "rebase"),
        value("", "reference"),
        value("", "ref-storage-format"),
        alias("", "ref-format", "ref-storage-format"),
        value("", "object-storage-format"),
        flag("", "dissociate"),
        value("", "depth"),
        value("j", "jobs"),
        flag("", "recommend-shallow"),
        flag("q", "quiet"),
        flag("", "progress"),
        flag("", "require-init"),
        flag("", "single-branch"),
        value("", "filter"),
    ];
    const FOREACH: &[Spec] = &[
        value("", "super-prefix"),
        flag("q", "quiet"),
        flag("", "recursive"),
    ];
    const INIT: &[Spec] = &[flag("q", "quiet")];
    const STATUS: &[Spec] = &[
        value("", "super-prefix"),
        flag("q", "quiet"),
        flag("", "cached"),
        flag("", "recursive"),
    ];
    const SYNC: &[Spec] = &[
        value("", "super-prefix"),
        flag("q", "quiet"),
        flag("", "recursive"),
    ];
    const DEINIT: &[Spec] = &[flag("q", "quiet"), flag("f", "force"), flag("", "all")];
    const SUMMARY: &[Spec] = &[
        flag("", "cached"),
        flag("", "files"),
        flag("", "for-status"),
        value("n", "summary-limit"),
    ];
    const ABSORB: &[Spec] = &[value("", "super-prefix")];
    const SET_URL: &[Spec] = &[flag("q", "quiet")];
    const SET_BRANCH: &[Spec] =
        &[flag("q", "quiet"), flag("d", "default"), value("b", "branch")];
    const CREATE_BRANCH: &[Spec] = &[
        flag("q", "quiet"),
        flag("f", "force"),
        flag("", "create-reflog"),
        optional("t", "track"),
        flag("n", "dry-run"),
    ];
    match subcommand {
        "clone" => Some(CLONE),
        "add" => Some(ADD),
        "update" => Some(UPDATE),
        "foreach" => Some(FOREACH),
        "init" => Some(INIT),
        "status" => Some(STATUS),
        "sync" => Some(SYNC),
        "deinit" => Some(DEINIT),
        "summary" => Some(SUMMARY),
        "absorbgitdirs" => Some(ABSORB),
        "set-url" => Some(SET_URL),
        "set-branch" => Some(SET_BRANCH),
        "create-branch" => Some(CREATE_BRANCH),
        "gitdir" | "migrate-gitdir-configs" | "get-default-remote" | "push-check" => Some(&[]),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct Event {
    name: &'static str,
    value: Option<Vec<u8>>,
    negated: bool,
}

#[derive(Clone, Debug, Default)]
struct Parsed {
    events: Vec<Event>,
    arguments: Vec<Vec<u8>>,
}

impl Parsed {
    fn flag(&self, name: &str) -> bool {
        let mut value = false;
        for event in &self.events {
            if event.name == name {
                value = !event.negated;
            }
        }
        value
    }

    fn flag_set(&self, name: &str) -> Option<bool> {
        let mut found = None;
        for event in &self.events {
            if event.name == name {
                found = Some(!event.negated);
            }
        }
        found
    }

    fn value(&self, name: &str) -> Option<Vec<u8>> {
        self.events
            .iter()
            .rev()
            .find(|event| event.name == name && !event.negated)
            .and_then(|event| event.value.clone())
    }

    fn values(&self, name: &str) -> Vec<Vec<u8>> {
        self.events
            .iter()
            .filter(|event| event.name == name && !event.negated)
            .filter_map(|event| event.value.clone())
            .collect()
    }

    fn integer(&self, name: &str, display: &str) -> Result<i64> {
        match self.value(name) {
            None => Ok(0),
            Some(value) => crate::options::integer(display, OsStr::from_bytes(&value)),
        }
    }

    fn super_prefix(&self) -> Option<Vec<u8>> {
        self.value("super-prefix").map(|mut value| {
            if !value.ends_with(b"/") {
                value.push(b'/');
            }
            value
        })
    }
}

fn parse_error(subcommand: &str, message: &str) -> xgit_core::Error {
    let mut text = b"error: ".to_vec();
    text.extend_from_slice(message.as_bytes());
    text.push(b'\n');
    text.extend_from_slice(usage_text(subcommand).as_bytes());
    xgit_core::Error::Usage { text, requested: false }
}

fn grep_option<'a>(specs: &'a [Spec], long: &str) -> Option<&'a Spec> {
    specs.iter().find(|spec| spec.long == long)
}

fn parse(subcommand: &str, input: &[OsString]) -> Result<Parsed> {
    let specs = specs(subcommand).ok_or_else(|| parse_error(subcommand, "unknown subcommand"))?;
    let mut parsed = Parsed::default();
    let mut index = 0usize;
    let mut done = false;
    while index < input.len() {
        let word = input[index].as_bytes();
        if done || word.len() < 2 || word[0] != b'-' || word == b"-" {
            parsed.arguments.push(word.to_vec());
            index += 1;
            continue;
        }
        if word == b"--" {
            done = true;
            index += 1;
            continue;
        }
        if word.starts_with(b"--") {
            let body = &word[2..];
            let (name_bytes, attached) = match body.iter().position(|&byte| byte == b'=') {
                Some(at) => (&body[..at], Some(body[at + 1..].to_vec())),
                None => (body, None),
            };
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| parse_error(subcommand, "unknown option"))?;
            let (spec, negated) = if let Some(spec) = grep_option(specs, name).filter(|spec| spec.canonical == spec.long) {
                (spec, false)
            } else if let Some(spec) = grep_option(specs, name) {
                (spec, false)
            } else if let Some(rest) = name.strip_prefix("no-")
                && let Some(spec) = grep_option(specs, rest).filter(|spec| spec.negatable)
                && spec.long != "no-fetch"
            {
                (spec, true)
            } else {
                return Err(parse_error(subcommand, &format!("unknown option `{name}'")));
            };
            match spec.kind {
                Kind::Flag => {
                    if attached.is_some() {
                        return Err(parse_error(
                            subcommand,
                            &format!("option `{name}' doesn't allow a value"),
                        ));
                    }
                    parsed.events.push(Event { name: spec.canonical, value: None, negated });
                }
                Kind::Required => {
                    if negated {
                        return Err(parse_error(subcommand, &format!("unknown option `{name}'")));
                    }
                    let value = match attached {
                        Some(value) => value,
                        None => {
                            index += 1;
                            let Some(next) = input.get(index) else {
                                return Err(parse_error(
                                    subcommand,
                                    &format!("option `{name}' requires a value"),
                                ));
                            };
                            next.as_bytes().to_vec()
                        }
                    };
                    parsed.events.push(Event { name: spec.canonical, value: Some(value), negated: false });
                }
                Kind::Optional => {
                    parsed.events.push(Event { name: spec.canonical, value: attached, negated });
                }
            }
            index += 1;
            continue;
        }
        let mut at = 1usize;
        while at < word.len() {
            let ch = word[at] as char;
            let Some(spec) = specs.iter().find(|spec| spec.short == Some(ch)) else {
                return Err(parse_error(subcommand, &format!("unknown switch `{ch}'")));
            };
            match spec.kind {
                Kind::Flag => {
                    parsed.events.push(Event { name: spec.canonical, value: None, negated: false });
                    at += 1;
                }
                Kind::Required => {
                    let rest = &word[at + 1..];
                    let value = if rest.is_empty() {
                        index += 1;
                        let Some(next) = input.get(index) else {
                            return Err(parse_error(
                                subcommand,
                                &format!("switch `{ch}' requires a value"),
                            ));
                        };
                        next.as_bytes().to_vec()
                    } else {
                        rest.to_vec()
                    };
                    parsed.events.push(Event { name: spec.canonical, value: Some(value), negated: false });
                    at = word.len();
                }
                Kind::Optional => {
                    let rest = &word[at + 1..];
                    let value = (!rest.is_empty()).then(|| rest.to_vec());
                    parsed.events.push(Event { name: spec.canonical, value, negated: false });
                    at = word.len();
                }
            }
        }
        index += 1;
    }
    Ok(parsed)
}

fn usage_text(subcommand: &str) -> String {
    let line = match subcommand {
        "clone" => "git submodule--helper clone [--prefix=<path>] [--quiet] [--reference <repository>] [--name <name>] [--depth <depth>] [--single-branch] [--filter <filter-spec>] --url <url> --path <path>",
        "add" => "git submodule add [<options>] [--] <repository> [<path>]",
        "update" => "git submodule [--quiet] update [--init [--filter=<filter-spec>]] [--remote] [-N|--no-fetch] [-f|--force] [--checkout|--merge|--rebase] [--[no-]recommend-shallow] [--reference <repository>] [--recursive] [--[no-]single-branch] [--] [<path>...]",
        "foreach" => "git submodule foreach [--quiet] [--recursive] [--] <command>",
        "init" => "git submodule init [<options>] [<path>]",
        "status" => "git submodule status [--quiet] [--cached] [--recursive] [<path>...]",
        "sync" => "git submodule sync [--quiet] [--recursive] [<path>]",
        "deinit" => "git submodule deinit [--quiet] [-f | --force] [--all | [--] [<path>...]]",
        "summary" => "git submodule summary [<options>] [<commit>] [--] [<path>]",
        "absorbgitdirs" => "git submodule absorbgitdirs [<options>] [<path>...]",
        "set-url" => "git submodule set-url [--quiet] <path> <newurl>",
        "set-branch" => "git submodule set-branch [-q|--quiet] (-d|--default) <path>\n   or: git submodule set-branch [-q|--quiet] (-b|--branch) <branch> <path>",
        "create-branch" => "git submodule--helper create-branch [-f|--force] [--create-reflog] [-q|--quiet] [-t|--track] [-n|--dry-run] <name> <start-oid> <start-name>",
        "gitdir" => "git submodule--helper gitdir <name>",
        "migrate-gitdir-configs" => "git submodule--helper migrate-gitdir-configs",
        "get-default-remote" => "git submodule--helper get-default-remote <path>",
        "push-check" => "git submodule--helper push-check <superproject-head> <remote> [<refspec>...]",
        _ => "git submodule--helper <command>",
    };
    format!("usage: {line}\n")
}

fn usage_error(subcommand: &str) -> xgit_core::Error {
    xgit_core::Error::Usage { text: usage_text(subcommand).into_bytes(), requested: false }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if matches!(arguments, [word] if word == "-h" || word == "--help-all") {
        let mut text = usage_text("");
        text.push('\n');
        return Err(xgit_core::Error::Usage { text: text.into_bytes(), requested: true });
    }
    let Some(first) = arguments.first() else {
        return Err(usage_error(""));
    };
    let subcommand = std::str::from_utf8(first.as_bytes())
        .map_err(|_| usage_error(""))?
        .to_owned();
    if specs(&subcommand).is_none() {
        return Err(usage_error(&subcommand));
    }
    if subcommand == "push-check" {
        let repository = context.repository()?;
        let prefix = context.enter_work_tree(&repository)?;
        return run_helper(context, &repository, prefix.as_bytes(), arguments);
    }
    let repository = context.repository()?;
    let prefix = context.enter_work_tree(&repository)?;
    run_helper(context, &repository, prefix.as_bytes(), arguments)
}

pub(super) fn run_helper(
    context: &mut Context<'_>,
    repository: &xgit_core::repository::Repository,
    prefix: &[u8],
    arguments: &[OsString],
) -> Result<u8> {
    let subcommand = std::str::from_utf8(arguments[0].as_bytes())
        .map_err(|_| usage_error(""))?
        .to_owned();
    let parsed = parse(&subcommand, &arguments[1..])?;
    let super_prefix = parsed.super_prefix();
    let directory = context.directory()?.to_owned();
    let environment = &context.environment;
    let (refs, odb, index) = RepoState::open(repository, environment, &directory)?;
    let work_tree = repository.work_tree.clone().unwrap_or_else(|| directory.clone());
    let state = RepoState {
        repository,
        environment,
        refs: &refs,
        odb: &odb,
        index: &index,
        work_tree,
        prefix: prefix.to_vec(),
        super_prefix,
    };
    let mut err = io::stderr().lock();
    let out: &mut dyn Write = &mut *context.out;
    let result = dispatch(&subcommand, &state, &parsed, out, &mut err);
    let _ = state.odb.notices().write_to(&mut err);
    let _ = err.flush();
    result
}

fn dispatch(
    subcommand: &str,
    state: &RepoState<'_>,
    parsed: &Parsed,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    match subcommand {
        "migrate-gitdir-configs" => core::module_migrate_gitdir_configs(state),
        "gitdir" => core::module_gitdir(state, &parsed.arguments, out),
        "get-default-remote" => core::module_get_default_remote(state, &parsed.arguments, out, err),
        "init" => {
            let options = InitOptions { quiet: parsed.flag("quiet"), paths: parsed.arguments.clone() };
            core::module_init(state, &options, err)
        }
        "status" => {
            let options = StatusOptions {
                quiet: parsed.flag("quiet"),
                cached: parsed.flag("cached"),
                recursive: parsed.flag("recursive"),
                paths: parsed.arguments.clone(),
            };
            core::module_status(state, &options, out, err)
        }
        "foreach" => {
            let options = ForeachOptions {
                quiet: parsed.flag("quiet"),
                recursive: parsed.flag("recursive"),
                super_prefix: parsed.super_prefix(),
                command: parsed.arguments.clone(),
            };
            core::module_foreach(state, &options, out, err)
        }
        "sync" => {
            let options = SyncOptions {
                quiet: parsed.flag("quiet"),
                recursive: parsed.flag("recursive"),
                super_prefix: parsed.super_prefix(),
                paths: parsed.arguments.clone(),
            };
            core::module_sync(state, &options, out, err)
        }
        "deinit" => {
            let options = DeinitOptions {
                quiet: parsed.flag("quiet"),
                force: parsed.flag("force"),
                all: parsed.flag("all"),
                paths: parsed.arguments.clone(),
            };
            core::module_deinit(state, &options, out, err)
        }
        "add" => {
            let mut options = AddOptions {
                branch: parsed.value("branch"),
                force: parsed.flag("force"),
                quiet: parsed.flag("quiet"),
                progress: parsed.flag("progress"),
                reference: parsed.value("reference"),
                dissociate: parsed.flag("dissociate"),
                name: parsed.value("name"),
                depth: parsed.integer("depth", "option `depth'")?,
                ref_storage_format: parsed.value("ref-storage-format"),
                object_storage_format: parsed.value("object-storage-format"),
                repository: parsed.arguments.first().cloned(),
                path: parsed.arguments.get(1).cloned(),
            };
            if options.depth == 0 && parsed.value("depth").is_none() {
                options.depth = -1;
            }
            if parsed.arguments.is_empty() || parsed.arguments.len() > 2 {
                return Err(usage_error("add"));
            }
            core::module_add(state, &options, out, err)
        }
        "clone" => {
            let options = CloneHelperOptions {
                prefix: parsed.value("prefix"),
                path: parsed.value("path"),
                name: parsed.value("name"),
                url: parsed.value("url"),
                reference: parsed.values("reference"),
                ref_storage_format: parsed.value("ref-storage-format"),
                object_storage_format: parsed.value("object-storage-format"),
                dissociate: parsed.flag("dissociate"),
                depth: parsed.integer("depth", "option `depth'")?,
                quiet: parsed.flag("quiet"),
                progress: parsed.flag("progress"),
                require_init: parsed.flag("require-init"),
                single_branch: parsed.flag("single-branch"),
                single_branch_set: parsed.flag_set("single-branch").is_some(),
                filter: parsed.value("filter"),
            };
            if !parsed.arguments.is_empty() {
                return Err(usage_error("clone"));
            }
            core::module_clone(state, &options, err)
        }
        "update" => {
            let mut update_default = UpdateStrategy::Unspecified;
            for event in &parsed.events {
                if event.negated {
                    continue;
                }
                update_default = match event.name {
                    "checkout" => UpdateStrategy::Checkout,
                    "merge" => UpdateStrategy::Merge,
                    "rebase" => UpdateStrategy::Rebase,
                    _ => continue,
                };
            }
            let recommend_shallow = match parsed.flag_set("recommend-shallow") {
                Some(true) => 1,
                Some(false) => 0,
                None => -1,
            };
            let single_branch = match parsed.flag_set("single-branch") {
                Some(true) => 1,
                Some(false) => 0,
                None => -1,
            };
            let options = UpdateOptions {
                super_prefix: parsed.super_prefix(),
                force: parsed.flag("force"),
                init: parsed.flag("init"),
                remote: parsed.flag("remote"),
                recursive: parsed.flag("recursive"),
                nofetch: parsed.flag("no-fetch"),
                update_default,
                references: parsed.values("reference"),
                ref_storage_format: parsed.value("ref-storage-format"),
                object_storage_format: parsed.value("object-storage-format"),
                dissociate: parsed.flag("dissociate"),
                depth: parsed.integer("depth", "option `depth'")?,
                max_jobs: if parsed.value("jobs").is_some() {
                    Some(parsed.integer("jobs", "option `jobs'")?)
                } else {
                    None
                },
                recommend_shallow,
                quiet: parsed.flag("quiet"),
                progress: parsed.flag("progress"),
                require_init: parsed.flag("require-init"),
                single_branch,
                filter: parsed.value("filter"),
                paths: parsed.arguments.clone(),
            };
            core::module_update(state, &options, out, err)
        }
        "summary" => {
            let summary_limit = if parsed.value("summary-limit").is_some() {
                parsed.integer("summary-limit", "option `summary-limit'")?
            } else {
                -1
            };
            let options = SummaryOptions {
                cached: parsed.flag("cached"),
                files: parsed.flag("files"),
                for_status: parsed.flag("for-status"),
                summary_limit,
                commit: None,
                paths: parsed.arguments.clone(),
            };
            core::module_summary(state, &options, out, err)
        }
        "absorbgitdirs" => {
            let options = AbsorbOptions {
                super_prefix: parsed.super_prefix(),
                paths: parsed.arguments.clone(),
            };
            core::module_absorbgitdirs(state, &options, err)
        }
        "set-url" => {
            if parsed.arguments.len() != 2 {
                return Err(usage_error("set-url"));
            }
            let options = SetUrlOptions {
                quiet: parsed.flag("quiet"),
                path: parsed.arguments.first().cloned(),
                new_url: parsed.arguments.get(1).cloned(),
            };
            core::module_set_url(state, &options, out, err)
        }
        "set-branch" => {
            if parsed.arguments.len() != 1 {
                if parsed.value("branch").is_none() && !parsed.flag("default") {
                    return Err(xgit_core::Error::Fatal(b"--branch or --default required".to_vec()));
                }
                return Err(usage_error("set-branch"));
            }
            let options = SetBranchOptions {
                default: parsed.flag("default"),
                branch: parsed.value("branch"),
                path: parsed.arguments.first().cloned(),
            };
            core::module_set_branch(state, &options)
        }
        "push-check" => {
            let options = PushCheckOptions {
                superproject_head: parsed.arguments.first().cloned(),
                remote: parsed.arguments.get(1).cloned(),
                refspecs: parsed.arguments.iter().skip(2).cloned().collect(),
            };
            core::module_push_check(state, &options)
        }
        "create-branch" => core::module_create_branch(state, &parsed.arguments, out, err),
        _ => Err(usage_error(subcommand)),
    }
}
