//! Hints that a setting can turn off.

use std::io::IsTerminal as _;

use crate::color::{self, ColorBool};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::{Notice, Notices};
use crate::{Error, Result};

macro_rules! topics {
    ($($topic:ident $name:literal,)*) => {
        /// What a hint is about. `advice.<name>` turns it off.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Topic {
            $($topic,)*
        }

        impl Topic {
            pub const ALL: &[Self] = &[$(Self::$topic,)*];

            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$topic => $name,)*
                }
            }
        }
    };
}

topics! {
    AddEmbeddedRepo "addEmbeddedRepo",
    AddEmptyPathspec "addEmptyPathspec",
    AddIgnoredFile "addIgnoredFile",
    AmbiguousFetchRefspec "ambiguousFetchRefspec",
    AmWorkDir "amWorkDir",
    CheckoutAmbiguousRemoteBranchName "checkoutAmbiguousRemoteBranchName",
    CommitBeforeMerge "commitBeforeMerge",
    DefaultBranchName "defaultBranchName",
    DetachedHead "detachedHead",
    Diverging "diverging",
    FetchSetHeadWarn "fetchRemoteHEADWarn",
    FetchShowForcedUpdates "fetchShowForcedUpdates",
    ForceDeleteBranch "forceDeleteBranch",
    GraftFileDeprecated "graftFileDeprecated",
    HistoryUpdateRefs "historyUpdateRefs",
    IgnoredHook "ignoredHook",
    ImplicitIdentity "implicitIdentity",
    MergeConflict "mergeConflict",
    NestedTag "nestedTag",
    ObjectNameWarning "objectNameWarning",
    PushAlreadyExists "pushAlreadyExists",
    PushFetchFirst "pushFetchFirst",
    PushNeedsForce "pushNeedsForce",
    PushNonFfCurrent "pushNonFFCurrent",
    PushNonFfMatching "pushNonFFMatching",
    PushRefNeedsUpdate "pushRefNeedsUpdate",
    PushRepoLooksLikeRef "pushRepoLooksLikeRef",
    PushUnqualifiedRefName "pushUnqualifiedRefName",
    PushUpdateRejected "pushUpdateRejected",
    PushNonFastForward "pushNonFastForward",
    RebaseTodoError "rebaseTodoError",
    RefSyntax "refSyntax",
    ResetNoRefresh "resetNoRefresh",
    ResolveConflict "resolveConflict",
    RmHints "rmHints",
    SequencerInUse "sequencerInUse",
    SetUpstreamFailure "setUpstreamFailure",
    SkippedCherryPicks "skippedCherryPicks",
    SparseIndexExpanded "sparseIndexExpanded",
    StatusAheadBehindWarning "statusAheadBehindWarning",
    StatusHints "statusHints",
    StatusUoption "statusUoption",
    SubmodulesNotUpdated "submodulesNotUpdated",
    SubmoduleAlternateErrorStrategyDie "submoduleAlternateErrorStrategyDie",
    SubmoduleMergeConflict "submoduleMergeConflict",
    SuggestDetachingHead "suggestDetachingHead",
    UpdateSparsePath "updateSparsePath",
    WaitingForEditor "waitingForEditor",
    WorktreeAddOrphan "worktreeAddOrphan",
}

/// The settings for hints, checked. Upstream `git_default_advice_config`.
#[derive(Clone, Debug)]
pub struct Advice {
    is_on: bool,
    /// What the user chose for a topic. The last choice counts.
    choices: Vec<(Topic, bool)>,
    hint: Vec<u8>,
    reset: Vec<u8>,
}

impl Advice {
    pub fn load(environment: &Environment, config: &Config) -> Result<Self> {
        let (mut hint, mut reset) = (b"\x1b[33m".to_vec(), b"\x1b[m".to_vec());
        let mut when = ColorBool::Auto;
        let mut choices = Vec::new();
        for entry in config.entries() {
            if entry.key == b"color.advice" {
                when = ColorBool::from_entry(entry)?;
            } else if let Some(slot) = entry.key.strip_prefix(b"color.advice.") {
                let color = match slot.to_ascii_lowercase().as_slice() {
                    b"hint" => &mut hint,
                    b"reset" => &mut reset,
                    _ => continue,
                };
                let value = entry.string()?;
                *color = color::parse(value).ok_or_else(|| Error::Failed {
                    message: message([
                        &"invalid color value: " as _,
                        &value as _,
                        &"\nfatal: " as _,
                        &entry.refusal() as _,
                    ]),
                    status: 128,
                })?;
            } else if let Some(name) = entry.key.strip_prefix(b"advice.")
                && let Some(topic) = Topic::ALL.iter().find(|topic| name.eq_ignore_ascii_case(topic.name().as_bytes()))
            {
                choices.push((*topic, entry.flag()?));
            }
        }
        // A pager reads standard output, so only a terminal counts here.
        let is_colored = when == ColorBool::Always
            || (std::io::stderr().is_terminal() && when.wants_color(environment, true)?);
        if !is_colored {
            hint.clear();
            reset.clear();
        }
        Ok(Self { is_on: environment.flag("GIT_ADVICE", true)?, choices, hint, reset })
    }

    fn choice(&self, topic: Topic) -> Option<bool> {
        self.choices.iter().rev().find(|(chosen, _)| *chosen == topic).map(|&(_, is_on)| is_on)
    }

    /// Upstream `advice_enabled`.
    pub fn is_enabled(&self, topic: Topic) -> bool {
        let is_enabled = |topic| self.choice(topic).unwrap_or(true);
        self.is_on
            && is_enabled(topic)
            && (topic != Topic::PushUpdateRejected || is_enabled(Topic::PushNonFastForward))
    }

    /// Records a hint unless it is turned off. One the user has not asked for says how to turn it
    /// off. Upstream `advise_if_enabled`.
    pub fn give(&self, topic: Topic, text: &[u8], notices: &Notices) {
        if !self.is_enabled(topic) {
            return;
        }
        let mut text = text.to_vec();
        if self.choice(topic).is_none() {
            let name = topic.name();
            let instructions = format!("\nDisable this message with \"git config set --global advice.{name} false\"");
            text.extend_from_slice(instructions.as_bytes());
        }
        self.write_hints(&text, notices);
    }

    /// Records hints without the turn-off instructions, for callers that checked the settings.
    /// Upstream `advise`.
    pub fn advise(&self, text: &[u8], notices: &Notices) {
        self.write_hints(text, notices);
    }

    fn write_hints(&self, text: &[u8], notices: &Notices) {
        for line in text.strip_suffix(b"\n").unwrap_or(text).split(|&byte| byte == b'\n') {
            let space = if line.is_empty() { "" } else { " " };
            let parts = [&self.hint as _, &"hint:" as _, &space as _, &line as _, &self.reset as _];
            notices.push(Notice::Plain(message(parts)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(settings: &[(&str, &str)], topic: Topic) -> Result<String> {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        for (name, value) in settings {
            environment.push_config(name.as_bytes(), Some(value.as_bytes()));
        }
        let config = Config::load(&environment, None)?;
        let notices = Notices::default();
        Advice::load(&environment, &config)?.give(topic, b"one\n\n\ttwo\n", &notices);
        let mut out = Vec::new();
        notices.write_to(&mut out).unwrap();
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn hints_follow_their_settings() {
        let plain = "hint: one\nhint:\nhint: \ttwo\n";
        let instructions = "hint:\nhint: Disable this message with \"git config set --global advice.nestedTag false\"\n";
        let never = ("color.advice", "never");
        assert_eq!(given(&[never], Topic::NestedTag).unwrap(), format!("{plain}{instructions}"));
        assert_eq!(given(&[never, ("advice.nestedtag", "true")], Topic::NestedTag).unwrap(), plain);
        assert_eq!(given(&[("advice.nestedTag", "false")], Topic::NestedTag).unwrap(), "");
        assert_eq!(given(&[("advice.pushNonFastForward", "false")], Topic::PushUpdateRejected).unwrap(), "");
        assert!(given(&[("advice.nestedTag", "maybe")], Topic::RmHints).is_err());
        assert_eq!(given(&[("advice.unknown", "maybe"), ("advice.rmHints", "false")], Topic::RmHints).unwrap(), "");
    }

    #[test]
    fn hints_can_have_colors() {
        let on = [("color.advice", "always"), ("advice.rmHints", "true")];
        let expected = "\x1b[33mhint: one\x1b[m\n\x1b[33mhint:\x1b[m\n\x1b[33mhint: \ttwo\x1b[m\n";
        assert_eq!(given(&on, Topic::RmHints).unwrap(), expected);
        let red = [&on[..], &[("color.advice.hint", "red")]].concat();
        assert_eq!(given(&red, Topic::RmHints).unwrap(), expected.replace("[33m", "[31m"));
        assert!(given(&[("color.advice.hint", "no-such-color")], Topic::RmHints).is_err());
    }
}
