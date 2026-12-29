//! Low-level three-way merge for rerere, from upstream `rerere.c`; driver selection and
//! execution live in `xmerge::driver`.

use crate::attributes::{Attributes, Sources, Value};
use crate::config::Config;
use crate::environment::Environment;
use crate::index::Index;
use crate::odb::Odb;
use crate::repository::Repository;
use crate::rerere::conflict;
use crate::rerere::report;
use crate::xmerge::{ConflictStyle, Favor};
use crate::Result;

pub(crate) use crate::xmerge::driver::LL_MERGE_CONFLICT;

fn conflict_style(config: &Config, err: &mut dyn std::io::Write) -> ConflictStyle {
    let Some(entry) = config.get("merge.conflictstyle") else { return ConflictStyle::Merge };
    let Some(value) = entry.value.as_deref() else {
        report::error(err, &[b"missing value for 'merge.conflictstyle'"]);
        return ConflictStyle::Merge;
    };
    match ConflictStyle::parse(value) {
        Some(style) => style,
        None => {
            report::error(err, &[b"unknown style '", value, b"' given for 'merge.conflictstyle'"]);
            ConflictStyle::Merge
        }
    }
}

fn attr_marker_size(values: &std::collections::HashMap<Vec<u8>, Value>, err: &mut dyn std::io::Write) -> usize {
    let value = match values.get(b"conflict-marker-size".as_slice()) {
        Some(Value::Value(value)) => Some(value.as_slice()),
        _ => None,
    };
    conflict::parse_marker_size(value, err)
}

pub(crate) fn merge(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    attributes: &Attributes,
    index: &Index,
    path: &[u8],
    ancestor: &[u8],
    ancestor_label: Option<&[u8]>,
    ours: &[u8],
    our_label: &[u8],
    theirs: &[u8],
    their_label: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<(i32, Vec<u8>)> {
    let sources = Sources { repository: Some(repository), odb: Some(odb), index: Some(index) };
    let values = attributes.get(sources, path)?;
    let merge_attr = values.get(b"merge".as_slice()).cloned();
    let marker_size = attr_marker_size(&values, err);
    let style = conflict_style(&repository.config, err);
    let request = crate::xmerge::driver::Request {
        path,
        ancestor,
        ours,
        theirs,
        ancestor_label,
        our_label,
        their_label,
        virtual_ancestor: false,
        favor: Favor::None,
        xdl_flags: 0,
        style,
        marker_size,
        extra_marker_size: 0,
    };
    crate::xmerge::driver::merge(
        environment,
        &repository.config,
        odb.notices(),
        merge_attr.as_ref(),
        &request,
        err,
    )
}
