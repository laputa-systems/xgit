//! `core.fsync` and `core.fsyncMethod`: which new files must reach the disk before they
//! replace what a reader may see.

use std::fs::File;
use std::io;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::Result;

/// The parts of a repository that `core.fsync` can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Component {
    LooseObject = 1 << 0,
    Pack = 1 << 1,
    PackMetadata = 1 << 2,
    CommitGraph = 1 << 3,
    Index = 1 << 4,
    Reference = 1 << 5,
    ObjectMap = 1 << 6,
}

const LOOSE: u8 = Component::LooseObject as u8;
const OBJECTS: u8 = LOOSE | Component::Pack as u8;
const DERIVED: u8 = Component::PackMetadata as u8 | Component::CommitGraph as u8;
const COMMITTED: u8 = OBJECTS | Component::Reference as u8;
const ADDED: u8 = COMMITTED | Component::Index as u8;
const DEFAULT: u8 = (OBJECTS | DERIVED) & !LOOSE;

const NAMES: &[(&[u8], u8)] = &[
    (b"loose-object", LOOSE),
    (b"pack", Component::Pack as u8),
    (b"pack-metadata", Component::PackMetadata as u8),
    (b"commit-graph", Component::CommitGraph as u8),
    (b"index", Component::Index as u8),
    (b"objects", OBJECTS),
    (b"reference", Component::Reference as u8),
    (b"derived-metadata", DERIVED),
    (b"committed", COMMITTED),
    (b"added", ADDED),
    (b"all", ADDED | DERIVED | Component::ObjectMap as u8),
];

/// How hard one invocation tries to make its files survive a power failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Durability {
    components: u8,
    /// `writeout-only`: hand the pages to the drive without flushing its cache.
    writeout_only: bool,
}

impl Durability {
    /// Warnings about unknown values go to `notices`. `batch` syncs each file by itself, which
    /// promises no less than upstream's single flush at the end.
    pub fn from_config(config: &Config, environment: &Environment, notices: &Notices) -> Result<Self> {
        let mut durability = Self { components: DEFAULT, writeout_only: false };
        let mut every_object = None;
        for entry in config.entries() {
            match entry.key.as_slice() {
                b"core.fsync" => durability.components = components(entry.string()?, notices),
                b"core.fsyncmethod" => match entry.string()? {
                    b"fsync" | b"batch" => durability.writeout_only = false,
                    b"writeout-only" => durability.writeout_only = true,
                    other => notices.warning(message([
                        &"ignoring unknown core.fsyncMethod value '" as _,
                        &other as _,
                        &"'" as _,
                    ])),
                },
                b"core.fsyncobjectfiles" => {
                    if every_object.is_none() {
                        notices.warning("core.fsyncObjectFiles is deprecated; use core.fsync instead");
                    }
                    every_object = Some(entry.flag()?);
                }
                _ => {}
            }
        }
        if every_object == Some(true) {
            durability.components |= LOOSE;
        }
        if !environment.flag("GIT_TEST_FSYNC", true)? {
            durability.components = 0;
        }
        Ok(durability)
    }

    /// Syncs a finished file when the settings cover its kind.
    pub fn sync(self, component: Component, file: &File) -> io::Result<()> {
        if !self.covers(component) {
            return Ok(());
        }
        if self.writeout_only && cfg!(target_vendor = "apple") {
            return Ok(rustix::fs::fsync(file)?);
        }
        file.sync_all()
    }

    pub(crate) fn covers(self, component: Component) -> bool {
        self.components & component as u8 != 0
    }
}

/// Upstream `parse_fsync_components`, which also accepts any prefix of a name.
fn components(mut text: &[u8], notices: &Notices) -> u8 {
    let mut current = DEFAULT;
    let mut positive = 0;
    let mut negative = 0;
    loop {
        let start = text.iter().position(|byte| !b", \t\n\r".contains(byte)).unwrap_or(text.len());
        text = &text[start..];
        let end = text.iter().position(|&byte| byte == b',').unwrap_or(text.len());
        let (mut name, rest) = text.split_at(end);
        if text == b"none" {
            current = 0;
            break;
        }
        let negated = name.first() == Some(&b'-');
        if negated {
            name = &name[1..];
            if name.is_empty() {
                notices.warning("invalid value for variable core.fsync");
            }
        }
        if name.is_empty() {
            break;
        }
        let mut bits = 0;
        for (known, component) in NAMES {
            if known.starts_with(name) {
                bits |= component;
            }
        }
        if bits == 0 {
            notices.warning(message([
                &"ignoring unknown core.fsync component '" as _,
                &name as _,
                &"'" as _,
            ]));
        }
        if negated {
            negative |= bits;
        } else {
            positive |= bits;
        }
        text = rest;
    }
    (current & !negative) | positive
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::Notice;

    fn load(pairs: &[(&[u8], &[u8])]) -> (Durability, Vec<Notice>) {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        for (name, value) in pairs {
            environment.push_config(name, Some(value));
        }
        let config = Config::load(&environment, None).unwrap();
        let notices = Notices::default();
        let durability = Durability::from_config(&config, &environment, &notices).unwrap();
        (durability, notices.take())
    }

    #[test]
    fn components_combine_like_upstream() {
        let covered = |value: &str| load(&[(b"core.fsync", value.as_bytes())]).0.components;
        assert_eq!(load(&[]).0.components, DEFAULT);
        assert_eq!(covered("none"), 0);
        assert_eq!(covered("reference"), DEFAULT | Component::Reference as u8);
        assert_eq!(covered("all,-loose-object"), DEFAULT | 0x7f);
        assert_eq!(covered("-pack"), DEFAULT & !(Component::Pack as u8 | Component::PackMetadata as u8));
        assert_eq!(covered("added, none"), ADDED);
        assert_eq!(covered("loose"), DEFAULT | LOOSE);
    }

    #[test]
    fn unknown_values_warn_and_change_nothing() {
        let (durability, notices) = load(&[(b"core.fsync", b"bogus"), (b"core.fsyncMethod", b"hope")]);
        assert_eq!(durability, load(&[]).0);
        assert_eq!(
            notices,
            [
                Notice::Warning(b"ignoring unknown core.fsync component 'bogus'".to_vec()),
                Notice::Warning(b"ignoring unknown core.fsyncMethod value 'hope'".to_vec()),
            ]
        );
    }

    #[test]
    fn the_deprecated_switch_covers_loose_objects() {
        let (durability, notices) = load(&[(b"core.fsyncObjectFiles", b"true")]);
        assert!(durability.covers(Component::LooseObject));
        assert_eq!(notices.len(), 1);
        assert!(!load(&[]).0.covers(Component::LooseObject));
    }
}
