use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ERROR, Installed, PLUGINS, Plugin, empty, has_table};
use crate::{
    agent_tools::open_canonical_dir,
    skills::{self, executable::Manifest as SkillManifest},
};

const COPY_ERROR: &str = "无法复制插件目录";
const MANIFEST_ERROR: &str = "无法读取插件清单";
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const MAX_JSON: u64 = 1024 * 1024;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS skills (
 id INTEGER PRIMARY KEY AUTOINCREMENT, uuid TEXT NOT NULL, plugin_uuid TEXT, name TEXT NOT NULL,
 description TEXT, instruction TEXT, source TEXT NOT NULL DEFAULT 'custom', slug TEXT, version TEXT,
 author TEXT, dir_name TEXT, install_dir TEXT, main_file TEXT, config TEXT, permissions TEXT,
 tool_defs TEXT, enabled NUMERIC NOT NULL, created_at DATETIME, updated_at DATETIME
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_skills_uuid ON skills(uuid);
CREATE INDEX IF NOT EXISTS idx_skills_plugin_uuid ON skills(plugin_uuid);
CREATE TABLE IF NOT EXISTS mcp_servers (
 id INTEGER PRIMARY KEY AUTOINCREMENT, uuid TEXT NOT NULL, plugin_uuid TEXT, name TEXT NOT NULL,
 description TEXT, transport TEXT NOT NULL, endpoint TEXT NOT NULL, args TEXT, env TEXT,
 headers TEXT, enabled NUMERIC NOT NULL, created_at DATETIME, updated_at DATETIME
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mcp_servers_uuid ON mcp_servers(uuid);
CREATE INDEX IF NOT EXISTS idx_mcp_servers_plugin_uuid ON mcp_servers(plugin_uuid);";

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Contributions {
    skills: Vec<SkillDir>,
    mcp_servers: BTreeMap<String, Mcp>,
}

#[derive(Deserialize)]
struct SkillDir {
    dir: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Mcp {
    command: String,
    url: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
}

struct BundleSkill {
    dir: PathBuf,
    name: String,
    description: String,
    instruction: String,
    manifest: SkillManifest,
}

struct Bundle {
    plugin: Plugin,
    skills: Vec<BundleSkill>,
    servers: BTreeMap<String, Mcp>,
}

impl Bundle {
    fn read(dir: &Path, source_name: &str) -> Result<Self, String> {
        let manifest = first_json(
            dir,
            &[
                ".aiclaw-plugin/plugin.json",
                ".codex-plugin/plugin.json",
                "plugin.json",
            ],
        )?
        .unwrap_or_else(|| json!({}));
        let field = |key| manifest[key].as_str().unwrap_or("").trim().to_owned();
        let mut plugin = Plugin {
            uuid: Uuid::new_v4().to_string(),
            id: field("id"),
            name: field("name"),
            description: field("description"),
            version: field("version"),
            root: dir.into(),
            enabled: false,
            manifest,
        };
        if plugin.name.is_empty() {
            plugin.name = source_name.into();
        }
        if !plugin.supported() {
            return Err("此插件的版本、平台或扩展类型暂不受支持".into());
        }
        super::settings::definitions(&plugin.manifest)?;
        let declared = normalize_permissions(&plugin.manifest["permissions"])?;
        if !plugin.manifest["permissions"].is_null() {
            plugin.manifest["permissions"] = json!(declared);
        }
        let mut contributions: Contributions = if empty(&plugin.manifest["contributes"]) {
            Contributions::default()
        } else {
            serde_json::from_value(plugin.manifest["contributes"].clone())
                .map_err(|_| MANIFEST_ERROR)?
        };
        if contributions.mcp_servers.is_empty()
            && let Some(value) = first_json(
                dir,
                &[
                    ".aiclaw-plugin/mcp.json",
                    ".codex-plugin/mcp.json",
                    ".mcp.json",
                    "mcp.json",
                ],
            )?
            && !value["mcpServers"].is_null()
        {
            contributions.mcp_servers = serde_json::from_value(value["mcpServers"].clone())
                .map_err(|_| "MCP 服务清单格式无效")?;
        }
        let dirs = if contributions.skills.is_empty() {
            discover_skills(dir)?
        } else {
            contributions
                .skills
                .into_iter()
                .map(|entry| relative_skill_dir(&entry.dir))
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut seen = BTreeSet::new();
        let mut skills = Vec::new();
        for relative in dirs {
            let path = dir.join(&relative);
            if !seen.insert(path.clone()) {
                return Err("插件技能目录重复".into());
            }
            let raw = first_json(&path, &["manifest.json"])?.unwrap_or_default();
            let manifest = SkillManifest::parse(&path, raw)?;
            let (name, description, instruction) = skills::bundle_metadata(&path, &manifest)?;
            if let Some(fields) = manifest.config.as_object() {
                if plugin.manifest["config"].is_null() {
                    plugin.manifest["config"] = json!({});
                }
                for (key, value) in fields {
                    let existing = &plugin.manifest["config"][key];
                    if existing.is_null() {
                        plugin.manifest["config"][key] = value.clone();
                    } else if existing != value {
                        return Err("插件与技能的同名配置定义冲突".into());
                    }
                }
            }
            skills.push(BundleSkill {
                dir: relative,
                name,
                description,
                instruction,
                manifest,
            });
        }
        let mut servers = BTreeMap::new();
        for (name, server) in contributions.mcp_servers {
            let name = name.trim();
            if name.is_empty()
                || name.len() > 160
                || name.chars().any(char::is_control)
                || !server.valid()
                || servers.insert(name.to_owned(), server).is_some()
            {
                return Err("MCP 服务名称、地址或命令无效".into());
            }
        }
        if skills.is_empty() && servers.is_empty() {
            return Err("插件目录内没有可加载的技能或 MCP 服务".into());
        }
        if plugin.manifest["schema_version"].as_i64() == Some(1) {
            let required = skills
                .iter()
                .flat_map(|skill| skill.manifest.permissions.iter().map(String::as_str))
                .chain(servers.values().map(|server| server.permission()));
            let missing: BTreeSet<_> = required
                .filter(|name| !declared.iter().any(|entry| entry == name))
                .collect();
            if !missing.is_empty() {
                let names = missing.into_iter().collect::<Vec<_>>().join("、");
                return Err(format!("插件清单缺少所需权限：{names}"));
            }
        }
        Ok(Self {
            plugin,
            skills,
            servers,
        })
    }

    fn persist(&self, db_path: &Path, db: &Connection) -> Result<Value, String> {
        let plugin = &self.plugin;
        let root = plugin.root.to_str().ok_or("插件安装路径无效")?;
        let now = chrono::Utc::now().to_rfc3339();
        db.execute(
            "INSERT INTO plugins (uuid,plugin_id,source,name,description,version,install_dir,manifest,enabled,created_at,updated_at)
             VALUES (?1,?2,'local',?3,?4,?5,?6,?7,0,?8,?8)",
            params![plugin.uuid,plugin.id,plugin.name,plugin.description,plugin.version,root,plugin.manifest.to_string(),now],
        ).map_err(|_| ERROR)?;
        for skill in &self.skills {
            let path = plugin.root.join(&skill.dir);
            let dir_name = skill
                .dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&skill.name);
            db.execute(
                "INSERT INTO skills (uuid,plugin_uuid,name,description,instruction,source,dir_name,install_dir,permissions,main_file,config,tool_defs,version,author,enabled,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,'local',?6,?7,?8,?9,?10,?11,?12,?13,0,?14,?14)",
                params![Uuid::new_v4().to_string(),plugin.uuid,skill.name,skill.description,skill.instruction,
                         dir_name,path.to_str().ok_or("技能安装路径无效")?,json!(skill.manifest.permissions).to_string(),
                         skill.manifest.main,skill.manifest.config.to_string(),skill.manifest.tool_definitions().to_string(),
                         skill.manifest.version,skill.manifest.author,now],
            ).map_err(|_| ERROR)?;
        }
        for (name, server) in &self.servers {
            let (transport, endpoint) = server.endpoint();
            db.execute(
                "INSERT INTO mcp_servers (uuid,plugin_uuid,name,transport,endpoint,args,env,headers,enabled,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,0,?9,?9)",
                params![Uuid::new_v4().to_string(),plugin.uuid,name,transport,endpoint,
                        json!(server.args).to_string(),json!(server.env).to_string(),json!(server.headers).to_string(),now],
            ).map_err(|_| ERROR)?;
        }
        Installed::from_db(db_path, db)
            .map_err(|_| ERROR)?
            .list()
            .into_iter()
            .find(|view| view["uuid"] == plugin.uuid)
            .ok_or_else(|| ERROR.into())
    }
}

impl Mcp {
    fn endpoint(&self) -> (&'static str, &str) {
        if self.url.trim().is_empty() {
            ("stdio", self.command.trim())
        } else {
            ("streamable_http", self.url.trim())
        }
    }

    fn permission(&self) -> &'static str {
        match self.endpoint().0 {
            "stdio" => "process.execute",
            _ => "network.access",
        }
    }

    fn valid(&self) -> bool {
        let (transport, endpoint) = self.endpoint();
        !endpoint.is_empty()
            && !endpoint.chars().any(char::is_control)
            && (transport == "stdio"
                || reqwest::Url::parse(endpoint).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none()
                }))
    }
}

fn first_json(root: &Path, candidates: &[&str]) -> Result<Option<Value>, String> {
    for relative in candidates {
        let path = root.join(relative);
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(MANIFEST_ERROR.into()),
        };
        let mut data = Vec::new();
        (&mut file)
            .take(MAX_JSON + 1)
            .read_to_end(&mut data)
            .map_err(|_| MANIFEST_ERROR)?;
        if data.len() as u64 > MAX_JSON {
            return Err("插件清单超过大小限制".into());
        }
        return serde_json::from_slice(&data)
            .map(Some)
            .map_err(|_| MANIFEST_ERROR.into());
    }
    Ok(None)
}

pub(crate) fn normalize_permissions(value: &Value) -> Result<Vec<String>, String> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let names = value.as_array().ok_or("插件权限清单格式无效")?;
    let mut permissions = BTreeSet::new();
    for name in names {
        let name = name
            .as_str()
            .ok_or("插件权限清单格式无效")?
            .trim()
            .to_ascii_lowercase();
        let name = match name.as_str() {
            "process" | "exec" => "process.execute",
            "filesystem:read" => "filesystem.read",
            "filesystem:write" => "filesystem.write",
            "network" => "network.access",
            "computer" => "computer.control",
            "channel:receive" => "channel.receive",
            "channel:send" => "channel.send",
            "secrets" => "secrets.read",
            "process.execute" | "filesystem.read" | "filesystem.write" | "network.access"
            | "computer.control" | "channel.receive" | "channel.send" | "secrets.read" => &name,
            _ => return Err("插件声明了未知权限".into()),
        };
        permissions.insert(name.to_owned());
    }
    Ok(permissions.into_iter().collect())
}

fn relative_skill_dir(relative: &str) -> Result<PathBuf, String> {
    let relative = relative.trim();
    if relative.is_empty() || cfg!(windows) && relative.contains(':') {
        return Err("插件技能目录无效".into());
    }
    Path::new(relative)
        .components()
        .try_fold(PathBuf::new(), |mut result, component| {
            match component {
                Component::Normal(name) => result.push(name),
                Component::CurDir => {}
                _ => return Err("插件技能必须位于插件目录内".into()),
            }
            Ok(result)
        })
}

fn discover_skills(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    if ["SKILL.md", "manifest.json"]
        .iter()
        .any(|file| root.join(file).is_file())
    {
        result.push(PathBuf::new());
    }
    let children = match fs::read_dir(root.join("skills")) {
        Ok(children) => children,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(_) => return Err("无法读取插件技能目录".into()),
    };
    for child in children {
        let child = child.map_err(|_| "无法读取插件技能目录")?;
        if ["SKILL.md", "manifest.json"]
            .iter()
            .any(|file| child.path().join(file).is_file())
        {
            result.push(Path::new("skills").join(child.file_name()));
        }
    }
    result.sort();
    Ok(result)
}

fn copy_bundle(
    source: &Dir,
    destination: &Dir,
    depth: usize,
    budget: &mut (usize, u64),
) -> Result<(), String> {
    if depth > 24 {
        return Err("插件目录层级过深".into());
    }
    for entry in source.entries().map_err(|_| COPY_ERROR)? {
        budget.0 = budget.0.checked_sub(1).ok_or("插件文件数量超出限制")?;
        let entry = entry.map_err(|_| COPY_ERROR)?;
        let name = entry.file_name();
        let info = source.symlink_metadata(&name).map_err(|_| COPY_ERROR)?;
        if info.is_dir() {
            let child = source.open_dir_nofollow(&name).map_err(|_| COPY_ERROR)?;
            destination.create_dir(&name).map_err(|_| COPY_ERROR)?;
            let target = destination
                .open_dir_nofollow(&name)
                .map_err(|_| COPY_ERROR)?;
            copy_bundle(&child, &target, depth + 1, budget)?;
        } else if info.is_file() {
            let mut options = OpenOptions::new();
            let file = source
                .open_with(&name, options.read(true).follow(FollowSymlinks::No))
                .map_err(|_| COPY_ERROR)?;
            let mut options = OpenOptions::new();
            let mut target = destination
                .open_with(&name, options.write(true).create_new(true))
                .map_err(|_| COPY_ERROR)?;
            let bytes =
                io::copy(&mut file.take(budget.1 + 1), &mut target).map_err(|_| COPY_ERROR)?;
            budget.1 = budget
                .1
                .checked_sub(bytes)
                .ok_or("插件文件总大小超出限制")?;
            #[cfg(unix)]
            {
                use cap_std::fs::{Permissions, PermissionsExt};
                target
                    .set_permissions(Permissions::from_mode(info.permissions().mode() & 0o777))
                    .map_err(|_| COPY_ERROR)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn install(db_path: &Path, source: &Path) -> Result<Value, String> {
    if !source.is_absolute() {
        return Err("请选择插件目录".into());
    }
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("插件目录名无效")?;
    let source = fs::canonicalize(source).map_err(|_| "无法读取插件目录")?;
    let parent = db_path.parent().ok_or(ERROR)?;
    fs::create_dir_all(parent).map_err(|_| ERROR)?;
    let parent = fs::canonicalize(parent).map_err(|_| ERROR)?;
    let root = parent.join("plugins");
    if root.starts_with(&source) {
        return Err("插件目录不能包含应用的插件安装目录".into());
    }
    fs::create_dir_all(&root).map_err(|_| COPY_ERROR)?;
    open_canonical_dir(&root)?;
    let dest = tempfile::Builder::new()
        .prefix("plugin-")
        .tempdir_in(&root)
        .map_err(|_| COPY_ERROR)?;
    copy_bundle(
        &open_canonical_dir(&source)?,
        &open_canonical_dir(dest.path())?,
        0,
        &mut (MAX_ENTRIES, MAX_BYTES),
    )?;
    let bundle = Bundle::read(dest.path(), source_name)?;

    let mut db = Connection::open(db_path).map_err(|_| ERROR)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| ERROR)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    tx.execute_batch(PLUGINS)
        .and_then(|_| tx.execute_batch(SCHEMA))
        .map_err(|_| ERROR)?;
    let result = bundle.persist(db_path, &tx)?;
    tx.commit().map_err(|_| ERROR)?;
    let _installed_path = dest.keep();
    Ok(result)
}

pub(crate) fn remove(db_path: &Path, uuid: &str) -> Result<(), String> {
    let mut db = super::open(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?
        .ok_or("找不到本地插件")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    let installed: Option<String> = tx
        .query_row(
            "SELECT install_dir FROM plugins WHERE uuid=?1 AND source='local'",
            [uuid],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| ERROR)?;
    let installed = installed.ok_or("找不到可卸载的本地插件")?;
    for table in [
        "skills",
        "mcp_servers",
        "plugin_configs",
        "channel_bindings",
        "channel_connections",
    ] {
        if has_table(&tx, table).map_err(|_| ERROR)? {
            tx.execute(&format!("DELETE FROM {table} WHERE plugin_uuid=?1"), [uuid])
                .map_err(|_| ERROR)?;
        }
    }
    tx.execute(
        "DELETE FROM plugins WHERE uuid=?1 AND source='local'",
        [uuid],
    )
    .map_err(|_| ERROR)?;

    let root = fs::canonicalize(db_path.parent().ok_or(ERROR)?)
        .map_err(|_| ERROR)?
        .join("plugins");
    let managed = managed_installation(&root, Path::new(&installed))?;
    tx.commit().map_err(|_| ERROR)?;
    if let Some((root, name)) = managed {
        root.remove_dir_all(name)
            .map_err(|_| "插件已卸载，无法清除剩余插件文件")?;
    }
    Ok(())
}

fn managed_installation(root: &Path, installed: &Path) -> Result<Option<(Dir, OsString)>, String> {
    // Old installations can use a different lexical path for the same app data parent.
    let Some(parent) = installed
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
    else {
        return Ok(None);
    };
    let Some(name) = installed.file_name() else {
        return Ok(None);
    };
    if parent != root {
        return Ok(None);
    }
    let directory = open_canonical_dir(root)?;
    match directory.symlink_metadata(name) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err("插件安装记录指向非目录文件".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("无法访问插件安装目录".into()),
    }
    Ok(Some((directory, name.into())))
}
