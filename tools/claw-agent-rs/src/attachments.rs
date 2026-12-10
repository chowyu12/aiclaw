use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, OpenOptions},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

mod document;
pub(crate) use document::{OfficeRead, OfficeWrite, read_workspace_office};
pub(crate) mod mobile;

pub const MAX_BYTES: usize = 25 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 128 * 1024;
const MAX_CLAIMS: usize = 32;

#[derive(Clone)]
pub(crate) struct Store(PathBuf);

pub(crate) struct ForkGrant {
    target: String,
    changed: Vec<(Dir, Record)>,
}

impl ForkGrant {
    pub(crate) fn keep(mut self) {
        self.changed.clear();
    }
}

impl Drop for ForkGrant {
    fn drop(&mut self) {
        for (directory, mut record) in self.changed.drain(..) {
            record.owners.retain(|owner| owner != &self.target);
            if let Err(error) = save(&directory, &record) {
                eprintln!("Failed to roll back attachment ownership: {error}");
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: String,
    name: String,
    size: usize,
    sha256: String,
    created_at: i64,
    draft_session_id: String,
    claim_hash: String,
    owners: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Claim {
    pub(crate) id: String,
    claim_token: String,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self(root)
    }

    fn open(&self, create: bool) -> Result<Option<Dir>, String> {
        let Some(parent) = self.0.parent().and_then(Path::parent) else {
            return Err("附件目录无效".into());
        };
        let relative = self.0.strip_prefix(parent).map_err(display)?;
        if create {
            fs::create_dir_all(parent).map_err(display)?;
        }
        let base = match Dir::open_ambient_dir(parent, ambient_authority()) {
            Ok(base) => base,
            Err(error) if error.kind() == ErrorKind::NotFound && !create => return Ok(None),
            Err(error) => return Err(display(error)),
        };
        let mut directory = base;
        for name in relative.iter() {
            if create {
                create_private_directory(&directory, Path::new(name))?;
            }
            directory = match directory.open_dir_nofollow(name) {
                Ok(directory) => directory,
                Err(error) if error.kind() == ErrorKind::NotFound && !create => return Ok(None),
                Err(error) => return Err(display(error)),
            };
        }
        check_private(&directory)?;
        Ok(Some(directory))
    }

    pub fn stage(&self, session: &str, file_name: &str, bytes: &[u8]) -> Result<Value, String> {
        if !document::can_store(file_name.rsplit(['/', '\\']).next().unwrap_or_default()) {
            return Err("附件格式无效或文件超过 25 MiB".into());
        }
        self.stage_channel_original(session, file_name, bytes)
    }

    pub(crate) fn stage_channel_original(
        &self,
        session: &str,
        file_name: &str,
        bytes: &[u8],
    ) -> Result<Value, String> {
        let name = file_name.rsplit(['/', '\\']).next().unwrap_or_default();
        if name.trim().is_empty()
            || name.len() > 512
            || matches!(name, "." | "..")
            || name.chars().any(char::is_control)
            || bytes.is_empty()
            || bytes.len() > MAX_BYTES
        {
            return Err("附件格式无效或文件超过 25 MiB".into());
        }
        let root = self.open(true)?.ok_or("无法打开附件目录")?;
        let id = Uuid::new_v4().to_string();
        let token = Uuid::new_v4().simple().to_string();
        create_private_directory(&root, Path::new(&id))?;
        let directory = root.open_dir_nofollow(&id).map_err(display)?;
        let record = Record {
            id: id.clone(),
            name: name.into(),
            size: bytes.len(),
            sha256: digest(bytes),
            created_at: chrono::Utc::now().timestamp_millis(),
            draft_session_id: session.into(),
            claim_hash: digest(token.as_bytes()),
            owners: Vec::new(),
        };
        let written =
            write_new(&directory, "original", bytes).and_then(|_| save(&directory, &record));
        if let Err(error) = written {
            let _ = root.remove_dir_all(&id);
            return Err(error);
        }
        Ok(
            json!({"id":id,"name":name,"size":record.size,"sha256":record.sha256,"claimToken":token}),
        )
    }

    pub(crate) fn discard_channel_draft(&self, session: &str, id: &str) -> Result<(), String> {
        let root = self.open(false)?.ok_or("附件不存在")?;
        let (_, record) = read_record(&root, id)?;
        if record.draft_session_id == session && record.owners.is_empty() {
            root.remove_dir_all(id).map_err(display)?;
        }
        Ok(())
    }

    pub(crate) fn bind(&self, session: &str, claims: &[Claim]) -> Result<(), String> {
        if session.is_empty() || claims.len() > MAX_CLAIMS {
            return Err("附件会话或附件数量无效".into());
        }
        if claims.is_empty() {
            return Ok(());
        }
        let root = self.open(false)?.ok_or("附件不存在")?;
        let mut pending = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for claim in claims {
            let (directory, mut record) = read_record(&root, &claim.id)?;
            if !matches!(claim.claim_token.len(), 32 | 48)
                || !claim
                    .claim_token
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                || digest(claim.claim_token.as_bytes()) != record.claim_hash
                || (!record.owns(session)
                    && (!record.owners.is_empty()
                        || (!record.draft_session_id.is_empty()
                            && record.draft_session_id != session)))
            {
                return Err("附件不属于此会话".into());
            }
            if !record.owns(session) && seen.insert(&claim.id) {
                record.owners.push(session.into());
                pending.push((directory, record));
            }
        }
        for (directory, record) in pending {
            save(&directory, &record)?;
        }
        Ok(())
    }

    pub(crate) fn list(&self, session: &str, offset: usize, limit: usize) -> Result<Value, String> {
        if session.is_empty() || !(1..=100).contains(&limit) {
            return Err("附件列表参数无效".into());
        }
        let mut records = Vec::new();
        if let Some(root) = self.open(false)? {
            for entry in root.entries().map_err(display)? {
                let entry = entry.map_err(display)?;
                let name = entry.file_name();
                let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
                    continue;
                };
                if let Ok((_, record)) = read_record(&root, id)
                    && record.owns(session)
                {
                    records.push(record);
                }
            }
        }
        records.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        let total = records.len();
        let attachments = records
            .iter()
            .skip(offset)
            .take(limit)
            .map(Record::public)
            .collect::<Vec<_>>();
        let mut result = json!({"attachments":attachments,"total":total});
        if offset.saturating_add(attachments.len()) < total {
            result["nextOffset"] = json!(offset + attachments.len());
        }
        Ok(result)
    }

    pub(crate) fn grant_fork(&self, source: &str, target: &str) -> Result<ForkGrant, String> {
        let mut grant = ForkGrant {
            target: target.into(),
            changed: Vec::new(),
        };
        self.visit_records(|directory, mut record| {
            if record.owns(source) && !record.owns(target) {
                record.owners.push(target.into());
                save(&directory, &record)?;
                grant.changed.push((directory, record));
            }
            Ok(())
        })?;
        Ok(grant)
    }

    pub(crate) fn revoke_sessions(&self, sessions: &[String]) -> Result<(), String> {
        let sessions: std::collections::HashSet<_> = sessions.iter().map(String::as_str).collect();
        self.visit_records(|directory, mut record| {
            let count = record.owners.len();
            record
                .owners
                .retain(|owner| !sessions.contains(owner.as_str()));
            if record.owners.len() != count {
                save(&directory, &record)?;
            }
            Ok(())
        })
    }

    fn visit_records(
        &self,
        mut visit: impl FnMut(Dir, Record) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(root) = self.open(false)? else {
            return Ok(());
        };
        for entry in root.entries().map_err(display)? {
            let name = entry.map_err(display)?.file_name();
            let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
                continue;
            };
            if let Ok((directory, record)) = read_record(&root, id) {
                visit(directory, record)?;
            }
        }
        Ok(())
    }

    fn original_record(&self, session: &str, id: &str) -> Result<(Record, Vec<u8>), String> {
        let root = self.open(false)?.ok_or("附件不存在")?;
        let (directory, record) = read_record(&root, id)?;
        if !record.owns(session) {
            return Err("附件不属于此会话".into());
        }
        let bytes = read_file(&directory, "original", record.size)?;
        if bytes.len() != record.size || digest(&bytes) != record.sha256 {
            return Err("附件原件已损坏，请重新上传".into());
        }
        Ok((record, bytes))
    }

    pub(crate) fn original(&self, session: &str, id: &str) -> Result<(String, Vec<u8>), String> {
        let (record, bytes) = self.original_record(session, id)?;
        Ok((record.name, bytes))
    }

    pub(crate) fn read_for_model(&self, session: &str, args: Value) -> Result<String, String> {
        let query: document::Query = serde_json::from_value(args).map_err(display)?;
        let Some(id) = query.attachment_id.as_deref() else {
            return self
                .list(
                    session,
                    query.offset.unwrap_or_default(),
                    query.limit.unwrap_or(50),
                )
                .map(|value| value.to_string());
        };
        let (record, bytes) = self.original_record(session, id)?;
        let mut result = document::parse(&record.name, &bytes, &query)?;
        result["attachment"] = record.public();
        Ok(result.to_string())
    }
}

impl Record {
    fn owns(&self, session: &str) -> bool {
        !session.is_empty() && self.owners.iter().any(|owner| owner == session)
    }

    fn public(&self) -> Value {
        json!({"id":self.id,"name":self.name,"size":self.size,"sha256":self.sha256,"createdAt":self.created_at,"originalRetained":true})
    }
}

fn valid_id(id: &str) -> bool {
    Uuid::try_parse(id).is_ok_and(|parsed| parsed.to_string() == id)
}

fn read_record(root: &Dir, id: &str) -> Result<(Dir, Record), String> {
    if !valid_id(id) {
        return Err("附件 ID 无效".into());
    }
    let directory = root.open_dir_nofollow(id).map_err(display)?;
    check_private(&directory)?;
    let bytes = read_file(&directory, "record.json", MAX_RECORD_BYTES)?;
    let record: Record = serde_json::from_slice(&bytes).map_err(display)?;
    if record.id != id
        || record.size == 0
        || record.size > MAX_BYTES
        || !valid_digest(&record.sha256)
        || !valid_digest(&record.claim_hash)
        || record.name.is_empty()
        || record.name.contains(['/', '\\'])
        || record.name.chars().any(char::is_control)
    {
        return Err("附件记录已损坏".into());
    }
    Ok((directory, record))
}

fn read_file(directory: &Dir, path: &str, max: usize) -> Result<Vec<u8>, String> {
    let info = directory.symlink_metadata(path).map_err(display)?;
    if !info.is_file() || info.len() > max as u64 {
        return Err("无效的附件文件".into());
    }
    let file = directory
        .open_with(
            path,
            OpenOptions::new().read(true).follow(FollowSymlinks::No),
        )
        .map_err(display)?;
    if !file.metadata().map_err(display)?.is_file() {
        return Err("无效的附件文件".into());
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(display)?;
    if bytes.len() > max {
        return Err("附件大小超过限制".into());
    }
    Ok(bytes)
}

fn create_private_directory(parent: &Dir, name: &Path) -> Result<(), String> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use cap_std::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match parent.create_dir_with(name, &builder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(display(error)),
    }
}

fn check_private(directory: &Dir) -> Result<(), String> {
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        if directory
            .dir_metadata()
            .map_err(display)?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err("附件目录权限无效".into());
        }
    }
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

fn write_new(directory: &Dir, name: &str, bytes: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = directory.open_with(name, &options).map_err(display)?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(display)
}

fn save(directory: &Dir, record: &Record) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(display)?;
    let name = format!("record-{}.tmp", Uuid::new_v4());
    write_new(directory, &name, &bytes)?;
    directory
        .rename(&name, directory, "record.json")
        .map_err(|error| {
            let _ = directory.remove_file(&name);
            display(error)
        })
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}
