//! The third pass: a thin pack leaves out objects that the receiver has, which are added
//! here so that the pack can stand alone.

use std::fs::File;
use std::io::{self, Read, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use crate::error::{errno_text, message};
use crate::object;
use crate::odb::{Object, Odb, ReadError};
use crate::oid::Oid;
use crate::pack::{self, HashFile, Trailer};
use crate::{Error, Result, zlib};

use super::entries::{Entries, Entry, Stored};
use super::examine::Examiner;
use super::finish_hash;
use super::resolve::Resolver;

const HEADER: usize = 12;

/// Appends local objects until every delta has a base or none can be found, and returns the
/// new checksum. `received` is the checksum of the pack as it arrived. Upstream
/// `conclude_pack`.
pub(super) fn complete(
    entries: &mut Entries<'_>,
    resolver: &mut Resolver<'_>,
    examiner: &mut Examiner<'_>,
    odb: &Odb,
    level: i32,
    name: &Path,
    received: Oid,
) -> Result<Oid> {
    let file = entries.file.try_clone().map_err(|error| Error::io("cannot reuse", name, &error))?;
    let arrived = entries.end;
    (&file).seek(SeekFrom::Start(arrived)).map_err(|error| Error::io("Failed seeking to end of", name, &error))?;
    let mut out = HashFile::write(file, name, received.kind());

    // In pack order a base mostly precedes its deltas, so few objects are added for bases
    // that turn out to be in the pack.
    let mut missing: Vec<(usize, Oid)> = resolver.deltas.by_oid.iter().map(|(oid, delta)| (*delta, *oid)).collect();
    missing.sort_unstable_by_key(|(delta, _)| *delta);
    for (delta, oid) in missing {
        if entries.list[delta].kind.is_some() {
            continue;
        }
        let Some(object) = local_object(odb, &oid)? else { continue };
        if object::hash_object(odb.hash(), object.kind, &object.data)? != oid {
            return Err(Error::fatal(format!("local object {oid} is corrupt")));
        }
        append(entries, &mut out, oid, object, level)?;
        let appended = entries.list.len() - 1;
        resolver.resolve_from(appended, entries, examiner)?;
    }
    let (tail, _) = out.finish(Trailer::Omit)?;
    reseal(entries, arrived, received, tail, name)
}

fn local_object(odb: &Odb, oid: &Oid) -> Result<Option<Object>> {
    match odb.read(oid) {
        Ok(object) => Ok(object),
        Err(ReadError::Corrupt(_)) => Ok(None),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn append(entries: &mut Entries<'_>, out: &mut HashFile, oid: Oid, object: Object, level: i32) -> Result<()> {
    let Object { kind, data }: Object = object;
    let header = pack::object_header(kind, data.len() as u64);
    let mut writer = zlib::Writer::new(Vec::new(), level);
    let packed = writer.write_all(&data).and_then(|()| writer.finish());
    let packed = packed.map_err(|error| Error::fatal(format!("unable to deflate appended object ({error})")))?;
    out.take_crc32();
    out.update(&header)?;
    out.update(&packed)?;
    out.flush()?;
    let offset = entries.end;
    entries.list.push(Entry {
        oid,
        kind: Some(kind),
        stored: Stored::Whole,
        offset,
        data: offset + header.len() as u64,
        size: data.len() as u64,
        crc32: out.take_crc32(),
        depth: 0,
        base: 0,
    });
    entries.end = offset + (header.len() + packed.len()) as u64;
    Ok(())
}

/// Corrects the object count and the checksum. Reads the whole file back, to be sure that it
/// holds what was hashed on the way in. Upstream `fixup_pack_header_footer`.
fn reseal(entries: &Entries<'_>, arrived: u64, received: Oid, tail: Oid, name: &Path) -> Result<Oid> {
    let failed = |action: &'static str| move |error: io::Error| Error::io(action, name, &error);
    let damaged = |what: &str| {
        Error::Fatal(message([&what as _, &" for " as _, &name as _, &" (disk corruption?)" as _]))
    };
    let count = u32::try_from(entries.list.len()).map_err(|_| Error::fatal("too many objects for a pack"))?;
    let mut file: &File = entries.file;
    file.seek(SeekFrom::Start(0)).map_err(failed("Failed seeking to start of"))?;
    let mut header = [0; HEADER];
    file.read_exact(&mut header).map_err(failed("Unable to reread header of"))?;
    let hash = received.kind();
    let (mut old, mut new) = (hash.hasher(), hash.hasher());
    old.update(&header);
    header[8..].copy_from_slice(&count.to_be_bytes());
    new.update(&header);

    let mut hash_until = |end: u64, position: u64, old: &mut crate::oid::Hasher| -> Result<()> {
        let mut left = end - position;
        let mut chunk = vec![0; 64 * 1024];
        while left > 0 {
            let wanted = usize::try_from(left).unwrap_or(usize::MAX).min(chunk.len());
            let count = file.read(&mut chunk[..wanted]).map_err(failed("Failed to checksum"))?;
            if count == 0 {
                return Err(Error::Fatal(message([
                    &"Failed to checksum '" as _,
                    &name as _,
                    &"': " as _,
                    &errno_text(&io::ErrorKind::UnexpectedEof.into()) as _,
                ])));
            }
            old.update(&chunk[..count]);
            new.update(&chunk[..count]);
            left -= count as u64;
        }
        Ok(())
    };
    hash_until(arrived, HEADER as u64, &mut old)?;
    if finish_hash(old)? != received {
        return Err(damaged("Unexpected checksum"));
    }
    let mut added = hash.hasher();
    hash_until(entries.end, arrived, &mut added)?;
    if finish_hash(added)? != tail {
        return Err(damaged("Unexpected tail checksum"));
    }
    let checksum = finish_hash(new)?;
    file.write_all(checksum.as_raw()).map_err(failed("write error on"))?;
    file.seek(SeekFrom::Start(0)).map_err(failed("Failed seeking to start of"))?;
    file.write_all(&header).map_err(failed("write error on"))?;
    Ok(checksum)
}
