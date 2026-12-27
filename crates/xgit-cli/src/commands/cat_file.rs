//! `git cat-file`: the type, size or content of objects, one by name or many from standard
//! input. Ported from upstream Git `builtin/cat-file.c`.

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::convert::{CheckoutMetadata, Converter};
use xgit_core::ctype;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::fetch_pack;
use xgit_core::mailmap::Mailmap;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Named, ObjectNames, Options};
use xgit_core::odb::{Info, Object, Odb, Order, ReadError, ReadResult, Storage};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::tree::{self, Mode};
use xgit_core::userdiff::{Textconv, UserDiff};
use xgit_core::{Error, Result, config, quote};

use crate::context::{Context, write_error};
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Heading,
    Query(Query),
    AllowUnknownType,
    UseMailmap,
    Batch(Input),
    InputNul,
    BothNul,
    AllObjects,
    Buffer,
    FollowSymlinks,
    Unordered,
    Path,
    Filter,
}

/// What to do with one object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Query {
    Exists,
    Pretty,
    Type,
    Size,
    Convert(Conversion),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Conversion {
    Textconv,
    Filters,
}

/// What standard input holds in batch mode, and what to print for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    /// Object names, answered with a line and the content.
    Contents,
    /// Object names, answered with a line.
    Info,
    Commands,
}

const fn query(query: Query, short: &'static str, help: &'static str) -> Opt<Id> {
    Opt::new(Id::Query(query), short, "", help).mode()
}

const fn conversion(conversion: Conversion, long: &'static str, help: &'static str) -> Opt<Id> {
    Opt::new(Id::Query(Query::Convert(conversion)), "", long, help).mode()
}

const fn batch(input: Input, long: &'static str, help: &'static str) -> Opt<Id> {
    Opt::new(Id::Batch(input), "", long, help).may_take("format").no_negation()
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git cat-file <type> <object>",
        "git cat-file (-e | -p | -t | -s) <object>",
        "git cat-file (--textconv | --filters)\n\
         \x20            [<rev>:<path|tree-ish> | --path=<path|tree-ish> <rev>]",
        "git cat-file (--batch | --batch-check | --batch-command) [--batch-all-objects]\n\
         \x20            [--buffer] [--follow-symlinks] [--unordered]\n\
         \x20            [--textconv | --filters] [-Z]",
    ],
    options: &[
        Opt::group(Id::Heading, "Check object existence or emit object contents"),
        query(Query::Exists, "e", "check if <object> exists"),
        query(Query::Pretty, "p", "pretty-print <object> content"),
        Opt::group(Id::Heading, "Emit [broken] object attributes"),
        query(Query::Type, "t", "show object type (one of 'blob', 'tree', 'commit', 'tag', ...)"),
        query(Query::Size, "s", "show object size"),
        Opt::new(Id::AllowUnknownType, "", "allow-unknown-type", "historical option -- no-op").hidden(),
        Opt::new(Id::UseMailmap, "", "use-mailmap", "use mail map file"),
        Opt::new(Id::UseMailmap, "", "mailmap", "alias of --use-mailmap"),
        Opt::group(Id::Heading, "Batch objects requested on stdin (or --batch-all-objects)"),
        batch(Input::Contents, "batch", "show full <object> or <rev> contents"),
        batch(Input::Info, "batch-check", "like --batch, but don't emit <contents>"),
        Opt::new(Id::InputNul, "z", "", "stdin is NUL-terminated").hidden(),
        Opt::new(Id::BothNul, "Z", "", "stdin and stdout is NUL-terminated"),
        batch(Input::Commands, "batch-command", "read commands from stdin"),
        Opt::new(
            Id::AllObjects,
            "",
            "batch-all-objects",
            "with --batch[-check]: ignores stdin, batches all known objects",
        )
        .mode(),
        Opt::group(Id::Heading, "Change or optimize batch output"),
        Opt::new(Id::Buffer, "", "buffer", "buffer --batch output"),
        Opt::new(Id::FollowSymlinks, "", "follow-symlinks", "follow in-tree symlinks"),
        Opt::new(Id::Unordered, "", "unordered", "do not order objects before emitting them"),
        Opt::group(
            Id::Heading,
            "Emit object (blob or tree) with conversion or filter (stand-alone, or with batch)",
        ),
        conversion(Conversion::Textconv, "textconv", "run textconv on object's content"),
        conversion(Conversion::Filters, "filters", "run filters on object's content"),
        Opt::new(Id::Path, "", "path", "use a <path> for (--textconv | --filters); Not with 'batch'")
            .takes("blob|tree"),
        Opt::new(Id::Filter, "", "filter", "object filtering").takes("args"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let flags = Flags::read(&parsed.events)?;
    let request = flags.request(&parsed.arguments)?;

    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let mut odb = Odb::open(&repository, environment, directory, &refs)?;
    if flags.all_objects {
        odb = odb.without_replacements();
    }
    let mut names = ObjectNames::new(&repository, environment, directory, &refs, &odb);
    if matches!(request, Request::Batch(_)) {
        names = names.without_id_warnings();
    }
    let mut session = Session {
        repository: &repository,
        environment,
        directory,
        odb: &odb,
        names,
        mailmap: None,
        conversion: None,
        out: &mut **out,
    };
    let result = session.answer(&request, flags.use_mailmap);
    session.print_notices();
    result
}

fn misuse(text: impl Into<Vec<u8>>) -> Error {
    match SYNTAX.misuse(None) {
        Error::Usage { text: usage, requested } => {
            Error::Usage { text: message([&"fatal: " as _, &text.into() as _, &"\n\n" as _, &usage as _]), requested }
        }
        other => other,
    }
}

fn usage_line(text: &str) -> Error {
    Error::Usage { text: format!("usage: {text}\n").into_bytes(), requested: false }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    NoBlobs,
    BlobsBelow(u64),
    Only(ObjectKind),
    Unsupported(&'static str),
}

impl Filter {
    fn parse(spec: &[u8]) -> Result<Self> {
        let invalid = || Error::Fatal(message([&"invalid filter-spec '" as _, &spec as _, &"'" as _]));
        let size = |text: &[u8]| config::parse_integer(text).and_then(|value| u64::try_from(value).ok());
        if spec == b"auto" {
            Err(Error::fatal("'auto' filter not supported by this command"))
        } else if spec == b"blob:none" {
            Ok(Self::NoBlobs)
        } else if let Some(limit) = spec.strip_prefix(b"blob:limit=") {
            size(limit).map(Self::BlobsBelow).ok_or_else(invalid)
        } else if let Some(depth) = spec.strip_prefix(b"tree:") {
            size(depth).map(|_| Self::Unsupported("tree")).ok_or_else(|| Error::fatal("expected 'tree:<depth>'"))
        } else if spec.starts_with(b"sparse:oid=") {
            Ok(Self::Unsupported("sparse:oid"))
        } else if spec.starts_with(b"sparse:path=") {
            Err(Error::fatal("sparse:path filters support has been dropped"))
        } else if let Some(name) = spec.strip_prefix(b"object:type=") {
            let unknown = "' for 'object:type=<type>' is not a valid object type";
            ObjectKind::from_name(name)
                .map(Self::Only)
                .ok_or_else(|| Error::Fatal(message([&"'" as _, &name as _, &unknown as _])))
        } else if spec.starts_with(b"combine:") {
            Ok(Self::Unsupported("combine"))
        } else {
            Err(invalid())
        }
    }

    fn excludes(self, info: Info) -> bool {
        match self {
            Self::NoBlobs => info.kind == ObjectKind::Blob,
            Self::BlobsBelow(limit) => info.kind == ObjectKind::Blob && info.size >= limit,
            Self::Only(kind) => info.kind != kind,
            Self::Unsupported(_) => false,
        }
    }
}

/// The command line as given.
#[derive(Default)]
struct Flags {
    query: Option<Query>,
    all_objects: bool,
    use_mailmap: bool,
    batch: Option<(Input, Option<Vec<u8>>)>,
    input_nul: bool,
    both_nul: bool,
    buffer: Option<bool>,
    follow_symlinks: bool,
    unordered: bool,
    path: Option<Vec<u8>>,
    filter: Option<Filter>,
}

impl Flags {
    fn read(events: &[Event<Id>]) -> Result<Self> {
        let mut flags = Self::default();
        for event in events {
            let on = !event.negated;
            let value = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            match event.id {
                Id::Heading | Id::AllowUnknownType => {}
                Id::Query(query) => flags.query = Some(query),
                Id::AllObjects => flags.all_objects = true,
                Id::UseMailmap => flags.use_mailmap = on,
                Id::Batch(_) if flags.batch.is_some() => {
                    let text = b"error: only one batch option may be specified\n".to_vec();
                    return Err(Error::Usage { text, requested: false });
                }
                Id::Batch(input) => flags.batch = Some((input, value)),
                Id::InputNul => flags.input_nul = on,
                Id::BothNul => flags.both_nul = on,
                Id::Buffer => flags.buffer = Some(on),
                Id::FollowSymlinks => flags.follow_symlinks = on,
                Id::Unordered => flags.unordered = on,
                Id::Path => flags.path = value,
                Id::Filter => {
                    let filter = value.as_deref().map(Filter::parse).transpose()?;
                    let is_second = flags.filter.is_some() && filter.is_some();
                    flags.filter = if is_second { Some(Filter::Unsupported("combine")) } else { filter };
                }
            }
        }
        Ok(flags)
    }

    fn request(&self, arguments: &[OsString]) -> Result<Request> {
        match self.filter {
            Some(Filter::Unsupported(name)) => {
                return Err(usage_line(&format!("objects filter not supported: '{name}'")));
            }
            Some(_) if self.batch.is_none() => {
                return Err(usage_line("objects filter only supported in batch mode"));
            }
            _ => {}
        }
        let conversion = match self.query {
            Some(Query::Convert(conversion)) => Some(conversion),
            _ => None,
        };
        if self.path.is_some() && conversion.is_none() {
            return Err(misuse("'--path=<path|tree-ish>' needs '--filters' or '--textconv'"));
        }
        if let Some((input, format)) = &self.batch {
            if conversion.is_none() {
                if let Some(query) = self.query {
                    return Err(misuse(format!("'{}' is incompatible with batch mode", query.option())));
                }
                if !arguments.is_empty() {
                    return Err(misuse("batch modes take no arguments"));
                }
            }
            return Ok(Request::Batch(Batch {
                input: *input,
                format: Format::parse(format.as_deref().unwrap_or(DEFAULT_FORMAT))?,
                conversion,
                all_objects: self.all_objects,
                order: if self.unordered { Order::ByStorage } else { Order::ById },
                filter: self.filter,
                follow_symlinks: self.follow_symlinks,
                buffered: self.buffer.unwrap_or(self.all_objects),
                input_end: if self.input_nul || self.both_nul { 0 } else { b'\n' },
                output_end: if self.both_nul { 0 } else { b'\n' },
            }));
        }
        let batch_only = [
            (self.follow_symlinks, "--follow-symlinks"),
            (self.buffer.is_some(), "--buffer"),
            (self.all_objects, "--batch-all-objects"),
            (self.input_nul, "-z"),
            (self.both_nul, "-Z"),
        ];
        if let Some((_, option)) = batch_only.iter().find(|(given, _)| *given) {
            return Err(misuse(format!("'{option}' requires a batch mode")));
        }
        let bytes = |argument: &OsString| argument.as_bytes().to_vec();
        match (self.query, arguments) {
            (Some(query), [name]) => Ok(Request::One { query, name: bytes(name), path: self.path.clone() }),
            (Some(query), []) => {
                let what = if conversion.is_some() { "<rev>" } else { "<object>" };
                Err(misuse(format!("{what} required with '{}'", query.option())))
            }
            (Some(_), _) => Err(misuse("too many arguments")),
            (None, []) => Err(SYNTAX.misuse(None)),
            (None, [kind, name]) => Ok(Request::Typed { kind: bytes(kind), name: bytes(name) }),
            (None, _) => {
                let count = arguments.len();
                Err(misuse(format!("only two arguments allowed in <type> <object> mode, not {count}")))
            }
        }
    }
}

impl Query {
    fn option(self) -> &'static str {
        match self {
            Self::Exists => "-e",
            Self::Pretty => "-p",
            Self::Type => "-t",
            Self::Size => "-s",
            Self::Convert(Conversion::Textconv) => "--textconv",
            Self::Convert(Conversion::Filters) => "--filters",
        }
    }
}

enum Request {
    One { query: Query, name: Vec<u8>, path: Option<Vec<u8>> },
    Typed { kind: Vec<u8>, name: Vec<u8> },
    Batch(Batch),
}

struct Batch {
    input: Input,
    format: Format,
    conversion: Option<Conversion>,
    all_objects: bool,
    order: Order,
    filter: Option<Filter>,
    follow_symlinks: bool,
    buffered: bool,
    input_end: u8,
    output_end: u8,
}

const DEFAULT_FORMAT: &[u8] = b"%(objectname) %(objecttype) %(objectsize)";
const MAX_REMOTE_OBJECTS: usize = 10_000;
const MAX_REMOTE_URL: usize = 8 * 1024;

/// Splits a command line the way upstream `split_cmdline` does.
fn split_cmdline(line: &[u8]) -> std::result::Result<Vec<Vec<u8>>, &'static str> {
    let mut buffer = line.to_vec();
    buffer.push(0);
    let mut words = vec![Vec::new()];
    let mut quoted: Option<u8> = None;
    let mut src = 0usize;
    while buffer[src] != 0 {
        let c = buffer[src];
        if quoted.is_none() && ctype::is_space(c) {
            words.push(Vec::new());
            src += 1;
            while buffer[src] != 0 && ctype::is_space(buffer[src]) {
                src += 1;
            }
        } else if quoted.is_none() && (c == b'\'' || c == b'"') {
            quoted = Some(c);
            src += 1;
        } else if Some(c) == quoted {
            quoted = None;
            src += 1;
        } else {
            let mut byte = c;
            if byte == b'\\' && quoted != Some(b'\'') {
                src += 1;
                byte = buffer[src];
                if byte == 0 {
                    return Err("cmdline ends with \\");
                }
            }
            if let Some(word) = words.last_mut() {
                word.push(byte);
            }
            src += 1;
        }
    }
    if quoted.is_some() {
        return Err("unclosed quote");
    }
    Ok(words)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Atom {
    Name,
    Type,
    Size,
    DiskSize,
    Rest,
    DeltaBase,
    Mode,
}

enum Piece {
    Text(Vec<u8>),
    Atom(Atom),
}

struct Format(Vec<Piece>);

impl Format {
    fn parse(mut format: &[u8]) -> Result<Self> {
        let mut pieces = Vec::new();
        while let Some(percent) = format.iter().position(|&byte| byte == b'%') {
            pieces.push(Piece::Text(format[..percent].to_vec()));
            format = &format[percent + 1..];
            if let Some(rest) = format.strip_prefix(b"%") {
                format = rest;
                pieces.push(Piece::Text(b"%".to_vec()));
            } else if let Some(inner) = format.strip_prefix(b"(") {
                let Some(end) = inner.iter().position(|&byte| byte == b')') else {
                    let reason = "' does not end in ')'";
                    return Err(Error::Fatal(message([
                        &"bad cat-file format: element '" as _,
                        &format as _,
                        &reason as _,
                    ])));
                };
                let atom = match &inner[..end] {
                    b"objectname" => Atom::Name,
                    b"objecttype" => Atom::Type,
                    b"objectsize" => Atom::Size,
                    b"objectsize:disk" => Atom::DiskSize,
                    b"rest" => Atom::Rest,
                    b"deltabase" => Atom::DeltaBase,
                    b"objectmode" => Atom::Mode,
                    name => {
                        return Err(Error::Fatal(message([
                            &"bad cat-file format: %(" as _,
                            &name as _,
                            &")" as _,
                        ])));
                    }
                };
                pieces.push(Piece::Atom(atom));
                format = &inner[end + 1..];
            } else {
                pieces.push(Piece::Text(b"%".to_vec()));
            }
        }
        pieces.push(Piece::Text(format.to_vec()));
        Ok(Self(pieces))
    }

    fn uses(&self, wanted: &[Atom]) -> bool {
        self.0.iter().any(|piece| matches!(piece, Piece::Atom(atom) if wanted.contains(atom)))
    }

    fn expand(&self, row: &Row<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(text) => out.extend_from_slice(text),
                Piece::Atom(atom) => {
                    if let Some(remote) = row.remote {
                        match atom {
                            Atom::Name => out.extend(row.oid.to_string().bytes()),
                            Atom::Type if remote.allowed_kind => {
                                if let Some(kind) = remote.kind {
                                    out.extend(kind.name().bytes());
                                }
                            }
                            Atom::Size if remote.allowed_size => {
                                out.extend(remote.size.to_string().bytes());
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match atom {
                        Atom::Rest => out.extend_from_slice(row.rest.unwrap_or_default()),
                        Atom::Type => out.extend(row.info.iter().flat_map(|info| info.kind.name().bytes())),
                        Atom::Name => out.extend(row.oid.to_string().bytes()),
                        Atom::Size => out.extend(row.info.map_or(0, |info| info.size).to_string().bytes()),
                        Atom::DiskSize => {
                            out.extend(row.storage.map_or(0, |storage| storage.size).to_string().bytes());
                        }
                        Atom::DeltaBase => {
                            let base = row.storage.and_then(|storage| storage.delta_base);
                            out.extend(base.unwrap_or_else(|| Oid::null(row.oid.kind())).to_string().bytes());
                        }
                        Atom::Mode => out.extend(row.mode.iter().flat_map(|mode| mode.to_string().into_bytes())),
                    }
                }
            }
        }
        out
    }
}

/// What is known about one object of a batch.
struct Row<'a> {
    oid: Oid,
    mode: Option<Mode>,
    rest: Option<&'a [u8]>,
    info: Option<Info>,
    storage: Option<Storage>,
    remote: Option<RemoteRow>,
}

#[derive(Clone, Copy)]
struct RemoteRow {
    allowed_size: bool,
    allowed_kind: bool,
    size: u64,
    kind: Option<ObjectKind>,
}

/// One line of `--batch-command`.
enum Command {
    Contents(Vec<u8>),
    Info(Vec<u8>),
    Mailmap(Vec<u8>),
    RemoteObjectInfo(Vec<u8>),
    Flush,
}

impl Command {
    fn parse(line: &[u8]) -> Result<Self> {
        let quoted = |lead: &str| Error::Fatal(message([&lead as _, &line as _, &"'" as _]));
        match line.first() {
            None => return Err(Error::fatal("empty command in input")),
            Some(b' ' | b'\t'..=b'\r') => return Err(quoted("whitespace before command: '")),
            Some(_) => {}
        }
        let known = ["contents", "flush", "info", "mailmap", "remote-object-info"];
        let found = known.iter().find_map(|name| Some((*name, line.strip_prefix(name.as_bytes())?)));
        let (name, tail) = found.ok_or_else(|| quoted("unknown command: '"))?;
        if name == "flush" {
            return if tail.is_empty() { Ok(Self::Flush) } else { Err(Error::fatal("flush takes no arguments")) };
        }
        let argument =
            tail.strip_prefix(b" ").ok_or_else(|| Error::fatal(format!("{name} requires arguments")))?.to_vec();
        match name {
            "contents" => Ok(Self::Contents(argument)),
            "info" => Ok(Self::Info(argument)),
            "mailmap" => Ok(Self::Mailmap(argument)),
            _ => Ok(Self::RemoteObjectInfo(argument)),
        }
    }
}

struct Session<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    odb: &'a Odb,
    names: ObjectNames<'a>,
    /// Set while identities are rewritten.
    mailmap: Option<Mailmap>,
    /// Loaded when an object is converted for `--filters` or `--textconv`.
    conversion: Option<ConversionContext>,
    out: &'a mut dyn Write,
}

struct ConversionContext {
    converter: Converter,
    attributes: Attributes,
    userdiff: UserDiff,
}

impl Session<'_> {
    fn answer(&mut self, request: &Request, use_mailmap: bool) -> Result<u8> {
        if use_mailmap {
            self.load_mailmap()?;
        }
        match request {
            Request::One { query, name, path } => self.one(*query, name, path.as_deref())?,
            Request::Typed { kind, name } => self.typed(kind, name)?,
            Request::Batch(batch) => self.batch(batch)?,
        }
        Ok(0)
    }

    fn load_mailmap(&mut self) -> Result<()> {
        let map = Mailmap::load(self.repository, self.environment, self.directory, self.odb, &self.names)?;
        self.mailmap = Some(map);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(|e| write_error(&e))
    }

    fn flush(&mut self) -> Result<()> {
        self.out.flush().map_err(|e| write_error(&e))
    }

    /// Standard error is the last resort for a message, so a failure to write it has no
    /// other place to go.
    fn print_notices(&self) {
        let _ = self.odb.notices().write_to(&mut io::stderr().lock());
    }

    /// Upstream says why an object is damaged and then answers as for a missing one. The
    /// reason is already in the notices.
    fn usable<T>(&self, read: ReadResult<Option<T>>) -> Result<Option<T>> {
        match read {
            Err(ReadError::Failed(error)) => Err(error),
            Err(ReadError::Corrupt(_)) => Ok(None),
            Ok(found) => Ok(found),
        }
    }

    fn info(&self, oid: &Oid) -> Result<Option<Info>> {
        self.usable(self.odb.info(oid))
    }

    fn object(&self, oid: &Oid) -> Result<Option<Object>> {
        self.usable(self.odb.read(oid))
    }

    /// The object's content, with identities rewritten when a mailmap is in use.
    fn content(&self, object: Object) -> Vec<u8> {
        match &self.mailmap {
            Some(map) if object.kind != ObjectKind::Blob => {
                map.rewrite_headers(&object.data, &[b"author ", b"committer ", b"tagger "])
            }
            _ => object.data,
        }
    }

    /// The type of an object and the size that its content will have.
    fn printed_info(&self, oid: &Oid) -> Result<Option<Info>> {
        let Some(info) = self.info(oid)? else { return Ok(None) };
        if self.mailmap.is_none() || !matches!(info.kind, ObjectKind::Commit | ObjectKind::Tag) {
            return Ok(Some(info));
        }
        let object = self.object(oid)?.ok_or_else(|| Error::fatal(format!("unable to read {oid}")))?;
        Ok(Some(Info { size: self.content(object).len() as u64, ..info }))
    }

    fn sparse_index_path(&self, name: &[u8]) -> Result<Option<xgit_core::index::SparseIndexPath>> {
        let resolved = xgit_core::index::resolve_sparse_index_path(
            self.repository,
            self.environment,
            self.odb,
            self.directory,
            None,
            name,
        )?;
        Ok(match resolved {
            xgit_core::index::SparseIndexPath::NotApplicable => None,
            other => Some(other),
        })
    }

    fn resolve_one(&self, name: &[u8], require_path: bool) -> Result<Named> {
        match self.sparse_index_path(name)? {
            Some(xgit_core::index::SparseIndexPath::Found { oid, mode, path }) => {
                return Ok(Named { oid, mode: Some(mode), path: Some(path) });
            }
            Some(xgit_core::index::SparseIndexPath::Missing(missing)) => {
                return match missing.error() {
                    Some(error) => Err(error),
                    None => Err(not_a_name(name)),
                };
            }
            Some(xgit_core::index::SparseIndexPath::NotApplicable) | None => {}
        }
        match self.names.resolve(name, &Options { explain: true, require_path, any_hash: true, ..Options::default() })? {
            Answer::Found(named) => Ok(named),
            _ => Err(not_a_name(name)),
        }
    }

    fn one(&mut self, query: Query, name: &[u8], path: Option<&[u8]>) -> Result<()> {
        let is_conversion = matches!(query, Query::Convert(_));
        let named = self.resolve_one(name, is_conversion && path.is_none())?;
        let no_info = || Error::fatal("git cat-file: could not get object info");
        match query {
            Query::Exists => {
                let exists = self.usable(self.odb.exists(&named.oid).map(Some))?;
                if exists == Some(true) { Ok(()) } else { Err(Error::Status(1)) }
            }
            Query::Type => {
                let info = self.info(&named.oid)?.ok_or_else(no_info)?;
                self.write(format!("{}\n", info.kind.name()).as_bytes())
            }
            Query::Size => {
                let info = self.printed_info(&named.oid)?.ok_or_else(no_info)?;
                self.write(format!("{}\n", info.size).as_bytes())
            }
            Query::Convert(Conversion::Filters) => self.filtered(&named, path),
            Query::Convert(Conversion::Textconv) => {
                let conversion_path = path.or(named.path.as_deref()).unwrap_or_default();
                let is_regular_file = named.mode.is_none_or(is_regular);
                if is_regular_file && !conversion_path.is_empty() && self.has_textconv(conversion_path)? {
                    let Some(object) = self.object(&named.oid)? else {
                        let text = message([&"cannot read data blob for " as _, &conversion_path as _]);
                        return Err(Error::fatal(text));
                    };
                    if let Some(content) = self.textconv(conversion_path, named.oid, &object.data)? {
                        return self.write(&content);
                    }
                }
                self.pretty(&named.oid, name)
            }
            Query::Pretty => self.pretty(&named.oid, name),
        }
    }

    fn pretty(&mut self, oid: &Oid, name: &[u8]) -> Result<()> {
        if self.info(oid)?.is_none() {
            return Err(not_a_name(name));
        }
        let unreadable = || Error::Fatal(message([&"Cannot read object " as _, &name as _]));
        let object = self.object(oid)?.ok_or_else(unreadable)?;
        if object.kind != ObjectKind::Tree {
            let content = self.content(object);
            return self.write(&content);
        }
        let quote_path = self.repository.config.flag("core.quotepath")?.unwrap_or(true);
        for entry in tree::entries(&object.data, oid.kind()) {
            let entry = entry?;
            let mut line = format!("{} {} {}\t", entry.mode, entry.mode.object_kind().name(), entry.oid).into_bytes();
            quote::quote_c_style(entry.name, quote_path, &mut line);
            line.push(b'\n');
            self.write(&line)?;
        }
        Ok(())
    }

    fn conversion(&mut self) -> Result<&mut ConversionContext> {
        if let Some(context) = &mut self.conversion {
            return Ok(context);
        }
        let repository = self.repository;
        let environment = self.environment;
        let config = &repository.config;
        let converter = Converter::load(environment, config, Some(repository), self.odb.notices())?;
        let attributes = Attributes::load(environment, config, repository.work_tree.as_deref(), Some(repository.common_dir.as_path()))?;
        let userdiff = UserDiff::load(config)?;
        Ok(self.conversion.insert(ConversionContext { converter, attributes, userdiff }))
    }

    fn convert_worktree(&mut self, path: &[u8], oid: Oid, data: Vec<u8>) -> Result<Vec<u8>> {
        let (repository, odb) = (self.repository, self.odb);
        let sources = Sources { repository: Some(repository), odb: Some(odb), index: None };
        let metadata = CheckoutMetadata { blob: Some(oid), ..CheckoutMetadata::default() };
        self.conversion()?.converter.convert_to_worktree(sources, path, data, &metadata)
    }

    fn has_textconv(&mut self, path: &[u8]) -> Result<bool> {
        let (repository, odb) = (self.repository, self.odb);
        let sources = Sources { repository: Some(repository), odb: Some(odb), index: None };
        let context = self.conversion()?;
        context.userdiff.has_textconv(&context.attributes, sources, path)
    }

    fn textconv(&mut self, path: &[u8], oid: Oid, data: &[u8]) -> Result<Option<Vec<u8>>> {
        let (repository, odb) = (self.repository, self.odb);
        let environment = self.environment;
        let notices = odb.notices().clone();
        let sources = Sources { repository: Some(repository), odb: Some(odb), index: None };
        let context = self.conversion()?;
        let request = Textconv {
            attributes: &context.attributes,
            sources,
            environment,
            converter: &context.converter,
            notices: &notices,
        };
        context.userdiff.textconv(&request, path, oid, data)
    }

    /// Only a regular file is converted; anything else has the same content in a worktree.
    fn filtered(&mut self, named: &Named, path: Option<&[u8]>) -> Result<()> {
        let path = path.or(named.path.as_deref()).unwrap_or_default();
        let Some(object) = self.object(&named.oid)? else {
            let text = format!("cannot read object {} '", named.oid);
            return Err(Error::Failed { message: message([&text as _, &path as _, &"'" as _]), status: 255 });
        };
        if object.kind != ObjectKind::Blob || named.mode.is_some_and(|mode| !is_regular(mode)) {
            return self.write(&object.data);
        }
        let content = self.convert_worktree(path, named.oid, object.data)?;
        self.write(&content)
    }

    fn typed(&mut self, kind: &[u8], name: &[u8]) -> Result<()> {
        let named = self.resolve_one(name, false)?;
        let invalid = || Error::Fatal(message([&"invalid object type \"" as _, &kind as _, &"\"" as _]));
        let wanted = ObjectKind::from_name(kind).ok_or_else(invalid)?;
        let bad = || Error::Fatal(message([&"git cat-file " as _, &name as _, &": bad file" as _]));
        let (_, object) = self.usable(self.odb.read_peeled(&named.oid, wanted))?.ok_or_else(bad)?;
        let content = self.content(object);
        self.write(&content)
    }

    fn batch(&mut self, batch: &Batch) -> Result<()> {
        if batch.all_objects {
            return self.batch_all(batch);
        }
        let mut input = io::stdin().lock();
        if batch.input == Input::Commands {
            return self.batch_commands(batch, &mut input);
        }
        let splits = batch.conversion.is_some() || batch.format.uses(&[Atom::Rest]);
        let is_blank = |byte: &u8| matches!(byte, b' ' | b'\t');
        while let Some(line) = read_record(&mut input, batch.input_end)? {
            let blank = line.iter().position(is_blank).filter(|_| splits);
            let (name, rest) = blank.map_or((&line[..], None), |at| {
                let tail = &line[at..];
                let start = tail.iter().position(|byte| !is_blank(byte)).unwrap_or(tail.len());
                (&line[..at], Some(&tail[start..]))
            });
            self.batch_name(batch, name, rest, batch.input == Input::Contents)?;
        }
        Ok(())
    }

    fn batch_all(&mut self, batch: &Batch) -> Result<()> {
        if self.odb.has_promisor_remote() {
            let text = "This repository uses promisor remotes. Some objects may not be loaded.";
            self.odb.notices().warning(text);
        }
        for oid in self.odb.objects(batch.order)? {
            let row = Row { oid, mode: None, rest: None, info: None, storage: None, remote: None };
            self.batch_object(batch, None, row, batch.input == Input::Contents)?;
        }
        Ok(())
    }

    fn batch_commands(&mut self, batch: &Batch, input: &mut dyn BufRead) -> Result<()> {
        let mut queue = Vec::new();
        while let Some(line) = read_record(input, batch.input_end)? {
            match Command::parse(&line)? {
                Command::Flush if !batch.buffered => return Err(Error::fatal("flush is only for --buffer mode")),
                Command::Flush => self.run_queue(batch, &mut queue)?,
                command if batch.buffered => queue.push(command),
                command => self.run_command(batch, &command)?,
            }
        }
        if !queue.is_empty() && !self.environment.flag("GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT", false)? {
            self.run_queue(batch, &mut queue)?;
        }
        Ok(())
    }

    fn run_queue(&mut self, batch: &Batch, queue: &mut Vec<Command>) -> Result<()> {
        for command in queue.drain(..) {
            self.run_command(batch, &command)?;
        }
        self.flush()
    }

    fn run_command(&mut self, batch: &Batch, command: &Command) -> Result<()> {
        match command {
            Command::Contents(name) => self.batch_name(batch, name, None, true),
            Command::Info(name) => self.batch_name(batch, name, None, false),
            Command::Mailmap(value) => {
                let invalid = || Error::Fatal(message([&"mailmap: invalid boolean '" as _, value as _, &"'" as _]));
                if config::parse_bool(value).ok_or_else(invalid)? {
                    return self.load_mailmap();
                }
                self.mailmap = None;
                Ok(())
            }
            Command::RemoteObjectInfo(line) => self.remote_object_info(batch, line),
            Command::Flush => Ok(()),
        }
    }

    fn remote_object_info(&mut self, batch: &Batch, line: &[u8]) -> Result<()> {
        let max_hex = HashKind::Sha256.hex_len();
        if line.len() >= MAX_REMOTE_URL + MAX_REMOTE_OBJECTS * (max_hex + 1) {
            return Err(Error::fatal("remote-object-info command too long"));
        }
        let args = split_cmdline(line).map_err(|reason| {
            Error::Fatal(message([
                &"remote-object-info: failed to parse command line: " as _,
                &reason.as_bytes() as _,
            ]))
        })?;
        if args.len().saturating_sub(1) > MAX_REMOTE_OBJECTS {
            return Err(Error::fatal(format!(
                "remote-object-info supports at most {MAX_REMOTE_OBJECTS} objects"
            )));
        }
        let remote = args.first().map_or(&[][..], Vec::as_slice);
        let hash = self.repository.format.hash;
        let hex_len = hash.hex_len();
        let mut oids = Vec::new();
        for argument in args.iter().skip(1) {
            let Some(oid) = Oid::from_hex(hash, argument) else {
                if argument.len() < hex_len
                    && argument.len() >= 4
                    && argument.iter().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(Error::fatal(format!(
                        "remote-object-info does not support short oids, {hex_len} characters required"
                    )));
                }
                return Err(Error::Fatal(message([
                    &"not a valid object name '" as _,
                    argument as _,
                    &"'" as _,
                ])));
            };
            oids.push(oid);
        }
        if oids.is_empty() {
            return Err(Error::fatal("remote-object-info requires objects"));
        }
        let wants_size = batch.format.uses(&[Atom::Size]);
        let wants_type = batch.format.uses(&[Atom::Type]);
        let results = fetch_pack::fetch_object_info(
            self.environment,
            &self.repository.config,
            self.repository,
            remote,
            &oids,
            wants_size,
            wants_type,
        )?;
        let allowed_size = results.sizes.is_some();
        let allowed_kind = results.types.is_some();
        for (index, oid) in oids.iter().enumerate() {
            if results.unrecognized[index] {
                let hex = oid.to_string();
                self.status(batch, hex.as_bytes(), "missing")?;
                continue;
            }
            let remote = RemoteRow {
                allowed_size,
                allowed_kind,
                size: results.sizes.as_ref().map_or(0, |sizes| sizes[index]),
                kind: results.types.as_ref().map(|types| types[index]),
            };
            let row = Row { oid: *oid, mode: None, rest: None, info: None, storage: None, remote: Some(remote) };
            self.print_notices();
            let mut output = batch.format.expand(&row);
            output.push(batch.output_end);
            self.write(&output)?;
            if !batch.buffered {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn batch_name(&mut self, batch: &Batch, name: &[u8], rest: Option<&[u8]>, contents: bool) -> Result<()> {
        let options = Options { follow_symlinks: batch.follow_symlinks, any_hash: true, ..Options::default() };
        let answer = match self.sparse_index_path(name)? {
            Some(xgit_core::index::SparseIndexPath::Found { oid, mode, path }) => {
                Answer::Found(Named { oid, mode: Some(mode), path: Some(path) })
            }
            Some(xgit_core::index::SparseIndexPath::Missing(_)) => Answer::Missing,
            Some(xgit_core::index::SparseIndexPath::NotApplicable) | None => self.names.resolve(name, &options)?,
        };
        match answer {
            Answer::Found(named) => {
                let row = Row { oid: named.oid, mode: named.mode, rest, info: None, storage: None, remote: None };
                self.batch_object(batch, Some(name), row, contents)
            }
            Answer::Missing => self.status(batch, name, "missing"),
            Answer::Ambiguous => self.status(batch, name, "ambiguous"),
            Answer::Outside(path) => self.symlink_status(batch, "symlink", &path),
            Answer::Dangling => self.symlink_status(batch, "dangling", name),
            Answer::Loop => self.symlink_status(batch, "loop", name),
            Answer::NotDirectory => self.symlink_status(batch, "notdir", name),
        }
    }

    fn status(&mut self, batch: &Batch, name: &[u8], status: &str) -> Result<()> {
        self.print_notices();
        self.write(&message([&name as _, &" " as _, &status as _, &&[batch.output_end][..] as _]))?;
        self.flush()
    }

    fn symlink_status(&mut self, batch: &Batch, status: &str, path: &[u8]) -> Result<()> {
        self.print_notices();
        let end = &[batch.output_end][..];
        self.write(&message([&format!("{status} {}", path.len()) as _, &end as _, &path as _, &end as _]))?;
        self.flush()
    }

    fn batch_object(&mut self, batch: &Batch, name: Option<&[u8]>, mut row: Row<'_>, contents: bool) -> Result<()> {
        let hex = row.oid.to_string();
        let name = name.unwrap_or(hex.as_bytes());
        let wants_storage = batch.format.uses(&[Atom::DiskSize, Atom::DeltaBase]);
        let wants_info = contents || batch.filter.is_some() || batch.format.uses(&[Atom::Type, Atom::Size]);
        if wants_info || wants_storage || !batch.all_objects {
            let wants_info = wants_info || self.mailmap.is_some();
            let mut found = true;
            if wants_storage || !wants_info {
                row.storage = self.usable(self.odb.storage(&row.oid))?;
                found = row.storage.is_some();
            }
            if found && wants_info {
                row.info = self.info(&row.oid)?;
                found = row.info.is_some();
            }
            if !found && row.mode == Some(Mode::GITLINK) {
                return self.status(batch, hex.as_bytes(), "submodule");
            }
            if !found {
                return self.status(batch, name, "missing");
            }
            if let (Some(filter), Some(info)) = (batch.filter, row.info)
                && filter.excludes(info)
            {
                return if batch.all_objects { Ok(()) } else { self.status(batch, name, "excluded") };
            }
            if wants_info {
                row.info = self.printed_info(&row.oid)?;
            }
        }
        self.print_notices();
        let mut line = batch.format.expand(&row);
        line.push(batch.output_end);
        self.write(&line)?;
        if contents {
            let is_blob = row.info.is_some_and(|info| info.kind == ObjectKind::Blob);
            if is_blob && batch.conversion.is_some() && row.rest.is_none() {
                return Err(Error::fatal(format!("missing path for '{hex}'")));
            }
            let lost = || {
                Error::fatal(if is_blob {
                    format!("unable to stream {hex} to stdout")
                } else {
                    format!("object {hex} disappeared")
                })
            };
            let content = match batch.conversion {
                Some(Conversion::Filters) if is_blob => {
                    let object = self.object(&row.oid)?.ok_or_else(lost)?;
                    self.convert_worktree(row.rest.unwrap_or_default(), row.oid, object.data)?
                }
                Some(Conversion::Textconv) if is_blob => {
                    let path = row.rest.unwrap_or_default();
                    let object = self.object(&row.oid)?.ok_or_else(lost)?;
                    if self.has_textconv(path)? {
                        match self.textconv(path, row.oid, &object.data)? {
                            Some(content) => content,
                            None => object.data,
                        }
                    } else {
                        self.content(object)
                    }
                }
                _ => {
                    let object = self.object(&row.oid)?.ok_or_else(lost)?;
                    self.content(object)
                }
            };
            self.write(&content)?;
            self.write(&[batch.output_end])?;
        }
        if batch.buffered { Ok(()) } else { self.flush() }
    }
}

fn is_regular(mode: Mode) -> bool {
    mode.object_kind() == ObjectKind::Blob && !mode.is_symlink()
}

fn not_a_name(name: &[u8]) -> Error {
    Error::Fatal(message([&"Not a valid object name " as _, &name as _]))
}

/// The next record without its terminator, or `None` at the end of the input. A line may end
/// in CRLF.
fn read_record(input: &mut dyn BufRead, end: u8) -> Result<Option<Vec<u8>>> {
    let mut record = Vec::new();
    let failed = |e: io::Error| Error::io("could not read", Path::new("standard input"), &e);
    if input.read_until(end, &mut record).map_err(failed)? == 0 {
        return Ok(None);
    }
    if record.last() == Some(&end) {
        record.pop();
    }
    if end == b'\n' && record.last() == Some(&b'\r') {
        record.pop();
    }
    Ok(Some(record))
}
