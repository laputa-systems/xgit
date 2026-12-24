use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, Entry, Scope};
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

/// The longest `.git` file upstream accepts.
const MAX_GITFILE_LEN: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefFormat {
    Files,
    Reftable,
}

/// The parts of the on-disk format that every reader and writer must respect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub version: i64,
    pub hash: HashKind,
    pub refs: RefFormat,
    /// `extensions.worktreeConfig`: each worktree also reads `config.worktree`.
    pub worktree_config: bool,
    /// `extensions.preciousObjects`: objects may never be pruned or repacked away.
    pub precious_objects: bool,
    /// `extensions.partialClone`: the promisor remote that can supply missing objects.
    pub partial_clone: Option<Vec<u8>>,
    /// `extensions.relativeWorktrees`.
    pub relative_worktrees: bool,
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
        match Format::read(&layout, &setup.config()) {
            Ok(_) => Ok(Some(setup)),
            Err(Error::Fatal(reason)) => {
                let name = setup.git_dir.as_path();
                let notices = Notices::default();
                notices.warning(message([&"ignoring git dir '" as _, &name as _, &"': " as _, &reason as _]));
                let _ = notices.write_to(&mut std::io::stderr().lock());
                Ok(None)
            }
            Err(error) => Err(error),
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
                check_ownership(environment, gitfile, Some(candidate), &git_dir)?;
                let name = match gitfile {
                    Some(_) => fs::canonicalize(&git_dir).map_err(|e| Error::io("Invalid path", &git_dir, &e))?,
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
            if is_git_directory(environment, candidate) {
                check_bare_allowed(environment, candidate)?;
                check_ownership(environment, None, None, candidate)?;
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
            None if is_git_directory(environment, &path) => path.clone(),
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
        let mut format = Format::read(&layout, &early.config())?;
        if format.worktree_config {
            layout.append(read(&early.worktree_config(), Scope::Worktree)?);
        }
        format.honor_environment(environment)?;

        // The shared file speaks for the main worktree only, unless each worktree has its own.
        let applies = !is_linked || format.worktree_config;
        let configured = layout.get("core.worktree").filter(|_| applies);
        let bare = applies && layout.flag("core.bare")? == Some(true);
        let work_tree = if let Some(named) = environment.get("GIT_WORK_TREE") {
            Some(directory.join(named))
        } else if let Some(entry) = configured {
            if bare {
                return Err(Error::fatal("core.bare and core.worktree do not make sense"));
            }
            Some(git_dir.join(OsStr::from_bytes(entry.string()?)))
        } else if bare {
            None
        } else {
            default_work_tree
        };
        let work_tree = work_tree.map(|path| fs::canonicalize(&path).unwrap_or(path));
        let is_configured = configured.is_some() || environment.get("GIT_WORK_TREE").is_some();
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
        let mut repository = Self { git_dir, common_dir, work_tree, format, config: Config::default(), setup };
        repository.config = Config::load(environment, Some(&repository))?;
        Ok(repository)
    }

    pub fn is_bare(&self) -> bool {
        self.work_tree.is_none()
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

/// The result of looking for a repository.
#[derive(Debug)]
pub enum Discovery {
    Found(Repository),
    /// Holds the error to report when the command cannot run without a repository.
    NotFound(Error),
}

impl Format {
    /// Reads the format and rejects every extension this implementation does not know.
    fn read(config: &Config, file: &Path) -> Result<Self> {
        let mut format = Self {
            version: config.integer("core.repositoryformatversion")?.unwrap_or(0),
            hash: HashKind::Sha1,
            refs: RefFormat::Files,
            worktree_config: false,
            precious_objects: false,
            partial_clone: None,
            relative_worktrees: false,
        };
        if format.version > 1 {
            let version = format.version;
            return Err(Error::fatal(format!("Expected git repo version <= 1, found {version}")));
        }
        let mut unknown: Vec<&[u8]> = Vec::new();
        let mut needs_v1: Vec<&[u8]> = Vec::new();
        for entry in config.entries() {
            let Some(name) = entry.key.strip_prefix(b"extensions.") else { continue };
            if !format.apply_extension(name, entry, file)? {
                unknown.push(name);
            } else if !matches!(name, b"noop" | b"preciousobjects" | b"partialclone" | b"worktreeconfig") {
                needs_v1.push(name);
            }
        }
        let complaint = |one: &str, many: &str, names: &[&[u8]]| {
            let mut text = if names.len() == 1 { one } else { many }.as_bytes().to_vec();
            for name in names {
                text.extend_from_slice(b"\n\t");
                text.extend_from_slice(name);
            }
            Err(Error::Fatal(text))
        };
        if format.version >= 1 && !unknown.is_empty() {
            return complaint(
                "unknown repository extension found:",
                "unknown repository extensions found:",
                &unknown,
            );
        }
        if format.version == 0 && !needs_v1.is_empty() {
            return complaint(
                "repo version is 0, but v1-only extension found:",
                "repo version is 0, but v1-only extensions found:",
                &needs_v1,
            );
        }
        Ok(format)
    }

    /// Returns whether upstream knows the extension; one that xgit lacks is an error.
    fn apply_extension(&mut self, name: &[u8], entry: &Entry, file: &Path) -> Result<bool> {
        let invalid = |value: &[u8]| {
            Error::Fatal(message([
                &"invalid value for '" as _,
                &entry.key as _,
                &"': '" as _,
                &value as _,
                &"' in " as _,
                &file as _,
            ]))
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
                self.refs = ref_format(value).ok_or_else(|| invalid(value))?;
            }
            b"compatobjectformat" | b"objectstorage" | b"submodulepathconfig" => {
                return Err(Error::Unsupported(message([&"repository extension " as _, &name as _])));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn honor_environment(&mut self, environment: &Environment) -> Result<()> {
        let backend = ["GIT_REF_STORAGE_FORMAT", "GIT_REFERENCE_BACKEND"]
            .into_iter()
            .find_map(|name| environment.get(name));
        if let Some(name) = backend {
            self.refs = ref_format(name.as_bytes()).ok_or_else(|| {
                Error::Fatal(message([&"unknown ref storage format: '" as _, &name as _, &"'" as _]))
            })?;
        }
        if environment.get("GIT_OBJECT_STORAGE_FORMAT").is_some() {
            return Err(Error::unsupported("GIT_OBJECT_STORAGE_FORMAT"));
        }
        Ok(())
    }
}

fn ref_format(name: &[u8]) -> Option<RefFormat> {
    match name {
        b"files" => Some(RefFormat::Files),
        b"reftable" => Some(RefFormat::Reftable),
        _ => None,
    }
}

/// Upstream `is_git_directory`: a plausible `HEAD`, an object store and `refs`.
fn is_git_directory(environment: &Environment, path: &Path) -> bool {
    let searchable = |path: &Path| {
        rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    };
    if !is_valid_head(&path.join("HEAD")) {
        return false;
    }
    let Ok(common) = common_dir(environment, path) else { return false };
    let objects = environment.get("GIT_OBJECT_DIRECTORY").map_or_else(|| common.join("objects"), PathBuf::from);
    searchable(&objects) && searchable(&common.join("refs"))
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
        return target.trim_ascii_start().starts_with(b"refs/");
    }
    [HashKind::Sha256, HashKind::Sha1]
        .into_iter()
        .any(|kind| text.get(..kind.hex_len()).is_some_and(|hex| Oid::from_hex(kind, hex).is_some()))
}

fn common_dir(environment: &Environment, git_dir: &Path) -> Result<PathBuf> {
    if let Some(common) = environment.get("GIT_COMMON_DIR") {
        return fs::canonicalize(common).map_err(|e| Error::io("Invalid path", Path::new(common), &e));
    }
    let pointer = git_dir.join("commondir");
    let text = match fs::read(&pointer) {
        Ok(text) => text,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(git_dir.to_owned());
        }
        Err(e) => return Err(Error::io("failed to read", &pointer, &e)),
    };
    let common = git_dir.join(OsStr::from_bytes(trim_newlines(&text)));
    fs::canonicalize(&common).map_err(|e| Error::io("Invalid path", &common, &e))
}

/// Resolves `.git`: a repository directory, or a file that names one. `None` when neither.
fn read_dot_git(environment: &Environment, path: &Path) -> Result<Option<PathBuf>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(Error::Fatal(message([&"error reading '" as _, &path as _, &"'" as _]))),
    };
    if metadata.is_dir() {
        return Ok(is_git_directory(environment, path).then(|| path.to_owned()));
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
    if !is_git_directory(environment, &git_dir) {
        let git_dir = git_dir.as_path();
        return Err(Error::Fatal(message([&"not a git repository: " as _, &git_dir as _])));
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

fn check_bare_allowed(environment: &Environment, path: &Path) -> Result<()> {
    let config = Config::load_protected(environment)?;
    let policy = config.string("safe.barerepository")?.unwrap_or(b"all");
    let bytes = path.as_os_str().as_bytes();
    let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    let belongs_to_work_tree = path.file_name() == Some(OsStr::new(".git"))
        || contains(b"/.git/worktrees/")
        || contains(b"/.git/modules/");
    match policy {
        b"all" => Ok(()),
        b"explicit" if belongs_to_work_tree => Ok(()),
        b"explicit" => Err(Error::Fatal(message([
            &"cannot use bare repository '" as _,
            &path as _,
            &"' (safe.bareRepository is 'explicit')" as _,
        ]))),
        _ => Err(Error::Fatal(message([
            &"invalid value for 'safe.bareRepository': '" as _,
            &policy as _,
            &"'" as _,
        ]))),
    }
}

/// Refuses a repository another user could have planted, unless `safe.directory` allows it.
fn check_ownership(
    environment: &Environment,
    gitfile: Option<&Path>,
    work_tree: Option<&Path>,
    git_dir: &Path,
) -> Result<()> {
    let pretend_foreign = environment.flag("GIT_TEST_ASSUME_DIFFERENT_OWNER", false)?;
    let paths = [gitfile, work_tree, Some(git_dir)];
    if !pretend_foreign && paths.into_iter().flatten().all(|path| is_owned(environment, path)) {
        return Ok(());
    }
    let named = work_tree.unwrap_or(git_dir);
    let target = fs::canonicalize(named).unwrap_or_else(|_| named.to_owned());
    let config = Config::load_protected(environment)?;
    let mut allowed = false;
    for entry in config.get_all("safe.directory") {
        allowed = match entry.value.as_deref() {
            None | Some(b"") => false,
            Some(b"*") => true,
            Some(_) => allowed || entry.path(environment)?.is_some_and(|path| allows(&path, &target)),
        };
    }
    if allowed {
        return Ok(());
    }
    let target = target.as_path();
    Err(Error::Fatal(message([
        &"detected dubious ownership in repository at '" as _,
        &target as _,
        &"'\nTo add an exception for this directory, call:\n\n\tgit config --global --add safe.directory " as _,
        &target as _,
    ])))
}

fn allows(entry: &Path, target: &Path) -> bool {
    if entry.file_name() == Some(OsStr::new("*")) {
        let parent = entry.parent().and_then(|parent| fs::canonicalize(parent).ok());
        return parent.is_some_and(|parent| target != parent && target.starts_with(parent));
    }
    entry.is_absolute() && fs::canonicalize(entry).is_ok_and(|entry| entry == target)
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

        let fixture = Fixture::new("unknown", &format!("{v1}novel = 1\n"));
        let error = Repository::discover(&isolated(), &fixture.path("work")).unwrap_err();
        assert_eq!(error, Error::fatal("unknown repository extension found:\n\tnovel"));

        let fixture = Fixture::new("v0", "[extensions]\nobjectformat = sha256\n");
        let error = Repository::discover(&isolated(), &fixture.path("work")).unwrap_err();
        assert_eq!(error, Error::fatal("repo version is 0, but v1-only extension found:\n\tobjectformat"));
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
        let refused = Repository::discover(&environment, &fixture.path("work")).unwrap_err();
        assert!(matches!(refused, Error::Fatal(text) if text.starts_with(b"detected dubious ownership")));
        environment.push_config(b"safe.directory", Some(fixture.path("work").as_os_str().as_bytes()));
        found(&environment, &fixture.path("work"));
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
