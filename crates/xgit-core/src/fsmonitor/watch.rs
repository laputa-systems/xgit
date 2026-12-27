//! Watching the worktree by comparing recursive snapshots on each poll.
//!
//! The daemon reports the same relative paths and directory suffixes as the platform listeners
//! in upstream `compat/fsmonitor/fsm-listen-darwin.c`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    is_dir: bool,
    is_symlink: bool,
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Node {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            is_dir: meta.is_dir(),
            is_symlink: meta.file_type().is_symlink(),
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    nodes: BTreeMap<Vec<u8>, Node>,
    root: Node,
    gitdir: Node,
}

#[derive(Debug)]
pub struct ScanResult {
    pub events: Vec<Vec<u8>>,
    pub snapshot: Snapshot,
    pub shutdown: Option<&'static str>,
}

pub struct Watch {
    worktree: PathBuf,
    gitdir: PathBuf,
}

impl Watch {
    pub fn new(worktree: &Path, gitdir: &Path) -> Self {
        Self { worktree: worktree.to_owned(), gitdir: gitdir.to_owned() }
    }

    /// Runs one consistent scan: the root metadata before and after walking the tree must match.
    fn stable_tree(&self) -> io::Result<(Node, BTreeMap<Vec<u8>, Node>, bool)> {
        let mut last: Option<(Node, BTreeMap<Vec<u8>, Node>)> = None;
        for _ in 0..64 {
            let before = Node::from_metadata(&fs::symlink_metadata(&self.worktree)?);
            let mut nodes = BTreeMap::new();
            let mut base = Vec::new();
            walk(&self.worktree, &mut base, &mut nodes)?;
            let after = Node::from_metadata(&fs::symlink_metadata(&self.worktree)?);
            let stable = before.dev == after.dev
                && before.ino == after.ino
                && before.mtime == after.mtime
                && before.ctime == after.ctime;
            if stable {
                return Ok((after, nodes, true));
            }
            last = Some((after, nodes));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if let Some((root, nodes)) = last {
            Ok((root, nodes, false))
        } else {
            let root = Node::from_metadata(&fs::symlink_metadata(&self.worktree)?);
            Ok((root, BTreeMap::new(), false))
        }
    }

    /// Records the current tree without reporting any path as changed.
    pub fn initial(&self) -> io::Result<Snapshot> {
        let gitdir_meta = fs::symlink_metadata(&self.gitdir)?;
        let (root, nodes, _) = self.stable_tree()?;
        Ok(Snapshot { nodes, root, gitdir: Node::from_metadata(&gitdir_meta) })
    }

    pub fn scan(&self, previous: &Snapshot) -> io::Result<ScanResult> {
        match fs::symlink_metadata(&self.worktree) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ScanResult {
                    events: Vec::new(),
                    snapshot: previous.clone(),
                    shutdown: Some("worktree removed"),
                });
            }
            Err(error) => return Err(error),
        };
        let gitdir_meta = match fs::symlink_metadata(&self.gitdir) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let (root, nodes, stable) = match self.stable_tree() {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ScanResult {
                    events: Vec::new(),
                    snapshot: previous.clone(),
                    shutdown: Some("worktree removed"),
                });
            }
            Err(error) => return Err(error),
        };
        let events = diff(&previous.nodes, &nodes);
        let Some(gitdir_meta) = gitdir_meta else {
            return Ok(ScanResult {
                events,
                snapshot: previous.clone(),
                shutdown: Some("gitdir removed"),
            });
        };
        let gitdir = Node::from_metadata(&gitdir_meta);
        if gitdir.dev != previous.gitdir.dev || gitdir.ino != previous.gitdir.ino {
            return Ok(ScanResult {
                events,
                snapshot: Snapshot { nodes, root, gitdir },
                shutdown: Some("gitdir renamed"),
            });
        }
        let root_replaced = root.ino != previous.root.ino || root.dev != previous.root.dev;
        let root_metadata_changed = root.mtime != previous.root.mtime || root.ctime != previous.root.ctime;
        if root_replaced || (stable && events.is_empty() && root_metadata_changed) {
            return Ok(ScanResult {
                events,
                snapshot: previous.clone(),
                shutdown: Some("root changed"),
            });
        }
        Ok(ScanResult {
            events,
            snapshot: Snapshot { nodes, root, gitdir },
            shutdown: None,
        })
    }
}

fn walk(directory: &Path, base: &mut Vec<u8>, out: &mut BTreeMap<Vec<u8>, Node>) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        if base.is_empty() && name_bytes == b".git" {
            continue;
        }
        let mut relative = if base.is_empty() { Vec::new() } else { [base.as_slice(), b"/"].concat() };
        relative.extend_from_slice(name_bytes);
        let meta = match fs::symlink_metadata(entry.path()) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let node = Node::from_metadata(&meta);
        let is_dir = node.is_dir;
        out.insert(relative.clone(), node);
        if is_dir {
            walk(&entry.path(), &mut relative, out)?;
        }
    }
    Ok(())
}

fn diff(old: &BTreeMap<Vec<u8>, Node>, new: &BTreeMap<Vec<u8>, Node>) -> Vec<Vec<u8>> {
    let mut events: Vec<Vec<u8>> = Vec::new();
    for (path, old_node) in old {
        match new.get(path) {
            None => push_event(&mut events, path, old_node.is_dir),
            Some(new_node) if new_node != old_node => {
                if old_node.is_dir != new_node.is_dir {
                    events.push(path.clone());
                    push_event(&mut events, path, old_node.is_dir);
                    push_event(&mut events, path, new_node.is_dir);
                } else {
                    push_event(&mut events, path, new_node.is_dir);
                }
            }
            Some(_) => {}
        }
    }
    for (path, new_node) in new {
        if !old.contains_key(path) {
            push_event(&mut events, path, new_node.is_dir);
        }
    }
    events.sort();
    events.dedup();
    events
}

fn push_event(events: &mut Vec<Vec<u8>>, path: &[u8], is_dir: bool) {
    if path.is_empty() {
        return;
    }
    if is_dir {
        events.push([path, b"/"].concat());
    } else {
        events.push(path.to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_the_worktree_root_shuts_down_even_with_events() {
        let root = std::env::temp_dir().join(format!("xgit-fsmonitor-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let worktree = root.join("work");
        let gitdir = root.join("gitdir");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(worktree.join("old"), b"one").unwrap();
        let watch = Watch::new(&worktree, &gitdir);
        let snapshot = watch.initial().unwrap();
        fs::rename(&worktree, root.join("moved")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join("new"), b"two").unwrap();
        let scan = watch.scan(&snapshot).unwrap();
        assert_eq!(scan.shutdown, Some("root changed"));
        assert!(!scan.events.is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
