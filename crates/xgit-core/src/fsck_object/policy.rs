//! fsck message ids, their default severities, and configuration overrides.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::{parse_integer, Config};
use crate::environment::Environment;
use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

/// How one fsck message is treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgType {
    Ignore,
    Info,
    Fatal,
    Error,
    Warn,
}

macro_rules! message_ids {
    ($(($variant:ident, $name:literal, $default:ident)),* $(,)?) => {
        /// One upstream fsck message id, named as its camelCase configuration key.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum MsgId {
            $($variant),*
        }

        impl MsgId {
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// The camelCase identifier shown before the diagnostic and used in config.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),*
                }
            }

            /// Upstream's built-in severity, before strictness or configuration.
            pub const fn default_type(self) -> MsgType {
                match self {
                    $(Self::$variant => MsgType::$default),*
                }
            }

            /// The id a configuration variable names after `fsck.`, ignoring case.
            pub fn from_config_name(name: &[u8]) -> Option<Self> {
                Self::ALL.iter().copied().find(|id| {
                    let full = id.name().as_bytes();
                    full.len() == name.len()
                        && full.iter().zip(name).all(|(&expected, &byte)| expected.eq_ignore_ascii_case(&byte))
                })
            }
        }
    };
}

message_ids!(
    (NulInHeader, "nulInHeader", Fatal),
    (UnterminatedHeader, "unterminatedHeader", Fatal),
    (BadHeaderContinuation, "badHeaderContinuation", Error),
    (BadDate, "badDate", Error),
    (BadDateOverflow, "badDateOverflow", Error),
    (BadEmail, "badEmail", Error),
    (BadGpgsig, "badGpgsig", Error),
    (BadHeadTarget, "badHeadTarget", Error),
    (BadName, "badName", Error),
    (BadObjectSha1, "badObjectSha1", Error),
    (BadPackedRefEntry, "badPackedRefEntry", Error),
    (BadPackedRefHeader, "badPackedRefHeader", Error),
    (BadParentSha1, "badParentSha1", Error),
    (BadReferentName, "badReferentName", Error),
    (BadRefContent, "badRefContent", Error),
    (BadRefFiletype, "badRefFiletype", Error),
    (BadRefName, "badRefName", Error),
    (BadRefOid, "badRefOid", Error),
    (BadTimezone, "badTimezone", Error),
    (BadTree, "badTree", Error),
    (BadTreeSha1, "badTreeSha1", Error),
    (BadType, "badType", Error),
    (DuplicateEntries, "duplicateEntries", Error),
    (GitattributesBlob, "gitattributesBlob", Error),
    (GitattributesLarge, "gitattributesLarge", Error),
    (GitattributesLineLength, "gitattributesLineLength", Error),
    (GitattributesMissing, "gitattributesMissing", Error),
    (GitmodulesBlob, "gitmodulesBlob", Error),
    (GitmodulesLarge, "gitmodulesLarge", Error),
    (GitmodulesMissing, "gitmodulesMissing", Error),
    (GitmodulesName, "gitmodulesName", Error),
    (GitmodulesPath, "gitmodulesPath", Error),
    (GitmodulesSymlink, "gitmodulesSymlink", Error),
    (GitmodulesUpdate, "gitmodulesUpdate", Error),
    (GitmodulesUrl, "gitmodulesUrl", Error),
    (MissingAuthor, "missingAuthor", Error),
    (MissingCommitter, "missingCommitter", Error),
    (MissingEmail, "missingEmail", Error),
    (MissingNameBeforeEmail, "missingNameBeforeEmail", Error),
    (MissingObject, "missingObject", Error),
    (MissingSpaceBeforeDate, "missingSpaceBeforeDate", Error),
    (MissingSpaceBeforeEmail, "missingSpaceBeforeEmail", Error),
    (MissingTag, "missingTag", Error),
    (MissingTagEntry, "missingTagEntry", Error),
    (MissingTree, "missingTree", Error),
    (MissingType, "missingType", Error),
    (MissingTypeEntry, "missingTypeEntry", Error),
    (MultipleAuthors, "multipleAuthors", Error),
    (PackedRefEntryNotTerminated, "packedRefEntryNotTerminated", Error),
    (PackedRefUnsorted, "packedRefUnsorted", Error),
    (TreeNotSorted, "treeNotSorted", Error),
    (UnknownType, "unknownType", Error),
    (ZeroPaddedDate, "zeroPaddedDate", Error),
    (BadReftableTableName, "badReftableTableName", Warn),
    (EmptyName, "emptyName", Warn),
    (FullPathname, "fullPathname", Warn),
    (HasDot, "hasDot", Warn),
    (HasDotdot, "hasDotdot", Warn),
    (HasDotgit, "hasDotgit", Warn),
    (LargePathname, "largePathname", Warn),
    (NullSha1, "nullSha1", Warn),
    (NulInCommit, "nulInCommit", Warn),
    (ZeroPaddedFilemode, "zeroPaddedFilemode", Warn),
    (BadFilemode, "badFilemode", Info),
    (BadTagName, "badTagName", Info),
    (EmptyPackedRefsFile, "emptyPackedRefsFile", Info),
    (GitattributesSymlink, "gitattributesSymlink", Info),
    (GitignoreSymlink, "gitignoreSymlink", Info),
    (GitmodulesParse, "gitmodulesParse", Info),
    (MailmapSymlink, "mailmapSymlink", Info),
    (MissingTaggerEntry, "missingTaggerEntry", Info),
    (RefMissingNewline, "refMissingNewline", Info),
    (SymlinkRef, "symlinkRef", Info),
    (SymrefTargetIsNotARef, "symrefTargetIsNotARef", Info),
    (TrailingRefContent, "trailingRefContent", Info),
    (ExtraHeaderEntry, "extraHeaderEntry", Ignore),
);

/// Options controlling object-content checks: hash width, severity table and skip list.
#[derive(Clone, Debug)]
pub struct Options {
    hash: HashKind,
    strict: bool,
    levels: Vec<MsgType>,
    skip_oids: HashSet<Oid>,
    max_tree_entry_len: usize,
}

impl Options {
    /// Starts with upstream's built-in severities. `strict` promotes default warnings to errors,
    /// as `FSCK_OPTIONS_STRICT` does.
    pub fn new(hash: HashKind, strict: bool) -> Self {
        let levels = MsgId::ALL
            .iter()
            .map(|id| {
                let default = id.default_type();
                if strict && default == MsgType::Warn {
                    MsgType::Error
                } else {
                    default
                }
            })
            .collect();
        Self { hash, strict, levels, skip_oids: HashSet::new(), max_tree_entry_len: 4096 }
    }

    /// The repository's object id width.
    pub fn hash(&self) -> HashKind {
        self.hash
    }

    /// Whether default warnings are errors.
    pub fn strict(&self) -> bool {
        self.strict
    }

    /// The tree-entry name limit configured through `largePathname`.
    pub fn max_tree_entry_len(&self) -> usize {
        self.max_tree_entry_len
    }

    /// Sets one message's configured severity, as `fsck_set_msg_type_from_ids` does.
    pub fn set_msg_type(&mut self, id: MsgId, msg_type: MsgType) {
        self.levels[id as usize] = msg_type;
    }

    /// The severity stored for one message.
    pub fn msg_type(&self, id: MsgId) -> MsgType {
        self.levels[id as usize]
    }

    /// The severity passed to the reporter: ignored messages vanish, fatal and info messages
    /// become error and warning.
    pub fn effective_type(&self, id: MsgId) -> Option<MsgType> {
        match self.levels[id as usize] {
            MsgType::Ignore => None,
            MsgType::Fatal | MsgType::Error => Some(MsgType::Error),
            MsgType::Info | MsgType::Warn => Some(MsgType::Warn),
        }
    }

    /// Whether `oid` is on the configured skip list.
    pub fn skipped(&self, oid: Option<&Oid>) -> bool {
        oid.is_some_and(|oid| self.skip_oids.contains(oid))
    }

    /// Applies `<section>.<msg-id>` and `<section>.skipList` entries in order, as upstream
    /// `git_fsck_config` does.
    pub fn apply_config(&mut self, config: &Config, environment: &Environment, section: &str) -> Result<()> {
        let prefix = format!("{section}.");
        for entry in config.entries() {
            let Some(rest) = entry.key.strip_prefix(prefix.as_bytes()) else { continue };
            if rest == b"skiplist" {
                if let Some(path) = entry.path(environment)? {
                    self.load_skip_list(&path)?;
                }
                continue;
            }
            let id = message_id(rest)?;
            self.set_from_text(id, rest, entry.string()?)?;
        }
        Ok(())
    }

    /// Applies a list such as `badDate=ignore,skipList=path` from a command line, as upstream
    /// `fsck_set_msg_types` does.
    ///
    /// # Errors
    ///
    /// Fails for unknown ids and types, a fatal id made less than an error, and a skip list
    /// that cannot be read.
    pub fn set_msg_types(&mut self, list: &[u8]) -> Result<()> {
        for item in list.split(|byte| b" ,|".contains(byte)).filter(|item| !item.is_empty()) {
            let end = item.iter().position(|byte| b"=:".contains(byte)).unwrap_or(item.len());
            let name = item[..end].to_ascii_lowercase();
            let value = item.get(end + 1..);
            if name == b"skiplist" {
                let path = value.ok_or_else(|| Error::fatal("skiplist requires a path"))?;
                self.load_skip_list(Path::new(OsStr::from_bytes(path)))?;
                continue;
            }
            let Some(value) = value else {
                return Err(Error::Fatal(message([&"Missing '=': '" as _, &name as _, &"'" as _])));
            };
            let id = message_id(&name)?;
            self.set_from_text(id, &name, value)?;
        }
        Ok(())
    }

    /// Upstream `fsck_set_msg_type`. `name` is the id as the user wrote it.
    fn set_from_text(&mut self, id: MsgId, name: &[u8], mut value: &[u8]) -> Result<()> {
        if id == MsgId::LargePathname
            && let Some(colon) = value.iter().position(|&byte| byte == b':')
        {
            let size = &value[colon + 1..];
            self.max_tree_entry_len =
                parse_integer(size).and_then(|size| usize::try_from(size).ok()).ok_or_else(|| {
                    Error::fatal(message([&"unable to parse max tree entry len: " as _, &size as _]))
                })?;
            value = &value[..colon];
        }
        let msg_type = parse_msg_type(value)?;
        if msg_type != MsgType::Error && id.default_type() == MsgType::Fatal {
            return Err(Error::fatal(message([
                &"Cannot demote " as _,
                &name as _,
                &" to " as _,
                &value as _,
            ])));
        }
        self.set_msg_type(id, msg_type);
        Ok(())
    }

    fn load_skip_list(&mut self, path: &Path) -> Result<()> {
        let bytes = std::fs::read(path).map_err(|_| {
            Error::fatal(message([&"could not open object name list: " as _, &path as _]))
        })?;
        for raw in bytes.split(|&byte| byte == b'\n') {
            if raw.contains(&0) {
                return Err(invalid_object_name(raw));
            }
            let line = match raw.iter().position(|&byte| byte == b'#') {
                Some(at) => &raw[..at],
                None => raw,
            };
            let line = trim_ascii_whitespace(line);
            if line.is_empty() {
                continue;
            }
            let Some(oid) = Oid::from_hex(self.hash, line) else {
                return Err(invalid_object_name(line));
            };
            self.skip_oids.insert(oid);
        }
        Ok(())
    }
}

fn message_id(name: &[u8]) -> Result<MsgId> {
    MsgId::from_config_name(name)
        .ok_or_else(|| Error::Fatal(message([&"Unhandled message id: " as _, &name as _])))
}

fn parse_msg_type(value: &[u8]) -> Result<MsgType> {
    match value {
        b"error" => Ok(MsgType::Error),
        b"warn" => Ok(MsgType::Warn),
        b"ignore" => Ok(MsgType::Ignore),
        _ => Err(Error::fatal(message([
            &"Unknown fsck message type: '" as _,
            &value as _,
            &"'" as _,
        ]))),
    }
}

fn invalid_object_name(line: &[u8]) -> Error {
    let mut text = b"invalid object name: ".to_vec();
    text.extend_from_slice(line);
    Error::Fatal(text)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_ids_resolve_config_names_and_defaults() {
        assert_eq!(
            MsgId::from_config_name(b"extraheaderentry"),
            Some(MsgId::ExtraHeaderEntry)
        );
        assert_eq!(MsgId::from_config_name(b"badDate"), Some(MsgId::BadDate));
        assert_eq!(MsgId::from_config_name(b"noSuchMessage"), None);
        assert_eq!(MsgId::ExtraHeaderEntry.default_type(), MsgType::Ignore);
        assert_eq!(MsgId::MissingTaggerEntry.default_type(), MsgType::Info);
        assert_eq!(MsgId::ZeroPaddedFilemode.default_type(), MsgType::Warn);
        assert_eq!(MsgId::NulInHeader.default_type(), MsgType::Fatal);
    }

    #[test]
    fn strict_promotes_default_warnings_and_config_overrides_them() {
        let options = Options::new(HashKind::Sha1, true);
        assert_eq!(options.effective_type(MsgId::ZeroPaddedFilemode), Some(MsgType::Error));
        assert_eq!(options.effective_type(MsgId::MissingTaggerEntry), Some(MsgType::Warn));
        assert_eq!(options.effective_type(MsgId::ExtraHeaderEntry), None);

        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/nonexistent/xgit-fsck-config");
        environment.push_config(b"fsck.extraHeaderEntry", Some(b"warn"));
        environment.push_config(b"fsck.badEmail", Some(b"ignore"));
        let config = Config::load(&environment, None).unwrap();
        let mut options = Options::new(HashKind::Sha1, true);
        options.apply_config(&config, &environment, "fsck").unwrap();
        assert_eq!(options.effective_type(MsgId::ExtraHeaderEntry), Some(MsgType::Warn));
        assert_eq!(options.effective_type(MsgId::BadEmail), None);
        assert_eq!(options.msg_type(MsgId::ExtraHeaderEntry), MsgType::Warn);
    }

    #[test]
    fn command_line_lists_set_types_and_skip_lists() {
        let scratch = crate::odb::tests::Scratch::new("fsck-list");
        let skip = scratch.path().join("skip");
        let oid = "1".repeat(40);
        std::fs::write(&skip, format!("# comment\n\n{oid} # why\n")).unwrap();
        let mut options = Options::new(HashKind::Sha1, true);
        let list = format!("BADDATE=warn, badEmail:ignore|largePathname=ignore:7,skipList={}", skip.display());
        options.set_msg_types(list.as_bytes()).unwrap();
        assert_eq!(options.msg_type(MsgId::BadDate), MsgType::Warn);
        assert_eq!(options.msg_type(MsgId::BadEmail), MsgType::Ignore);
        assert_eq!((options.msg_type(MsgId::LargePathname), options.max_tree_entry_len()), (MsgType::Ignore, 7));
        assert!(options.skipped(Oid::from_hex(HashKind::Sha1, oid.as_bytes()).as_ref()));
        for (list, text) in [
            ("badDate", "Missing '=': 'baddate'"),
            ("NoSuch=warn", "Unhandled message id: nosuch"),
            ("badDate=loud", "Unknown fsck message type: 'loud'"),
            ("nulInHeader=warn", "Cannot demote nulinheader to warn"),
            ("skiplist", "skiplist requires a path"),
            ("skiplist=/none/x", "could not open object name list: /none/x"),
        ] {
            assert_eq!(options.set_msg_types(list.as_bytes()), Err(Error::fatal(text)));
        }
        assert_eq!(options.set_msg_types(b""), Ok(()));
    }

    #[test]
    fn fatal_messages_cannot_be_demoted() {
        let mut options = Options::new(HashKind::Sha1, true);
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/nonexistent/xgit-fsck-config");
        environment.push_config(b"fsck.nulInHeader", Some(b"warn"));
        let config = Config::load(&environment, None).unwrap();
        let error = options.apply_config(&config, &environment, "fsck").unwrap_err();
        assert!(matches!(error, Error::Fatal(text) if text.starts_with(b"Cannot demote ")));
    }
}
