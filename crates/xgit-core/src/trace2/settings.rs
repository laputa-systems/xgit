//! Where traces go and what they hold. Ported from upstream `trace2/tr2_sysenv.c`.

use std::os::unix::ffi::OsStrExt as _;

use crate::config::{Config, Scope, global_config_paths, system_config_path};
use crate::environment::Environment;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Setting {
    ConfigParameters,
    EnvironmentVariables,
    DestinationDebug,
    Normal,
    NormalBrief,
    Event,
    EventBrief,
    EventNesting,
    Perf,
    PerfBrief,
    MaxFiles,
}

const NAMES: [(Setting, &str, &str); 11] = [
    (Setting::ConfigParameters, "GIT_TRACE2_CONFIG_PARAMS", "trace2.configparams"),
    (Setting::EnvironmentVariables, "GIT_TRACE2_ENV_VARS", "trace2.envvars"),
    (Setting::DestinationDebug, "GIT_TRACE2_DST_DEBUG", "trace2.destinationdebug"),
    (Setting::Normal, "GIT_TRACE2", "trace2.normaltarget"),
    (Setting::NormalBrief, "GIT_TRACE2_BRIEF", "trace2.normalbrief"),
    (Setting::Event, "GIT_TRACE2_EVENT", "trace2.eventtarget"),
    (Setting::EventBrief, "GIT_TRACE2_EVENT_BRIEF", "trace2.eventbrief"),
    (Setting::EventNesting, "GIT_TRACE2_EVENT_NESTING", "trace2.eventnesting"),
    (Setting::Perf, "GIT_TRACE2_PERF", "trace2.perftarget"),
    (Setting::PerfBrief, "GIT_TRACE2_PERF_BRIEF", "trace2.perfbrief"),
    (Setting::MaxFiles, "GIT_TRACE2_MAX_FILES", "trace2.maxfiles"),
];

impl Setting {
    /// The name that messages use, also for a value that came from a config file.
    pub(super) fn variable(self) -> &'static str {
        NAMES.iter().find(|(setting, ..)| *setting == self).map_or("", |(_, variable, _)| variable)
    }
}

/// The settings that have a value. None of the values is empty when it comes from a variable.
#[derive(Debug, Default)]
pub(super) struct Settings {
    values: Vec<(Setting, Vec<u8>)>,
}

impl Settings {
    /// Reads the system and global configuration, which the environment overrides. Repository
    /// and command-line configuration must not decide where traces go. A file that cannot be
    /// read is left for the command itself to report.
    pub(super) fn load(environment: &Environment) -> Self {
        let mut paths = Vec::new();
        if !environment.flag("GIT_CONFIG_NOSYSTEM", false).unwrap_or(false) {
            paths.push(system_config_path(environment));
        }
        paths.extend(global_config_paths(environment));
        let mut settings = Self::default();
        for path in paths {
            let Ok(config) = Config::from_file(environment, &path, Scope::Global) else { continue };
            for entry in config.entries() {
                let known = NAMES.iter().find(|(.., key)| entry.key == key.as_bytes());
                if let (Some((setting, ..)), Some(value)) = (known, &entry.value) {
                    settings.set(*setting, value);
                }
            }
        }
        for (setting, variable, _) in NAMES {
            if let Some(value) = environment.get(variable).filter(|value| !value.is_empty()) {
                settings.set(setting, value.as_bytes());
            }
        }
        settings
    }

    fn set(&mut self, setting: Setting, value: &[u8]) {
        self.values.retain(|(known, _)| *known != setting);
        self.values.push((setting, value.to_vec()));
    }

    pub(super) fn get(&self, setting: Setting) -> Option<&[u8]> {
        self.values.iter().find(|(known, _)| *known == setting).map(|(_, value)| value.as_slice())
    }

    /// A count, read as C `atoi` does; `None` when it is unset or negative.
    pub(super) fn number(&self, setting: Setting) -> Option<usize> {
        leading_number(self.get(setting)?)
    }

    pub(super) fn any_target(&self) -> bool {
        [Setting::Normal, Setting::Perf, Setting::Event].into_iter().any(|target| self.get(target).is_some())
    }

    /// Whether the user wants to hear why a target is not used.
    pub(super) fn warns(&self) -> bool {
        self.number(Setting::DestinationDebug).is_some_and(|level| level > 0)
    }
}

fn leading_number(text: &[u8]) -> Option<usize> {
    let text = text.trim_ascii_start();
    let digits = text.strip_prefix(b"+").or_else(|| text.strip_prefix(b"-")).unwrap_or(text);
    let digits = digits.iter().take_while(|byte| byte.is_ascii_digit());
    let number = digits.fold(0_usize, |sum, byte| sum.saturating_mul(10).saturating_add(usize::from(byte - b'0')));
    (number == 0 || !text.starts_with(b"-")).then_some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_like_atoi() {
        let cases: [(&[u8], _); 6] =
            [(b" 12x", Some(12)), (b"+3", Some(3)), (b"-3", None), (b"-0", Some(0)), (b"x", Some(0)), (b"", Some(0))];
        for (text, expected) in cases {
            assert_eq!(leading_number(text), expected);
        }
    }
}
