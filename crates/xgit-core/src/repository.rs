use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::ctype;
use crate::config::{Config, Entry, Origin, Scope, real_path};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::{BREAKING_CHANGES, Error, Result, quote, trace2};

/// The hash function a repository uses when nothing chooses another, and that commands use
/// outside a repository. Upstream `GIT_HASH_DEFAULT`.
pub const DEFAULT_HASH: HashKind = if BREAKING_CHANGES { HashKind::Sha256 } else { HashKind::Sha1 };

/// The longest `.git` file upstream accepts.
const MAX_GITFILE_LEN: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefFormat {
    Files,
    Reftable,
}

impl RefFormat {
    pub fn from_name(name: &[u8]) -> Option<Self> {
        [Self::Files, Self::Reftable].into_iter().find(|format| format.name().as_bytes() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Reftable => "reftable",
        }
    }
}

/// The parts of the on-disk format that every reader and writer must respect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub version: i64,
    pub hash: HashKind,
    /// `extensions.compatObjectFormat`: the other hash, in which every object also has an id.
    pub compat: Option<HashKind>,
    pub refs: RefFormat,
    /// Where the refs are if not in the repository. A relative path starts at the shared
    /// directory. See `Repository::ref_directories`.
    pub ref_location: Option<PathBuf>,
    /// Where objects are if not in the usual `objects` directory. A relative path starts at the
    /// shared directory. A repository that [`Repository::discover`] found may have any; see
    /// `extensions.objectStorage`.
    pub object_location: Option<PathBuf>,
    /// `extensions.worktreeConfig`: each worktree also reads `config.worktree`.
    pub worktree_config: bool,
    /// `extensions.preciousObjects`: objects may never be pruned or repacked away.
    pub precious_objects: bool,
    /// `extensions.partialClone`: the promisor remote that can supply missing objects.
    pub partial_clone: Option<Vec<u8>>,
    /// `extensions.relativeWorktrees`.
    pub relative_worktrees: bool,
    /// `extensions.submodulePathConfig`: submodule gitdirs come from configuration.
    pub submodule_path_config: bool,
}

/// An opened repository. All paths are absolute.
#[derive(Debug)]
pub struct Repository {
    /// Per-worktree state: `HEAD`, `index`, `logs/HEAD`.
    pub git_dir: PathBuf,
    /// Shared state: `objects`, `refs`, `packed-refs`, `config`. Equal to `git_dir` in
    /// the main worktree.
    pub common_dir: PathBuf,
    /// `None` for a bare repository.
    pub work_tree: Option<PathBuf>,
    /// Both `core.bare` and `core.worktree` are set. Only work that needs the worktree fails.
    pub worktree_config_is_bogus: bool,
    pub format: Format,
    pub config: Config,
    pub setup: SetupPaths,
}

/// The repository as upstream names it once it is set up. Messages, `--show-origin` and
/// relative includes in config files use these names, not the absolute paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupPaths {
    /// The directory upstream moves to, where the names below start. Absolute.
    pub directory: PathBuf,
    /// `.git`, `.` or an absolute path.
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

impl SetupPaths {
    pub fn config(&self) -> PathBuf {
        Self::file(&self.common_dir, "config")
    }

    pub fn worktree_config(&self) -> PathBuf {
        Self::file(&self.git_dir, "config.worktree")
    }

    fn file(directory: &Path, name: &str) -> PathBuf {
        if directory == Path::new(".") { PathBuf::from(name) } else { directory.join(name) }
    }
}

/// Where a repository was found, before anything in it has been read.
struct Location {
    git_dir: PathBuf,
    /// How upstream names `git_dir` in `root`.
    name: PathBuf,
    /// The directory that has or is the repository; for `GIT_DIR` the current one.
    root: PathBuf,
    is_explicit: bool,
    /// The worktree, unless configuration says otherwise.
    work_tree: Option<PathBuf>,
}

enum Search {
    Found(Location),
    NotFound(Error),
}

impl Repository {
    /// Finds the repository for `directory`, honoring `GIT_DIR`, `GIT_WORK_TREE`,
    /// `GIT_CEILING_DIRECTORIES`, `safe.directory` and `safe.bareRepository`.
    ///
    /// `Ok(None)` means that no repository was found. A repository that exists but cannot be
    /// used is an error, except to callers that treat [`Discovery::NotFound`] the same way.
    pub fn discover(environment: &Environment, directory: &Path) -> Result<Discovery> {
        match Self::search(environment, directory)? {
            Search::Found(location) => Self::open(environment, location, directory).map(Discovery::Found),
            Search::NotFound(error) => Ok(Discovery::NotFound(error)),
        }
    }

    /// Where the repository for `directory` is, without setting it up. A repository that may
    /// not be used does not count. Upstream `discover_git_directory`.
    pub(crate) fn locate(environment: &Environment, directory: &Path) -> Result<Option<SetupPaths>> {
        let Ok(Search::Found(location)) = Self::search(environment, directory) else { return Ok(None) };
        let common_dir = common_dir(environment, &location.git_dir)?;
        let git_dir = if location.root == directory { location.name } else { location.git_dir.clone() };
        let is_shared = common_dir != location.git_dir;
        let common_dir = if is_shared { common_dir } else { git_dir.clone() };
        let setup = SetupPaths { directory: directory.to_owned(), git_dir, common_dir };
        let layout = Config::from_named_file(environment, directory, &setup.config(), Scope::Local)?;
        match Format::read(&layout)? {
            Verdict::Unversioned | Verdict::Supported(_) => Ok(Some(setup)),
            Verdict::Rejected(reason) => {
                let name = setup.git_dir.as_path();
                let notices = Notices::default();
                notices.warning(message([&"ignoring git dir '" as _, &name as _, &"': " as _, &reason as _]));
                if let Some(mut stderr) = crate::system::stderr_file() {
                    let _ = notices.write_to(&mut stderr);
                }
                Ok(None)
            }
            Verdict::Unsupported { reason, .. } => Err(reason),
        }
    }

    fn search(environment: &Environment, directory: &Path) -> Result<Search> {
        if let Some(git_dir) = environment.get("GIT_DIR") {
            return Self::search_explicit(environment, directory, Path::new(git_dir));
        }
        let ceiling = ceiling(environment, directory);
        let across = environment.flag("GIT_DISCOVERY_ACROSS_FILESYSTEM", false)?;
        let device = |path: &Path| {
            fs::metadata(path).map(|m| m.dev()).map_err(|e| Error::io("failed to stat", path, &e))
        };
        let start = device(directory)?;
        for candidate in directory.ancestors() {
            if ceiling.as_ref().is_some_and(|ceiling| candidate == ceiling) && candidate != directory {
                break;
            }
            if !across && device(candidate)? != start {
                return Ok(Search::NotFound(Error::Fatal(message([
                    &"not a git repository (or any parent up to mount point " as _,
                    &candidate as _,
                    &")\nStopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set)." as _,
                ]))));
            }
            let dot_git = candidate.join(".git");
            if let Some(git_dir) = read_dot_git(environment, &dot_git)? {
                let gitfile = (git_dir != dot_git).then_some(dot_git.as_path());
                let git_dir = match gitfile {
                    Some(_) => fs::canonicalize(&git_dir).map_err(|e| Error::io("Invalid path", &git_dir, &e))?,
                    None => git_dir,
                };
                if let Some(refusal) = ownership_refusal(environment, gitfile, Some(candidate), &git_dir)? {
                    return Ok(Search::NotFound(refusal));
                }
                let name = match gitfile {
                    Some(_) => git_dir.clone(),
                    None => PathBuf::from(".git"),
                };
                return Ok(Search::Found(Location {
                    git_dir,
                    name,
                    root: candidate.to_owned(),
                    is_explicit: false,
                    work_tree: Some(candidate.to_owned()),
                }));
            }
            if is_git_directory(environment, candidate)? {
                trace2::data(
                    "setup",
                    None,
                    "implicit-bare-repository",
                    candidate.as_os_str().as_bytes(),
                );
                let refusal = match bare_refusal(environment, candidate)? {
                    None => ownership_refusal(environment, None, None, candidate)?,
                    refusal => refusal,
                };
                if let Some(refusal) = refusal {
                    return Ok(Search::NotFound(refusal));
                }
                return Ok(Search::Found(Location {
                    git_dir: candidate.to_owned(),
                    name: PathBuf::from("."),
                    root: candidate.to_owned(),
                    is_explicit: false,
                    work_tree: None,
                }));
            }
        }
        Ok(Search::NotFound(Error::fatal("not a git repository (or any of the parent directories): .git")))
    }

    fn search_explicit(environment: &Environment, directory: &Path, named: &Path) -> Result<Search> {
        let path = directory.join(named);
        let git_dir = match read_dot_git(environment, &path)? {
            Some(git_dir) => git_dir,
            None if is_git_directory(environment, &path)? => path.clone(),
            None => {
                return Ok(Search::NotFound(Error::Fatal(message([
                    &"not a git repository: '" as _,
                    &named as _,
                    &"'" as _,
                ]))));
            }
        };
        // Without a configured worktree, an explicit GIT_DIR makes the current directory one.
        let implicit = environment.flag("GIT_IMPLICIT_WORK_TREE", true)?;
        let name = if git_dir == path {
            named.to_owned()
        } else {
            fs::canonicalize(&git_dir).map_err(|e| Error::io("Invalid path", &git_dir, &e))?
        };
        Ok(Search::Found(Location {
            git_dir,
            name,
            root: directory.to_owned(),
            is_explicit: true,
            work_tree: implicit.then(|| directory.to_owned()),
        }))
    }

    fn open(environment: &Environment, location: Location, directory: &Path) -> Result<Self> {
        match Inspection::new(environment, location, directory)? {
            Inspection::Accepted(place, format) => Self::load(environment, place, format?, true),
            Inspection::Rejected(reason) => Err(Error::Fatal(reason)),
        }
    }

    fn load(
        environment: &Environment,
        place: Place,
        format: Format,
        check_deprecated_config: bool,
    ) -> Result<Self> {
        let Place { git_dir, common_dir, work_tree, worktree_config_is_bogus, setup, .. } = place;
        let config = Config::default();
        let mut repository =
            Self { git_dir, common_dir, work_tree, worktree_config_is_bogus, format, config, setup };
        repository.config = Config::load(environment, Some(RepositoryView::from(&repository)))?;
        if check_deprecated_config
            && BREAKING_CHANGES
            && let Some(text) = crate::config::auto_comment_char_removed(&repository.config)
        {
            return Err(Error::Fatal(text));
        }
        Ok(repository)
    }

    /// The directory with the refs of this worktree, and the one with those that all worktrees
    /// share. `GIT_COMMON_DIR` does not count here. Upstream `refs_compute_filesystem_location`.
    pub(crate) fn ref_directories(&self) -> Result<(PathBuf, PathBuf)> {
        let common = named_common_dir(&self.git_dir)?;
        let Some(location) = &self.format.ref_location else { return Ok((self.git_dir.clone(), common)) };
        let shared = real_path(&common.join(location))?;
        let own = match self.git_dir.file_name() {
            Some(id) if common != self.git_dir => shared.join("worktrees").join(id),
            _ => shared.clone(),
        };
        Ok((own, shared))
    }

    pub fn is_bare(&self) -> bool {
        self.work_tree.is_none()
    }

    /// Upstream `startup_info->original_cwd`: the directory the process started in, relative
    /// to the worktree root, when it started strictly inside the worktree.
    pub fn original_cwd(&self, environment: &Environment) -> Option<Vec<u8>> {
        let work_tree = self.work_tree.as_deref()?;
        let startup = startup_directory(environment)?;
        let relative = startup.strip_prefix(work_tree).ok()?;
        if relative.as_os_str().is_empty() {
            return None;
        }
        let precompose = crate::convert::Precompose::from_config(&self.config).ok()?;
        Some(precompose.bytes(relative.as_os_str().as_bytes()))
    }

    /// Where relative paths in the environment start: the root of the worktree that `directory`
    /// is in, and `directory` elsewhere, because upstream first goes to that root.
    pub fn start_directory<'a>(&'a self, directory: &'a Path) -> &'a Path {
        self.work_tree.as_deref().filter(|root| directory.starts_with(root)).unwrap_or(directory)
    }

    /// `directory` relative to the worktree root with a trailing slash, as pathspecs and
    /// `git rev-parse --show-prefix` expect. `None` outside the worktree; empty at its root.
    pub fn prefix(&self, directory: &Path) -> Option<OsString> {
        let relative = directory.strip_prefix(self.work_tree.as_ref()?).ok()?;
        let mut prefix = relative.as_os_str().as_bytes().to_vec();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        Some(OsString::from_vec(prefix))
    }
}

/// The directory the process started in: the shell's `PWD` before any `-C`, resolved, or
/// the current directory when the environment names none. Upstream records `getcwd` before
/// parsing global options; commands here only see what the parent left behind.
pub fn startup_directory(environment: &Environment) -> Option<PathBuf> {
    if let Some(pwd) = environment.get("PWD") {
        let path = Path::new(pwd);
        if path.is_absolute()
            && let Ok(resolved) = fs::canonicalize(path)
            && resolved.is_dir()
        {
            return Some(resolved);
        }
    }
    let directory = std::env::current_dir().ok()?;
    let resolved = fs::canonicalize(directory).ok()?;
    resolved.is_dir().then_some(resolved)
}

/// The parts of a repository that do not depend on how it stores objects and refs.
#[derive(Debug)]
struct Place {
    git_dir: PathBuf,
    common_dir: PathBuf,
    work_tree: Option<PathBuf>,
    worktree_config_is_bogus: bool,
    setup: SetupPaths,
    worktree_config: bool,
}

enum Inspection {
    /// The format is an error when upstream can use the repository but xgit cannot.
    Accepted(Place, Result<Format>),
    /// Upstream cannot use the repository either, for this reason.
    Rejected(Vec<u8>),
}

impl Inspection {
    fn new(environment: &Environment, location: Location, directory: &Path) -> Result<Self> {
        let Location { git_dir, name, root, is_explicit, work_tree: default_work_tree } = location;
        let git_dir = fs::canonicalize(&git_dir).map_err(|e| Error::io("cannot access", &git_dir, &e))?;
        let common_dir = common_dir(environment, &git_dir)?;
        let is_linked = git_dir != common_dir;
        let setup_in = |directory: &Path, git_dir: PathBuf| SetupPaths {
            directory: directory.to_owned(),
            common_dir: if is_linked { common_dir.clone() } else { git_dir.clone() },
            git_dir,
        };
        // The format is read without includes: they cannot decide how to read the repository.
        let early = setup_in(&root, name.clone());
        let read = |name: &Path, scope| Config::from_named_file(environment, &root, name, scope);
        let mut layout = read(&early.config(), Scope::Local)?;
        let (format, worktree_config) = match Format::read(&layout)? {
            Verdict::Unversioned => (Ok(Format::UNVERSIONED), false),
            Verdict::Supported(format) => {
                let worktree_config = format.worktree_config;
                (Ok(format), worktree_config)
            }
            Verdict::Unsupported { reason, worktree_config } => (Err(reason), worktree_config),
            Verdict::Rejected(reason) => return Ok(Self::Rejected(reason)),
        };
        if worktree_config {
            layout.append(read(&early.worktree_config(), Scope::Worktree)?);
        }
        let refs = ref_storage_from(environment)?;
        let objects = object_storage_from(environment)?;
        let format = format.map(|mut format| {
            if let Some((refs, location)) = refs {
                (format.refs, format.ref_location) = (refs, location);
            }
            if let Some(location) = objects {
                format.object_location = location;
            }
            format
        });

        // The shared file speaks for the main worktree only, unless each worktree has its own.
        let applies = !is_linked || worktree_config;
        let configured = layout.get("core.worktree").filter(|_| applies);
        let bare = applies && layout.flag("core.bare")? == Some(true);
        let named = environment.get("GIT_WORK_TREE");
        let worktree_config_is_bogus = named.is_none() && bare && configured.is_some();
        if worktree_config_is_bogus {
            let notices = Notices::default();
            notices.warning("core.bare and core.worktree do not make sense");
            if let Some(mut stderr) = crate::system::stderr_file() {
                let _ = notices.write_to(&mut stderr);
            }
        }
        let work_tree = if let Some(named) = named {
            if named.is_empty() {
                return Err(Error::fatal("The empty string is not a valid path"));
            }
            Some(directory.join(named))
        } else if bare {
            None
        } else if let Some(entry) = configured {
            Some(git_dir.join(OsStr::from_bytes(entry.string()?)))
        } else {
            default_work_tree
        };
        let work_tree = match work_tree {
            Some(path) => Some(real_path_die_on_error(&path)?),
            None => None,
        };
        let is_configured = configured.is_some() || named.is_some();
        let name = if root == directory { name } else { git_dir.clone() };
        let setup = if is_explicit || is_configured {
            match work_tree.as_deref().filter(|&tree| tree != directory && directory.starts_with(tree)) {
                Some(tree) => setup_in(tree, git_dir.clone()),
                None => setup_in(directory, name),
            }
        } else if work_tree.is_none() {
            setup_in(directory, name)
        } else {
            early
        };
        let place = Place { git_dir, common_dir, work_tree, worktree_config_is_bogus, setup, worktree_config };
        Ok(Self::Accepted(place, format))
    }
}

/// The repository as `git config` opens it, and no other command. Where
/// [`Repository::discover`] refuses an extension that upstream knows and xgit lacks, this
/// still gives access to the configuration files, so that the extension can be removed. What
/// needs objects or refs goes through [`RepositoryView::contents`], which then refuses.
#[derive(Debug)]
pub struct RepositoryForConfig(Access);

#[derive(Debug)]
enum Access {
    Full(Repository),
    FilesOnly { place: Place, reason: Error },
}

impl RepositoryForConfig {
    /// As [`Repository::discover`], except that `None` also stands for a repository whose
    /// version or extensions upstream rejects, which leaves a warning.
    pub fn discover(environment: &Environment, directory: &Path, notices: &Notices) -> Result<Option<Self>> {
        let Search::Found(location) = Repository::search(environment, directory)? else { return Ok(None) };
        Ok(match Inspection::new(environment, location, directory)? {
            Inspection::Accepted(place, Ok(format)) => {
                // `git config` must be able to change a setting that repository setup refuses.
                Some(Self(Access::Full(Repository::load(environment, place, format, false)?)))
            }
            Inspection::Accepted(place, Err(reason @ Error::Unsupported(_))) => {
                Some(Self(Access::FilesOnly { place, reason }))
            }
            Inspection::Accepted(_, Err(error)) => return Err(error),
            Inspection::Rejected(reason) => {
                notices.warning(reason);
                None
            }
        })
    }

    pub fn view(&self) -> RepositoryView<'_> {
        match &self.0 {
            Access::Full(repository) => repository.into(),
            Access::FilesOnly { place, reason } => RepositoryView {
                setup: &place.setup,
                common_dir: &place.common_dir,
                work_tree: place.work_tree.as_deref(),
                worktree_config: place.worktree_config,
                contents: Err(reason),
            },
        }
    }

    /// The settings in effect.
    pub fn config(&self, environment: &Environment) -> Result<Config> {
        match &self.0 {
            Access::Full(repository) => Ok(repository.config.clone()),
            Access::FilesOnly { .. } => Config::load(environment, Some(self.view())),
        }
    }
}

/// What reading configuration needs to know of a repository.
#[derive(Clone, Copy, Debug)]
pub struct RepositoryView<'a> {
    pub setup: &'a SetupPaths,
    pub common_dir: &'a Path,
    pub work_tree: Option<&'a Path>,
    pub worktree_config: bool,
    contents: Result<&'a Repository, &'a Error>,
}

impl<'a> RepositoryView<'a> {
    /// The repository, to read objects or refs from.
    pub fn contents(&self) -> Result<&'a Repository> {
        self.contents.map_err(Clone::clone)
    }
}

impl<'a> From<&'a Repository> for RepositoryView<'a> {
    fn from(repository: &'a Repository) -> Self {
        Self {
            setup: &repository.setup,
            common_dir: &repository.common_dir,
            work_tree: repository.work_tree.as_deref(),
            worktree_config: repository.format.worktree_config,
            contents: Ok(repository),
        }
    }
}

/// The result of looking for a repository.
#[derive(Debug)]
pub enum Discovery {
    Found(Repository),
    /// Holds the error to report when the command cannot run without a repository.
    NotFound(Error),
}

/// What the configuration file of a repository says about its format.
pub(crate) enum Verdict {
    /// There is no version. Upstream then ignores the extensions too.
    Unversioned,
    Supported(Format),
    /// Upstream can use the repository, xgit cannot.
    Unsupported { reason: Error, worktree_config: bool },
    /// Upstream cannot use it either.
    Rejected(Vec<u8>),
}

enum Extension {
    Applied,
    Unknown,
}

impl Format {
    pub(crate) const UNVERSIONED: Self = Self {
        version: 0,
        hash: HashKind::Sha1,
        compat: None,
        refs: RefFormat::Files,
        ref_location: None,
        object_location: None,
        worktree_config: false,
        precious_objects: false,
        partial_clone: None,
        relative_worktrees: false,
        submodule_path_config: false,
    };

    /// Reads the format and judges every extension.
    pub(crate) fn read(config: &Config) -> Result<Verdict> {
        let version = config.integer("core.repositoryformatversion")?;
        let mut format = Self::UNVERSIONED;
        let mut unknown: Vec<&[u8]> = Vec::new();
        let mut needs_v1: Vec<&[u8]> = Vec::new();
        for entry in config.entries() {
            let Some(name) = entry.key.strip_prefix(b"extensions.") else { continue };
            match format.apply_extension(name, entry)? {
                Extension::Applied => {}
                Extension::Unknown => {
                    unknown.push(name);
                    continue;
                }
            }
            if name == b"compatobjectformat" && needs_v1.contains(&name) {
                let first = config.get_all("extensions.compatobjectformat").next();
                let first = first.and_then(|entry| entry.value.as_deref()).unwrap_or_default();
                let problem = "'extensions.compatobjectformat' already specified as '";
                return Err(bad_line(entry, message([&problem as _, &first as _, &"'" as _])));
            }
            if is_for_version_1(name) {
                needs_v1.push(name);
            }
        }
        let Some(version) = version.filter(|&version| version >= 0) else { return Ok(Verdict::Unversioned) };
        format.version = version;
        if version > 1 {
            let reason = format!("Expected git repo version <= 1, found {version}");
            return Ok(Verdict::Rejected(reason.into_bytes()));
        }
        let complaint = |one: &str, many: &str, names: &[&[u8]]| {
            let mut text = if names.len() == 1 { one } else { many }.as_bytes().to_vec();
            for name in names {
                text.extend_from_slice(b"\n\t");
                text.extend_from_slice(name);
            }
            Ok(Verdict::Rejected(text))
        };
        if version >= 1 && !unknown.is_empty() {
            return complaint(
                "unknown repository extension found:",
                "unknown repository extensions found:",
                &unknown,
            );
        }
        if version == 0 && !needs_v1.is_empty() {
            return complaint(
                "repo version is 0, but v1-only extension found:",
                "repo version is 0, but v1-only extensions found:",
                &needs_v1,
            );
        }
        let same = format.compat.filter(|&compat| compat == format.hash).map(|hash| {
            let name = hash.name();
            Error::unsupported(format!("extensions.compatObjectFormat = {name} in a repository that uses {name}"))
        });
        Ok(match same {
            Some(reason) => Verdict::Unsupported { reason, worktree_config: format.worktree_config },
            None => Verdict::Supported(format),
        })
    }

    fn apply_extension(&mut self, name: &[u8], entry: &Entry) -> Result<Extension> {
        let invalid = |value: &[u8]| {
            let problem = [&"invalid value for '" as _, &entry.key as _, &"': '" as _, &value as _, &"'" as _];
            bad_line(entry, message(problem))
        };
        match name {
            b"noop" | b"noop-v1" => {}
            b"preciousobjects" => self.precious_objects = entry.flag()?,
            b"partialclone" => self.partial_clone = Some(entry.string()?.to_vec()),
            b"worktreeconfig" => self.worktree_config = entry.flag()?,
            b"relativeworktrees" => self.relative_worktrees = entry.flag()?,
            b"objectformat" => {
                let value = entry.string()?;
                self.hash = HashKind::from_name(value).ok_or_else(|| invalid(value))?;
            }
            b"refstorage" => {
                let value = entry.string()?;
                (self.refs, self.ref_location) = ref_storage(value).ok_or_else(|| invalid(value))?;
            }
            b"compatobjectformat" => {
                let value = entry.string()?;
                self.compat = Some(HashKind::from_name(value).ok_or_else(|| invalid(value))?);
            }
            b"objectstorage" => {
                let value = entry.string()?;
                self.object_location = object_storage(value).ok_or_else(|| invalid(value))?;
            }
            b"submodulepathconfig" => self.submodule_path_config = entry.flag()?,
            _ => return Ok(Extension::Unknown),
        }
        Ok(Extension::Applied)
    }
}

/// The first extension the repository names that no format version knows, which upstream
/// `upgrade_repository_format` refuses to carry from version 0 into version 1.
pub(crate) fn unknown_extension(config: &Config) -> Result<Option<Vec<u8>>> {
    let mut format = Format::UNVERSIONED;
    for entry in config.entries() {
        let Some(name) = entry.key.strip_prefix(b"extensions.") else { continue };
        if matches!(format.apply_extension(name, entry)?, Extension::Unknown) {
            return Ok(Some(name.to_vec()));
        }
    }
    Ok(None)
}

/// The error for a setting that upstream refuses while it reads the file.
fn bad_line(entry: &Entry, problem: Vec<u8>) -> Error {
    let place = match &entry.origin {
        Origin::File { path, line } => {
            message([&format!("\nfatal: bad config line {line} in file ") as _, &&**path as _])
        }
        Origin::Stdin { .. } | Origin::Blob { .. } | Origin::CommandLine => Vec::new(),
    };
    Error::Failed { message: [problem, place].concat(), status: 128 }
}

/// Whether a configuration with a version has a known extension that only version 1 allows.
pub(crate) fn needs_version_1(config: &Config) -> Result<bool> {
    if config.integer("core.repositoryformatversion")?.is_none_or(|version| version < 0) {
        return Ok(false);
    }
    let mut format = Format::UNVERSIONED;
    for entry in config.entries() {
        let Some(name) = entry.key.strip_prefix(b"extensions.") else { continue };
        if is_for_version_1(name) && !matches!(format.apply_extension(name, entry)?, Extension::Unknown) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether upstream refuses a repository below version 1 that has the extension.
fn is_for_version_1(extension: &[u8]) -> bool {
    !matches!(extension, b"noop" | b"preciousobjects" | b"partialclone" | b"worktreeconfig")
}

/// A storage format and the location after `://`, if there is one.
fn split_uri(value: &[u8]) -> (&[u8], Option<PathBuf>) {
    match value.windows(3).position(|window| window == b"://") {
        Some(at) => (&value[..at], Some(PathBuf::from(OsStr::from_bytes(&value[at + 3..])))),
        None => (value, None),
    }
}

/// The ref format and location that a setting names. `None` for an unknown format.
pub(crate) fn ref_storage(value: &[u8]) -> Option<(RefFormat, Option<PathBuf>)> {
    let (name, location) = split_uri(value);
    Some((RefFormat::from_name(name)?, location))
}

/// The object location that a setting names. `None` for an unknown format.
pub(crate) fn object_storage(value: &[u8]) -> Option<Option<PathBuf>> {
    let (name, location) = split_uri(value);
    (name == b"files").then(|| location.filter(|location| !location.as_os_str().is_empty()))
}

/// Upstream `object_storage_format_to_name`: the canonical name of a format URI, without its
/// payload.
pub(crate) fn object_storage_format_name(value: &[u8]) -> Option<&'static [u8]> {
    let (name, _) = split_uri(value);
    (name == b"files").then_some(b"files".as_slice())
}

/// Upstream `object_storage_format_by_name`: a bare format name, refusing a URI payload.
pub(crate) fn object_storage_by_name(value: &[u8]) -> Option<&'static [u8]> {
    let (name, location) = split_uri(value);
    if location.is_some() {
        return None;
    }
    object_storage_format_name(name)
}

/// The ref storage that the environment chooses over the configured one.
fn ref_storage_from(environment: &Environment) -> Result<Option<(RefFormat, Option<PathBuf>)>> {
    let chosen = ["GIT_REF_STORAGE_FORMAT", "GIT_REFERENCE_BACKEND"].into_iter().find_map(|name| environment.get(name));
    let Some(name) = chosen else { return Ok(None) };
    let unknown = || Error::Fatal(message([&"unknown ref storage format: '" as _, &name as _, &"'" as _]));
    ref_storage(name.as_bytes()).ok_or_else(unknown).map(Some)
}

/// The object location that the environment chooses over the configured one.
fn object_storage_from(environment: &Environment) -> Result<Option<Option<PathBuf>>> {
    let Some(name) = environment.get("GIT_OBJECT_STORAGE_FORMAT") else { return Ok(None) };
    let unknown = || Error::Fatal(message([&"unknown object storage format: '" as _, &name as _, &"'" as _]));
    object_storage(name.as_bytes()).ok_or_else(unknown).map(Some)
}

/// Upstream `is_git_directory`: a plausible `HEAD`, an object store and `refs`.
fn is_git_directory(environment: &Environment, path: &Path) -> Result<bool> {
    let searchable = |path: &Path| {
        rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    };
    if !is_valid_head(&path.join("HEAD")) {
        return Ok(false);
    }
    let common = match common_dir(environment, path) {
        Err(_) if environment.get("GIT_COMMON_DIR").is_some() => return Ok(false),
        common => common?,
    };
    let objects = environment.get("GIT_OBJECT_DIRECTORY").map_or_else(|| common.join("objects"), PathBuf::from);
    Ok(searchable(&objects) && searchable(&common.join("refs")))
}

fn is_valid_head(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path) {
        return target.as_os_str().as_bytes().starts_with(b"refs/");
    }
    let mut text = Vec::new();
    let read = fs::File::open(path).and_then(|file| file.take(255).read_to_end(&mut text));
    if read.is_err() {
        return false;
    }
    if let Some(target) = text.strip_prefix(b"ref:") {
        return ctype::trim_start(target).starts_with(b"refs/");
    }
    [HashKind::Sha256, HashKind::Sha1]
        .into_iter()
        .any(|kind| text.get(..kind.hex_len()).is_some_and(|hex| Oid::from_hex(kind, hex).is_some()))
}

pub(crate) fn common_dir(environment: &Environment, git_dir: &Path) -> Result<PathBuf> {
    if let Some(common) = environment.get("GIT_COMMON_DIR") {
        return real_path(Path::new(common));
    }
    named_common_dir(git_dir)
}

/// Upstream `real_pathdup(path, 1)`: the canonical path, or the first component that does not
/// exist named in the error. A missing last component is allowed.
fn real_path_die_on_error(path: &Path) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                && !parent.as_os_str().is_empty()
                && let Ok(resolved) = fs::canonicalize(parent)
            {
                return Ok(resolved.join(name));
            }
            let mut missing = path.to_owned();
            while let Some(parent) = missing.parent() {
                if parent.as_os_str().is_empty() || parent == missing || parent.exists() {
                    break;
                }
                missing = parent.to_owned();
            }
            Err(Error::io("Invalid path", &missing, &error))
        }
    }
}

/// The shared directory that a git directory itself names. Upstream `get_common_dir_noenv`.
fn named_common_dir(git_dir: &Path) -> Result<PathBuf> {
    let pointer = git_dir.join("commondir");
    let text = match fs::read(&pointer) {
        Ok(text) if text.is_empty() => {
            // Upstream prints whatever `errno` holds, which no failed call has set.
            let reason = errno_text(&std::io::Error::from_raw_os_error(0));
            return Err(Error::Fatal(message([
                &"failed to read " as _,
                &pointer.as_path() as _,
                &format!(": {reason}") as _,
            ])));
        }
        Ok(text) => text,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(git_dir.to_owned());
        }
        Err(e) => {
            let (pointer, reason) = (pointer.as_path(), format!(": {}", errno_text(&e)));
            return Err(Error::Fatal(message([&"failed to read " as _, &pointer as _, &reason as _])));
        }
    };
    let common = git_dir.join(OsStr::from_bytes(trim_newlines(&text)));
    real_path(&common)
}

/// The shared directory of the linked worktree whose `.git` file `path` is. `None` when it is
/// anything else, valid or not.
pub fn shared_directory(environment: &Environment, path: &Path) -> Result<Option<PathBuf>> {
    if !path.is_file() {
        return Ok(None);
    }
    let Ok(Some(git_dir)) = read_dot_git(environment, path) else { return Ok(None) };
    let git_dir = real_path(&git_dir)?;
    let common = common_dir(environment, &git_dir)?;
    Ok((common != git_dir).then_some(common))
}

/// Resolves `.git`: a repository directory, or a file that names one. `None` when neither.
pub(crate) fn read_dot_git(environment: &Environment, path: &Path) -> Result<Option<PathBuf>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(Error::Fatal(message([&"error reading '" as _, &path as _, &"'" as _]))),
    };
    if metadata.is_dir() {
        return Ok(is_git_directory(environment, path)?.then(|| path.to_owned()));
    }
    let refuse = |what: &str| Error::Fatal(message([&format!("{what}: ") as _, &path as _]));
    if !metadata.is_file() {
        return Err(Error::Fatal(message([&"not a regular file: '" as _, &path as _, &"'" as _])));
    }
    if metadata.len() > MAX_GITFILE_LEN {
        return Err(Error::Fatal(message([&"too large to be a .git file: '" as _, &path as _, &"'" as _])));
    }
    let text = fs::read(path).map_err(|e| Error::io("error opening", path, &e))?;
    let target = text.strip_prefix(b"gitdir: ").ok_or_else(|| refuse("invalid gitfile format"))?;
    let target = trim_newlines(target);
    if target.is_empty() {
        return Err(refuse("no path in gitfile"));
    }
    let git_dir = path.with_file_name("").join(OsStr::from_bytes(target));
    if !is_git_directory(environment, &git_dir)? {
        return Err(refuse("gitfile does not point to a valid repository"));
    }
    Ok(Some(git_dir))
}

fn trim_newlines(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|byte| !matches!(byte, b'\n' | b'\r')).map_or(0, |last| last + 1);
    &text[..end]
}

/// The nearest configured directory above `directory` that discovery must not enter.
fn ceiling(environment: &Environment, directory: &Path) -> Option<PathBuf> {
    let list = environment.get("GIT_CEILING_DIRECTORIES")?;
    let mut resolve = true;
    std::env::split_paths(list)
        .filter_map(|entry| {
            if entry.as_os_str().is_empty() {
                // Entries after an empty one are trusted not to contain symlinks.
                resolve = false;
                return None;
            }
            if !entry.is_absolute() {
                return None;
            }
            if resolve { fs::canonicalize(entry).ok() } else { Some(entry) }
        })
        .filter(|entry| directory != entry && directory.starts_with(entry))
        .max_by_key(|entry| entry.components().count())
}

/// Why a bare repository that was found, not named, may not be used.
fn bare_refusal(environment: &Environment, path: &Path) -> Result<Option<Error>> {
    let config = Config::load_protected(environment)?;
    let mut explicit = BREAKING_CHANGES;
    for entry in config.get_all("safe.barerepository") {
        explicit = match entry.string()? {
            b"explicit" => true,
            b"all" => false,
            _ => return Err(Error::Fatal(entry.refusal())),
        };
    }
    let bytes = path.as_os_str().as_bytes();
    let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    let belongs_to_work_tree = path.file_name() == Some(OsStr::new(".git"))
        || contains(b"/.git/worktrees/")
        || contains(b"/.git/modules/");
    Ok((explicit && !belongs_to_work_tree).then(|| {
        Error::Fatal(message([
            &"cannot use bare repository '" as _,
            &path as _,
            &"' (safe.bareRepository is 'explicit')" as _,
        ]))
    }))
}

/// Refuses a repository another user could have planted, unless `safe.directory` allows it.
fn ownership_refusal(
    environment: &Environment,
    gitfile: Option<&Path>,
    work_tree: Option<&Path>,
    git_dir: &Path,
) -> Result<Option<Error>> {
    let pretend_foreign = environment.flag("GIT_TEST_ASSUME_DIFFERENT_OWNER", false)?;
    let paths = [gitfile, work_tree, Some(git_dir)];
    if !pretend_foreign && paths.into_iter().flatten().all(|path| is_owned(environment, path)) {
        return Ok(None);
    }
    let named = work_tree.unwrap_or(git_dir);
    let target = fs::canonicalize(named).unwrap_or_else(|_| named.to_owned());
    let config = Config::load_protected(environment)?;
    let notices = Notices::default();
    let mut allowed = false;
    for entry in config.get_all("safe.directory") {
        allowed = match entry.value.as_deref() {
            None | Some(b"") => false,
            Some(b"*") => true,
            Some(_) => allowed || match entry.path(environment)? {
                Some(path) if path.is_absolute() || path.as_os_str() == "." => allows(&path, &target),
                Some(path) => {
                    let path = path.as_path();
                    notices.warning(message([&"safe.directory '" as _, &path as _, &"' not absolute" as _]));
                    false
                }
                None => false,
            },
        };
    }
    if let Some(mut stderr) = crate::system::stderr_file() {
        let _ = notices.write_to(&mut stderr);
    }
    if allowed {
        return Ok(None);
    }
    let mut word = Vec::new();
    quote::shell_if_needed(target.as_os_str().as_bytes(), &mut word);
    let target = target.as_path();
    Ok(Some(Error::Fatal(message([
        &"detected dubious ownership in repository at '" as _,
        &target as _,
        &"'\nTo add an exception for this directory, call:\n\n\tgit config --global --add safe.directory " as _,
        &word as _,
    ]))))
}

fn allows(entry: &Path, target: &Path) -> bool {
    if entry.file_name() == Some(OsStr::new("*")) {
        let parent = entry.parent().and_then(|parent| fs::canonicalize(parent).ok());
        return parent.is_some_and(|parent| target != parent && target.starts_with(parent));
    }
    fs::canonicalize(entry).is_ok_and(|entry| entry == target)
}

fn is_owned(environment: &Environment, path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else { return false };
    let user = rustix::process::geteuid();
    if user.is_root() && metadata.uid() != 0 {
        let invoker = environment.get("SUDO_UID").and_then(OsStr::to_str);
        return invoker.and_then(|uid| uid.parse().ok()) == Some(metadata.uid());
    }
    metadata.uid() == user.as_raw()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository skeleton in a directory that is removed when the test ends.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str, config: &str) -> Self {
            let root = std::env::temp_dir().join(format!("xgit-{}-{name}", std::process::id()));
            for directory in ["work/sub", "work/.git/objects", "work/.git/refs"] {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            let root = fs::canonicalize(root).unwrap();
            fs::write(root.join("work/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
            fs::write(root.join("work/.git/config"), config).unwrap();
            Self(root)
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn isolated() -> Environment {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment
    }

    fn found(environment: &Environment, directory: &Path) -> Repository {
        match Repository::discover(environment, directory).unwrap() {
            Discovery::Found(repository) => repository,
            Discovery::NotFound(error) => panic!("not found: {error:?}"),
        }
    }

    #[test]
    fn discovery_walks_up_and_computes_the_prefix() {
        let fixture = Fixture::new("walk", "[core]\nrepositoryformatversion = 0\nbare = false\n");
        let repository = found(&isolated(), &fixture.path("work/sub"));
        assert_eq!(repository.work_tree, Some(fixture.path("work")));
        assert_eq!(repository.git_dir, fixture.path("work/.git"));
        assert_eq!(repository.prefix(&fixture.path("work/sub")), Some("sub/".into()));
        assert_eq!(repository.prefix(&fixture.path("work")), Some("".into()));
    }

    #[test]
    fn a_linked_worktree_shares_the_common_directory() {
        let fixture = Fixture::new("linked", "[core]\nbare = true\n");
        fs::create_dir_all(fixture.path("work/.git/worktrees/w")).unwrap();
        fs::create_dir_all(fixture.path("linked")).unwrap();
        fs::write(fixture.path("work/.git/worktrees/w/HEAD"), "ref: refs/heads/w\n").unwrap();
        fs::write(fixture.path("work/.git/worktrees/w/commondir"), "../..\n").unwrap();
        fs::write(fixture.path("linked/.git"), "gitdir: ../work/.git/worktrees/w\n").unwrap();
        let repository = found(&isolated(), &fixture.path("linked"));
        assert_eq!(repository.git_dir, fixture.path("work/.git/worktrees/w"));
        assert_eq!(repository.common_dir, fixture.path("work/.git"));
        assert_eq!(repository.work_tree, Some(fixture.path("linked")));
    }

    #[test]
    fn extensions_select_formats_and_unknown_ones_are_refused() {
        let v1 = "[core]\nrepositoryformatversion = 1\n[extensions]\n";
        let fixture = Fixture::new("v1", &format!("{v1}objectformat = sha256\nrefstorage = reftable\n"));
        let repository = found(&isolated(), &fixture.path("work"));
        assert_eq!((repository.format.hash, repository.format.refs), (HashKind::Sha256, RefFormat::Reftable));

        for (hash, other) in [(HashKind::Sha1, HashKind::Sha256), (HashKind::Sha256, HashKind::Sha1)] {
            let settings = |compat: HashKind| {
                format!("{v1}compatobjectformat = {}\nobjectformat = {}\n[a]\nb = 1\n", compat.name(), hash.name())
            };
            let fixture = Fixture::new("compat", &settings(other));
            let format = found(&isolated(), &fixture.path("work")).format;
            assert_eq!((format.hash, format.compat), (hash, Some(other)));

            let fixture = Fixture::new("compat-same", &settings(hash));
            let error = Repository::discover(&isolated(), &fixture.path("work")).unwrap_err();
            assert!(matches!(error, Error::Unsupported(_)), "{error:?}");
            let notices = Notices::default();
            let repository = RepositoryForConfig::discover(&isolated(), &fixture.path("work"), &notices);
            let config = repository.unwrap().unwrap().config(&isolated()).unwrap();
            assert_eq!(config.integer("a.b"), Ok(Some(1)));
        }

        let fixture = Fixture::new("unknown", &format!("{v1}novel = 1\n"));
        let error = Repository::discover(&isolated(), &fixture.path("work")).unwrap_err();
        assert_eq!(error, Error::fatal("unknown repository extension found:\n\tnovel"));

        let v0 = "[core]\nrepositoryformatversion = 0\n[extensions]\n";
        let fixture = Fixture::new("v0", &format!("{v0}objectformat = sha256\n"));
        let error = Repository::discover(&isolated(), &fixture.path("work")).unwrap_err();
        assert_eq!(error, Error::fatal("repo version is 0, but v1-only extension found:\n\tobjectformat"));

        let fixture = Fixture::new("unversioned", "[extensions]\nobjectformat = sha256\nnovel = 1\n");
        assert_eq!(found(&isolated(), &fixture.path("work")).format.hash, HashKind::Sha1);
    }

    #[test]
    fn a_missing_feature_leaves_only_the_configuration() {
        let v1 = "[core]\nrepositoryformatversion = 1\n[extensions]\n";
        let environment = isolated();
        let open = |fixture: &Fixture, notices: &Notices| {
            RepositoryForConfig::discover(&environment, &fixture.path("work"), notices)
        };
        let extension = "compatobjectformat = sha1";
        let fixture = Fixture::new("missing", &format!("{v1}{extension}\n[a]\nb = 1\n"));
        let reason = Error::unsupported("extensions.compatObjectFormat = sha1 in a repository that uses sha1");
        assert_eq!(Repository::discover(&environment, &fixture.path("work")).unwrap_err(), reason);
        let repository = open(&fixture, &Notices::default()).unwrap().unwrap();
        assert_eq!(repository.config(&environment).unwrap().integer("a.b"), Ok(Some(1)));
        assert_eq!(repository.view().contents().unwrap_err(), reason);

        let fixture = Fixture::new("rejected", &format!("{v1}compatobjectformat = sha256\nnovel = 1\n"));
        let notices = Notices::default();
        assert!(open(&fixture, &notices).unwrap().is_none());
        assert_eq!(notices.take().len(), 1);

        let fixture = Fixture::new("invalid", &format!("{v1}compatobjectformat = md5\n"));
        assert!(matches!(open(&fixture, &notices), Err(Error::Failed { status: 128, .. })));
    }

    #[test]
    fn storage_settings_name_a_format_and_a_location() {
        let v1 = "[core]\nrepositoryformatversion = 1\n[extensions]\n";
        for value in ["files", "files://"] {
            let fixture = Fixture::new("objects", &format!("{v1}objectstorage = {value}\n"));
            assert_eq!(found(&isolated(), &fixture.path("work")).format.object_location, None);
        }
        let fixture = Fixture::new("storage", &format!("{v1}refstorage = reftable://first\nobjectstorage = files://store\n"));
        let open = |name: &str, value: &str| {
            let mut environment = isolated();
            environment.set(name, value);
            Repository::discover(&environment, &fixture.path("work"))
        };
        let format = found(&isolated(), &fixture.path("work")).format;
        assert_eq!((format.refs, format.ref_location), (RefFormat::Reftable, Some("first".into())));
        assert_eq!(format.object_location, Some("store".into()));
        for name in ["GIT_REF_STORAGE_FORMAT", "GIT_REFERENCE_BACKEND"] {
            let format = |value| match open(name, value).unwrap() {
                Discovery::Found(repository) => (repository.format.refs, repository.format.ref_location),
                Discovery::NotFound(error) => panic!("not found: {error:?}"),
            };
            assert_eq!(format("files"), (RefFormat::Files, None));
            assert_eq!(format("files:///second"), (RefFormat::Files, Some("/second".into())));
            assert_eq!(open(name, "no://x").unwrap_err(), Error::fatal("unknown ref storage format: 'no://x'"));
        }
        let name = "GIT_OBJECT_STORAGE_FORMAT";
        let object_location = |value| match open(name, value).unwrap() {
            Discovery::Found(repository) => repository.format.object_location,
            Discovery::NotFound(error) => panic!("not found: {error:?}"),
        };
        assert_eq!(object_location("files"), None);
        assert_eq!(object_location("files://x"), Some("x".into()));
        assert_eq!(open(name, "no").unwrap_err(), Error::fatal("unknown object storage format: 'no'"));
    }

    #[test]
    fn a_bare_repository_with_a_worktree_setting_stays_usable() {
        let fixture = Fixture::new("bogus", "[core]\nbare = true\nworktree = ..\n");
        let mut environment = isolated();
        let repository = found(&environment, &fixture.path("work/.git"));
        assert!(repository.worktree_config_is_bogus && repository.is_bare());
        environment.set("GIT_WORK_TREE", fixture.path("work/sub"));
        let repository = found(&environment, &fixture.path("work/.git"));
        assert!(!repository.worktree_config_is_bogus);
        assert_eq!(repository.work_tree, Some(fixture.path("work/sub")));
    }

    #[test]
    fn ceilings_and_foreign_owners_stop_discovery() {
        let fixture = Fixture::new("stop", "");
        let mut environment = isolated();
        environment.set("GIT_CEILING_DIRECTORIES", fixture.path("work"));
        let stopped = Repository::discover(&environment, &fixture.path("work/sub")).unwrap();
        assert!(matches!(stopped, Discovery::NotFound(_)));

        let mut environment = isolated();
        environment.set("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
        let refused = Repository::discover(&environment, &fixture.path("work")).unwrap();
        assert!(matches!(refused, Discovery::NotFound(Error::Fatal(text)) if text.starts_with(b"detected dubious ownership")));
        let for_config = RepositoryForConfig::discover(&environment, &fixture.path("work"), &Notices::default());
        assert!(for_config.unwrap().is_none());
        environment.push_config(b"safe.directory", Some(fixture.path("work").as_os_str().as_bytes()));
        found(&environment, &fixture.path("work"));
    }

    #[test]
    fn only_an_absolute_pattern_or_a_dot_makes_a_foreign_directory_safe() {
        let fixture = Fixture::new("safe", "");
        let here = std::env::current_dir().and_then(fs::canonicalize).unwrap();
        let outside = here.parent().unwrap().join("elsewhere");
        assert!(!allows(Path::new("."), &outside));
        assert!(allows(Path::new("."), &here));

        let refused = |value: &[u8]| {
            let mut environment = isolated();
            environment.set("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
            environment.push_config(b"safe.directory", Some(value));
            ownership_refusal(&environment, None, Some(&outside), &fixture.path("work/.git")).unwrap().is_some()
        };
        assert!(refused(b"../*"));
        assert!(!refused(message([&here.parent().unwrap() as _, &"/*" as _]).as_slice()));
    }

    #[test]
    fn every_bare_repository_policy_is_checked_in_order() {
        let fixture = Fixture::new("policy", "[core]\nbare = true\n");
        fs::rename(fixture.path("work/.git"), fixture.path("bare")).unwrap();
        let refusal = |values: &[&str]| {
            let mut environment = isolated();
            for value in values {
                environment.push_config(b"safe.bareRepository", Some(value.as_bytes()));
            }
            bare_refusal(&environment, &fixture.path("bare"))
        };
        assert_eq!(refusal(&[]).unwrap().is_some(), BREAKING_CHANGES);
        assert_eq!(refusal(&["explicit", "all"]), Ok(None));
        assert!(refusal(&["all", "explicit"]).unwrap().is_some());
        let unreadable = Error::fatal("unable to parse 'safe.barerepository' from command-line config");
        assert_eq!(refusal(&["bogus", "all"]), Err(unreadable));
    }

    #[test]
    fn empty_locations_are_refused() {
        let fixture = Fixture::new("empty", "");
        let mut environment = isolated();
        environment.set("GIT_WORK_TREE", "");
        let refusal = Repository::discover(&environment, &fixture.path("work")).unwrap_err();
        assert_eq!(refusal, Error::fatal("The empty string is not a valid path"));

        fs::write(fixture.path("work/.git/commondir"), "").unwrap();
        assert!(matches!(common_dir(&isolated(), &fixture.path("work/.git")), Err(Error::Fatal(_))));
        fs::write(fixture.path("work/.git/commondir"), "\n").unwrap();
        assert_eq!(common_dir(&isolated(), &fixture.path("work/.git")), Ok(fixture.path("work/.git")));
    }

    #[test]
    fn explicit_git_dir_uses_the_current_directory_as_the_worktree() {
        let fixture = Fixture::new("explicit", "");
        let mut environment = isolated();
        environment.set("GIT_DIR", fixture.path("work/.git"));
        let repository = found(&environment, &fixture.path("work/sub"));
        assert_eq!(repository.work_tree, Some(fixture.path("work/sub")));
        environment.set("GIT_IMPLICIT_WORK_TREE", "0");
        assert!(found(&environment, &fixture.path("work/sub")).is_bare());
    }
}
