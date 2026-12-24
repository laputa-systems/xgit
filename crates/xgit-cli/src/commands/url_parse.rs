//! `git url-parse`: extract URL components or validate URLs.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::url::{self, UrlInfo};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Component,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Component {
    Scheme,
    User,
    Password,
    Host,
    Port,
    Path,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git url-parse [-c <component>] [--] <url>..."],
    options: &[Opt::new(Id::Component, "c", "component", "which URL component to extract")
        .takes("component")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut component: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            Id::Component => {
                component = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
        }
    }
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let selected = match component.as_deref() {
        Some(name) => Some(component_from(name)?),
        None => None,
    };

    for argument in &parsed.arguments {
        let url = argument.as_os_str().as_bytes();
        let info = parse_or_die(url)?;
        if let Some(component) = selected {
            let mut line = extract_component(component, &info);
            line.push(b'\n');
            context.write(&line)?;
        }
    }
    Ok(0)
}

fn component_from(argument: &[u8]) -> Result<Component> {
    match argument {
        b"path" => Ok(Component::Path),
        b"host" => Ok(Component::Host),
        b"scheme" => Ok(Component::Scheme),
        b"user" => Ok(Component::User),
        b"password" => Ok(Component::Password),
        b"port" => Ok(Component::Port),
        _ => Err(Error::fatal(message([
            &"invalid git URL component '" as _,
            &argument as _,
            &"'" as _,
        ]))),
    }
}

fn parse_or_die(url: &[u8]) -> Result<UrlInfo> {
    if url::url_is_local_not_ssh(url) {
        if url.first() == Some(&b'/') {
            return Err(Error::fatal(message([
                &"'" as _,
                &url as _,
                &"' is not a URL; if you meant a local repository, use 'file://" as _,
                &url as _,
                &"'" as _,
            ])));
        }
        // Windows drive-letter paths are not recognized on the supported Unix targets.
        return Err(Error::fatal(message([
            &"'" as _,
            &url as _,
            &"' is not a URL; if you meant a local repository, use a 'file://' URL with an absolute path" as _,
        ])));
    }
    url::url_parse(url).map_err(|error| {
        Error::fatal(message([
            &"invalid git URL '" as _,
            &url as _,
            &"': " as _,
            &error as _,
        ]))
    })
}

fn extract_component(component: Component, info: &UrlInfo) -> Vec<u8> {
    let (offset, length) = match component {
        Component::Scheme => (0, info.scheme_len),
        Component::User => (info.user_off, info.user_len),
        Component::Password => (info.passwd_off, info.passwd_len),
        Component::Host => (info.host_off, info.host_len),
        Component::Port => (info.port_off, info.port_len),
        Component::Path => (info.path_off, info.path_len),
    };
    info.url[offset..offset + length].to_vec()
}
