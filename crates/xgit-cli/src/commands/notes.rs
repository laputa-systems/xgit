//! `git notes`: add, show, list, copy, append, edit, remove, prune and get-ref.
//!
//! Behavior follows upstream `builtin/notes.c`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;

use xgit_core::editor;
use xgit_core::error::errno_text;
use xgit_core::config::{Config, Entry, Origin};
use xgit_core::notes::{
    CombineNotes, MergeOptions, NOTES_INIT_WRITABLE, NOTES_MERGE_PARTIAL,
    Notes, NotesMergeStrategy, NotesTree, expand_loose_notes_ref, expand_notes_ref,
    find_merge_in_progress, init_copy_notes_for_rewrite, merge_abort, merge_commit,
    merge_worktree_display, notes_merge, set_merge_ref, update_notes_ref,
};
use xgit_core::object::ObjectKind;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::run_command::ChildProcess;
use xgit_core::stripspace;
use xgit_core::{Error, Result};

use crate::context::{write_error, Context};
use crate::options::{Opt, Rules, Syntax};

const NOTE_TEMPLATE: &[u8] = b"Write/edit the notes for the following object:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopId {
    Ref,
}

static TOP: Syntax<TopId> = Syntax {
    usage: &[
        "git notes [--ref <notes-ref>] [list [<object>]]",
        "git notes [--ref <notes-ref>] add [-f] [--allow-empty] [--[no-]separator|--separator=<paragraph-break>] [--[no-]stripspace] [-m <msg> | -F <file> | (-c | -C) <object>] [<object>] [-e]",
        "git notes [--ref <notes-ref>] copy [-f] <from-object> <to-object>",
        "git notes [--ref <notes-ref>] append [--allow-empty] [--[no-]separator|--separator=<paragraph-break>] [--[no-]stripspace] [-m <msg> | -F <file> | (-c | -C) <object>] [<object>] [-e]",
        "git notes [--ref <notes-ref>] edit [--allow-empty] [<object>]",
        "git notes [--ref <notes-ref>] show [<object>]",
        "git notes [--ref <notes-ref>] merge [-v | -q] [-s <strategy>] <notes-ref>",
        "git notes merge --commit [-v | -q]",
        "git notes merge --abort [-v | -q]",
        "git notes [--ref <notes-ref>] remove [<object>...]",
        "git notes [--ref <notes-ref>] prune [-n] [-v]",
        "git notes [--ref <notes-ref>] get-ref",
    ],
    options: &[Opt::new(TopId::Ref, "", "ref", "use notes from <notes-ref>").takes("notes-ref")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

const LIST_USAGE: &[&str] = &["git notes [list [<object>]]"];
const SHOW_USAGE: &[&str] = &["git notes show [<object>]"];
const GET_REF_USAGE: &[&str] = &["git notes get-ref"];
const PRUNE_USAGE: &[&str] = &["git notes prune [<options>]"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListId {}
static LIST: Syntax<ListId> = Syntax {
    usage: LIST_USAGE,
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShowId {}
static SHOW: Syntax<ShowId> = Syntax {
    usage: SHOW_USAGE,
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GetRefId {}
static GET_REF: Syntax<GetRefId> = Syntax {
    usage: GET_REF_USAGE,
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PruneId {
    DryRun,
    Verbose,
}
static PRUNE: Syntax<PruneId> = Syntax {
    usage: PRUNE_USAGE,
    options: &[
        Opt::new(PruneId::DryRun, "n", "dry-run", "do not remove, show only"),
        Opt::new(PruneId::Verbose, "v", "verbose", "report pruned notes"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = TOP.parse(&context.environment, arguments)?;
    let mut override_ref: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            TopId::Ref => {
                if event.negated {
                    override_ref = None;
                } else {
                    override_ref = Some(event.value.as_deref().unwrap_or_default().as_bytes().to_vec());
                }
            }
        }
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let mut environment = context.environment.clone();
    if let Some(mut reference) = override_ref {
        expand_notes_ref(&mut reference);
        environment.set("GIT_NOTES_REF", OsString::from_vec(reference));
    }
    let notes = Notes::new(&repository, &environment, &refs, &odb, &directory)?;
    let words = &parsed.arguments;
    let Some((subcommand, rest)) = words.split_first() else {
        return list(context, &notes, &[]);
    };
    let name = subcommand.as_bytes();
    match name {
        b"list" => list(context, &notes, rest),
        b"add" => add(context, &notes, rest),
        b"copy" => copy(context, &notes, rest),
        b"append" => append_edit(context, &notes, b"append", rest),
        b"edit" => append_edit(context, &notes, b"edit", rest),
        b"show" => show(context, &notes, rest),
        b"merge" => merge(context, &notes, rest),
        b"remove" => remove(context, &notes, rest),
        b"prune" => prune(context, &notes, rest),
        b"get-ref" => get_ref(context, &notes, rest),
        _ => {
            let mut text = b"unknown subcommand: `".to_vec();
            text.extend_from_slice(name);
            text.push(b'\'');
            Err(TOP.misuse(Some(&text)))
        }
    }
}

fn list(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = LIST.parse(&context.environment, arguments)?;
    if parsed.arguments.len() > 1 {
        return Err(LIST.misuse(Some(b"too many arguments")));
    }
    let mut tree = notes.init_notes_check(b"list", 0)?;
    if let Some(name) = parsed.arguments.first() {
        let object = resolve_die(notes, name.as_bytes())?;
        let Some(note) = tree.get_note(notes, &object)? else {
            return Err(Error::Failed {
                message: format!("no note found for object {object}.").into_bytes(),
                status: 1,
            });
        };
        let mut line = note.to_string().into_bytes();
        line.push(b'\n');
        context.write(&line)?;
        return Ok(0);
    }
    let mut output = Vec::new();
    let mut callback = |object: &xgit_core::oid::Oid, note: &xgit_core::oid::Oid, _path: &[u8]| -> Result<()> {
        output.extend_from_slice(note.to_string().as_bytes());
        output.push(b' ');
        output.extend_from_slice(object.to_string().as_bytes());
        output.push(b'\n');
        Ok(())
    };
    tree.for_each_note(notes, 0, &mut callback)?;
    drop(callback);
    context.write(&output)?;
    Ok(0)
}

fn show(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SHOW.parse(&context.environment, arguments)?;
    if parsed.arguments.len() > 1 {
        return Err(SHOW.misuse(Some(b"too many arguments")));
    }
    let name = parsed.arguments.first().map_or(&b"HEAD"[..], |word| word.as_bytes());
    let object = resolve_die(notes, name)?;
    let mut tree = notes.init_notes_check(b"show", 0)?;
    let Some(note) = tree.get_note(notes, &object)? else {
        return Err(Error::Failed {
            message: format!("no note found for object {object}.").into_bytes(),
            status: 1,
        });
    };
    let Some(data) = notes.read_blob(&note)? else {
        return Err(Error::fatal(format!("unable to read {note}")));
    };
    context.write(&data)?;
    Ok(0)
}

fn get_ref(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = GET_REF.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(GET_REF.misuse(Some(b"too many arguments")));
    }
    let mut line = notes.default_ref()?;
    line.push(b'\n');
    context.write(&line)?;
    Ok(0)
}

fn prune(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = PRUNE.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(PRUNE.misuse(Some(b"too many arguments")));
    }
    let mut show_only = false;
    let mut verbose = false;
    for event in &parsed.events {
        match event.id {
            PruneId::DryRun => show_only = !event.negated,
            PruneId::Verbose => verbose = !event.negated,
        }
    }
    let mut tree = notes.init_notes_check(b"prune", NOTES_INIT_WRITABLE)?;
    let missing = tree.prune_notes(notes, show_only)?;
    if verbose || show_only {
        let mut output = Vec::new();
        for oid in missing {
            output.extend_from_slice(oid.to_string().as_bytes());
            output.push(b'\n');
        }
        context.write(&output)?;
    }
    if !show_only {
        let mut message = Vec::new();
        message.extend_from_slice(b"Notes removed by 'git notes prune'");
        notes.commit_notes(&mut tree, &message)?;
    }
    Ok(0)
}

fn resolve_die(notes: &Notes<'_>, name: &[u8]) -> Result<xgit_core::oid::Oid> {
    match notes.resolve_oid(name)? {
        Some(oid) => Ok(oid),
        None => Err(Error::fatal(format!(
            "failed to resolve '{}' as a valid ref.",
            String::from_utf8_lossy(name)
        ))),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StripMode {
    Unspecified,
    No,
    Yes,
}

struct NoteMsg {
    buf: Vec<u8>,
    stripspace: StripMode,
}

struct NoteData {
    use_editor: bool,
    stripspace: StripMode,
    edit_path: Option<PathBuf>,
    buf: Vec<u8>,
    messages: Vec<NoteMsg>,
}

impl NoteData {
    fn new() -> Self {
        Self {
            use_editor: false,
            stripspace: StripMode::Unspecified,
            edit_path: None,
            buf: Vec::new(),
            messages: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoteId {
    Message,
    File,
    Reedit,
    Edit,
    Reuse,
    AllowEmpty,
    Force,
    Separator,
    Stripspace,
}

const NOTE_USAGE_ADD: &[&str] = &["git notes add [<options>] [<object>]"];
const NOTE_USAGE_APPEND: &[&str] = &["git notes append [<options>] [<object>]"];
const NOTE_USAGE_EDIT: &[&str] = &["git notes edit [<object>]"];

static ADD: Syntax<NoteId> = Syntax {
    usage: NOTE_USAGE_ADD,
    options: &[
        Opt::new(NoteId::Message, "m", "message", "note contents as a string").takes("message").no_negation(),
        Opt::new(NoteId::File, "F", "file", "note contents in a file").takes("file").no_negation(),
        Opt::new(NoteId::Reedit, "c", "reedit-message", "reuse and edit specified note object")
            .takes("object")
            .no_negation(),
        Opt::new(NoteId::Edit, "e", "edit", "edit note message in editor"),
        Opt::new(NoteId::Reuse, "C", "reuse-message", "reuse specified note object")
            .takes("object")
            .no_negation(),
        Opt::new(NoteId::AllowEmpty, "", "allow-empty", "allow storing empty note"),
        Opt::new(NoteId::Force, "f", "force", "replace existing notes"),
        Opt::new(NoteId::Separator, "", "separator", "insert <paragraph-break> between paragraphs")
            .may_take("<paragraph-break>"),
        Opt::new(NoteId::Stripspace, "", "stripspace", "remove unnecessary whitespace"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static APPEND: Syntax<NoteId> = Syntax {
    usage: NOTE_USAGE_APPEND,
    options: &[
        Opt::new(NoteId::Message, "m", "message", "note contents as a string").takes("message").no_negation(),
        Opt::new(NoteId::File, "F", "file", "note contents in a file").takes("file").no_negation(),
        Opt::new(NoteId::Reedit, "c", "reedit-message", "reuse and edit specified note object")
            .takes("object")
            .no_negation(),
        Opt::new(NoteId::Reuse, "C", "reuse-message", "reuse specified note object")
            .takes("object")
            .no_negation(),
        Opt::new(NoteId::Edit, "e", "edit", "edit note message in editor"),
        Opt::new(NoteId::AllowEmpty, "", "allow-empty", "allow storing empty note"),
        Opt::new(NoteId::Separator, "", "separator", "insert <paragraph-break> between paragraphs")
            .may_take("<paragraph-break>"),
        Opt::new(NoteId::Stripspace, "", "stripspace", "remove unnecessary whitespace"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static EDIT: Syntax<NoteId> = Syntax {
    usage: NOTE_USAGE_EDIT,
    options: &[
        Opt::new(NoteId::Message, "m", "message", "note contents as a string").takes("message").no_negation(),
        Opt::new(NoteId::File, "F", "file", "note contents in a file").takes("file").no_negation(),
        Opt::new(NoteId::Reedit, "c", "reedit-message", "reuse and edit specified note object")
            .takes("object")
            .no_negation(),
        Opt::new(NoteId::Reuse, "C", "reuse-message", "reuse specified note object")
            .takes("object")
            .no_negation(),
        Opt::new(NoteId::Edit, "e", "edit", "edit note message in editor"),
        Opt::new(NoteId::AllowEmpty, "", "allow-empty", "allow storing empty note"),
        Opt::new(NoteId::Separator, "", "separator", "insert <paragraph-break> between paragraphs")
            .may_take("<paragraph-break>"),
        Opt::new(NoteId::Stripspace, "", "stripspace", "remove unnecessary whitespace"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct NoteOptions {
    data: NoteData,
    allow_empty: bool,
    force: bool,
    separator: Option<Vec<u8>>,
}

fn gather_note_options(
    notes: &Notes<'_>,
    events: &[crate::options::Event<NoteId>],
) -> Result<NoteOptions> {
    let mut options = NoteOptions {
        data: NoteData::new(),
        allow_empty: false,
        force: false,
        separator: Some(b"\n".to_vec()),
    };
    for event in events {
        let value = event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default();
        match event.id {
            NoteId::Message => {
                options.data.messages.push(NoteMsg { buf: value, stripspace: StripMode::Yes });
            }
            NoteId::File => {
                let buf = if value == b"-" {
                    let mut data = Vec::new();
                    io::stdin().lock().read_to_end(&mut data).map_err(|error| {
                        Error::fatal(format!("cannot read '-': {}", errno_text(&error)))
                    })?;
                    data
                } else {
                    let path = OsStr::from_bytes(&value);
                    read_file_message(path)?
                };
                options.data.messages.push(NoteMsg { buf, stripspace: StripMode::Yes });
            }
            NoteId::Reuse | NoteId::Reedit => {
                if event.id == NoteId::Reedit {
                    options.data.use_editor = true;
                }
                let buf = read_reuse_object(notes, &value)?;
                options.data.messages.push(NoteMsg { buf, stripspace: StripMode::No });
            }
            NoteId::Edit => options.data.use_editor = !event.negated,
            NoteId::AllowEmpty => options.allow_empty = !event.negated,
            NoteId::Force => options.force = !event.negated,
            NoteId::Separator => {
                if event.negated {
                    options.separator = None;
                } else {
                    options.separator = Some(
                        event.value.as_ref().map_or_else(|| b"\n".to_vec(), |value| value.as_bytes().to_vec()),
                    );
                }
            }
            NoteId::Stripspace => {
                options.data.stripspace = if event.negated { StripMode::No } else { StripMode::Yes };
            }
        }
    }
    Ok(options)
}

fn read_file_message(path: &OsStr) -> Result<Vec<u8>> {
    let mut file = File::open(path).map_err(|error| {
        let mut text = b"could not open or read '".to_vec();
        text.extend_from_slice(path.as_bytes());
        text.extend_from_slice(b"': ");
        text.extend_from_slice(errno_text(&error).as_bytes());
        Error::Fatal(text)
    })?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|error| {
        let mut text = b"could not open or read '".to_vec();
        text.extend_from_slice(path.as_bytes());
        text.extend_from_slice(b"': ");
        text.extend_from_slice(errno_text(&error).as_bytes());
        Error::Fatal(text)
    })?;
    Ok(data)
}

fn read_reuse_object(notes: &Notes<'_>, name: &[u8]) -> Result<Vec<u8>> {
    let object = resolve_die(notes, name)?;
    match notes.odb().read(&object) {
        Ok(Some(object)) => {
            if object.kind != ObjectKind::Blob {
                return Err(Error::fatal(format!(
                    "cannot read note data from non-blob object '{}'.",
                    String::from_utf8_lossy(name)
                )));
            }
            Ok(object.data)
        }
        Ok(None) => Err(Error::fatal(format!(
            "failed to read object '{}'.",
            String::from_utf8_lossy(name)
        ))),
        Err(xgit_core::odb::ReadError::Failed(error)) => Err(error),
        Err(xgit_core::odb::ReadError::Corrupt(summary)) => Err(Error::Fatal(summary)),
    }
}

fn append_separator(message: &mut Vec<u8>, separator: Option<&[u8]>) {
    let Some(separator) = separator else { return };
    message.extend_from_slice(separator);
    if separator.last() != Some(&b'\n') {
        message.push(b'\n');
    }
}

fn concat_messages(data: &mut NoteData, separator: Option<&[u8]>) {
    let mut buf = Vec::new();
    for message in &data.messages {
        if !buf.is_empty() {
            append_separator(&mut buf, separator);
        }
        buf.extend_from_slice(&message.buf);
        let strip = (data.stripspace == StripMode::Unspecified && message.stripspace == StripMode::Yes)
            || data.stripspace == StripMode::Yes;
        if strip {
            buf = stripspace::strip(&buf, None);
        }
    }
    data.buf = buf;
}

fn stderr_bytes(bytes: &[u8]) {
    let _ = io::stderr().lock().write_all(bytes);
}

fn prepare_note_data(
    notes: &Notes<'_>,
    data: &mut NoteData,
    object: &xgit_core::oid::Oid,
    old_note: Option<&xgit_core::oid::Oid>,
) -> Result<()> {
    if !data.use_editor && !data.messages.is_empty() {
        return Ok(());
    }
    let edit_path = notes.repository().git_dir.join("NOTES_EDITMSG");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&edit_path)
        .map_err(|error| Error::io("could not open", &edit_path, &error))?;
    if !data.messages.is_empty() {
        file.write_all(&data.buf).map_err(|error| Error::io("could not write", &edit_path, &error))?;
    } else if let Some(old_note) = old_note
        && let Some(bytes) = notes.read_blob(old_note)?
    {
        file.write_all(&bytes).map_err(|error| Error::io("could not write", &edit_path, &error))?;
    }
    let marker = stripspace::comment_marker(&notes.repository().config)?;
    let mut template = vec![b'\n'];
    template.extend_from_slice(&stripspace::comment(b"\n", &marker));
    template.extend_from_slice(&stripspace::comment(NOTE_TEMPLATE, &marker));
    template.extend_from_slice(&stripspace::comment(b"\n", &marker));
    file.write_all(&template).map_err(|error| Error::io("could not write", &edit_path, &error))?;
    drop(file);
    data.buf.clear();
    if !launch_editor(notes, &edit_path, &mut data.buf)? {
        return Err(Error::fatal("please supply the note contents using either -m or -F option"));
    }
    if data.stripspace != StripMode::No {
        data.buf = stripspace::strip(&data.buf, Some(&marker));
    }
    data.edit_path = Some(edit_path);
    let _ = object;
    Ok(())
}

fn launch_editor(notes: &Notes<'_>, path: &std::path::Path, buffer: &mut Vec<u8>) -> Result<bool> {
    let Some(command) = editor::command(notes.environment(), &notes.repository().config)? else {
        stderr_bytes(b"error: Terminal is dumb, but EDITOR unset\n");
        return Ok(false);
    };
    if command != b":" {
        let real = fs::canonicalize(path).map_err(|error| Error::io("unable to resolve", path, &error))?;
        let arguments = vec![OsString::from_vec(command.clone()), real.into_os_string()];
        let process = ChildProcess {
            shell: true,
            class: Some("editor"),
            ..ChildProcess::new(notes.environment(), arguments)
        };
        let status = process.run(notes.odb().notices());
        let _ = notes.odb().notices().write_to(&mut io::stderr().lock());
        if status == -1 {
            let mut text = b"error: unable to start editor '".to_vec();
            text.extend_from_slice(&command);
            text.extend_from_slice(b"'\n");
            stderr_bytes(&text);
            return Ok(false);
        }
        if status != 0 {
            let mut text = b"error: there was a problem with the editor '".to_vec();
            text.extend_from_slice(&command);
            text.extend_from_slice(b"'\n");
            stderr_bytes(&text);
            return Ok(false);
        }
    }
    match fs::read(path) {
        Ok(data) => {
            *buffer = data;
            Ok(true)
        }
        Err(error) => {
            let mut text = b"error: could not read file '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(errno_text(&error).as_bytes());
            text.push(b'\n');
            stderr_bytes(&text);
            Ok(false)
        }
    }
}

fn write_note_data(notes: &Notes<'_>, data: &NoteData) -> Result<xgit_core::oid::Oid> {
    notes.writer().write(ObjectKind::Blob, &data.buf, || {
        Error::fatal("unable to write note object")
    })
}

fn free_note_data(data: &mut NoteData) {
    if let Some(path) = data.edit_path.take() {
        let _ = fs::remove_file(path);
    }
}

fn add(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = ADD.parse(&context.environment, arguments)?;
    if parsed.arguments.len() > 1 {
        return Err(ADD.misuse(Some(b"too many arguments")));
    }
    let mut options = gather_note_options(notes, &parsed.events)?;
    if !options.data.messages.is_empty() {
        concat_messages(&mut options.data, options.separator.as_deref());
    }
    let object_name = parsed.arguments.first().map_or(&b"HEAD"[..], |word| word.as_bytes()).to_vec();
    let object = resolve_die(notes, &object_name)?;
    let mut tree = notes.init_notes_check(b"add", NOTES_INIT_WRITABLE)?;
    let note = tree.get_note(notes, &object)?;
    if let Some(note) = note {
        if !options.force {
            if !options.data.messages.is_empty() {
                free_note_data(&mut options.data);
                return Err(Error::Failed {
                    message: format!(
                        "Cannot add notes. Found existing notes for object {object}. Use '-f' to overwrite existing notes"
                    )
                    .into_bytes(),
                    status: 1,
                });
            }
            return append_edit(context, notes, b"edit", &parsed.arguments);
        }
        let mut text = b"Overwriting existing notes for object ".to_vec();
        text.extend_from_slice(object.to_string().as_bytes());
        text.push(b'\n');
        stderr_bytes(&text);
        let _ = note;
    }
    prepare_note_data(notes, &mut options.data, &object, note.as_ref())?;
    if !options.data.buf.is_empty() || options.allow_empty {
        let new_note = write_note_data(notes, &options.data)?;
        tree.add_note(notes, &object, &new_note, Some(CombineNotes::Overwrite))?;
        notes.commit_notes(&mut tree, b"Notes added by 'git notes add'")?;
    } else {
        let mut text = b"Removing note for object ".to_vec();
        text.extend_from_slice(object.to_string().as_bytes());
        text.push(b'\n');
        stderr_bytes(&text);
        tree.remove_note(notes, &object)?;
        notes.commit_notes(&mut tree, b"Notes removed by 'git notes add'")?;
    }
    free_note_data(&mut options.data);
    Ok(0)
}

fn append_edit(
    context: &mut Context<'_>,
    notes: &Notes<'_>,
    subcommand: &[u8],
    arguments: &[OsString],
) -> Result<u8> {
    let edit = subcommand == b"edit";
    let syntax = if edit { &EDIT } else { &APPEND };
    let parsed = syntax.parse(&context.environment, arguments)?;
    if parsed.arguments.len() > 1 {
        return Err(syntax.misuse(Some(b"too many arguments")));
    }
    let mut options = gather_note_options(notes, &parsed.events)?;
    if !options.data.messages.is_empty() {
        concat_messages(&mut options.data, options.separator.as_deref());
        if edit {
            stderr_bytes(
                b"The -m/-F/-c/-C options have been deprecated for the 'edit' subcommand.\n\
Please use 'git notes add -f -m/-F/-c/-C' instead.\n",
            );
        }
    }
    let object_name = parsed.arguments.first().map_or(&b"HEAD"[..], |word| word.as_bytes()).to_vec();
    let object = resolve_die(notes, &object_name)?;
    let mut tree = notes.init_notes_check(subcommand, NOTES_INIT_WRITABLE)?;
    let note = tree.get_note(notes, &object)?;
    prepare_note_data(notes, &mut options.data, &object, if edit { note.as_ref() } else { None })?;
    if let Some(note) = note
        && !edit
    {
        let Some(previous) = notes.read_blob(&note)? else {
            return Err(Error::fatal(format!("unable to read {note}")));
        };
        let mut buf = Vec::new();
        if !previous.is_empty() {
            buf.extend_from_slice(&previous);
        }
        if !options.data.buf.is_empty() && !previous.is_empty() {
            append_separator(&mut buf, options.separator.as_deref());
        }
        buf.extend_from_slice(&options.data.buf);
        options.data.buf = buf;
    }
    let mut logmsg = Vec::new();
    if !options.data.buf.is_empty() || options.allow_empty {
        let new_note = write_note_data(notes, &options.data)?;
        tree.add_note(notes, &object, &new_note, Some(CombineNotes::Overwrite))?;
        logmsg.extend_from_slice(b"Notes added by 'git notes ");
        logmsg.extend_from_slice(subcommand);
        logmsg.push(b'\'');
    } else {
        let mut text = b"Removing note for object ".to_vec();
        text.extend_from_slice(object.to_string().as_bytes());
        text.push(b'\n');
        stderr_bytes(&text);
        tree.remove_note(notes, &object)?;
        logmsg.extend_from_slice(b"Notes removed by 'git notes ");
        logmsg.extend_from_slice(subcommand);
        logmsg.push(b'\'');
    }
    notes.commit_notes(&mut tree, &logmsg)?;
    free_note_data(&mut options.data);
    Ok(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyId {
    Force,
    Stdin,
    ForRewrite,
}

static COPY: Syntax<CopyId> = Syntax {
    usage: &[
        "git notes copy [<options>] <from-object> <to-object>",
        "git notes copy --stdin [<from-object> <to-object>]...",
    ],
    options: &[
        Opt::new(CopyId::Force, "f", "force", "replace existing notes"),
        Opt::new(CopyId::Stdin, "", "stdin", "read objects from stdin"),
        Opt::new(CopyId::ForRewrite, "", "for-rewrite", "load rewriting config for <command> (implies --stdin)")
            .takes("command"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn copy(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = COPY.parse(&context.environment, arguments)?;
    let mut force = false;
    let mut from_stdin = false;
    let mut rewrite_cmd: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            CopyId::Force => force = !event.negated,
            CopyId::Stdin => from_stdin = !event.negated,
            CopyId::ForRewrite => {
                rewrite_cmd = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
        }
    }
    if from_stdin || rewrite_cmd.is_some() {
        if !parsed.arguments.is_empty() {
            return Err(COPY.misuse(Some(b"too many arguments")));
        }
        return copy_from_stdin(context, notes, force, rewrite_cmd);
    }
    if parsed.arguments.is_empty() {
        return Err(COPY.misuse(Some(b"too few arguments")));
    }
    if parsed.arguments.len() > 2 {
        return Err(COPY.misuse(Some(b"too many arguments")));
    }
    let from_obj = resolve_die(notes, parsed.arguments[0].as_bytes())?;
    let object_name = parsed.arguments.get(1).map_or(&b"HEAD"[..], |word| word.as_bytes()).to_vec();
    let object = resolve_die(notes, &object_name)?;
    let mut tree = notes.init_notes_check(b"copy", NOTES_INIT_WRITABLE)?;
    if let Some(note) = tree.get_note(notes, &object)? {
        if !force {
            let _ = note;
            return Err(Error::Failed {
                message: format!(
                    "Cannot copy notes. Found existing notes for object {object}. Use '-f' to overwrite existing notes"
                )
                .into_bytes(),
                status: 1,
            });
        }
        let mut text = b"Overwriting existing notes for object ".to_vec();
        text.extend_from_slice(object.to_string().as_bytes());
        text.push(b'\n');
        stderr_bytes(&text);
    }
    let Some(from_note) = tree.get_note(notes, &from_obj)? else {
        return Err(Error::Failed {
            message: format!("missing notes on source object {from_obj}. Cannot copy.").into_bytes(),
            status: 1,
        });
    };
    tree.add_note(notes, &object, &from_note, Some(CombineNotes::Overwrite))?;
    notes.commit_notes(&mut tree, b"Notes added by 'git notes copy'")?;
    Ok(0)
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn split_trim_space(line: &[u8]) -> Vec<Vec<u8>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    loop {
        while start < line.len() && is_space(line[start]) {
            start += 1;
        }
        let end = line[start..]
            .iter()
            .position(|&byte| byte == b' ')
            .map_or(line.len(), |offset| start + offset);
        let mut trimmed = end;
        while trimmed > start && is_space(line[trimmed - 1]) {
            trimmed -= 1;
        }
        parts.push(line[start..trimmed].to_vec());
        if end >= line.len() {
            break;
        }
        start = end + 1;
    }
    parts
}

fn copy_from_stdin(
    _context: &mut Context<'_>,
    notes: &Notes<'_>,
    force: bool,
    rewrite_cmd: Option<Vec<u8>>,
) -> Result<u8> {
    let mut local: Option<NotesTree> = None;
    let mut rewrite = None;
    if let Some(command) = &rewrite_cmd {
        rewrite = init_copy_notes_for_rewrite(notes, command)?;
        if rewrite.is_none() {
            return Ok(0);
        }
    } else {
        local = Some(notes.init_notes(None, None, NOTES_INIT_WRITABLE)?);
    }
    let mut retval = 0u8;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    loop {
        let mut line = Vec::new();
        let read = input
            .read_until(b'\n', &mut line)
            .map_err(|error| Error::fatal(format!("read error from stdin: {}", errno_text(&error))))?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        let parts = split_trim_space(&line);
        if parts.len() < 2 {
            let mut text = b"malformed input line: '".to_vec();
            text.extend_from_slice(&line);
            text.extend_from_slice(b"'.");
            return Err(Error::Fatal(text));
        }
        let from = match notes.resolve_oid(&parts[0])? {
            Some(oid) => oid,
            None => return Err(resolve_error(&parts[0], false)),
        };
        let to = match notes.resolve_oid(&parts[1])? {
            Some(oid) => oid,
            None => return Err(resolve_error(&parts[1], false)),
        };
        let failed = if let Some(rewrite) = rewrite.as_mut() {
            rewrite.copy_note_for_rewrite(notes, &from, &to)?
        } else if let Some(tree) = local.as_mut() {
            tree.copy_note(notes, &from, &to, force, Some(CombineNotes::Overwrite))?
        } else {
            false
        };
        if failed {
            let mut text = b"error: failed to copy notes from '".to_vec();
            text.extend_from_slice(&parts[0]);
            text.extend_from_slice(b"' to '");
            text.extend_from_slice(&parts[1]);
            text.extend_from_slice(b"'\n");
            stderr_bytes(&text);
            retval = 1;
        }
    }
    let msg = b"Notes added by 'git notes copy'";
    if let Some(rewrite) = rewrite {
        rewrite.finish_copy_notes_for_rewrite(notes, msg)?;
    } else if let Some(tree) = local.as_mut() {
        notes.commit_notes(tree, msg)?;
    }
    Ok(retval)
}

fn resolve_error(name: &[u8], capital: bool) -> Error {
    let mut text = if capital { b"Failed to resolve '".to_vec() } else { b"failed to resolve '".to_vec() };
    text.extend_from_slice(name);
    text.extend_from_slice(b"' as a valid ref.");
    Error::Fatal(text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoveId {
    IgnoreMissing,
    Stdin,
}

static REMOVE: Syntax<RemoveId> = Syntax {
    usage: &["git notes remove [<object>]"],
    options: &[
        Opt::new(RemoveId::IgnoreMissing, "", "ignore-missing", "attempt to remove non-existent note is not an error"),
        Opt::new(RemoveId::Stdin, "", "stdin", "read object names from the standard input"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn remove_one(
    notes: &Notes<'_>,
    tree: &mut NotesTree,
    name: &[u8],
    ignore_missing: bool,
) -> Result<bool> {
    let Some(object) = notes.resolve_oid(name)? else {
        let mut text = b"error: Failed to resolve '".to_vec();
        text.extend_from_slice(name);
        text.extend_from_slice(b"' as a valid ref.\n");
        stderr_bytes(&text);
        return Ok(true);
    };
    let removed = tree.remove_note(notes, &object)?;
    let status = !removed;
    if status {
        let mut text = b"Object ".to_vec();
        text.extend_from_slice(name);
        text.extend_from_slice(b" has no note\n");
        stderr_bytes(&text);
    } else {
        let mut text = b"Removing note for object ".to_vec();
        text.extend_from_slice(name);
        text.push(b'\n');
        stderr_bytes(&text);
    }
    Ok(status && !ignore_missing)
}

fn remove(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = REMOVE.parse(&context.environment, arguments)?;
    let mut ignore_missing = false;
    let mut from_stdin = false;
    for event in &parsed.events {
        match event.id {
            RemoveId::IgnoreMissing => ignore_missing = !event.negated,
            RemoveId::Stdin => from_stdin = !event.negated,
        }
    }
    let mut tree = notes.init_notes_check(b"remove", NOTES_INIT_WRITABLE)?;
    let mut failed = false;
    if parsed.arguments.is_empty() && !from_stdin {
        failed |= remove_one(notes, &mut tree, b"HEAD", ignore_missing)?;
    } else {
        for name in &parsed.arguments {
            failed |= remove_one(notes, &mut tree, name.as_bytes(), ignore_missing)?;
        }
    }
    if from_stdin {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        loop {
            let mut line = Vec::new();
            let read = input
                .read_until(b'\n', &mut line)
                .map_err(|error| Error::fatal(format!("read error from stdin: {}", errno_text(&error))))?;
            if read == 0 {
                break;
            }
            while line.last().is_some_and(|&byte| is_space(byte)) {
                line.pop();
            }
            failed |= remove_one(notes, &mut tree, &line, ignore_missing)?;
        }
    }
    if !failed {
        notes.commit_notes(&mut tree, b"Notes removed by 'git notes remove'")?;
    }
    Ok(u8::from(failed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeId {
    Verbosity,
    Quiet,
    Strategy,
    Commit,
    Abort,
}

static MERGE: Syntax<MergeId> = Syntax {
    usage: &[
        "git notes merge [<options>] <notes-ref>",
        "git notes merge --commit [<options>]",
        "git notes merge --abort [<options>]",
    ],
    options: &[
        Opt::group(MergeId::Verbosity, "General options"),
        Opt::new(MergeId::Verbosity, "v", "verbose", "be more verbose"),
        Opt::new(MergeId::Quiet, "q", "quiet", "be more quiet"),
        Opt::group(MergeId::Strategy, "Merge options"),
        Opt::new(MergeId::Strategy, "s", "strategy", "resolve notes conflicts using the given strategy (manual/ours/theirs/union/cat_sort_uniq)").takes("strategy"),
        Opt::group(MergeId::Commit, "Committing unmerged notes"),
        Opt::new(MergeId::Commit, "", "commit", "finalize notes merge by committing unmerged notes").no_negation(),
        Opt::group(MergeId::Abort, "Aborting notes merge resolution"),
        Opt::new(MergeId::Abort, "", "abort", "abort notes merge").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn merge(context: &mut Context<'_>, notes: &Notes<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = MERGE.parse(&context.environment, arguments)?;
    let mut verbosity = 0i32;
    let mut strategy_option: Option<Vec<u8>> = None;
    let mut do_commit = false;
    let mut do_abort = false;
    for event in &parsed.events {
        match event.id {
            MergeId::Verbosity => {
                if event.negated {
                    verbosity = 0;
                } else if verbosity >= 0 {
                    verbosity += 1;
                } else {
                    verbosity = 1;
                }
            }
            MergeId::Quiet => {
                if event.negated {
                    verbosity = 0;
                } else if verbosity <= 0 {
                    verbosity -= 1;
                } else {
                    verbosity = -1;
                }
            }
            MergeId::Strategy => {
                strategy_option = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
            MergeId::Commit => do_commit = !event.negated,
            MergeId::Abort => do_abort = !event.negated,
        }
    }
    let do_merge = strategy_option.is_some() || !(do_commit || do_abort);
    if usize::from(do_merge) + usize::from(do_commit) + usize::from(do_abort) != 1 {
        return Err(MERGE.misuse(Some(b"cannot mix --commit, --abort or -s/--strategy")));
    }
    if do_merge {
        if parsed.arguments.len() != 1 {
            return Err(MERGE.misuse(Some(b"must specify a notes ref to merge")));
        }
    } else if !parsed.arguments.is_empty() {
        return Err(MERGE.misuse(Some(b"too many arguments")));
    }
    let effective_verbosity = verbosity + 2;
    if do_abort {
        let mut out = Vec::new();
        let result = merge_abort(notes, effective_verbosity, &mut out);
        context.write(&out)?;
        result?;
        return Ok(0);
    }
    if do_commit {
        let mut out = Vec::new();
        let result = merge_commit(notes, effective_verbosity, &mut out);
        context.write(&out)?;
        result?;
        return Ok(0);
    }
    let local_ref = notes.default_ref()?;
    let mut remote_ref = parsed.arguments[0].as_bytes().to_vec();
    expand_loose_notes_ref(notes, &mut remote_ref)?;
    let mut tree = notes.init_notes_check(b"merge", NOTES_INIT_WRITABLE)?;
    let strategy = if let Some(raw) = &strategy_option {
        match NotesMergeStrategy::parse(raw) {
            Some(strategy) => strategy,
            None => {
                let mut text = b"unknown -s/--strategy: ".to_vec();
                text.extend_from_slice(raw);
                return Err(MERGE.misuse(Some(&text)));
            }
        }
    } else {
        configured_strategy(notes, &local_ref)?
    };
    let mut logmsg = b"notes: Merged notes from ".to_vec();
    logmsg.extend_from_slice(&remote_ref);
    logmsg.extend_from_slice(b" into ");
    logmsg.extend_from_slice(&local_ref);
    let commit_msg = logmsg[b"notes: ".len()..].to_vec();
    let mut options = MergeOptions {
        local_ref: local_ref.clone(),
        remote_ref: remote_ref.clone(),
        commit_msg,
        verbosity: effective_verbosity,
        strategy,
        has_worktree: false,
    };
    let mut out = Vec::new();
    let outcome = notes_merge(notes, &mut tree, &mut options, &mut out)?;
    context.write(&out)?;
    if !outcome.conflicted {
        update_notes_ref(notes, &local_ref, &outcome.result_oid, &logmsg)?;
        return Ok(0);
    }
    update_notes_ref(notes, NOTES_MERGE_PARTIAL, &outcome.result_oid, &logmsg)?;
    if let Some(path) = find_merge_in_progress(notes, &local_ref)? {
        let mut text = b"a notes merge into ".to_vec();
        text.extend_from_slice(&local_ref);
        text.extend_from_slice(b" is already in-progress at ");
        text.extend_from_slice(&path);
        return Err(Error::fatal(text));
    }
    set_merge_ref(notes, &local_ref)?;
    let path = merge_worktree_display(notes);
    let mut text = b"Automatic notes merge failed. Fix conflicts in ".to_vec();
    text.extend_from_slice(path.as_os_str().as_bytes());
    text.extend_from_slice(
        b" and commit the result with 'git notes merge --commit', or abort the merge with 'git notes merge --abort'.\n",
    );
    io::stderr().lock().write_all(&text).map_err(|error| write_error(&error))?;
    Ok(1)
}

fn configured_strategy(notes: &Notes<'_>, local_ref: &[u8]) -> Result<NotesMergeStrategy> {
    let short = local_ref.strip_prefix(b"refs/notes/").unwrap_or(local_ref);
    let mut lookup = b"notes.".to_vec();
    lookup.extend_from_slice(short);
    lookup.extend_from_slice(b".mergestrategy");
    let mut display = b"notes.".to_vec();
    display.extend_from_slice(short);
    display.extend_from_slice(b".mergeStrategy");
    let config: &Config = &notes.repository().config;
    let found = config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key.as_slice() == lookup.as_slice())
        .map(|entry| (entry, display.clone()))
        .or_else(|| {
            config
                .entries()
                .iter()
                .rev()
                .find(|entry| entry.key.as_slice() == b"notes.mergestrategy")
                .map(|entry| (entry, b"notes.mergeStrategy".to_vec()))
        });
    let Some((entry, display_key)) = found else {
        return Ok(NotesMergeStrategy::Manual);
    };
    let value = entry.string()?.to_vec();
    match NotesMergeStrategy::parse(&value) {
        Some(strategy) => Ok(strategy),
        None => Err(strategy_config_error(entry, &display_key, &value)),
    }
}

fn strategy_config_error(entry: &Entry, display_key: &[u8], value: &[u8]) -> Error {
    let mut text = b"unknown notes merge strategy ".to_vec();
    text.extend_from_slice(value);
    text.extend_from_slice(b"\nfatal: ");
    match &entry.origin {
        Origin::CommandLine => {
            text.extend_from_slice(b"unable to parse '");
            text.extend_from_slice(display_key);
            text.extend_from_slice(b"' from command-line config");
        }
        Origin::File { path, line } => {
            text.extend_from_slice(b"bad config variable '");
            text.extend_from_slice(display_key);
            text.extend_from_slice(b"' in file '");
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(format!("' at line {line}").as_bytes());
        }
        Origin::Stdin { line } => {
            text.extend_from_slice(b"bad config variable '");
            text.extend_from_slice(display_key);
            text.extend_from_slice(format!("' in standard input at line {line}").as_bytes());
        }
        Origin::Blob { name, line } => {
            text.extend_from_slice(b"bad config variable '");
            text.extend_from_slice(display_key);
            text.extend_from_slice(b"' in blob '");
            text.extend_from_slice(name);
            text.extend_from_slice(format!("' at line {line}").as_bytes());
        }
    }
    Error::Failed { message: text, status: 128 }
}
