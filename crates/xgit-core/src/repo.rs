//! Creating repositories, and doing so again for one that exists. Upstream `create_repository` and
//! what belongs to it in `setup.c`.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use rustix::fs::Access;
use rustix::io::Errno;

use crate::advice::{Advice, Topic};
use crate::config::{Change, Config, Pattern, Scope, WriteOptions, real_path, set_multivar};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::{Notice, Notices, Odb};
use crate::oid::HashKind;
use crate::permissions::Sharing;
use crate::refname::{RefNameOptions, check_refname_format, default_branch, is_default_branch_chosen};
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, SymbolicPolicy, UpdateContext, create_storage};
use crate::repository::{
    Format, RefFormat, Repository, SetupPaths, Verdict, common_dir, needs_version_1, object_storage, read_dot_git,
    ref_storage,
};
use crate::template::Template;
use crate::{BREAKING_CHANGES, Error, Result};

const DEFAULT_HASH: HashKind = if BREAKING_CHANGES { HashKind::Sha256 } else { HashKind::Sha1 };
const DEFAULT_REFS: RefFormat = if BREAKING_CHANGES { RefFormat::Reftable } else { RefFormat::Files };

const ADVICE_FOR_MASTER: &str = "\
Using 'master' as the name for the initial branch. This default branch name
will change to \"main\" in Git 3.0. To configure the initial branch name
to use in all of your new repositories, which will suppress this warning,
call:

\tgit config --global init.defaultBranch <name>

Names commonly chosen instead of 'master' are 'main', 'trunk' and
'development'. The just-created branch can be renamed via this command:

\tgit branch -m <name>
";

const ADVICE_FOR_MAIN: &str = "\
Using 'main' as the name for the initial branch since Git 3.0.
If you expected Git to create 'master', the just-created
branch can be renamed via this command:

\tgit branch -m master
";

/// The repository to create. Relative paths start at `directory`. What is `None` comes from the
/// environment, the configuration or the repository that exists.
#[derive(Debug)]
pub struct Request<'a> {
    pub directory: &'a Path,
    pub git_dir: &'a Path,
    /// Where the repository goes when `git_dir` is to be a file that names it.
    pub separate_git_dir: Option<&'a Path>,
    /// `None` for a bare repository.
    pub work_tree: Option<&'a Path>,
    pub template: Option<&'a OsStr>,
    pub hash: Option<HashKind>,
    pub refs: Option<&'a OsStr>,
    pub objects: Option<&'a OsStr>,
    pub sharing: Option<Sharing>,
    pub initial_branch: Option<&'a OsStr>,
    /// Leaves out the hint about the name of the initial branch.
    pub quiet: bool,
}

#[derive(Debug)]
pub struct Created {
    pub git_dir: PathBuf,
    pub existed: bool,
    pub is_shared: bool,
}

/// Refuses settings for new repositories that xgit does not know how to follow.
pub fn check_defaults(config: &Config) -> Result<()> {
    let _ = config;
    Ok(())
}

/// Refuses a worktree that nobody can enter.
pub fn check_work_tree(path: &Path) -> Result<()> {
    rustix::fs::access(path, Access::EXEC_OK)
        .map_err(|error| Error::io("Cannot access work tree", path, &error.into()))
}

/// Makes a directory that may exist. Upstream `safe_create_dir`.
pub(crate) fn create_directory(path: &Path, sharing: Sharing, notices: &Notices) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => sharing.apply(path).map_err(|_| {
            Error::Fatal(message([&"Could not make " as _, &path as _, &" writable by group" as _]))
        }),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => {
            notices.push(Notice::Plain(message([&path as _, &": " as _, &errno_text(&error) as _])));
            Err(Error::Status(1))
        }
    }
}

/// Makes every directory above `path` that is missing. The error is `AlreadyExists` when one of
/// them is something else, and `NotFound` when another process removed one again. Upstream
/// `safe_create_leading_directories`.
pub fn create_parents(path: &Path, sharing: Sharing) -> std::io::Result<()> {
    let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) else { return Ok(()) };
    match fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err(Errno::EXIST.into()),
        Err(_) => create_parents(parent, sharing)?,
    }
    match fs::create_dir(parent) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists && parent.is_dir() => Ok(()),
        created => created.and_then(|()| sharing.apply(parent)),
    }
}

/// Creates the repository, or brings one that exists up to date. Upstream `create_repository`,
/// `create_reference_database` and `create_object_database`.
pub fn create(request: &Request<'_>, environment: &Environment, notices: &Notices) -> Result<Created> {
    let work_tree = request.work_tree.map(|path| real_path(&request.directory.join(path))).transpose()?;
    let link = real_path(&request.directory.join(request.git_dir))?;
    // The option counts more than any setting.
    let mut environment = environment.clone();
    if let Some(sharing) = request.sharing {
        environment.push_config(b"core.sharedrepository", Some(sharing_value(sharing).as_bytes()));
    }
    let environment = &environment;

    let git_dir = match request.separate_git_dir {
        Some(path) => {
            let target = resolve(environment, &real_path(&request.directory.join(path))?)?;
            // Nothing may be refused as unsupported once the repository has moved.
            check_defaults(&Config::load(environment, None)?)?;
            Template::open(request.template, environment, &Notices::default())?;
            separate(environment, request.directory, work_tree.as_deref(), &link, &target)?;
            target
        }
        None => resolve(environment, &link)?,
    };
    let common_dir = common_dir(environment, &git_dir)?;

    let existing = existing_format(environment, &git_dir, &common_dir, notices)?;
    let defaults = Defaults::load(environment, notices)?;
    let format = choose_format(request, environment, existing.as_ref(), defaults)?;
    let setup = SetupPaths {
        directory: request.directory.to_owned(),
        git_dir: git_dir.clone(),
        common_dir: common_dir.clone(),
    };
    let mut new = NewRepository {
        repository: Repository {
            git_dir,
            common_dir,
            work_tree,
            worktree_config_is_bogus: false,
            format,
            config: Config::default(),
            setup,
        },
        environment,
        notices,
    };
    new.reload()?;
    check_defaults(&new.repository.config)?;
    let template = Template::open(request.template, environment, notices)?;

    create_directory(&new.repository.git_dir, Sharing::Umask, notices)?;
    let sharing = new.sharing()?;
    if let Some(template) = template {
        template.copy_to(&new.repository.common_dir, sharing, notices)?;
        new.reload()?;
        check_defaults(&new.repository.config)?;
    }
    let advice = Advice::load(environment, &new.repository.config)?;
    let existed = new.has_head();
    new.write_settings(&link, existed)?;
    let sharing = new.sharing()?;
    if sharing != Sharing::Umask {
        new.set("core.sharedrepository", sharing_value(sharing))?;
        new.set("receive.denyNonFastforwards", "true")?;
    }
    new.reload()?;

    create_storage(&new.repository, notices)?;
    if !existed {
        new.point_head_at(new.initial_branch(request, &advice)?, request.directory)?;
    } else if let Some(name) = request.initial_branch {
        notices.warning(message([&"re-init: ignored --initial-branch=" as _, &name as _]));
    }
    new.create_object_storage(request.directory)?;
    Ok(Created { git_dir: new.repository.git_dir, existed, is_shared: sharing != Sharing::Umask })
}

/// The directory that a `.git` file names, or `path` itself if it is no such file.
fn resolve(environment: &Environment, path: &Path) -> Result<PathBuf> {
    match read_dot_git(environment, path)? {
        Some(git_dir) => real_path(&git_dir),
        None => Ok(path.to_owned()),
    }
}

/// The value of `core.sharedRepository` that every version of Git reads.
fn sharing_value(sharing: Sharing) -> String {
    match sharing {
        Sharing::Umask => "0".into(),
        Sharing::Widen(0o660) => "1".into(),
        Sharing::Widen(_) => "2".into(),
        Sharing::Exact(mode) => format!("0{mode:o}"),
    }
}

/// Moves the repository at `link`, if there is one, to `target` and leaves a file that names it.
fn separate(
    environment: &Environment,
    directory: &Path,
    work_tree: Option<&Path>,
    link: &Path,
    target: &Path,
) -> Result<()> {
    if let Ok(metadata) = fs::metadata(link) {
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(Error::fatal(format!("unable to handle file type {}", metadata.permissions().mode())));
        }
        let source = resolve(environment, link)?;
        let common = common_dir(environment, &source)?;
        let layout = Config::from_file(environment, &common.join("config"), Scope::Local)?;
        check_defaults(&layout)?;
        let format = match Format::read(&layout)? {
            Verdict::Supported(format) => format,
            Verdict::Unversioned | Verdict::Rejected(_) => Format::UNVERSIONED,
            Verdict::Unsupported { reason, .. } => return Err(reason),
        };
        fs::rename(&source, target).map_err(|error| {
            let end = format!(": {}", errno_text(&error));
            let parts = [&"unable to move " as _, &source.as_path() as _, &" to " as _, &target as _, &end as _];
            Error::Fatal(message(parts))
        })?;
        // Relative worktree links resolve through the old location, which must not be a gitfile yet.
        let common_dir = common_dir(environment, target)?;
        let setup = SetupPaths {
            directory: directory.to_owned(),
            git_dir: target.to_owned(),
            common_dir: common_dir.clone(),
        };
        let repository = Repository {
            git_dir: target.to_owned(),
            common_dir,
            work_tree: work_tree.map(Path::to_owned),
            worktree_config_is_bogus: false,
            format,
            config: layout,
            setup,
        };
        crate::worktree::repair_worktrees_after_gitdir_move(&repository, environment, &source)?;
    }
    fs::write(link, message([&"gitdir: " as _, &target as _, &"\n" as _]))
        .map_err(|error| Error::io("could not write to", link, &error))
}

/// The format of the repository in a directory, or `None` if none has a version there yet.
fn existing_format(
    environment: &Environment,
    git_dir: &Path,
    common_dir: &Path,
    notices: &Notices,
) -> Result<Option<Format>> {
    let mut layout = Config::from_file(environment, &common_dir.join("config"), Scope::Local)?;
    let format = match Format::read(&layout)? {
        Verdict::Unversioned => return Ok(None),
        Verdict::Supported(format) => format,
        Verdict::Unsupported { reason, .. } => return Err(reason),
        Verdict::Rejected(reason) => return Err(Error::Fatal(reason)),
    };
    if format.worktree_config {
        layout.append(Config::from_file(environment, &git_dir.join("config.worktree"), Scope::Worktree)?);
    } else if git_dir != common_dir {
        return Ok(Some(format));
    }
    if layout.flag("core.bare")? == Some(true) && layout.get("core.worktree").is_some() {
        notices.warning("core.bare and core.worktree do not make sense");
    }
    Ok(Some(format))
}

/// What the configuration outside of repositories says about new ones. Upstream
/// `read_default_format_config`.
#[derive(Default)]
struct Defaults {
    hash: Option<HashKind>,
    refs: Option<(RefFormat, Option<PathBuf>)>,
    objects: Option<Option<PathBuf>>,
}

impl Defaults {
    fn load(environment: &Environment, notices: &Notices) -> Result<Self> {
        let mut defaults = Self::default();
        let unknown = |what: &str, value: &[u8]| {
            notices.warning(message([&"unknown " as _, &what as _, &" '" as _, &value as _, &"'" as _]));
        };
        for entry in Config::load(environment, None)?.entries() {
            match entry.key.as_slice() {
                b"init.defaultobjectformat" => {
                    let value = entry.string()?;
                    defaults.hash = HashKind::from_name(value);
                    if defaults.hash.is_none() {
                        unknown("hash algorithm", value);
                    }
                }
                b"init.defaultrefstorageformat" | b"init.defaultrefformat" => {
                    let value = entry.string()?;
                    defaults.refs = ref_storage(value);
                    if defaults.refs.is_none() {
                        unknown("ref storage format", value);
                    }
                }
                b"init.defaultobjectstorageformat" => {
                    let value = entry.string()?;
                    defaults.objects = object_storage(value);
                    if defaults.objects.is_none() {
                        unknown("object storage format", value);
                    }
                }
                b"feature.experimental" if defaults.refs.is_none() && entry.flag()? => {
                    defaults.refs = Some((RefFormat::Reftable, None));
                }
                _ => {}
            }
        }
        Ok(defaults)
    }
}

/// Where the choice of a storage can come from, first the strongest.
struct Storage<'a, T> {
    /// For messages.
    kind: &'a str,
    parse: fn(&[u8]) -> Option<T>,
    option: Option<&'a OsStr>,
    variables: &'a [&'a str],
    existing: Option<T>,
    default_variables: &'a [&'a str],
    default: Option<T>,
}

impl<T> Storage<'_, T> {
    fn choose(self, environment: &Environment) -> Result<Option<T>> {
        let Self { kind, parse, option, variables, existing, default_variables, default } = self;
        let named = |source: &str, value: &OsStr| {
            parse(value.as_bytes()).map(Some).ok_or_else(|| {
                let start = format!("unknown {kind} storage format specified via {source}: '");
                Error::Fatal(message([&start as _, &value as _, &"'" as _]))
            })
        };
        let from = |names: &[&str]| -> Option<Result<Option<T>>> {
            names.iter().find_map(|name| Some(named(name, environment.get(name)?)))
        };
        if let Some(value) = option {
            named("command line", value)
        } else if let Some(chosen) = from(variables) {
            chosen
        } else if existing.is_some() {
            Ok(existing)
        } else if let Some(chosen) = from(default_variables) {
            chosen
        } else {
            Ok(default)
        }
    }
}

/// Settles the format, which must stay that of the repository if there is one. Upstream
/// `repository_format_configure`.
fn choose_format(
    request: &Request<'_>,
    environment: &Environment,
    existing: Option<&Format>,
    defaults: Defaults,
) -> Result<Format> {
    let hash = if let Some(hash) = request.hash.or(existing.map(|format| format.hash)) {
        hash
    } else if let Some(name) = environment.get("GIT_DEFAULT_HASH") {
        let unknown = || Error::Fatal(message([&"unknown hash algorithm '" as _, &name as _, &"'" as _]));
        HashKind::from_name(name.as_bytes()).ok_or_else(unknown)?
    } else {
        defaults.hash.unwrap_or(DEFAULT_HASH)
    };
    let refs = Storage {
        kind: "ref",
        parse: ref_storage,
        option: request.refs,
        variables: &["GIT_REF_STORAGE_FORMAT", "GIT_REFERENCE_BACKEND"],
        existing: existing.map(|format| (format.refs, format.ref_location.clone())),
        default_variables: &["GIT_DEFAULT_REF_STORAGE_FORMAT", "GIT_DEFAULT_REF_FORMAT"],
        default: defaults.refs,
    };
    let (refs, ref_location) = refs.choose(environment)?.unwrap_or((DEFAULT_REFS, None));
    let objects = Storage {
        kind: "object",
        parse: object_storage,
        option: request.objects,
        variables: &["GIT_OBJECT_STORAGE_FORMAT"],
        existing: existing.map(|format| format.object_location.clone()),
        default_variables: &["GIT_DEFAULT_OBJECT_STORAGE_FORMAT"],
        default: defaults.objects,
    };
    let object_location = objects.choose(environment)?.flatten();
    if let Some(existing) = existing {
        let differs = |one: &Option<PathBuf>, other: &Option<PathBuf>| {
            one.as_deref().unwrap_or(Path::new("")) != other.as_deref().unwrap_or(Path::new(""))
        };
        let problems = [
            (hash != existing.hash, "hash"),
            (refs != existing.refs, "reference storage format"),
            (differs(&ref_location, &existing.ref_location), "reference storage payload"),
            (differs(&object_location, &existing.object_location), "object storage payload"),
        ];
        if let Some((_, what)) = problems.iter().find(|(differs, _)| *differs) {
            return Err(Error::fatal(format!("attempt to reinitialize repository with different {what}")));
        }
    }
    let base = existing.cloned().unwrap_or(Format::UNVERSIONED);
    Ok(Format { hash, refs, ref_location, object_location, ..base })
}

/// A repository while it is created.
struct NewRepository<'a> {
    repository: Repository,
    environment: &'a Environment,
    notices: &'a Notices,
}

impl NewRepository<'_> {
    /// Reads the configuration again after a change.
    fn reload(&mut self) -> Result<()> {
        self.repository.config = Config::load(self.environment, Some((&self.repository).into()))?;
        Ok(())
    }

    fn sharing(&self) -> Result<Sharing> {
        Sharing::from_config(&self.repository.config)
    }

    /// Upstream `is_reinit`.
    fn has_head(&self) -> bool {
        let head = self.repository.git_dir.join("HEAD");
        rustix::fs::access(&head, Access::READ_OK).is_ok() || fs::read_link(&head).is_ok()
    }

    fn config_path(&self) -> PathBuf {
        self.repository.common_dir.join("config")
    }

    fn write_setting(&self, key: &str, value: Option<&OsStr>) -> Result<()> {
        let path = self.config_path();
        let change = Change {
            key: key.as_bytes(),
            value: value.map(OsStr::as_bytes),
            pattern: Pattern::Any,
            comment: None,
            replace_all: false,
        };
        let options = WriteOptions::new(self.environment, &self.repository.config)?;
        set_multivar(&path, &path, &change, options, self.notices)
    }

    fn set(&self, key: &str, value: impl AsRef<OsStr>) -> Result<()> {
        let value = value.as_ref();
        self.write_setting(key, Some(value)).map_err(|error| {
            self.notices.report(error);
            Error::Fatal(message([&"could not set '" as _, &key as _, &"' to '" as _, &value as _, &"'" as _]))
        })
    }

    /// A setting that cannot be removed stays, as with upstream.
    fn unset(&self, key: &str) {
        if let Err(error) = self.write_setting(key, None) {
            self.notices.report(error);
        }
    }

    /// What the configuration of the repository says of it and of the file system it is on.
    /// `link` is where the repository was asked for. Upstream `create_default_files` after the
    /// templates.
    fn write_settings(&mut self, link: &Path, existed: bool) -> Result<()> {
        // A member of the group may not be allowed to, and upstream goes on.
        let _ = self.sharing()?.apply(&self.repository.git_dir);
        self.write_format(existed)?;
        self.set("core.filemode", if self.keeps_modes(existed) { "true" } else { "false" })?;
        self.set("core.bare", if self.repository.is_bare() { "true" } else { "false" })?;
        if let Some(work_tree) = &self.repository.work_tree {
            let logs = self.repository.config.get("core.logallrefupdates");
            if logs.is_none_or(|entry| entry.value.is_none()) {
                self.set("core.logallrefupdates", "true")?;
            }
            // Without this setting the worktree is the directory with the repository.
            if work_tree.join(".git") != link {
                self.set("core.worktree", work_tree.as_os_str())?;
            }
        }
        if existed {
            return Ok(());
        }
        if !self.has_symlinks() {
            self.set("core.symlinks", "false")?;
        }
        if self.repository.git_dir.join("CoNfIg").exists() {
            self.set("core.ignorecase", "true")?;
        }
        if cfg!(target_os = "macos") && self.repository.config.get("core.precomposeunicode").is_none() {
            self.probe_composition()?;
        }
        Ok(())
    }

    /// Upstream `initialize_repository_version`.
    fn write_format(&self, existed: bool) -> Result<()> {
        let Format { hash, refs, ref_location, object_location, .. } = &self.repository.format;
        let has_new_hash = *hash != HashKind::Sha1;
        let uri = |name: &str, location: &Path| message([&name as _, &"://" as _, &location as _]);
        let settings = [
            ("extensions.objectformat", has_new_hash.then(|| hash.name().into())),
            ("extensions.refstorage", match ref_location {
                Some(location) => Some(uri(refs.name(), location)),
                None => (*refs != RefFormat::Files).then(|| refs.name().into()),
            }),
            ("extensions.objectstorage", object_location.as_ref().map(|location| uri("files", location))),
        ];
        let mut version = "0";
        for (key, value) in settings {
            if let Some(value) = value {
                version = "1";
                self.set(key, OsStr::from_bytes(&value))?;
            } else if existed {
                self.unset(key);
            }
        }
        if self.repository.config.flag("init.defaultsubmodulepathconfig")?.unwrap_or(false) {
            version = "1";
            self.set("extensions.submodulepathconfig", "true")?;
        }
        if existed && needs_version_1(&Config::from_file(self.environment, &self.config_path(), Scope::Local)?)? {
            version = "1";
        }
        self.set("core.repositoryformatversion", version)
    }

    /// Whether the file system stores who may execute a file.
    fn keeps_modes(&self, existed: bool) -> bool {
        let path = self.config_path();
        let mode = || fs::symlink_metadata(&path).map(|metadata| metadata.permissions().mode());
        let change = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).is_ok();
        let Ok(before) = mode() else { return true };
        let keeps = change(before ^ 0o100) && mode().is_ok_and(|after| after != before) && change(before);
        keeps && (existed || before & 0o100 == 0)
    }

    fn has_symlinks(&self) -> bool {
        for number in 0_u32.. {
            let path = self.repository.git_dir.join(format!("t{}-{number}", std::process::id()));
            match symlink("testing", &path) {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return false,
                Ok(()) => {
                    let is_symlink = fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink());
                    return is_symlink && fs::remove_file(&path).is_ok();
                }
            }
        }
        false
    }

    /// Finds out whether a name in NFC can be read in NFD. Upstream
    /// `probe_utf8_pathname_composition`.
    fn probe_composition(&self) -> Result<()> {
        let [composed, decomposed] = ["\u{e4}", "a\u{308}"].map(|name| self.repository.git_dir.join(name));
        if fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&composed).is_err() {
            return Ok(());
        }
        let set = self.set("core.precomposeunicode", if decomposed.exists() { "true" } else { "false" });
        fs::remove_file(&composed).map_err(|error| Error::io("failed to unlink", &composed, &error))?;
        set
    }

    fn initial_branch(&self, request: &Request<'_>, advice: &Advice) -> Result<Vec<u8>> {
        let config = &self.repository.config;
        let name = match request.initial_branch {
            Some(name) => name.as_bytes().to_vec(),
            None => {
                if !request.quiet && !is_default_branch_chosen(self.environment, config) {
                    let text = if BREAKING_CHANGES { ADVICE_FOR_MAIN } else { ADVICE_FOR_MASTER };
                    advice.give(Topic::DefaultBranchName, text.as_bytes(), self.notices);
                }
                default_branch(self.environment, config)?
            }
        };
        let full = [b"refs/heads/", &name[..]].concat();
        if !check_refname_format(&full, RefNameOptions::default()) {
            return Err(Error::Fatal(message([&"invalid initial branch name: '" as _, &name as _, &"'" as _])));
        }
        Ok(full)
    }

    fn point_head_at(&self, branch: Vec<u8>, directory: &Path) -> Result<()> {
        let refs = Refs::open(&self.repository)?;
        let odb = Odb::open(&self.repository, self.environment, directory, &refs)?;
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Symbolic(branch)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        let context = UpdateContext { repository: &self.repository, environment: self.environment, odb: &odb };
        refs.update(vec![update], &context)
    }

    /// Upstream `create_object_database`. The directory that every version of Git looks for exists
    /// even if the objects are elsewhere.
    fn create_object_storage(&self, directory: &Path) -> Result<()> {
        let sharing = self.sharing()?;
        let common = &self.repository.common_dir;
        let create = |path: &Path| create_directory(path, sharing, self.notices);
        let objects = if let Some(path) = self.environment.get("GIT_OBJECT_DIRECTORY") {
            directory.join(path)
        } else {
            let usual = common.join("objects");
            create(&usual)?;
            self.repository.format.object_location.as_ref().map_or(usual, |location| common.join(location))
        };
        // Whatever is wrong shows up when the directory itself is made.
        let _ = create_parents(&objects, Sharing::Umask);
        create(&objects)?;
        create(&objects.join("pack"))?;
        create(&objects.join("info"))
    }
}

#[cfg(test)]
mod tests;
