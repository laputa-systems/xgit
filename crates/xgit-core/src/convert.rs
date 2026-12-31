//! What happens to the content of a file on its way into an object and back: filters, encodings,
//! line endings and `$Id$`, as attributes and settings ask.
//!
//! Ported from upstream `convert.c`.

mod actions;
mod delayed;
mod encoding;
mod filter;
mod ident;
mod line_endings;
mod precompose;
mod process;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;

use crate::attributes::{Attributes, Direction as AttributeDirection, Sources};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{Index, Stage, Storage};
use crate::object::ObjectKind;
use crate::odb::{Notice, Notices, Odb};
use crate::oid::HashKind;
use crate::repository::Repository;
use crate::{Error, Result};

use actions::Actions;
#[doc(inline)]
pub use actions::EolAttr;
#[doc(inline)]
pub use delayed::DelayedCheckout;
use filter::{Direction, Filters, Outcome};
#[doc(inline)]
pub use filter::CheckoutMetadata;
use line_endings::Staged;
pub use precompose::Precompose;

/// Converts the files of one worktree. Long-running filters keep running until this is dropped.
///
/// Problems that do not end a conversion go to the notices given to [`Self::load`], in the order
/// upstream prints them, also when the conversion then fails.
#[derive(Debug)]
pub struct Converter {
    attributes: Attributes,
    line_endings: line_endings::Settings,
    /// `core.checkRoundtripEncoding`.
    checked_encodings: Vec<u8>,
    hash: HashKind,
    filters: Filters,
    notices: Notices,
    /// Problems with attribute files, each reported once.
    warned: RefCell<BTreeSet<Vec<u8>>>,
}

/// What a checkout of a path asks of conversion, from the same attributes as `convert_attrs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckoutConversion {
    /// A configured filter driver applies. Upstream `ca->drv`.
    pub filter: bool,
    /// Writing the blob to the worktree can change its bytes: `ident`, an encoding, or line
    /// endings written as CRLF. Upstream `!no_checkout_conversion(ca)` without the driver.
    pub rewrites: bool,
}

/// What a file gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Smudged {
    Content(Vec<u8>),
    /// A filter wants more time; the path is now in the [`DelayedCheckout`].
    Delayed,
}

impl Converter {
    /// Without a repository only the global and system attributes count, and ids are SHA-1.
    pub fn load(
        environment: &Environment,
        config: &Config,
        repository: Option<&Repository>,
        notices: &Notices,
    ) -> Result<Self> {
        let work_tree = repository.and_then(|repository| repository.work_tree.as_deref());
        let common_dir = repository.map(|repository| repository.common_dir.as_path());
        Ok(Self {
            attributes: Attributes::load(environment, config, work_tree, common_dir)?,
            line_endings: line_endings::Settings::from_config(config)?,
            checked_encodings: config.string("core.checkroundtripencoding")?.unwrap_or(b"SHIFT-JIS").to_vec(),
            hash: repository.map_or(HashKind::Sha1, |repository| repository.format.hash),
            filters: Filters::new(environment, config, work_tree, notices),
            notices: notices.clone(),
            warned: RefCell::default(),
        })
    }

    /// The content of a file as a blob. Line endings that depend on the content are compared with
    /// the blob in the index of `sources`; without it the path counts as new. With [`Storage::Write`]
    /// a lossy encoding round trip is checked and failed encodings are fatal; other storages report
    /// them and keep the content. Upstream `convert_to_git`.
    pub fn convert_to_git(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        data: Vec<u8>,
        storage: Storage,
    ) -> Result<Vec<u8>> {
        let staged = sources.index.zip(sources.odb).map(|(index, odb)| Staged { index, odb });
        self.convert_to_git_with(sources, path, data, storage, staged)
    }

    fn convert_to_git_with(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        mut data: Vec<u8>,
        storage: Storage,
        staged: Option<Staged<'_>>,
    ) -> Result<Vec<u8>> {
        let actions = self.actions(sources, path)?;
        if let Some(driver) = actions.driver {
            match self.filters.apply(driver, Direction::Clean, path, &data, None)? {
                Outcome::Filtered(output) => data = output,
                Outcome::Unfiltered | Outcome::Delayed if driver.required => {
                    return Err(Error::Fatal(message([
                        &path as _,
                        &": clean filter '" as _,
                        &driver.name as _,
                        &"' failed" as _,
                    ])));
                }
                Outcome::Unfiltered | Outcome::Delayed => {}
            }
        }
        if let Some(encoding) = &actions.encoding {
            let checked = &self.checked_encodings;
            data = encoding::to_git(path, data, encoding, storage, checked, &self.notices)?;
        }
        data = self.line_endings.to_git(path, data, actions.line_endings, storage, staged, &self.notices)?;
        Ok(if actions.ident { ident::to_git(data) } else { data })
    }

    /// The content as it would be stored in a blob, whatever its line endings in the worktree.
    /// Upstream `renormalize_buffer`.
    ///
    /// # Errors
    ///
    /// Fails when a configured required filter fails.
    pub fn renormalize_buffer(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        mut data: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let actions = self.actions(sources, path)?;
        data = ident::to_worktree(data, self.hash)?;
        if actions.driver.is_some_and(|driver| driver.smudges()) {
            data = line_endings::to_worktree(data, actions.line_endings);
        }
        if let Some(encoding) = &actions.encoding {
            data = encoding::to_worktree(path, data, encoding, &self.notices);
        }
        if let Some(driver) = actions.driver {
            match self.filters.apply(driver, Direction::Smudge(&CheckoutMetadata::default()), path, &data, None)? {
                Outcome::Filtered(output) => data = output,
                Outcome::Unfiltered | Outcome::Delayed if driver.required => {
                    return Err(Error::Fatal(message([
                        &path as _,
                        &": smudge filter " as _,
                        &driver.name as _,
                        &" failed" as _,
                    ])));
                }
                Outcome::Unfiltered | Outcome::Delayed => {}
            }
        }
        self.convert_to_git_with(sources, path, data, Storage::HashOnly, None)
    }

    /// Whether [`Self::convert_to_git`] may change some content of this path: it has a filter, an
    /// encoding, `ident` or line endings to convert. The content itself is not looked at, so `true`
    /// does not mean that a given file differs from its blob. Upstream `would_convert_to_git`.
    pub fn would_convert_to_git(&self, sources: Sources<'_>, path: &[u8]) -> Result<bool> {
        let actions = self.actions(sources, path)?;
        Ok(actions.driver.is_some()
            || actions.encoding.is_some()
            || actions.ident
            || actions.line_endings != line_endings::Action::Binary)
    }

    /// The content of a blob as a file. Upstream `convert_to_working_tree`.
    pub fn convert_to_worktree(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        data: Vec<u8>,
        metadata: &CheckoutMetadata,
    ) -> Result<Vec<u8>> {
        match self.smudge(sources, path, data, metadata, None)? {
            Smudged::Content(data) => Ok(data),
            Smudged::Delayed => Err(Error::fatal("a filter delayed a file without being allowed to")),
        }
    }

    /// Like [`Self::convert_to_worktree`], but a filter may put the file off if `delayed` lets it.
    /// Upstream `async_convert_to_working_tree`.
    pub fn convert_to_worktree_or_delay(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        data: Vec<u8>,
        metadata: &CheckoutMetadata,
        delayed: &mut DelayedCheckout,
    ) -> Result<Smudged> {
        self.smudge(sources, path, data, metadata, Some(delayed))
    }

    fn smudge(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        mut data: Vec<u8>,
        metadata: &CheckoutMetadata,
        delayed: Option<&mut DelayedCheckout>,
    ) -> Result<Smudged> {
        let actions = self.actions(sources, path)?;
        if actions.ident {
            data = ident::to_worktree(data, self.hash)?;
        }
        data = line_endings::to_worktree(data, actions.line_endings);
        if let Some(encoding) = &actions.encoding {
            data = encoding::to_worktree(path, data, encoding, &self.notices);
        }
        let Some(driver) = actions.driver else { return Ok(Smudged::Content(data)) };
        match self.filters.apply(driver, Direction::Smudge(metadata), path, &data, delayed)? {
            Outcome::Filtered(output) => Ok(Smudged::Content(output)),
            Outcome::Delayed => Ok(Smudged::Delayed),
            Outcome::Unfiltered if driver.required => Err(Error::Fatal(message([
                &path as _,
                &": smudge filter " as _,
                &driver.name as _,
                &" failed" as _,
            ]))),
            Outcome::Unfiltered => Ok(Smudged::Content(data)),
        }
    }

    /// The paths among the delayed ones that the filter `command`, one of
    /// [`DelayedCheckout::filters`], has ready now. Empty when it has no more. `None` if it failed,
    /// which is reported; it must not be asked again. Upstream `async_query_available_blobs`.
    pub fn available_blobs(&self, command: &[u8]) -> Result<Option<BTreeSet<Vec<u8>>>> {
        self.filters.available_blobs(command)
    }

    /// Upstream `get_convert_attr_ascii`: the line-ending attributes of `path` as `git ls-files
    /// --eol` prints them.
    pub fn convert_attr_ascii(&self, sources: Sources<'_>, path: &[u8]) -> Result<&'static str> {
        Ok(self.actions(sources, path)?.attr.ascii())
    }

    /// Upstream `git_attr_set_direction` for the attributes this converter reads.
    pub fn set_direction(&mut self, direction: AttributeDirection) {
        self.attributes.set_direction(direction);
    }

    /// The attributes this converter reads, for pathspec `:(attr:...)` matching.
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    /// The conversion attributes a checkout of `path` uses. Upstream `convert_attrs`.
    pub fn checkout_conversion(&self, sources: Sources<'_>, path: &[u8]) -> Result<CheckoutConversion> {
        let actions = self.actions(sources, path)?;
        Ok(CheckoutConversion {
            filter: actions.driver.is_some(),
            rewrites: actions.ident
                || actions.encoding.is_some()
                || match actions.attr {
                    EolAttr::Binary | EolAttr::TextLf | EolAttr::AutoLf => false,
                    EolAttr::Auto | EolAttr::AutoCrlf | EolAttr::TextCrlf => true,
                    EolAttr::Text => matches!(actions.line_endings, line_endings::Action::Text(line_endings::Eol::Crlf)),
                    EolAttr::Undefined => matches!(actions.line_endings, line_endings::Action::Auto(line_endings::Eol::Crlf)),
                },
        })
    }

    /// Upstream `convert_attrs`.
    fn actions(&self, sources: Sources<'_>, path: &[u8]) -> Result<Actions<'_>> {
        let (values, notices) = self.attributes.get_with_notices(sources, path)?;
        for notice in notices {
            let text = match &notice {
                Notice::Error(text)
                | Notice::Warning(text)
                | Notice::Plain(text)
                | Notice::Hint(text) => text.clone(),
            };
            if self.warned.borrow_mut().insert(text) {
                self.notices.push(notice);
            }
        }
        Actions::resolve(&values, &self.line_endings, &self.filters)
    }
}

/// Upstream `gather_convert_stats_ascii`: how the line endings of this content look.
pub fn convert_stats_ascii(data: &[u8]) -> &'static str {
    let statistics = line_endings::Statistics::of(data);
    if statistics.is_binary() {
        return "-text";
    }
    match (statistics.crlf > 0, statistics.lone_lf > 0) {
        (false, true) => "lf",
        (true, false) => "crlf",
        (true, true) => "mixed",
        (false, false) => "none",
    }
}

/// Upstream `get_cached_convert_stats_ascii`: the stats of the blob the index holds for `path`,
/// which is the merged entry or, in a conflict, ours. Anything but a readable blob is `none`.
pub fn cached_convert_stats_ascii(index: &Index, odb: &Odb, path: &[u8]) -> &'static str {
    let Ok(stages) = index.stages(path) else { return "none" };
    let entry = stages
        .iter()
        .find(|entry| entry.stage == Stage::Merged)
        .or_else(|| stages.iter().find(|entry| entry.stage == Stage::Ours));
    let Some(entry) = entry else { return "none" };
    match odb.read(&entry.oid) {
        Ok(Some(object)) if object.kind == ObjectKind::Blob => convert_stats_ascii(&object.data),
        _ => "none",
    }
}

/// Upstream `get_wt_convert_stats_ascii`: `""` when the file cannot be read.
pub fn worktree_convert_stats_ascii(path: &Path) -> &'static str {
    match std::fs::read(path) {
        Ok(data) => convert_stats_ascii(&data),
        Err(_) => "",
    }
}
