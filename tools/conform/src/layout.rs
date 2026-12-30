use std::path::{Path, PathBuf};
use std::process::Command;

/// Where the checkout under test and the shared, pinned inputs live.
pub struct Layout {
    /// The worktree `conform` was started in.
    pub worktree: PathBuf,
    /// `.work` of the primary checkout. Every linked worktree shares its sources.
    pub shared: PathBuf,
}

impl Layout {
    pub fn discover() -> Result<Self, String> {
        let worktree = git_path(&["rev-parse", "--show-toplevel"])?;
        let common = git_path(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let primary = common.parent().ok_or("the common git directory has no parent")?;
        Ok(Self { shared: primary.join(".work"), worktree })
    }

    pub fn suites(&self) -> PathBuf {
        self.worktree.join("conformance/suites.tsv")
    }

    /// The directory script scratch directories are made under. On macOS a scratch path also
    /// holds a gnupg agent socket (`<trash>/gpghome/S.gpg-agent`), and a Unix socket path is
    /// capped at 103 bytes while the checkout path alone is longer; there the scratch root is
    /// the short real directory `$HOME/.s`. Every other use keeps the long path.
    pub fn scratch_root(&self) -> PathBuf {
        let long = self.shared.join("t");
        if !cfg!(target_os = "macos") {
            return long;
        }
        let Some(home) = std::env::var_os("HOME") else { return long };
        let short = PathBuf::from(home).join(".s");
        if std::fs::create_dir_all(&short).is_err() {
            return long;
        }
        short
    }

    pub fn commands(&self) -> PathBuf {
        self.worktree.join("conformance/commands.tsv")
    }

    pub fn modules(&self) -> PathBuf {
        self.worktree.join("conformance/modules.tsv")
    }

    pub fn excluded_cases(&self) -> PathBuf {
        self.worktree.join("conformance/excluded-cases.tsv")
    }

    pub fn waiting(&self) -> PathBuf {
        self.worktree.join("conformance/waiting.tsv")
    }

    pub fn debt(&self, profile: Profile) -> PathBuf {
        self.worktree.join(format!("conformance/debt/{}.{}.tsv", profile.name(), platform()))
    }

    /// What the historical grit-git CLI passes, measured by this runner in pure mode.
    pub fn donor(&self) -> PathBuf {
        self.worktree.join(format!("conformance/donor/grit-git.{}.tsv", platform()))
    }

    pub fn baseline(&self, profile: Profile) -> PathBuf {
        self.worktree.join(format!("conformance/baseline/{}.{}.tsv", profile.name(), platform()))
    }

    pub fn passing(&self, profile: Profile) -> PathBuf {
        self.worktree.join(format!("conformance/passing/{}.{}.tsv", profile.name(), platform()))
    }

    pub fn oracle_tree(&self, profile: Profile) -> PathBuf {
        self.shared.join("src").join(match profile {
            Profile::Base | Profile::Alt => "git",
            Profile::Next => "git-next",
        })
    }

    pub fn native_tests(&self) -> PathBuf {
        self.worktree.join("conformance/native")
    }

    pub fn subject_bin(&self, profile: Profile) -> PathBuf {
        self.worktree.join(match profile {
            Profile::Base | Profile::Alt => "target/prefix/bin",
            Profile::Next => "target/prefix-next/bin",
        })
    }

    pub fn results(&self, subject: &str, profile: Profile) -> PathBuf {
        self.worktree.join("target/conform").join(format!("{subject}-{}", profile.name()))
    }
}

fn git_path(args: &[&str]) -> Result<PathBuf, String> {
    let output = Command::new("git").args(args).output().map_err(|e| format!("git: {e}"))?;
    if !output.status.success() {
        return Err(format!("git {} failed; run conform inside the xgit checkout", args.join(" ")));
    }
    let text = String::from_utf8(output.stdout).map_err(|_| "non-UTF-8 checkout path")?;
    Ok(PathBuf::from(text.trim_end_matches('\n')))
}

pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// One oracle build plus the repository-format defaults its suite runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Upstream defaults: SHA-1 objects, files refs.
    Base,
    /// The same build with SHA-256 objects and reftable refs as defaults.
    Alt,
    /// The `WITH_BREAKING_CHANGES` build that previews Git 3.0.
    Next,
}

impl Profile {
    pub const ALL: [Self; 3] = [Self::Base, Self::Alt, Self::Next];

    pub fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Alt => "alt",
            Self::Next => "next",
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|profile| profile.name() == text)
            .ok_or_else(|| format!("unknown profile {text:?}; expected base, alt or next"))
    }

    pub fn environment(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Base | Self::Next => &[],
            Self::Alt => &[
                ("GIT_TEST_DEFAULT_HASH", "sha256"),
                ("GIT_TEST_DEFAULT_REF_FORMAT", "reftable"),
            ],
        }
    }
}

pub fn require(path: &Path, remedy: &str) -> Result<(), String> {
    if path.exists() {
        Ok(())
    } else {
        Err(format!("{} is missing; run `{remedy}`", path.display()))
    }
}
