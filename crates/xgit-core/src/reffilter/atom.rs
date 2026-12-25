//! The format string: its atoms, their arguments and validation.

use crate::color::{ColorBool, parse as parse_color};
use crate::oid::Oid;
use crate::{Error, Result};

use super::describe::DescribeArgs;
use super::trailer::TrailerOptions;
use super::Workspace;

/// Output is written unquoted.
pub const QUOTE_NONE: u32 = 0;
/// Output is quoted as POSIX shell words.
pub const QUOTE_SHELL: u32 = 1;
/// Output is quoted as Perl single-quoted strings.
pub const QUOTE_PERL: u32 = 2;
/// Output is quoted as Python single-quoted strings.
pub const QUOTE_PYTHON: u32 = 4;
/// Output is quoted as Tcl double-quoted strings.
pub const QUOTE_TCL: u32 = 8;

/// A bit set of the `QUOTE_*` styles.
pub type QuoteStyle = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpType {
    Str,
    Ulong,
    Time,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    None,
    Obj,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomType {
    Refname,
    ObjectType,
    ObjectSize,
    ObjectName,
    DeltaBase,
    Tree,
    Parent,
    NumParent,
    Object,
    Type,
    Tag,
    Author,
    AuthorName,
    AuthorEmail,
    AuthorDate,
    Committer,
    CommitterName,
    CommitterEmail,
    CommitterDate,
    Tagger,
    TaggerName,
    TaggerEmail,
    TaggerDate,
    Creator,
    CreatorDate,
    Describe,
    Subject,
    Body,
    Trailers,
    Contents,
    Signature,
    Raw,
    Upstream,
    Push,
    Symref,
    Flag,
    Head,
    Color,
    WorktreePath,
    Align,
    End,
    If,
    Then,
    Else,
    Rest,
    AheadBehind,
    IsBase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignPosition {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefnameOption {
    Normal,
    Short,
    Lstrip,
    Rstrip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefnameSpec {
    pub option: RefnameOption,
    pub lstrip: i32,
    pub rstrip: i32,
}

impl Default for RefnameSpec {
    fn default() -> Self {
        Self { option: RefnameOption::Normal, lstrip: 0, rstrip: 0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteRefOption {
    Ref,
    Track,
    TrackShort,
    RemoteName,
    RemoteRef,
}

#[derive(Clone, Debug)]
pub struct RemoteRefSpec {
    pub option: RemoteRefOption,
    pub refname: RefnameSpec,
    pub nobracket: bool,
    pub push: bool,
    pub push_remote: bool,
}

#[derive(Clone, Debug)]
pub enum ContentsOption {
    Bare,
    Body,
    BodyDep,
    Length,
    Lines(u32),
    Sig,
    Sub,
    SubSanitize,
    Trailers,
}

#[derive(Clone, Debug)]
pub struct ContentsSpec {
    pub option: ContentsOption,
    pub trailer: Option<TrailerOptions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawOption {
    Bare,
    Length,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpStatus {
    Equal,
    Unequal,
    None,
}

#[derive(Clone, Debug)]
pub struct IfSpec {
    pub cmp: CmpStatus,
    pub text: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OidOption {
    Full,
    Length(usize),
    Short,
}

#[derive(Clone, Debug)]
pub struct OidSpec {
    pub option: OidOption,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureOption {
    Bare,
    Grade,
    Signer,
    Key,
    Fingerprint,
    PriKeyFp,
    TrustLevel,
}

#[derive(Clone, Debug)]
pub struct BaseSpec {
    pub name: Option<Vec<u8>>,
    pub commit: Oid,
}

#[derive(Clone, Debug)]
pub enum Spec {
    None,
    Refname(RefnameSpec),
    RemoteRef(RemoteRefSpec),
    Contents(ContentsSpec),
    Raw(RawOption),
    IfThenElse(IfSpec),
    Oid(OidSpec),
    ObjectSize { disk: bool },
    NameOption { mailmap: bool },
    EmailOption { trim: bool, localpart: bool, mailmap: bool },
    Signature(SignatureOption),
    Align { position: AlignPosition, width: u32 },
    Color(Vec<u8>),
    Describe(DescribeArgs),
    Head(Option<Vec<u8>>),
    Base(BaseSpec),
}

#[derive(Clone, Debug)]
pub struct UsedAtom {
    pub kind: AtomType,
    pub name: Vec<u8>,
    pub type_: CmpType,
    pub source: Source,
    pub spec: Spec,
    pub deref: bool,
}

impl UsedAtom {
    pub fn plain_name(&self) -> &[u8] {
        if self.deref { &self.name[1..] } else { &self.name }
    }
}

/// A format string, its quoting style and the atoms it uses.
#[derive(Clone, Debug)]
pub struct Format {
    /// The format text, or `None` for the command's default.
    pub format: Option<Vec<u8>>,
    /// The `QUOTE_*` bits; at most one style is allowed.
    pub quote_style: QuoteStyle,
    /// When colors requested by `%(color)` are printed.
    pub use_color: ColorBool,
    /// The `--count` limit: 0 means all refs.
    pub max_count: i32,
    /// Whether empty formatted refs skip their newline.
    pub omit_empty: bool,
    pub(crate) atoms: Vec<UsedAtom>,
    pub(crate) need_tagged: bool,
    pub(crate) need_symref: bool,
    pub(crate) need_color_reset_at_eol: bool,
}

impl Default for Format {
    fn default() -> Self {
        Self {
            format: None,
            quote_style: QUOTE_NONE,
            use_color: ColorBool::Auto,
            max_count: 0,
            omit_empty: false,
            atoms: Vec::new(),
            need_tagged: false,
            need_symref: false,
            need_color_reset_at_eol: false,
        }
    }
}

/// Why a format was rejected.
pub enum VerifyError {
    /// A fatal error, already worded as upstream prints it.
    Fatal(Error),
    /// A missing `)`, to be followed by the command usage.
    Malformed(Vec<u8>),
    /// A usage error.
    Usage(Error),
}

impl From<VerifyError> for Error {
    fn from(error: VerifyError) -> Self {
        match error {
            VerifyError::Fatal(error) | VerifyError::Usage(error) => error,
            VerifyError::Malformed(text) => {
                let mut message = b"malformed format string ".to_vec();
                message.extend_from_slice(&text);
                Error::Fatal(message)
            }
        }
    }
}

const VALID_ATOMS: &[(&[u8], AtomType, Source, CmpType)] = &[
    (b"refname", AtomType::Refname, Source::None, CmpType::Str),
    (b"objecttype", AtomType::ObjectType, Source::Other, CmpType::Str),
    (b"objectsize", AtomType::ObjectSize, Source::Other, CmpType::Ulong),
    (b"objectname", AtomType::ObjectName, Source::Other, CmpType::Str),
    (b"deltabase", AtomType::DeltaBase, Source::Other, CmpType::Str),
    (b"tree", AtomType::Tree, Source::Obj, CmpType::Str),
    (b"parent", AtomType::Parent, Source::Obj, CmpType::Str),
    (b"numparent", AtomType::NumParent, Source::Obj, CmpType::Ulong),
    (b"object", AtomType::Object, Source::Obj, CmpType::Str),
    (b"type", AtomType::Type, Source::Obj, CmpType::Str),
    (b"tag", AtomType::Tag, Source::Obj, CmpType::Str),
    (b"author", AtomType::Author, Source::Obj, CmpType::Str),
    (b"authorname", AtomType::AuthorName, Source::Obj, CmpType::Str),
    (b"authoremail", AtomType::AuthorEmail, Source::Obj, CmpType::Str),
    (b"authordate", AtomType::AuthorDate, Source::Obj, CmpType::Time),
    (b"committer", AtomType::Committer, Source::Obj, CmpType::Str),
    (b"committername", AtomType::CommitterName, Source::Obj, CmpType::Str),
    (b"committeremail", AtomType::CommitterEmail, Source::Obj, CmpType::Str),
    (b"committerdate", AtomType::CommitterDate, Source::Obj, CmpType::Time),
    (b"tagger", AtomType::Tagger, Source::Obj, CmpType::Str),
    (b"taggername", AtomType::TaggerName, Source::Obj, CmpType::Str),
    (b"taggeremail", AtomType::TaggerEmail, Source::Obj, CmpType::Str),
    (b"taggerdate", AtomType::TaggerDate, Source::Obj, CmpType::Time),
    (b"creator", AtomType::Creator, Source::Obj, CmpType::Str),
    (b"creatordate", AtomType::CreatorDate, Source::Obj, CmpType::Time),
    (b"describe", AtomType::Describe, Source::Obj, CmpType::Str),
    (b"subject", AtomType::Subject, Source::Obj, CmpType::Str),
    (b"body", AtomType::Body, Source::Obj, CmpType::Str),
    (b"trailers", AtomType::Trailers, Source::Obj, CmpType::Str),
    (b"contents", AtomType::Contents, Source::Obj, CmpType::Str),
    (b"signature", AtomType::Signature, Source::Obj, CmpType::Str),
    (b"raw", AtomType::Raw, Source::Obj, CmpType::Str),
    (b"upstream", AtomType::Upstream, Source::None, CmpType::Str),
    (b"push", AtomType::Push, Source::None, CmpType::Str),
    (b"symref", AtomType::Symref, Source::None, CmpType::Str),
    (b"flag", AtomType::Flag, Source::None, CmpType::Str),
    (b"HEAD", AtomType::Head, Source::None, CmpType::Str),
    (b"color", AtomType::Color, Source::None, CmpType::Str),
    (b"worktreepath", AtomType::WorktreePath, Source::None, CmpType::Str),
    (b"align", AtomType::Align, Source::None, CmpType::Str),
    (b"end", AtomType::End, Source::None, CmpType::Str),
    (b"if", AtomType::If, Source::None, CmpType::Str),
    (b"then", AtomType::Then, Source::None, CmpType::Str),
    (b"else", AtomType::Else, Source::None, CmpType::Str),
    (b"rest", AtomType::Rest, Source::None, CmpType::Str),
    (b"ahead-behind", AtomType::AheadBehind, Source::Other, CmpType::Str),
    (b"is-base", AtomType::IsBase, Source::Other, CmpType::Str),
];

impl Format {
    /// Verifies the format and parses every atom, recording the atoms it uses.
    ///
    /// # Errors
    ///
    /// Returns a fatal error for unknown atoms or bad arguments, or the malformed text when a
    /// parenthesis is missing, so the caller can print its usage.
    ///
    /// Upstream `verify_ref_format`.
    pub fn verify(&mut self, workspace: &Workspace) -> std::result::Result<(), VerifyError> {
        self.need_color_reset_at_eol = false;
        let format = self.format.clone().unwrap_or_default();
        let mut cp = 0usize;
        while cp < format.len() {
            let Some(sp) = find_next(&format, cp) else { break };
            let Some(close) = format[sp + 2..].iter().position(|&byte| byte == b')') else {
                return Err(VerifyError::Malformed(format[sp..].to_vec()));
            };
            let ep = sp + 2 + close;
            let at = self
                .parse_atom(workspace, &format[sp + 2..ep])
                .map_err(VerifyError::Fatal)?;
            let atom = &self.atoms[at];
            if atom.kind == AtomType::Rest {
                let mut message = b"this command reject atom %(".to_vec();
                message.extend_from_slice(&format[sp + 2..ep]);
                message.push(b')');
                return Err(VerifyError::Fatal(Error::fatal(message)));
            }
            if matches!(self.quote_style, QUOTE_PYTHON | QUOTE_SHELL | QUOTE_TCL)
                && atom.kind == AtomType::Raw
                && matches!(atom.spec, Spec::Raw(RawOption::Bare))
            {
                let mut message = b"--format=".to_vec();
                message.extend_from_slice(&format[sp + 2..ep]);
                message.extend_from_slice(b" cannot be used with --python, --shell, --tcl");
                return Err(VerifyError::Fatal(Error::fatal(message)));
            }
            cp = ep + 1;
            let plain = &atom.name[..];
            if let Some(color) = plain.strip_prefix(b"color:") {
                self.need_color_reset_at_eol = color != b"reset";
            }
        }
        if self.need_color_reset_at_eol && !self.want_color(workspace) {
            self.need_color_reset_at_eol = false;
        }
        Ok(())
    }

    /// Whether colors requested by `%(color)` are printed in `workspace`.
    pub fn want_color(&self, workspace: &Workspace) -> bool {
        self.use_color
            .wants_color(workspace.environment, workspace.stdout_is_terminal)
            .unwrap_or(false)
    }

    /// Parses one atom and appends it, or returns the existing index with the same name.
    ///
    /// # Errors
    ///
    /// Returns the fatal error upstream prints for an unknown atom or bad argument.
    pub fn parse_atom(&mut self, workspace: &Workspace, atom: &[u8]) -> Result<usize> {
        if let Some(index) = self.atoms.iter().position(|used| used.name == atom) {
            return Ok(index);
        }
        let mut sp = 0usize;
        if atom.first() == Some(&b'*') && atom.len() > 1 {
            sp = 1;
        }
        if atom.len() <= sp {
            let mut message = b"malformed field name: ".to_vec();
            message.extend_from_slice(atom);
            return Err(Error::fatal(message));
        }
        let rest = &atom[sp..];
        let colon = rest.iter().position(|&byte| byte == b':');
        let atom_name = colon.map_or(rest, |at| &rest[..at]);
        let entry = VALID_ATOMS.iter().find(|(name, ..)| *name == atom_name);
        let Some((_, kind, source, cmp_type)) = entry.copied() else {
            let mut message = b"unknown field name: ".to_vec();
            message.extend_from_slice(atom);
            return Err(Error::fatal(message));
        };
        let arg: Option<&[u8]> = colon.and_then(|at| {
            let value = &rest[at + 1..];
            (!value.is_empty()).then_some(value)
        });
        let want_color = self.want_color(workspace);
        let spec = parse_spec(workspace, kind, atom, arg, want_color)?;
        let deref = sp == 1;
        if deref {
            self.need_tagged = true;
        }
        if kind == AtomType::Symref {
            self.need_symref = true;
        }
        let cmp_type = match (&kind, &spec) {
            (AtomType::Raw, Spec::Raw(RawOption::Length))
            | (AtomType::Contents, Spec::Contents(ContentsSpec { option: ContentsOption::Length, .. })) => {
                CmpType::Ulong
            }
            _ => cmp_type,
        };
        self.atoms.push(UsedAtom {
            kind,
            name: atom.to_vec(),
            type_: cmp_type,
            source,
            spec,
            deref,
        });
        Ok(self.atoms.len() - 1)
    }
}

pub fn find_next(format: &[u8], from: usize) -> Option<usize> {
    let mut cp = from;
    while cp < format.len() {
        if format[cp] == b'%' {
            match format.get(cp + 1) {
                Some(&b'(') => return Some(cp),
                Some(&b'%') => cp += 2,
                _ => cp += 1,
            }
            continue;
        }
        cp += 1;
    }
    None
}

fn atom_head(name: &[u8]) -> &[u8] {
    name.iter().position(|&byte| byte == b':').map_or(name, |at| &name[..at])
}

fn err_no_arg(name: &[u8]) -> Error {
    let head = atom_head(name);
    let mut message = b"%(".to_vec();
    message.extend_from_slice(head);
    message.extend_from_slice(b") does not take arguments");
    Error::fatal(message)
}

fn err_bad_arg(name: &[u8], arg: &[u8]) -> Error {
    let head = atom_head(name);
    let mut message = b"unrecognized %(".to_vec();
    message.extend_from_slice(head);
    message.extend_from_slice(b") argument: ");
    message.extend_from_slice(arg);
    Error::fatal(message)
}

/// Upstream `match_atom_arg_value`: one `name[=value]` in a comma-separated option list.
pub(crate) fn match_arg_value<'a>(
    to_parse: &'a [u8],
    candidate: &[u8],
) -> Option<(&'a [u8], Option<&'a [u8]>)> {
    let after = to_parse.strip_prefix(candidate)?;
    let (value, tail) = if let Some(rest) = after.strip_prefix(b"=") {
        match rest.iter().position(|&byte| byte == b',') {
            Some(at) => (Some(&rest[..at]), &rest[at..]),
            None => (Some(rest), &rest[rest.len()..]),
        }
    } else if after.is_empty() || after[0] == b',' {
        (None, after)
    } else {
        return None;
    };
    let rest = tail.strip_prefix(b",").unwrap_or(tail);
    Some((rest, value))
}

pub(crate) fn parse_maybe_bool(value: &[u8]) -> Option<bool> {
    if value.is_empty() {
        return Some(false);
    }
    for word in [b"true".as_slice(), b"yes", b"on"] {
        if value.eq_ignore_ascii_case(word) {
            return Some(true);
        }
    }
    for word in [b"false".as_slice(), b"no", b"off"] {
        if value.eq_ignore_ascii_case(word) {
            return Some(false);
        }
    }
    crate::config::parse_integer(value).map(|number| number != 0)
}

pub(crate) fn match_bool_arg<'a>(to_parse: &'a [u8], candidate: &[u8]) -> Option<(&'a [u8], bool)> {
    let (rest, value) = match_arg_value(to_parse, candidate)?;
    let flag = match value {
        None => true,
        Some(value) => parse_maybe_bool(value)?,
    };
    Some((rest, flag))
}

pub(crate) fn parse_u32(value: &[u8]) -> Option<u32> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn parse_i32(value: &[u8]) -> Option<i32> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn refname_spec(arg: Option<&[u8]>, name: &[u8]) -> Result<RefnameSpec> {
    let Some(arg) = arg else { return Ok(RefnameSpec::default()) };
    if arg == b"short" {
        return Ok(RefnameSpec { option: RefnameOption::Short, ..RefnameSpec::default() });
    }
    let mut spec = RefnameSpec::default();
    if let Some(rest) = arg.strip_prefix(b"lstrip=").or_else(|| arg.strip_prefix(b"strip=")) {
        spec.option = RefnameOption::Lstrip;
        spec.lstrip = parse_i32(rest).ok_or_else(|| {
            let mut message = b"Integer value expected refname:lstrip=".to_vec();
            message.extend_from_slice(rest);
            Error::fatal(message)
        })?;
        return Ok(spec);
    }
    if let Some(rest) = arg.strip_prefix(b"rstrip=") {
        spec.option = RefnameOption::Rstrip;
        spec.rstrip = parse_i32(rest).ok_or_else(|| {
            let mut message = b"Integer value expected refname:rstrip=".to_vec();
            message.extend_from_slice(rest);
            Error::fatal(message)
        })?;
        return Ok(spec);
    }
    Err(err_bad_arg(name, arg))
}

fn remote_ref_spec(name: &[u8], arg: Option<&[u8]>) -> Result<RemoteRefSpec> {
    let push = name == b"push" || name.starts_with(b"push:");
    let mut spec = RemoteRefSpec {
        option: RemoteRefOption::Ref,
        refname: RefnameSpec::default(),
        nobracket: false,
        push,
        push_remote: false,
    };
    let Some(arg) = arg else { return Ok(spec) };
    for item in arg.split(|&byte| byte == b',') {
        match item {
            b"track" => spec.option = RemoteRefOption::Track,
            b"trackshort" => spec.option = RemoteRefOption::TrackShort,
            b"nobracket" => spec.nobracket = true,
            b"remotename" => {
                spec.option = RemoteRefOption::RemoteName;
                spec.push_remote = true;
            }
            b"remoteref" => {
                spec.option = RemoteRefOption::RemoteRef;
                spec.push_remote = true;
            }
            _ => {
                spec.option = RemoteRefOption::Ref;
                spec.refname = refname_spec(Some(arg), name)?;
            }
        }
    }
    Ok(spec)
}

fn oid_spec(name: &[u8], arg: Option<&[u8]>) -> Result<OidSpec> {
    let spec = OidSpec { option: OidOption::Full };
    let Some(arg) = arg else { return Ok(spec) };
    if arg == b"short" {
        return Ok(OidSpec { option: OidOption::Short });
    }
    if let Some(rest) = arg.strip_prefix(b"short=") {
        let Some(mut length) = parse_u32(rest).filter(|&value| value != 0) else {
            let mut message = b"positive value expected '".to_vec();
            message.extend_from_slice(rest);
            message.extend_from_slice(b"' in %(");
            message.extend_from_slice(name);
            message.extend_from_slice(b")");
            return Err(Error::fatal(message));
        };
        if length < 4 {
            length = 4;
        }
        return Ok(OidSpec { option: OidOption::Length(length as usize) });
    }
    Err(err_bad_arg(name, arg))
}

fn email_spec(name: &[u8], arg: Option<&[u8]>) -> Result<Spec> {
    let mut spec = Spec::EmailOption { trim: false, localpart: false, mailmap: false };
    let mut rest = arg;
    loop {
        let (option, next): (u8, Option<&[u8]>) = match rest {
            None => (0, None),
            Some(rest) => {
                if let Some(tail) = rest.strip_prefix(b"trim") {
                    (1, Some(tail))
                } else if let Some(tail) = rest.strip_prefix(b"localpart") {
                    (2, Some(tail))
                } else if let Some(tail) = rest.strip_prefix(b"mailmap") {
                    (4, Some(tail))
                } else {
                    return Err(err_bad_arg(name, rest));
                }
            }
        };
        if let Spec::EmailOption { trim, localpart, mailmap } = &mut spec {
            match option {
                1 => *trim = true,
                2 => *localpart = true,
                4 => *mailmap = true,
                _ => {}
            }
        }
        let Some(tail) = next else { break };
        if tail.is_empty() {
            break;
        }
        if let Some(after) = tail.strip_prefix(b",") {
            rest = Some(after);
            continue;
        }
        return Err(err_bad_arg(name, tail));
    }
    Ok(spec)
}

fn contents_spec(arg: Option<&[u8]>) -> Result<Spec> {
    let contents = |option: ContentsOption| Spec::Contents(ContentsSpec { option, trailer: None });
    let Some(arg) = arg else { return Ok(contents(ContentsOption::Bare)) };
    match arg {
        b"body" => Ok(contents(ContentsOption::Body)),
        b"size" => Ok(contents(ContentsOption::Length)),
        b"signature" => Ok(contents(ContentsOption::Sig)),
        b"subject" => Ok(contents(ContentsOption::Sub)),
        b"trailers" => super::trailer::parse_options(b"").map(trailers_spec).map_err(trailer_error),
        _ => {
            if let Some(rest) = arg.strip_prefix(b"trailers:") {
                return super::trailer::parse_options(rest).map(trailers_spec).map_err(trailer_error);
            }
            if let Some(rest) = arg.strip_prefix(b"lines=") {
                let Some(lines) = parse_u32(rest) else {
                    let mut message = b"positive value expected contents:lines=".to_vec();
                    message.extend_from_slice(rest);
                    return Err(Error::fatal(message));
                };
                return Ok(contents(ContentsOption::Lines(lines)));
            }
            Err(err_bad_arg(b"contents", arg))
        }
    }
}

fn trailer_error(error: super::trailer::OptionError) -> Error {
    match error {
        super::trailer::OptionError::ExpectedKey => Error::fatal("expected %(trailers:key=<value>)"),
        super::trailer::OptionError::Unknown(arg) => {
            let mut message = b"unknown %(trailers) argument: ".to_vec();
            message.extend_from_slice(&arg);
            Error::fatal(message)
        }
    }
}

fn trailers_spec(options: super::trailer::TrailerOptions) -> Spec {
    Spec::Contents(ContentsSpec { option: ContentsOption::Trailers, trailer: Some(options) })
}

fn align_spec(arg: Option<&[u8]>) -> Result<Spec> {
    let Some(arg) = arg else {
        return Err(Error::fatal("expected format: %(align:<width>,<position>)"));
    };
    let mut position = AlignPosition::Left;
    let mut width: u32 = u32::MAX;
    for part in arg.split(|&byte| byte == b',') {
        if let Some(rest) = part.strip_prefix(b"position=") {
            position = parse_align_position(rest).ok_or_else(|| {
                let mut message = b"unrecognized position:".to_vec();
                message.extend_from_slice(rest);
                Error::fatal(message)
            })?;
        } else if let Some(rest) = part.strip_prefix(b"width=") {
            let Some(value) = parse_u32(rest) else {
                let mut message = b"unrecognized width:".to_vec();
                message.extend_from_slice(rest);
                return Err(Error::fatal(message));
            };
            width = value;
        } else if let Some(value) = parse_u32(part) {
            width = value;
        } else if let Some(found) = parse_align_position(part) {
            position = found;
        } else {
            let mut message = b"unrecognized %(align) argument: ".to_vec();
            message.extend_from_slice(part);
            return Err(Error::fatal(message));
        }
    }
    if width == u32::MAX {
        return Err(Error::fatal("positive width expected with the %(align) atom"));
    }
    Ok(Spec::Align { position, width })
}

fn parse_align_position(text: &[u8]) -> Option<AlignPosition> {
    match text {
        b"right" => Some(AlignPosition::Right),
        b"middle" => Some(AlignPosition::Middle),
        b"left" => Some(AlignPosition::Left),
        _ => None,
    }
}

fn color_spec(arg: Option<&[u8]>, want_color: bool) -> Result<Spec> {
    let Some(arg) = arg else {
        return Err(Error::fatal("expected format: %(color:<color>)"));
    };
    let Some(escape) = parse_color(arg) else {
        let mut message = b"unrecognized color: %(color:".to_vec();
        message.extend_from_slice(arg);
        message.extend_from_slice(b")");
        return Err(Error::fatal(message));
    };
    Ok(Spec::Color(if want_color { escape } else { Vec::new() }))
}

fn if_spec(arg: Option<&[u8]>) -> Result<Spec> {
    let Some(arg) = arg else {
        return Ok(Spec::IfThenElse(IfSpec { cmp: CmpStatus::None, text: None }));
    };
    if let Some(rest) = arg.strip_prefix(b"equals=") {
        return Ok(Spec::IfThenElse(IfSpec { cmp: CmpStatus::Equal, text: Some(rest.to_vec()) }));
    }
    if let Some(rest) = arg.strip_prefix(b"notequals=") {
        return Ok(Spec::IfThenElse(IfSpec { cmp: CmpStatus::Unequal, text: Some(rest.to_vec()) }));
    }
    Err(err_bad_arg(b"if", arg))
}

fn signature_spec(arg: Option<&[u8]>) -> Result<Spec> {
    let option = match arg {
        None => SignatureOption::Bare,
        Some(b"signer") => SignatureOption::Signer,
        Some(b"grade") => SignatureOption::Grade,
        Some(b"key") => SignatureOption::Key,
        Some(b"fingerprint") => SignatureOption::Fingerprint,
        Some(b"primarykeyfingerprint") => SignatureOption::PriKeyFp,
        Some(b"trustlevel") => SignatureOption::TrustLevel,
        Some(arg) => return Err(err_bad_arg(b"signature", arg)),
    };
    Ok(Spec::Signature(option))
}

fn resolve_base_commit(workspace: &Workspace, arg: &[u8]) -> Result<Oid> {
    let names = workspace.names().without_id_warnings();
    let options = crate::object_name::Options {
        hint: crate::object_name::Hint::Committish,
        quiet: true,
        ..crate::object_name::Options::default()
    };
    let refused = || Error::fatal([&b"failed to find '"[..], arg, b"'"].concat());
    let oid = match names.resolve(arg, &options) {
        Ok(crate::object_name::Answer::Found(found)) => found.oid,
        Ok(_) => return Err(refused()),
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(_) => return Err(refused()),
    };
    match workspace.odb().peel_tags(&oid) {
        Ok(Some((peeled, object))) if object.kind == crate::object::ObjectKind::Commit => Ok(peeled),
        Ok(_) => Err(refused()),
        Err(crate::odb::ReadError::Failed(error)) => Err(error),
        Err(_) => Err(refused()),
    }
}

fn parse_spec(
    workspace: &Workspace,
    kind: AtomType,
    name: &[u8],
    arg: Option<&[u8]>,
    want_color: bool,
) -> Result<Spec> {
    match kind {
        AtomType::Refname | AtomType::Symref => Ok(Spec::Refname(refname_spec(arg, name)?)),
        AtomType::ObjectType => {
            if arg.is_some() {
                return Err(err_no_arg(b"objecttype"));
            }
            Ok(Spec::None)
        }
        AtomType::ObjectSize => match arg {
            None => Ok(Spec::ObjectSize { disk: false }),
            Some(b"disk") => Ok(Spec::ObjectSize { disk: true }),
            Some(arg) => Err(err_bad_arg(b"objectsize", arg)),
        },
        AtomType::ObjectName | AtomType::Tree | AtomType::Parent => {
            Ok(Spec::Oid(oid_spec(name, arg)?))
        }
        AtomType::DeltaBase => {
            if arg.is_some() {
                return Err(err_no_arg(b"deltabase"));
            }
            Ok(Spec::None)
        }
        AtomType::AuthorName | AtomType::CommitterName | AtomType::TaggerName => match arg {
            None => Ok(Spec::NameOption { mailmap: false }),
            Some(b"mailmap") => Ok(Spec::NameOption { mailmap: true }),
            Some(arg) => Err(err_bad_arg(name, arg)),
        },
        AtomType::AuthorEmail | AtomType::CommitterEmail | AtomType::TaggerEmail => {
            email_spec(name, arg)
        }
        AtomType::Describe => Ok(Spec::Describe(super::describe::parse_atom_args(arg)?)),
        AtomType::Subject => match arg {
            None => Ok(Spec::Contents(ContentsSpec { option: ContentsOption::Sub, trailer: None })),
            Some(b"sanitize") => {
                Ok(Spec::Contents(ContentsSpec { option: ContentsOption::SubSanitize, trailer: None }))
            }
            Some(arg) => Err(err_bad_arg(b"subject", arg)),
        },
        AtomType::Body => {
            if arg.is_some() {
                return Err(err_no_arg(b"body"));
            }
            Ok(Spec::Contents(ContentsSpec { option: ContentsOption::BodyDep, trailer: None }))
        }
        AtomType::Trailers => {
            let options = super::trailer::parse_options(arg.unwrap_or(b"")).map_err(trailer_error)?;
            Ok(trailers_spec(options))
        }
        AtomType::Contents => contents_spec(arg),
        AtomType::Signature => signature_spec(arg),
        AtomType::Raw => match arg {
            None => Ok(Spec::Raw(RawOption::Bare)),
            Some(b"size") => Ok(Spec::Raw(RawOption::Length)),
            Some(arg) => Err(err_bad_arg(b"raw", arg)),
        },
        AtomType::Upstream | AtomType::Push => Ok(Spec::RemoteRef(remote_ref_spec(name, arg)?)),
        AtomType::Head => {
            if arg.is_some() {
                return Err(err_no_arg(b"HEAD"));
            }
            Ok(Spec::Head(super::worktree::resolve_head(workspace)))
        }
        AtomType::Color => color_spec(arg, want_color),
        AtomType::Align => align_spec(arg),
        AtomType::If => if_spec(arg),
        AtomType::Rest => {
            if arg.is_some() {
                return Err(err_no_arg(b"rest"));
            }
            Ok(Spec::None)
        }
        AtomType::AheadBehind => {
            let Some(arg) = arg else {
                return Err(Error::fatal("expected format: %(ahead-behind:<committish>)"));
            };
            let commit = resolve_base_commit(workspace, arg)?;
            Ok(Spec::Base(BaseSpec { name: None, commit }))
        }
        AtomType::IsBase => {
            let Some(arg) = arg else {
                return Err(Error::fatal("expected format: %(is-base:<committish>)"));
            };
            let commit = resolve_base_commit(workspace, arg)?;
            Ok(Spec::Base(BaseSpec { name: Some(arg.to_vec()), commit }))
        }
        AtomType::NumParent
        | AtomType::Object
        | AtomType::Type
        | AtomType::Tag
        | AtomType::Author
        | AtomType::AuthorDate
        | AtomType::Committer
        | AtomType::CommitterDate
        | AtomType::Tagger
        | AtomType::TaggerDate
        | AtomType::Creator
        | AtomType::CreatorDate
        | AtomType::Flag
        | AtomType::WorktreePath
        | AtomType::End
        | AtomType::Then
        | AtomType::Else => Ok(Spec::None),
    }
}
