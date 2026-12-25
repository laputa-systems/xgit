//! What `hook.*` settings say. Ported from upstream `hook.c`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt as _;
use std::thread;

use crate::config::{self, Config, Scope};
use crate::error::message;
use crate::odb::Notices;
use crate::{Error, Result};

use super::is_known;

/// A hook that settings define. Upstream `struct hook_config_cache_entry`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configured {
    pub name: Vec<u8>,
    /// `None` only if the hook is disabled.
    pub command: Option<Vec<u8>>,
    /// Where the setting is that ties the hook to the event.
    pub scope: Scope,
    pub is_disabled: bool,
    /// Whether it may run at the same time as other hooks.
    pub is_parallel: bool,
}

#[derive(Debug, Default)]
pub(super) struct Settings {
    /// By event.
    hooks: BTreeMap<Vec<u8>, Vec<Configured>>,
    /// Events with `hook.<event>.enabled=false`.
    pub disabled_events: BTreeSet<Vec<u8>>,
    pub event_jobs: BTreeMap<Vec<u8>, NonZeroU32>,
    pub jobs: Option<NonZeroU32>,
}

/// A name and the place of the setting that ties it to an event.
type Tie = (Vec<u8>, Scope);

/// Everything as it is read. Upstream `struct hook_all_config_cb`.
#[derive(Default)]
struct Reader {
    commands: BTreeMap<Vec<u8>, Vec<u8>>,
    /// In the order in which the events first appear.
    events: Vec<(Vec<u8>, Vec<Tie>)>,
    disabled: BTreeSet<Vec<u8>>,
    parallel: BTreeMap<Vec<u8>, bool>,
    /// In the order in which the names first appear.
    event_jobs: Vec<(Vec<u8>, NonZeroU32)>,
    jobs: Option<NonZeroU32>,
}

impl Settings {
    /// Upstream `build_hook_config_map`.
    pub fn read(config: &Config, notices: &Notices) -> Result<Self> {
        let mut reader = Reader::default();
        for entry in config.entries() {
            let Some((name, variable)) = config::split_key(&entry.key, "hook") else { continue };
            match (name, &entry.value) {
                (None, Some(value)) if variable == b"jobs" => {
                    reader.jobs = jobs(&entry.key, value, notices).or(reader.jobs);
                }
                (None, _) => {}
                (Some(name), None) if variable == b"enabled" || variable == b"parallel" => {
                    reader.set(name, variable, b"true", entry.scope, notices)?;
                }
                (Some(name), _) => reader.set(name, variable, entry.string()?, entry.scope, notices)?,
            }
        }
        reader.finish(notices)
    }

    /// The hooks of the event in the order they run.
    pub fn hooks(&self, event: &OsStr) -> &[Configured] {
        self.hooks.get(event.as_bytes()).map_or(&[], Vec::as_slice)
    }
}

impl Reader {
    /// Upstream `hook_config_lookup_all`.
    fn set(&mut self, name: &[u8], variable: &[u8], value: &[u8], scope: Scope, notices: &Notices) -> Result<()> {
        match variable {
            b"event" if value.is_empty() => self.events.iter_mut().for_each(|(_, ties)| untie(ties, name)),
            b"event" => {
                if is_known(name) {
                    return Err(Error::Fatal(message([
                        &"hook friendly-name '" as _,
                        &name as _,
                        &"' collides with a known event name; please choose a different friendly-name" as _,
                    ])));
                }
                if name == value {
                    notices.warning(message([
                        &"hook friendly-name '" as _,
                        &name as _,
                        &"' is the same as its event; this may cause ambiguity with hook." as _,
                        &name as _,
                        &".enabled" as _,
                    ]));
                }
                let known = self.events.iter().position(|(event, _)| event == value);
                let at = known.unwrap_or_else(|| {
                    self.events.push((value.to_vec(), Vec::new()));
                    self.events.len() - 1
                });
                let ties = &mut self.events[at].1;
                untie(ties, name);
                ties.push((name.to_vec(), scope));
            }
            b"command" => {
                self.commands.insert(name.to_vec(), value.to_vec());
            }
            b"enabled" => match config::parse_bool(value) {
                Some(false) => {
                    self.disabled.insert(name.to_vec());
                }
                Some(true) => {
                    self.disabled.remove(name);
                }
                None => {}
            },
            b"parallel" => match config::parse_bool(value) {
                Some(is_parallel) => {
                    self.parallel.insert(name.to_vec(), is_parallel);
                }
                None => notices.warning(message([
                    &"hook." as _,
                    &name as _,
                    &".parallel must be a boolean, ignoring: '" as _,
                    &value as _,
                    &"'" as _,
                ])),
            },
            b"jobs" => {
                let key = message([&"hook." as _, &name as _, &".jobs" as _]);
                let Some(jobs) = jobs(&key, value, notices) else { return Ok(()) };
                match self.event_jobs.iter_mut().find(|(event, _)| event == name) {
                    Some(known) => known.1 = jobs,
                    None => self.event_jobs.push((name.to_vec(), jobs)),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether settings use the name for a hook and not for an event. Upstream `is_friendly_name`.
    fn names_hook(&self, name: &[u8]) -> bool {
        self.commands.contains_key(name)
            || self.parallel.get(name) == Some(&true)
            || self.events.iter().any(|(_, ties)| ties.iter().any(|(tied, _)| tied == name))
    }

    fn finish(self, notices: &Notices) -> Result<Settings> {
        let names: Vec<&[u8]> = self.event_jobs.iter().map(|(name, _)| name.as_slice()).collect();
        for name in hash_order(&names) {
            if self.names_hook(name) {
                notices.warning(message([
                    &"hook." as _,
                    &name as _,
                    &".jobs is set but '" as _,
                    &name as _,
                    &"' looks like a hook friendly-name, not an event name; hook.<event>.jobs uses the event \
                      name (e.g. hook.post-receive.jobs), so this setting will be ignored" as _,
                ]));
            }
        }
        let disabled_events = self.disabled.iter().filter(|name| !self.names_hook(name)).cloned().collect();
        let events: BTreeMap<&[u8], &[Tie]> =
            self.events.iter().map(|(event, ties)| (event.as_slice(), ties.as_slice())).collect();
        let names: Vec<&[u8]> = self.events.iter().map(|(event, _)| event.as_slice()).collect();
        let mut hooks = BTreeMap::new();
        for event in hash_order(&names) {
            let ties = events.get(event).copied().unwrap_or_default();
            let configured = ties.iter().map(|tie| self.configured(tie, notices)).collect::<Result<Vec<_>>>()?;
            hooks.insert(event.to_vec(), configured);
        }
        Ok(Settings { hooks, disabled_events, event_jobs: self.event_jobs.into_iter().collect(), jobs: self.jobs })
    }

    fn configured(&self, (name, scope): &Tie, notices: &Notices) -> Result<Configured> {
        let is_disabled = self.disabled.contains(name);
        let command = self.commands.get(name).cloned();
        if command.is_none() && !is_disabled {
            return Err(Error::Fatal(message([
                &"'hook." as _,
                &name.as_slice() as _,
                &".command' must be configured or 'hook." as _,
                &name.as_slice() as _,
                &".event' must be removed; aborting." as _,
            ])));
        }
        if command.is_none() {
            let name = name.as_slice();
            notices.warning(message([&"disabled hook '" as _, &name as _, &"' has no command configured" as _]));
        }
        let is_parallel = self.parallel.get(name) == Some(&true);
        Ok(Configured { name: name.clone(), command, scope: *scope, is_disabled, is_parallel })
    }
}

/// The last hook takes the free place, as in upstream `unsorted_string_list_remove`.
fn untie(ties: &mut Vec<Tie>, name: &[u8]) {
    if let Some(at) = ties.iter().position(|(tied, _)| tied == name) {
        ties.swap_remove(at);
    }
}

/// A number of jobs, -1 being one for each processor. `None` leaves a warning.
fn jobs(key: &[u8], value: &[u8], notices: &Notices) -> Option<NonZeroU32> {
    let number = config::parse_integer(value).and_then(|number| i32::try_from(number).ok());
    let found = number.and_then(jobs_from_number);
    if found.is_none() {
        let expected = if number.is_some() { "a positive integer or -1" } else { "an integer" };
        notices.warning(message([
            &key as _,
            &" must be " as _,
            &expected as _,
            &", ignoring: '" as _,
            &value as _,
            &"'" as _,
        ]));
    }
    found
}

/// `None` for zero and for negative numbers other than -1, which means one for each processor.
pub fn jobs_from_number(number: i32) -> Option<NonZeroU32> {
    if number == -1 {
        let processors = thread::available_parallelism().map_or(1, usize::from);
        return u32::try_from(processors).ok().and_then(NonZeroU32::new);
    }
    u32::try_from(number).ok().and_then(NonZeroU32::new)
}

/// The names, each given once, in the order in which an upstream `strmap` that they were added to
/// visits them. Warnings come in this order, and the first mistake in it is the one reported.
fn hash_order<'n>(names: &[&'n [u8]]) -> Vec<&'n [u8]> {
    let hash = |name: &[u8]| {
        name.iter().fold(0x811c_9dc5_u32, |hash, &byte| hash.wrapping_mul(0x0100_0193) ^ u32::from(byte))
    };
    let mut table: Vec<Vec<(u32, &[u8])>> = vec![Vec::new(); 64];
    // The newest entry of a bucket is visited first, so buckets are kept in reverse.
    let add = |table: &mut Vec<Vec<(u32, &'n [u8])>>, entry: (u32, &'n [u8])| {
        let mask = table.len() - 1;
        table[entry.0 as usize & mask].push(entry);
    };
    for (count, name) in names.iter().enumerate() {
        add(&mut table, (hash(name), name));
        if count + 1 > table.len() * 80 / 100 {
            let mut larger = vec![Vec::new(); table.len() * 4];
            table.iter().flat_map(|bucket| bucket.iter().rev()).for_each(|&entry| add(&mut larger, entry));
            table = larger;
        }
    }
    table.iter().flat_map(|bucket| bucket.iter().rev()).map(|&(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_in_the_order_of_a_hash_table() {
        let names: Vec<Vec<u8>> = (b'a'..=b'h').map(|byte| vec![byte]).collect();
        let names: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        let ordered = hash_order(&names);
        let mask = |name: &&[u8]| (0x811c_9dc5_u32.wrapping_mul(0x0100_0193) ^ u32::from(name[0])) & 63;
        assert!(ordered.is_sorted_by_key(mask));
        assert_eq!(ordered.len(), names.len());
    }

    #[test]
    fn a_table_that_grows_keeps_every_name() {
        let names: Vec<Vec<u8>> = (0..300).map(|number| format!("event-{number}").into_bytes()).collect();
        let names: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        let mut ordered = hash_order(&names);
        ordered.sort_unstable();
        let mut expected = names.clone();
        expected.sort_unstable();
        assert_eq!(ordered, expected);
    }
}
