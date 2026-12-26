//! The settings `git receive-pack` reads. Ported from `receive_pack_config` in upstream
//! `builtin/receive-pack.c`.

use std::path::PathBuf;

use crate::config::{Config, Entry};
use crate::environment::Environment;
use crate::fsck_object::{self, MsgId};
use crate::oid::HashKind;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyAction {
    Unconfigured,
    Ignore,
    Warn,
    Refuse,
    UpdateInstead,
}

#[derive(Debug)]
enum FsckOverride {
    SkipList(PathBuf),
    Message { id: MsgId, value: Vec<u8> },
}

/// Everything of `receive.*`, `transfer.*` and `repack.*` that this command obeys.
#[derive(Debug)]
pub struct Settings {
    pub deny_deletes: bool,
    pub deny_non_fast_forwards: bool,
    pub deny_current_branch: DenyAction,
    pub deny_delete_current: DenyAction,
    pub receive_fsck_objects: Option<bool>,
    pub transfer_fsck_objects: Option<bool>,
    fsck_overrides: Vec<FsckOverride>,
    pub warnings: Vec<Vec<u8>>,
    pub advertise_atomic_push: bool,
    pub advertise_push_options: bool,
    pub advertise_sid: bool,
    pub prefer_ofs_delta: bool,
    pub auto_gc: bool,
    pub max_input_size: Option<u64>,
    pub hidden_refs: Vec<Vec<u8>>,
    pub unpack_limit: u64,
}

impl Settings {
    pub fn read(config: &Config, environment: &Environment) -> Result<Self> {
        let mut settings = Self {
            deny_deletes: false,
            deny_non_fast_forwards: false,
            deny_current_branch: DenyAction::Unconfigured,
            deny_delete_current: DenyAction::Unconfigured,
            receive_fsck_objects: None,
            transfer_fsck_objects: None,
            fsck_overrides: Vec::new(),
            warnings: Vec::new(),
            advertise_atomic_push: true,
            advertise_push_options: false,
            advertise_sid: false,
            prefer_ofs_delta: true,
            auto_gc: true,
            max_input_size: None,
            hidden_refs: Vec::new(),
            unpack_limit: 100,
        };
        for key in ["transfer.unpacklimit", "receive.unpacklimit"] {
            if let Some(entry) = config.get(key)
                && let Ok(value) = entry.size()
            {
                settings.unpack_limit = value;
            }
        }
        let mut cert_nonce_seed = None;
        let mut cert_nonce_slop = None;
        let mut proc_receive_refs = Vec::new();
        let mut auto_update_server_info = false;
        let mut shallow_update = false;
        for entry in config.entries() {
            let key = entry.key.as_slice();
            match key {
                b"transfer.hiderefs" | b"receive.hiderefs" => {
                    let value = require_value(entry)?;
                    let mut end = value.len();
                    while end > 0 && value[end - 1] == b'/' {
                        end -= 1;
                    }
                    settings.hidden_refs.push(value[..end].to_vec());
                }
                b"receive.denydeletes" => settings.deny_deletes = entry.flag()?,
                b"receive.denynonfastforwards" => settings.deny_non_fast_forwards = entry.flag()?,
                b"receive.fsckobjects" => settings.receive_fsck_objects = Some(entry.flag()?),
                b"transfer.fsckobjects" => settings.transfer_fsck_objects = Some(entry.flag()?),
                b"receive.denycurrentbranch" => {
                    settings.deny_current_branch = deny_action(entry)?;
                }
                b"receive.denydeletecurrent" => {
                    settings.deny_delete_current = deny_action(entry)?;
                }
                b"repack.usedeltabaseoffset" => settings.prefer_ofs_delta = entry.flag()?,
                b"receive.updateserverinfo" => auto_update_server_info = entry.flag()?,
                b"receive.autogc" => settings.auto_gc = entry.flag()?,
                b"receive.shallowupdate" => shallow_update = entry.flag()?,
                b"receive.certnonceseed" => cert_nonce_seed = Some(require_value(entry)?.to_vec()),
                b"receive.certnonceslop" => cert_nonce_slop = Some(entry.size()?),
                b"receive.advertiseatomic" => settings.advertise_atomic_push = entry.flag()?,
                b"receive.advertisepushoptions" => settings.advertise_push_options = entry.flag()?,
                b"receive.keepalive" => {
                    entry.small_integer()?;
                }
                b"receive.maxinputsize" => {
                    let value = entry.integer()?;
                    settings.max_input_size = (value > 0).then_some(value as u64);
                }
                b"receive.procreceiverefs" => proc_receive_refs.push(require_value(entry)?.to_vec()),
                b"transfer.advertisesid" => settings.advertise_sid = entry.flag()?,
                _ => {
                    if let Some(rest) = key.strip_prefix(b"receive.fsck.") {
                        settings.read_fsck(entry, rest, environment)?;
                    }
                }
            }
        }
        if cert_nonce_seed.is_some() || cert_nonce_slop.is_some() {
            return Err(Error::unsupported("push certificates in receive-pack"));
        }
        if !proc_receive_refs.is_empty() {
            return Err(Error::unsupported("receive.procReceiveRefs in receive-pack"));
        }
        if auto_update_server_info {
            return Err(Error::unsupported("receive.updateServerInfo in receive-pack"));
        }
        if shallow_update {
            return Err(Error::unsupported("receive.shallowUpdate in receive-pack"));
        }
        if settings.deny_current_branch == DenyAction::UpdateInstead {
            return Err(Error::unsupported("receive.denyCurrentBranch=updateInstead"));
        }
        Ok(settings)
    }

    fn read_fsck(&mut self, entry: &Entry, rest: &[u8], environment: &Environment) -> Result<()> {
        if rest == b"skiplist" {
            require_value(entry)?;
            let path = entry.path(environment)?;
            if let Some(path) = path {
                self.fsck_overrides.push(FsckOverride::SkipList(path));
            }
            return Ok(());
        }
        let value = require_value(entry)?;
        match MsgId::from_config_name(rest) {
            Some(id) => {
                self.fsck_overrides.push(FsckOverride::Message { id, value: value.to_vec() });
            }
            None => {
                let mut text = b"skipping unknown msg id '".to_vec();
                text.extend_from_slice(rest);
                text.push(b'\'');
                self.warnings.push(text);
            }
        }
        Ok(())
    }

    pub fn fsck_enabled(&self) -> bool {
        self.receive_fsck_objects.or(self.transfer_fsck_objects).unwrap_or(false)
    }

    /// The content checks for a received pack, as `--strict` gives them to the unpacker.
    pub fn fsck_options(&self, hash: HashKind) -> Result<fsck_object::Options> {
        let mut options = fsck_object::Options::new(hash, true);
        let mut list: Vec<u8> = Vec::new();
        let mut separate = false;
        for item in &self.fsck_overrides {
            if separate {
                list.push(b',');
            }
            separate = true;
            match item {
                FsckOverride::SkipList(path) => {
                    list.extend_from_slice(b"skiplist=");
                    list.extend_from_slice(path.as_os_str().as_encoded_bytes());
                }
                FsckOverride::Message { id, value } => {
                    list.extend_from_slice(id.name().as_bytes());
                    list.push(b'=');
                    list.extend_from_slice(value);
                }
            }
        }
        if !list.is_empty() {
            options.set_msg_types(&list)?;
        }
        Ok(options)
    }
}

fn require_value(entry: &Entry) -> Result<&[u8]> {
    entry.string()
}

fn deny_action(entry: &Entry) -> Result<DenyAction> {
    if let Some(value) = entry.value.as_deref() {
        let is = |word: &[u8]| value.eq_ignore_ascii_case(word);
        if is(b"ignore") {
            return Ok(DenyAction::Ignore);
        }
        if is(b"warn") {
            return Ok(DenyAction::Warn);
        }
        if is(b"refuse") {
            return Ok(DenyAction::Refuse);
        }
        if is(b"updateinstead") {
            return Ok(DenyAction::UpdateInstead);
        }
    }
    Ok(if entry.flag()? { DenyAction::Refuse } else { DenyAction::Ignore })
}
