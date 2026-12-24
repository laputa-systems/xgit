use std::collections::BTreeMap;

use crate::Result;

use super::entries::{Entries, Stored};
use super::{Listing, Output};

/// Lists the objects, if asked, and how long the delta chains are. Upstream
/// `show_pack_info`.
pub(super) fn show(entries: &Entries<'_>, listing: Listing, out: Output<'_>) -> Result<()> {
    let mut whole = 0_usize;
    let mut chains = BTreeMap::<u32, usize>::new();
    for (position, entry) in entries.list.iter().enumerate() {
        let delta = entry.stored != Stored::Whole;
        if delta {
            *chains.entry(entry.depth).or_default() += 1;
        } else {
            whole += 1;
        }
        if listing == Listing::Summary {
            continue;
        }
        let kind = entry.kind.map_or("", |kind| kind.name());
        let stored = entries.end_of(position) - entry.offset;
        let mut line = format!("{} {kind:<6} {} {stored} {}", entry.oid, entry.size, entry.offset);
        if delta {
            line.push_str(&format!(" {} {}", entry.depth, entries.list[entry.base].oid));
        }
        line.push('\n');
        out(line.as_bytes())?;
    }
    let objects = |count| if count == 1 { "object" } else { "objects" };
    if whole > 0 {
        out(format!("non delta: {whole} {}\n", objects(whole)).as_bytes())?;
    }
    for (length, count) in chains {
        out(format!("chain length = {length}: {count} {}\n", objects(count)).as_bytes())?;
    }
    Ok(())
}
