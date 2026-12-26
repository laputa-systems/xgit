use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::odb::{Notices, PackFile};
use crate::Result;

use super::file::update_info_file;
use super::ServerInfo;

struct PackInfo {
    basename: Vec<u8>,
    old_num: Option<usize>,
}

fn warn_inaccessible(path: &Path, error: &io::Error, notices: &Notices) {
    notices.warning(message([
        &"unable to access '" as _,
        &path as _,
        &"': " as _,
        &errno_text(error) as _,
    ]));
}

/// Reads an old `info/packs`: `Err(())` means the whole file is stale. Non-`P` lines are
/// reported and ignored, as upstream `read_pack_info_file`.
fn read_pack_info_file(
    path: &Path,
    display: &Path,
    notices: &Notices,
) -> std::result::Result<BTreeMap<Vec<u8>, usize>, ()> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return Err(());
        }
        Err(error) => {
            warn_inaccessible(display, &error, notices);
            return Err(());
        }
    };
    let mut old_num = 0usize;
    let mut found = BTreeMap::new();
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { return Err(()) };
        let line = line.strip_suffix(b"\r").map_or(line.as_slice(), |stripped| stripped);
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix(b"P ") {
            found.insert(name.to_vec(), old_num);
            old_num += 1;
        } else if line.first() == Some(&b'D') || line.first() == Some(&b'T') {
            return Err(());
        } else {
            notices.error(message([&"unrecognized: " as _, &line as _]));
        }
    }
    Ok(found)
}

fn init_pack_info(server: &ServerInfo<'_>, force: bool, packs: &[PackFile]) -> Result<Vec<PackInfo>> {
    let (objects, display_objects) = server.odb.directory();
    let path = objects.join("info/packs");
    let display = display_objects.join("info/packs");
    let mut info = Vec::new();
    for pack in packs {
        let Some(name) = pack.path.file_name() else { continue };
        info.push(PackInfo { basename: name.as_bytes().to_vec(), old_num: None });
    }
    let old = if force {
        Err(())
    } else {
        read_pack_info_file(&path, &display, server.notices())
    };
    if let Ok(old) = old {
        for pack in &mut info {
            pack.old_num = old.get(&pack.basename).copied();
        }
    }
    info.sort_by(|a, b| match (a.old_num, b.old_num) {
        (Some(one), Some(other)) => one.cmp(&other),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    Ok(info)
}

pub(super) fn update_info_packs(
    server: &ServerInfo<'_>,
    force: bool,
    packs: &[PackFile],
) -> Result<bool> {
    let info = init_pack_info(server, force, packs)?;
    let (objects, display_objects) = server.odb.directory();
    let path: PathBuf = objects.join("info/packs");
    let display = display_objects.join("info/packs");
    update_info_file(
        &path,
        &display,
        server.sharing(),
        force,
        server.notices(),
        |out| {
            for pack in &info {
                out.extend_from_slice(b"P ");
                out.extend_from_slice(&pack.basename);
                out.push(b'\n');
            }
            out.push(b'\n');
            Ok(true)
        },
    )
}
