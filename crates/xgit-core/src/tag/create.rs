//! Creating annotated tag objects: header, message, editor and trailers.

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::advice::{Advice, Topic};
use crate::compat_object;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::gpg;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

use super::{CleanupMode, editor, message as body, trailer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreateOptions {
    pub message_given: bool,
    pub use_editor: bool,
    pub cleanup: CleanupMode,
    pub sign: bool,
}

pub struct CreateRequest<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub odb: &'a Odb,
    pub object: Oid,
    pub object_ref: &'a [u8],
    pub tag: &'a [u8],
    pub message: Vec<u8>,
    pub options: CreateOptions,
    pub previous: Option<Oid>,
    pub trailers: &'a [Vec<u8>],
    pub edit_path: &'a Path,
    /// The signing key `-u` names, overriding the configured key.
    pub keyid: Option<&'a [u8]>,
}

fn object_kind(odb: &Odb, object: &Oid) -> Result<ObjectKind> {
    match odb.info(object) {
        Ok(Some(info)) => Ok(info.kind),
        Ok(None) => Err(Error::fatal("bad object type.")),
        Err(ReadError::Failed(error)) => Err(error),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
    }
}

const NESTED_TAIL: &[u8] = b"\n\tgit tag -f ";

fn nested_advice(tag: &[u8], object_ref: &[u8]) -> Vec<u8> {
    let mut text = b"You have created a nested tag. The object referred to by your new tag is\n\
already a tag. If you meant to tag the object that it points to, use:\n"
        .to_vec();
    text.extend_from_slice(NESTED_TAIL);
    text.extend_from_slice(tag);
    text.push(b' ');
    text.extend_from_slice(object_ref);
    text.extend_from_slice(b"^{}");
    text
}

pub fn create_tag(mut request: CreateRequest<'_>) -> Result<Oid> {
    let options = request.options;
    let kind = object_kind(request.odb, &request.object)?;
    let notices = Notices::default();
    if kind == ObjectKind::Tag {
        let advice = Advice::load(request.environment, &request.repository.config)?;
        advice.give(Topic::NestedTag, &nested_advice(request.tag, request.object_ref), &notices);
        let _ = notices.write_to(&mut std::io::stderr().lock());
    }

    let settings = IdentSettings::from_config(&request.repository.config)?;
    let tagger = ident::committer_info(request.environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let mut header = b"object ".to_vec();
    header.extend_from_slice(request.object.to_string().as_bytes());
    header.extend_from_slice(b"\ntype ");
    header.extend_from_slice(kind.name().as_bytes());
    header.extend_from_slice(b"\ntag ");
    header.extend_from_slice(request.tag);
    header.extend_from_slice(b"\ntagger ");
    header.extend_from_slice(&tagger);
    header.extend_from_slice(b"\n\n");

    let should_edit = options.use_editor || !options.message_given;
    let mut message = std::mem::take(&mut request.message);
    if should_edit || !request.trailers.is_empty() {
        let mut content = Vec::new();
        if options.message_given && !message.is_empty() {
            body::complete_newline(&mut message);
            content.extend_from_slice(&message);
            message.clear();
        } else if let Some(previous) = request.previous {
            content.extend_from_slice(&body::write_body(request.odb, &previous)?);
        } else {
            let comment = crate::stripspace::comment_marker(&request.repository.config)?;
            content.extend_from_slice(&body::template(
                request.tag,
                &comment,
                options.cleanup == CleanupMode::None,
            ));
        }
        body::write_initial(request.edit_path, &content)?;
        if !request.trailers.is_empty() {
            let mut text = body::read_file(request.edit_path)?;
            if let Err(error) = trailer::amend(&mut text, request.trailers) {
                if let Error::Failed { message, .. } = error {
                    let mut stderr = std::io::stderr().lock();
                    let _ = stderr.write_all(b"error: ");
                    let _ = stderr.write_all(&message);
                    let _ = stderr.write_all(b"\n");
                }
                return Err(Error::fatal("unable to pass trailers to --trailers"));
            }
            let mut lock = crate::lockfile::Lock::acquire(
                request.edit_path,
                crate::lockfile::LockOptions { mode: 0o600, ..Default::default() },
            )?;
            if let Err(error) = lock.write_all(&text) {
                return Err(Error::fatal(format!(
                    "could not write to temporary file: {}",
                    errno_text(&error)
                )));
            }
            lock.commit().map_err(|error| {
                Error::fatal(format!(
                    "could not rename temporary file to {}: {}",
                    request.edit_path.display(),
                    errno_text(&error)
                ))
            })?;
        }
        if should_edit {
            match editor::launch(request.environment, &request.repository.config, request.edit_path) {
                Ok(data) => message = data,
                Err(error) => {
                    if !matches!(error, Error::Unsupported(_)) {
                        let _ = std::io::stderr()
                            .lock()
                            .write_all(b"Please supply the message using either -m or -F option.\n");
                    }
                    return Err(error);
                }
            }
        } else if !request.trailers.is_empty() {
            message = body::read_file(request.edit_path)?;
        }
    }

    body::cleanup(&request.repository.config, &mut message, options.cleanup)?;
    if !options.message_given && message.is_empty() {
        return Err(Error::fatal("no tag message?"));
    }
    let mut data = header;
    data.extend_from_slice(&message);

    if options.sign {
        let sign_settings = gpg::Settings::from_config(&request.repository.config, request.environment)?;
        let signing_key = || match request.keyid {
            Some(keyid) => gpg::SigningKey::Explicit(keyid),
            None => gpg::SigningKey::Default,
        };
        let sign_failed = || {
            let mut message = b"unable to sign the tag\nThe tag message has been left in ".to_vec();
            message.extend_from_slice(request.edit_path.as_os_str().as_bytes());
            Error::Failed { message, status: 128 }
        };
        let mut signature = Vec::new();
        let signed = gpg::sign_buffer(
            &data,
            &mut signature,
            signing_key(),
            &sign_settings,
            request.environment,
            &request.repository.config,
            &notices,
        )?;
        if !signed {
            let _ = notices.write_to(&mut std::io::stderr().lock());
            return Err(sign_failed());
        }
        if let Some(compat) = request.odb.compat() {
            let from = request.odb.hash();
            let known = |oid: &Oid| request.odb.translate(oid, compat);
            let compat_data = match compat_object::convert(ObjectKind::Tag, &data, from, compat, &known) {
                Ok(converted) => converted.into_owned(),
                Err(_) => {
                    let _ = notices.write_to(&mut std::io::stderr().lock());
                    return Err(sign_failed());
                }
            };
            let mut compat_signature = Vec::new();
            let signed = gpg::sign_buffer(
                &compat_data,
                &mut compat_signature,
                signing_key(),
                &sign_settings,
                request.environment,
                &request.repository.config,
                &notices,
            )?;
            if !signed {
                let _ = notices.write_to(&mut std::io::stderr().lock());
                return Err(sign_failed());
            }
            compat_object::add_header_signature(&mut data, &compat_signature, compat);
        }
        let _ = notices.write_to(&mut std::io::stderr().lock());
        data.extend_from_slice(&signature);
    }

    let writer = loose::Writer::open(request.odb, &request.repository.config, request.environment)?;
    writer.write(ObjectKind::Tag, &data, || Error::fatal("unable to write tag file"))
}
