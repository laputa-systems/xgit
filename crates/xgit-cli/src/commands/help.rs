//! `git help`: display help information about Git. Ported from upstream `builtin/help.c`.

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use xgit_core::config::Config;
use xgit_core::error::errno_text;
use xgit_core::help::{self, Format, Listing, Unknown};
use xgit_core::odb::Notices;
use xgit_core::run_command::{ChildProcess, Stream};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    All,
    ExternalCommands,
    Aliases,
    ExcludeGuides,
    Man,
    Web,
    Info,
    Verbose,
    Guides,
    UserInterfaces,
    DeveloperInterfaces,
    Config,
    ConfigForCompletion,
    ConfigSectionsForCompletion,
    AliasesForCompletion,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git help [-a|--all] [--[no-]verbose] [--[no-]external-commands] [--[no-]aliases]",
        "git help [[-i|--info] [-m|--man] [-w|--web]] [<command>|<doc>]",
        "git help [-g|--guides]",
        "git help [-c|--config]",
        "git help [--user-interfaces]",
        "git help [--developer-interfaces]",
    ],
    options: &[
        Opt::new(Id::All, "a", "all", "print all available commands").mode(),
        Opt::new(Id::ExternalCommands, "", "external-commands", "show external commands in --all"),
        Opt::new(Id::Aliases, "", "aliases", "show aliases in --all"),
        Opt::new(Id::ExcludeGuides, "", "exclude-guides", "exclude guides").hidden(),
        Opt::new(Id::Man, "m", "man", "show man page"),
        Opt::new(Id::Web, "w", "web", "show manual in web browser"),
        Opt::new(Id::Info, "i", "info", "show info page"),
        Opt::new(Id::Verbose, "v", "verbose", "print command description"),
        Opt::new(Id::Guides, "g", "guides", "print list of useful guides").mode(),
        Opt::new(
            Id::UserInterfaces,
            "",
            "user-interfaces",
            "print list of user-facing repository, command and file interfaces",
        )
        .mode(),
        Opt::new(
            Id::DeveloperInterfaces,
            "",
            "developer-interfaces",
            "print list of file formats, protocols and other developer interfaces",
        )
        .mode(),
        Opt::new(Id::Config, "c", "config", "print all configuration variable names").mode(),
        Opt::new(Id::ConfigForCompletion, "", "config-for-completion", "").mode().hidden(),
        Opt::new(Id::ConfigSectionsForCompletion, "", "config-sections-for-completion", "").mode().hidden(),
        Opt::new(Id::AliasesForCompletion, "", "aliases-for-completion", "").mode().hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Debug)]
struct Options {
    mode: Option<Id>,
    external_commands: Option<bool>,
    aliases: Option<bool>,
    exclude_guides: bool,
    format: Option<Format>,
    verbose: bool,
}

impl Options {
    fn fold(events: &[Event<Id>]) -> Self {
        let mut options = Self {
            mode: None,
            external_commands: None,
            aliases: None,
            exclude_guides: false,
            format: None,
            verbose: true,
        };
        for event in events {
            let enabled = !event.negated;
            match event.id {
                Id::All
                | Id::Guides
                | Id::UserInterfaces
                | Id::DeveloperInterfaces
                | Id::Config
                | Id::ConfigForCompletion
                | Id::ConfigSectionsForCompletion
                | Id::AliasesForCompletion => options.mode = Some(event.id),
                Id::ExternalCommands => options.external_commands = Some(enabled),
                Id::Aliases => options.aliases = Some(enabled),
                Id::ExcludeGuides => options.exclude_guides = enabled,
                Id::Man => options.format = enabled.then_some(Format::Man),
                Id::Web => options.format = enabled.then_some(Format::Web),
                Id::Info => options.format = enabled.then_some(Format::Info),
                Id::Verbose => options.verbose = enabled,
            }
        }
        options
    }
}

fn mode_name(mode: Id) -> &'static str {
    match mode {
        Id::All => "--all",
        Id::Guides => "--guides",
        Id::UserInterfaces => "--user-interfaces",
        Id::DeveloperInterfaces => "--developer-interfaces",
        Id::Config => "--config",
        Id::ConfigForCompletion => "--config-for-completion",
        Id::ConfigSectionsForCompletion => "--config-sections-for-completion",
        Id::AliasesForCompletion => "--aliases-for-completion",
        _ => "",
    }
}

fn usage_fatal(text: &str) -> Error {
    let mut message = format!("fatal: {text}\n\n").into_bytes();
    if let Error::Usage { text, .. } = SYNTAX.misuse(None) {
        message.extend_from_slice(&text);
    }
    Error::Usage { text: message, requested: false }
}

fn opt_mode_usage(arguments: &[OsString], mode: Id, format: Option<Format>) -> Result<()> {
    if !arguments.is_empty() {
        let name = mode_name(mode);
        return Err(usage_fatal(&format!(
            "the '{name}' option doesn't take any non-option arguments"
        )));
    }
    if let Some(format) = format {
        let opt = match format {
            Format::Man => "--man",
            Format::Info => "--info",
            Format::Web => "--web",
        };
        return Err(usage_fatal(&format!(
            "options '{}' and '{opt}' cannot be used together",
            mode_name(mode)
        )));
    }
    Ok(())
}

fn write_stderr(bytes: &[u8]) {
    let _ = std::io::stderr().lock().write_all(bytes);
}

fn exec_path(context: &Context<'_>) -> Result<Option<PathBuf>> {
    if let Some(path) = context.environment.get("GIT_EXEC_PATH").filter(|path| !path.is_empty()) {
        return Ok(Some(PathBuf::from(path)));
    }
    let path = help::installation_path("libexec/git-core")?;
    Ok(Some(PathBuf::from(OsString::from_vec(path))))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = Options::fold(&parsed.events);
    if options.mode != Some(Id::All) && (options.external_commands.is_some() || options.aliases.is_some()) {
        return Err(usage_fatal(
            "the '--no-[external-commands|aliases]' options can only be used with '--all'",
        ));
    }
    match options.mode {
        Some(Id::All) => {
            opt_mode_usage(&parsed.arguments, Id::All, options.format)?;
            let directory = context.directory()?.to_owned();
            let exec = exec_path(context)?;
            let config = Config::load_early(&context.environment, &directory)?;
            if options.verbose {
                let text = help::all_commands_help(
                    &config,
                    &context.environment,
                    exec.as_deref(),
                    options.external_commands.unwrap_or(true),
                    options.aliases.unwrap_or(true),
                )?;
                context.write(&text)?;
            } else {
                let text = help::all_commands_no_verbose(&context.environment, &config, exec.as_deref())?;
                context.write(&text)?;
            }
            return Ok(0);
        }
        Some(Id::Guides) => {
            opt_mode_usage(&parsed.arguments, Id::Guides, options.format)?;
            context.write(&help::guides_help())?;
            return Ok(0);
        }
        Some(Id::UserInterfaces) => {
            opt_mode_usage(&parsed.arguments, Id::UserInterfaces, options.format)?;
            context.write(&help::user_interfaces_help())?;
            return Ok(0);
        }
        Some(Id::DeveloperInterfaces) => {
            opt_mode_usage(&parsed.arguments, Id::DeveloperInterfaces, options.format)?;
            context.write(&help::developer_interfaces_help())?;
            return Ok(0);
        }
        Some(Id::Config) => {
            opt_mode_usage(&parsed.arguments, Id::Config, options.format)?;
            context.write(&help::config_listing(Listing::Human))?;
            context.write(b"\n'git help config' for more information\n")?;
            return Ok(0);
        }
        Some(Id::ConfigForCompletion) => {
            opt_mode_usage(&parsed.arguments, Id::ConfigForCompletion, options.format)?;
            context.write(&help::config_listing(Listing::Vars))?;
            return Ok(0);
        }
        Some(Id::ConfigSectionsForCompletion) => {
            opt_mode_usage(&parsed.arguments, Id::ConfigSectionsForCompletion, options.format)?;
            context.write(&help::config_listing(Listing::Sections))?;
            return Ok(0);
        }
        Some(Id::AliasesForCompletion) => {
            opt_mode_usage(&parsed.arguments, Id::AliasesForCompletion, options.format)?;
            let directory = context.directory()?.to_owned();
            let config = Config::load_early(&context.environment, &directory)?;
            context.write(&help::aliases_for_completion(&config)?)?;
            return Ok(0);
        }
        _ => {}
    }

    let Some(first) = parsed.arguments.first() else {
        context.write(&help::common_help())?;
        return Ok(0);
    };
    show_documentation(context, &options, first.as_os_str())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingKind {
    Path,
    Cmd,
}

impl SettingKind {
    fn parse(name: &[u8]) -> Option<Self> {
        match name {
            b"path" => Some(Self::Path),
            b"cmd" => Some(Self::Cmd),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Cmd => "cmd",
        }
    }
}

#[derive(Debug, Default)]
struct Settings {
    format: Option<Format>,
    html_path: Option<Vec<u8>>,
    viewers: Vec<Vec<u8>>,
    viewer_info: Vec<(Vec<u8>, Vec<u8>)>,
}

fn warning(parts: &[&[u8]]) {
    let mut text = b"warning: ".to_vec();
    for part in parts {
        text.extend_from_slice(part);
    }
    text.push(b'\n');
    write_stderr(&text);
}

fn supported_viewer(name: &[u8]) -> bool {
    ["man", "woman", "konqueror"]
        .iter()
        .any(|tool| tool.len() >= name.len() && tool.as_bytes()[..name.len()].eq_ignore_ascii_case(name))
}

impl Settings {
    fn read(config: &Config) -> Result<Self> {
        let mut settings = Self::default();
        for entry in config.entries() {
            let key = entry.key.as_slice();
            if key == b"help.format" {
                settings.format = Some(help::parse_format(entry.string()?)?);
            } else if key == b"help.htmlpath" {
                settings.html_path = Some(entry.string()?.to_vec());
            } else if key == b"man.viewer" {
                settings.viewers.push(entry.string()?.to_vec());
            } else if let Some(rest) = key.strip_prefix(b"man.")
                && let Some(dot) = rest.iter().rposition(|&byte| byte == b'.')
            {
                let name = &rest[..dot];
                let Some(kind) = SettingKind::parse(&rest[dot + 1..]) else { continue };
                let value = entry.string()?.to_vec();
                match (kind, supported_viewer(name)) {
                    (SettingKind::Path, true) | (SettingKind::Cmd, false) => {
                        settings.viewer_info.push((name.to_vec(), value));
                    }
                    (SettingKind::Path, false) => warning(&[
                        b"'",
                        name,
                        b"': path for unsupported man viewer.\nPlease consider using 'man.<tool>.cmd' instead.",
                    ]),
                    (SettingKind::Cmd, true) => warning(&[
                        b"'",
                        name,
                        b"': cmd for supported man viewer.\nPlease consider using 'man.<tool>.path' instead.",
                    ]),
                }
            }
        }
        Ok(settings)
    }

    fn viewer_info(&self, name: &[u8]) -> Option<&[u8]> {
        self.viewer_info
            .iter()
            .rev()
            .find(|(tool, _)| tool.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }
}

fn first_word(alias: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    let mut first = Vec::new();
    let mut collecting = true;
    let mut quoted = 0_u8;
    let mut at = 0;
    while at < alias.len() {
        let byte = alias[at];
        if quoted == 0 && xgit_core::ctype::is_space(byte) {
            collecting = false;
            at += 1;
            while at < alias.len() && xgit_core::ctype::is_space(alias[at]) {
                at += 1;
            }
        } else if quoted == 0 && (byte == b'\'' || byte == b'"') {
            quoted = byte;
            at += 1;
        } else if quoted != 0 && byte == quoted {
            quoted = 0;
            at += 1;
        } else {
            let mut copied = byte;
            if byte == b'\\' && quoted != b'\'' {
                at += 1;
                if at >= alias.len() {
                    return Err("cmdline ends with \\");
                }
                copied = alias[at];
            }
            if collecting {
                first.push(copied);
            }
            at += 1;
        }
    }
    if quoted != 0 {
        return Err("unclosed quote");
    }
    Ok(first)
}

fn aliased_line(command: &[u8], alias: &[u8]) -> Vec<u8> {
    let mut text = b"'".to_vec();
    text.extend_from_slice(command);
    text.extend_from_slice(b"' is aliased to '");
    text.extend_from_slice(alias);
    text.extend_from_slice(b"'\n");
    text
}

fn show_documentation(context: &mut Context<'_>, options: &Options, first: &OsStr) -> Result<u8> {
    let directory = context.directory()?.to_owned();
    let config = context.config()?;
    let settings = Settings::read(&config)?;
    let format = options.format.or(settings.format).unwrap_or(Format::Man);
    let exec = exec_path(context)?;
    let mut command = first.as_bytes().to_vec();
    if !help::is_git_command(&command, &context.environment, exec.as_deref()) {
        let early = Config::load_early(&context.environment, &directory)?;
        if let Some(alias) = help::alias_lookup(&early, &command)? {
            let line = aliased_line(&command, &alias);
            if !options.exclude_guides || alias.starts_with(b"!") {
                context.write(&line)?;
                return Ok(0);
            }
            write_stderr(&line);
            let word = first_word(&alias).map_err(|reason| {
                let mut text = b"bad alias.".to_vec();
                text.extend_from_slice(&command);
                text.extend_from_slice(b" string: ");
                text.extend_from_slice(reason.as_bytes());
                Error::fatal(text)
            })?;
            command = word;
        } else if options.exclude_guides {
            match help::unknown_command(&context.environment, &directory, exec.as_deref(), &command)? {
                Unknown::Exit { stderr } => {
                    write_stderr(&stderr);
                    return Ok(1);
                }
                Unknown::Assumed { stderr, command: assumed } => {
                    write_stderr(&stderr);
                    command = assumed;
                }
            }
        }
    }
    let page = help::page_name(&command, &context.environment, exec.as_deref());
    match format {
        Format::Man => show_man_page(context, &settings, &page),
        Format::Info => show_info_page(context, &page),
        Format::Web => show_html_page(context, &config, &settings, &page),
    }
}

fn config_value(config: &Config, key: &[u8]) -> Option<Vec<u8>> {
    config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key == key)
        .and_then(|entry| entry.value.clone())
}

fn browser_setting(config: &Config, tool: &[u8], setting: SettingKind) -> Option<Vec<u8>> {
    let mut key = b"browser.".to_vec();
    key.extend_from_slice(tool);
    key.push(b'.');
    key.extend_from_slice(setting.name().as_bytes());
    config_value(config, &key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowserKind {
    Firefox,
    Iceweasel,
    Seamonkey,
    Iceape,
    Chrome,
    GoogleChrome,
    Chromium,
    ChromiumBrowser,
    Konqueror,
    Opera,
    W3m,
    Elinks,
    Links,
    Lynx,
    Dillo,
    Open,
    Start,
    Cygstart,
    XdgOpen,
}

impl BrowserKind {
    const ALL: &'static [Self] = &[
        Self::Firefox,
        Self::Iceweasel,
        Self::Seamonkey,
        Self::Iceape,
        Self::Chrome,
        Self::GoogleChrome,
        Self::Chromium,
        Self::ChromiumBrowser,
        Self::Konqueror,
        Self::Opera,
        Self::W3m,
        Self::Elinks,
        Self::Links,
        Self::Lynx,
        Self::Dillo,
        Self::Open,
        Self::Start,
        Self::Cygstart,
        Self::XdgOpen,
    ];
    const DISPLAY: &'static [Self] = &[
        Self::Firefox,
        Self::Iceweasel,
        Self::GoogleChrome,
        Self::Chrome,
        Self::Chromium,
        Self::ChromiumBrowser,
        Self::Konqueror,
        Self::Opera,
        Self::Seamonkey,
        Self::Iceape,
        Self::W3m,
        Self::Elinks,
        Self::Links,
        Self::Lynx,
        Self::Dillo,
        Self::XdgOpen,
    ];
    const NO_DISPLAY: &'static [Self] = &[Self::W3m, Self::Elinks, Self::Links, Self::Lynx];

    fn parse(name: &[u8]) -> Option<Self> {
        Self::ALL.iter().copied().find(|browser| browser.name() == name)
    }

    fn name(self) -> &'static [u8] {
        match self {
            Self::Firefox => b"firefox",
            Self::Iceweasel => b"iceweasel",
            Self::Seamonkey => b"seamonkey",
            Self::Iceape => b"iceape",
            Self::Chrome => b"chrome",
            Self::GoogleChrome => b"google-chrome",
            Self::Chromium => b"chromium",
            Self::ChromiumBrowser => b"chromium-browser",
            Self::Konqueror => b"konqueror",
            Self::Opera => b"opera",
            Self::W3m => b"w3m",
            Self::Elinks => b"elinks",
            Self::Links => b"links",
            Self::Lynx => b"lynx",
            Self::Dillo => b"dillo",
            Self::Open => b"open",
            Self::Start => b"start",
            Self::Cygstart => b"cygstart",
            Self::XdgOpen => b"xdg-open",
        }
    }
}

fn browser_path(
    environment: &xgit_core::environment::Environment,
    config: &Config,
    tool: BrowserKind,
) -> Vec<u8> {
    if let Some(path) = browser_setting(config, tool.name(), SettingKind::Path).filter(|path| !path.is_empty()) {
        return path;
    }
    if tool == BrowserKind::Chromium && exists_in_path(environment, b"chromium-browser") {
        return b"chromium-browser".to_vec();
    }
    tool.name().to_vec()
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o100 != 0)
}

fn exists_in_path(environment: &xgit_core::environment::Environment, name: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    if name.contains(&b'/') {
        return is_executable(Path::new(OsStr::from_bytes(name)));
    }
    let Some(path) = environment.get("PATH") else { return false };
    path.as_bytes().split(|&byte| byte == b':').any(|directory| {
        let directory = if directory.is_empty() { b".".as_slice() } else { directory };
        is_executable(&Path::new(OsStr::from_bytes(directory)).join(OsStr::from_bytes(name)))
    })
}

fn firefox_new_tab(environment: &xgit_core::environment::Environment, path: &[u8]) -> bool {
    let notices = Notices::default();
    let arguments = vec![OsString::from_vec(path.to_vec()), OsString::from("-version")];
    let mut child = ChildProcess::new(environment, arguments);
    child.stdout = Stream::Pipe;
    child.clean_on_exit = true;
    let Ok(mut running) = child.start(&notices) else { return true };
    let output = running.exchange(b"").output;
    let _ = running.finish();
    let Some(space) = output.iter().rposition(|&byte| byte == b' ') else { return true };
    let rest = &output[space + 1..];
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 || rest.get(digits) != Some(&b'.') {
        return true;
    }
    let version = rest[..digits].iter().fold(0_u32, |value, byte| value * 10 + u32::from(byte - b'0'));
    version >= 2
}

fn run_program(environment: &xgit_core::environment::Environment, program: &[u8], arguments: &[Vec<u8>]) -> i32 {
    let notices = Notices::default();
    let mut words = vec![OsString::from_vec(program.to_vec())];
    for argument in arguments {
        words.push(OsString::from_vec(argument.clone()));
    }
    let mut child = ChildProcess::new(environment, words);
    child.clean_on_exit = true;
    child.run(&notices)
}

enum Recipe {
    Known(BrowserKind),
    Custom(Vec<u8>),
}

fn open_html(context: &mut Context<'_>, config: &Config, page_path: &[u8]) -> Result<u8> {
    let mut configured = None;
    let mut option_used: &[u8] = b"help.browser";
    for key in [b"help.browser".as_slice(), b"web.browser".as_slice()] {
        if let Some(value) = config_value(config, key).filter(|value| !value.is_empty()) {
            configured = Some(value);
            option_used = key;
            break;
        }
    }
    let mut selected_path = Vec::new();
    let mut recipe = None;
    if let Some(tool) = configured {
        if let Some(browser) = BrowserKind::parse(&tool) {
            let path = browser_path(&context.environment, config, browser);
            if !exists_in_path(&context.environment, &path) {
                let mut text = b"The browser ".to_vec();
                text.extend_from_slice(browser.name());
                text.extend_from_slice(b" is not available as '");
                text.extend_from_slice(&path);
                text.extend_from_slice(b"'.");
                return Err(Error::fatal(text));
            }
            selected_path = path;
            recipe = Some(Recipe::Known(browser));
        } else if let Some(command) =
            browser_setting(config, &tool, SettingKind::Cmd).filter(|command| !command.is_empty())
        {
            recipe = Some(Recipe::Custom(command));
        } else {
            let mut line = b"git config option ".to_vec();
            line.extend_from_slice(option_used);
            line.extend_from_slice(b" set to unknown browser: ");
            line.extend_from_slice(&tool);
            line.extend_from_slice(b"\nResetting to default...\n");
            write_stderr(&line);
        }
    }
    if recipe.is_none() {
        let mut candidates: Vec<BrowserKind> = Vec::new();
        if context.environment.get("DISPLAY").is_some_and(|value| !value.is_empty()) {
            if context.environment.get("KDE_FULL_SESSION") == Some(OsStr::new("true")) {
                candidates.push(BrowserKind::Konqueror);
            }
            candidates.extend_from_slice(BrowserKind::DISPLAY);
        } else {
            candidates.extend_from_slice(BrowserKind::NO_DISPLAY);
        }
        if context.environment.get("SECURITYSESSIONID").is_some_and(|value| !value.is_empty())
            || context.environment.get("TERM_PROGRAM").is_some_and(|value| !value.is_empty())
        {
            candidates.insert(0, BrowserKind::Open);
        }
        if is_executable(Path::new("/bin/start")) {
            candidates.insert(0, BrowserKind::Start);
        }
        if is_executable(Path::new("/usr/bin/cygstart")) {
            candidates.insert(0, BrowserKind::Cygstart);
        }
        for candidate in candidates {
            let path = browser_path(&context.environment, config, candidate);
            if exists_in_path(&context.environment, &path) {
                selected_path = path;
                recipe = Some(Recipe::Known(candidate));
                break;
            }
        }
    }
    let Some(recipe) = recipe else {
        return Err(Error::fatal("No known browser available."));
    };
    let page = page_path.to_vec();
    let status = match recipe {
        Recipe::Known(browser) => match browser {
            BrowserKind::Firefox | BrowserKind::Iceweasel | BrowserKind::Seamonkey | BrowserKind::Iceape => {
                let mut arguments = Vec::new();
                if firefox_new_tab(&context.environment, &selected_path) {
                    arguments.push(b"-new-tab".to_vec());
                }
                arguments.push(page);
                run_program(&context.environment, &selected_path, &arguments)
            }
            BrowserKind::GoogleChrome
            | BrowserKind::Chrome
            | BrowserKind::Chromium
            | BrowserKind::ChromiumBrowser
            | BrowserKind::Opera
            | BrowserKind::Dillo
            | BrowserKind::W3m
            | BrowserKind::Elinks
            | BrowserKind::Links
            | BrowserKind::Lynx
            | BrowserKind::Open
            | BrowserKind::Cygstart
            | BrowserKind::XdgOpen => run_program(&context.environment, &selected_path, &[page]),
            BrowserKind::Konqueror => {
                let mut path = selected_path.clone();
                let base = Path::new(OsStr::from_bytes(&selected_path))
                    .file_name()
                    .map(|name| name.as_encoded_bytes().to_vec())
                    .unwrap_or_default();
                if base == b"konqueror" && path.ends_with(b"konqueror") {
                    path.truncate(path.len() - b"konqueror".len());
                    path.extend_from_slice(b"kfmclient");
                }
                let new_base = Path::new(OsStr::from_bytes(&path))
                    .file_name()
                    .map(|name| name.as_encoded_bytes().to_vec())
                    .unwrap_or_default();
                let mut man_page = b"man:".to_vec();
                man_page.extend_from_slice(&page);
                man_page.extend_from_slice(b"(1)");
                if new_base == b"kfmclient" {
                    run_program(&context.environment, &path, &[b"newTab".to_vec(), man_page])
                } else {
                    run_program(&context.environment, &path, &[page])
                }
            }
            BrowserKind::Start => {
                let argument = b"\"web-browse\"".to_vec();
                run_program(&context.environment, &selected_path, &[argument, page])
            }
        },
        Recipe::Custom(command) => {
            let notices = Notices::default();
            let arguments = vec![OsString::from_vec(command), OsString::from_vec(page)];
            let mut child = ChildProcess::new(&context.environment, arguments);
            child.shell = true;
            child.clean_on_exit = true;
            child.run(&notices)
        }
    };
    Ok(u8::try_from(status).unwrap_or(1))
}

fn show_html_page(
    context: &mut Context<'_>,
    config: &Config,
    settings: &Settings,
    page: &[u8],
) -> Result<u8> {
    let base = match &settings.html_path {
        Some(path) => path.clone(),
        None => help::installation_path("share/doc/git-doc")?,
    };
    let mut page_path = base.clone();
    page_path.push(b'/');
    page_path.extend_from_slice(page);
    page_path.extend_from_slice(b".html");
    if !base.windows(3).any(|window| window == b"://") {
        let path = PathBuf::from(OsString::from_vec(page_path.clone()));
        if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            let mut text = b"'".to_vec();
            text.extend_from_slice(&page_path);
            text.extend_from_slice(b"': documentation file not found.");
            return Err(Error::fatal(text));
        }
    }
    open_html(context, config, &page_path)
}

fn warning_errno(what: &[u8], name: &[u8], error: &std::io::Error) {
    let mut text = b"warning: ".to_vec();
    text.extend_from_slice(what);
    text.extend_from_slice(b" '");
    text.extend_from_slice(name);
    text.extend_from_slice(b"': ");
    text.extend_from_slice(errno_text(error).as_bytes());
    text.push(b'\n');
    write_stderr(&text);
}

fn run_replacing(
    environment: &xgit_core::environment::Environment,
    program: &[u8],
    arguments: &[Vec<u8>],
) -> std::result::Result<i32, std::io::Error> {
    let notices = Notices::default();
    let mut words = vec![OsString::from_vec(program.to_vec())];
    for argument in arguments {
        words.push(OsString::from_vec(argument.clone()));
    }
    let mut child = ChildProcess::new(environment, words);
    child.clean_on_exit = true;
    let running = child.start(&notices)?;
    Ok(running.finish())
}

fn check_emacsclient_version(environment: &xgit_core::environment::Environment) -> bool {
    use std::io::Read as _;
    let notices = Notices::default();
    let mut child = ChildProcess::new(
        environment,
        vec![OsString::from("emacsclient"), OsString::from("--version")],
    );
    child.stdout_to_stderr = true;
    child.stderr = Stream::Pipe;
    child.clean_on_exit = true;
    let Ok(mut running) = child.start(&notices) else {
        write_stderr(b"error: Failed to start emacsclient.\n");
        return false;
    };
    let mut buffer = Vec::new();
    if let Some(mut stderr) = running.stderr.take() {
        let _ = stderr.read_to_end(&mut buffer);
    }
    let _ = running.finish();
    if !buffer.starts_with(b"emacsclient") {
        write_stderr(b"error: Failed to parse emacsclient version.\n");
        return false;
    }
    let rest = &buffer[b"emacsclient".len()..];
    let mut at = rest.iter().take_while(|byte| byte.is_ascii_whitespace()).count();
    let negative = rest.get(at) == Some(&b'-');
    if negative {
        at += 1;
    }
    let start = at;
    while rest.get(at).is_some_and(u8::is_ascii_digit) {
        at += 1;
    }
    let version: i32 = std::str::from_utf8(&rest[start..at])
        .ok()
        .and_then(|text| text.parse().ok())
        .map_or(0, |value: i32| if negative { -value } else { value });
    if version < 22 {
        let text = format!("error: emacsclient version '{version}' too old (< 22).\n");
        write_stderr(text.as_bytes());
        return false;
    }
    true
}

fn exec_man_cmd(
    environment: &xgit_core::environment::Environment,
    command: &[u8],
    page: &[u8],
) -> Option<i32> {
    let mut shell_command = command.to_vec();
    shell_command.push(b' ');
    shell_command.extend_from_slice(page);
    match run_replacing(environment, b"/bin/sh", &[b"-c".to_vec(), shell_command]) {
        Ok(status) => Some(status),
        Err(_) => {
            let mut text = b"warning: failed to exec '".to_vec();
            text.extend_from_slice(command);
            text.extend_from_slice(b"'\n");
            write_stderr(&text);
            None
        }
    }
}

fn exec_viewer(
    environment: &xgit_core::environment::Environment,
    settings: &Settings,
    name: &[u8],
    page: &[u8],
) -> Option<i32> {
    if name.eq_ignore_ascii_case(b"man") {
        let path = settings.viewer_info(b"man").unwrap_or(b"man").to_vec();
        return match run_replacing(environment, &path, &[page.to_vec()]) {
            Ok(status) => Some(status),
            Err(error) => {
                warning_errno(b"failed to exec", &path, &error);
                None
            }
        };
    }
    if name.eq_ignore_ascii_case(b"woman") {
        if !check_emacsclient_version(environment) {
            return None;
        }
        let path = settings.viewer_info(b"woman").unwrap_or(b"emacsclient").to_vec();
        let mut expression = b"(woman \"".to_vec();
        expression.extend_from_slice(page);
        expression.extend_from_slice(b"\")");
        return match run_replacing(environment, &path, &[b"-e".to_vec(), expression]) {
            Ok(status) => Some(status),
            Err(error) => {
                warning_errno(b"failed to exec", &path, &error);
                None
            }
        };
    }
    if name.eq_ignore_ascii_case(b"konqueror") {
        let display = environment.get("DISPLAY").is_some_and(|value| !value.is_empty());
        if !display {
            return None;
        }
        let mut path = match settings.viewer_info(b"konqueror") {
            Some(path) => path.to_vec(),
            None => b"kfmclient".to_vec(),
        };
        if path.ends_with(b"/konqueror") {
            path.truncate(path.len() - b"konqueror".len());
            path.extend_from_slice(b"kfmclient");
        }
        let mut man_page = b"man:".to_vec();
        man_page.extend_from_slice(page);
        man_page.extend_from_slice(b"(1)");
        return match run_replacing(environment, &path, &[b"newTab".to_vec(), man_page]) {
            Ok(status) => Some(status),
            Err(error) => {
                warning_errno(b"failed to exec", &path, &error);
                None
            }
        };
    }
    if let Some(command) = settings.viewer_info(name) {
        return exec_man_cmd(environment, command, page);
    }
    let mut text = b"warning: '".to_vec();
    text.extend_from_slice(name);
    text.extend_from_slice(b"': unknown man viewer.\n");
    write_stderr(&text);
    None
}

fn show_man_page(context: &mut Context<'_>, settings: &Settings, page: &[u8]) -> Result<u8> {
    let mut environment = context.environment.clone();
    let mut manpath = help::installation_path("share/man")?;
    manpath.push(b':');
    if let Some(old) = environment.get("MANPATH") {
        use std::os::unix::ffi::OsStrExt as _;
        manpath.extend_from_slice(old.as_bytes());
    }
    environment.set("MANPATH", OsString::from_vec(manpath));
    for viewer in &settings.viewers {
        if let Some(status) = exec_viewer(&environment, settings, viewer, page) {
            return Ok(u8::try_from(status).unwrap_or(1));
        }
    }
    if let Some(fallback) = context.environment.get("GIT_MAN_VIEWER") {
        use std::os::unix::ffi::OsStrExt as _;
        if let Some(status) = exec_viewer(&environment, settings, fallback.as_bytes(), page) {
            return Ok(u8::try_from(status).unwrap_or(1));
        }
    }
    if let Some(status) = exec_viewer(&environment, settings, b"man", page) {
        return Ok(u8::try_from(status).unwrap_or(1));
    }
    Err(Error::fatal("no man viewer handled the request"))
}

fn show_info_page(context: &mut Context<'_>, page: &[u8]) -> Result<u8> {
    let mut environment = context.environment.clone();
    environment.set("INFOPATH", OsString::from_vec(help::installation_path("share/info")?));
    let notices = Notices::default();
    let arguments = vec![
        OsString::from("info"),
        OsString::from("gitman"),
        OsString::from_vec(page.to_vec()),
    ];
    let mut child = ChildProcess::new(&environment, arguments);
    child.clean_on_exit = true;
    let status = child.run(&notices);
    if status < 0 {
        return Err(Error::fatal("no info viewer handled the request"));
    }
    Ok(u8::try_from(status).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_cmdline_keeps_the_first_word_with_quotes_and_escapes() {
        assert_eq!(first_word(b"commit -v"), Ok(b"commit".to_vec()));
        assert_eq!(first_word(b"  log\t--oneline"), Ok(Vec::new()));
        assert_eq!(first_word(b"\"log --oneline\" --all"), Ok(b"log --oneline".to_vec()));
        assert_eq!(first_word(b"log\\ --all"), Ok(b"log --all".to_vec()));
        assert_eq!(first_word(b"log \\"), Err("cmdline ends with \\"));
        assert_eq!(first_word(b"log \"open"), Err("unclosed quote"));
    }

    #[test]
    fn mode_options_exclude_each_other() {
        let words = [OsString::from("-a"), OsString::from("-c")];
        let error = SYNTAX.parse(&xgit_core::environment::Environment::default(), &words).unwrap_err();
        assert_eq!(
            error,
            Error::Usage {
                text: b"error: options '-c' and '-a' cannot be used together\n".to_vec(),
                requested: false
            }
        );
    }
}
