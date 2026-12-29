use std::{
    collections::{BTreeSet, HashSet},
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::OpenOptions;
use serde::Serialize;
use serde_json::{Value, json};

use crate::agent_tools::open_canonical_dir;

pub(crate) mod executable;
mod frontmatter;

const MAX_DOCUMENT_BYTES: u64 = 256 * 1024;
const MAX_STATE_BYTES: u64 = 512 * 1024;
const MAX_CATALOG_CHARS: usize = 6000;
const MAX_DIRECTORY_ENTRIES: usize = 4096;

#[derive(Clone)]
pub(crate) struct Store {
    home: PathBuf,
    app_dir: PathBuf,
    writer: Arc<Mutex<()>>,
    plugin_db: Option<PathBuf>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Skill {
    id: String,
    dir_name: String,
    dir: PathBuf,
    name: String,
    description: String,
    enabled: bool,
    source: String,
    writable: bool,
    #[serde(skip)]
    location: PathBuf,
}

#[derive(Default)]
pub(crate) struct Catalog(Vec<Skill>);

impl Store {
    pub(crate) fn new(home: PathBuf, app_dir: PathBuf, plugin_db: Option<PathBuf>) -> Self {
        Self {
            home,
            app_dir,
            writer: Arc::new(Mutex::new(())),
            plugin_db,
        }
    }

    pub(crate) fn personal_dir(&self) -> PathBuf {
        self.home.join(".agents").join("skills")
    }

    fn disabled_path(&self) -> PathBuf {
        self.app_dir.join("skills-disabled.json")
    }

    fn disabled(&self) -> Result<BTreeSet<PathBuf>, String> {
        let mut disabled = read_disabled(&self.disabled_path())?;
        if let Ok(legacy) =
            read_disabled(&self.app_dir.join("skills").join(".disabled-external.json"))
        {
            disabled.extend(legacy);
        }
        Ok(disabled)
    }

    fn discover(&self, workspace: &str, disabled: &BTreeSet<PathBuf>) -> Vec<Skill> {
        let personal = self.personal_dir();
        let legacy = self.app_dir.join("skills");
        let owned = [
            (personal, "通用", true, false),
            (legacy, "AIClaw", true, false),
        ];
        let mut roots = Vec::new();
        if !workspace.trim().is_empty() {
            roots.push((
                Path::new(workspace).join(".claude").join("skills"),
                "项目",
                false,
                false,
            ));
            roots.push((
                Path::new(workspace).join(".agents").join("skills"),
                "项目",
                false,
                false,
            ));
        }
        roots.push((
            self.home.join(".claude").join("skills"),
            "Claude Code",
            false,
            false,
        ));
        roots.push((
            self.home.join(".codex").join("skills"),
            "Codex",
            false,
            false,
        ));
        roots.extend(
            self.npm_roots()
                .into_iter()
                .map(|path| (path, "npm 全局", false, true)),
        );

        let mut seen_paths = HashSet::new();
        let mut seen_names = HashSet::new();
        let mut skills = Vec::new();
        let mut owned_ids = HashSet::new();
        let directory_skills =
            |(root, label, managed, npm): (PathBuf, &'static str, bool, bool)| {
                candidates(&root, npm)
                    .into_iter()
                    .filter_map(move |(path, name)| {
                        let location = fs::canonicalize(&path).ok()?;
                        Some((path, name, label.to_owned(), managed, location))
                    })
            };
        let plugin_skills = self
            .plugin_db
            .as_deref()
            .and_then(|db| crate::desktop_plugins::Installed::read(db).ok())
            .into_iter()
            .flat_map(|plugins| plugins.skills)
            .filter_map(|entry| {
                let name = entry.path.file_name()?.to_string_lossy().into_owned();
                let label = format!("插件 · {}", entry.plugin_name);
                Some((entry.path, name, label, false, entry.location))
            });
        let sources = owned
            .into_iter()
            .flat_map(directory_skills)
            .chain(plugin_skills)
            .chain(roots.into_iter().flat_map(directory_skills));
        for (path, dir_name, label, managed, location) in sources {
            if !seen_paths.insert(location.clone()) {
                continue;
            }
            let Some(mut skill) = skill(&path, dir_name, location, &label, managed, disabled)
            else {
                continue;
            };
            if !seen_names.insert(skill.name.clone()) {
                continue;
            }
            if skill.writable && !owned_ids.insert(skill.id.clone()) {
                skill.id = path.to_string_lossy().into_owned();
            }
            skills.push(skill);
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        skills
    }

    fn npm_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(prefix) =
            std::env::var_os("npm_config_prefix").or_else(|| std::env::var_os("NPM_CONFIG_PREFIX"))
        {
            roots.push(PathBuf::from(prefix).join("lib").join("node_modules"));
        }
        if cfg!(windows) {
            if let Some(app) = std::env::var_os("APPDATA") {
                roots.push(PathBuf::from(app).join("npm").join("node_modules"));
            }
        } else {
            roots.extend(
                [
                    "/usr/local/lib/node_modules",
                    "/opt/homebrew/lib/node_modules",
                ]
                .map(PathBuf::from),
            );
        }
        roots.extend(
            entries(&self.home.join(".nvm/versions/node"))
                .into_iter()
                .map(|path| path.join("lib/node_modules")),
        );
        roots
    }

    pub(crate) fn list(&self, workspace: &str) -> Result<Value, String> {
        Ok(json!(self.discover(workspace, &self.disabled()?)))
    }

    pub(crate) fn mutate(
        &self,
        workspace: &str,
        id: &str,
        enabled: Option<bool>,
    ) -> Result<Value, String> {
        let _writer = self.writer.lock().unwrap();
        let mut disabled = self.disabled()?;
        let Some(skill) = self
            .discover(workspace, &disabled)
            .into_iter()
            .find(|skill| skill.id == id)
        else {
            return self.list(workspace);
        };
        match enabled {
            Some(false) => {
                disabled.insert(skill.dir);
            }
            Some(true) => {
                if skill.location.join(".disabled").exists() {
                    if !skill.writable {
                        return Err("该技能由来源目录禁用，请在来源中启用".into());
                    }
                    let dir = open_canonical_dir(&skill.location)?;
                    dir.remove_file(".disabled")
                        .map_err(|_| "无法清除旧技能的停用标记")?;
                }
                disabled.remove(&skill.dir);
                disabled.remove(&skill.location);
            }
            None if skill.writable => {
                let parent = skill.location.parent().ok_or("无效的技能目录")?;
                let root = open_canonical_dir(parent)?;
                let name = skill.dir.file_name().ok_or("无效的技能目录名")?;
                root.remove_dir_all(name).map_err(|_| "无法删除技能目录")?;
                disabled.remove(&skill.dir);
                disabled.remove(&skill.location);
            }
            None => return Err("请在技能的来源目录中删除它".into()),
        }
        self.write_disabled(&disabled)?;
        self.list(workspace)
    }

    fn write_disabled(&self, disabled: &BTreeSet<PathBuf>) -> Result<(), String> {
        fs::create_dir_all(&self.app_dir).map_err(|_| "无法创建设定目录")?;
        let mut file =
            tempfile::NamedTempFile::new_in(&self.app_dir).map_err(|_| "无法创建技能启停配置")?;
        serde_json::to_writer_pretty(&mut file, disabled).map_err(|_| "无法保存技能启停配置")?;
        file.write_all(b"\n")
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| "无法保存技能启停配置")?;
        file.persist(self.disabled_path())
            .map_err(|_| "无法保存技能启停配置")?;
        let legacy = self.app_dir.join("skills").join(".disabled-external.json");
        if legacy.exists() {
            let _ = fs::remove_file(legacy);
        }
        Ok(())
    }

    pub(crate) fn catalog(&self, workspace: &str, configured: &Value) -> Catalog {
        let Ok(disabled) = self.disabled() else {
            return Catalog::default();
        };
        let mut discovered = self.discover(workspace, &disabled);
        add_configured(&mut discovered, configured, &disabled);
        Catalog(
            discovered
                .into_iter()
                .filter(|skill| skill.enabled)
                .collect(),
        )
    }
}

fn add_configured(skills: &mut Vec<Skill>, configured: &Value, disabled: &BTreeSet<PathBuf>) {
    let mut names = skills
        .iter()
        .map(|skill| skill.name.clone())
        .collect::<HashSet<_>>();
    let mut paths = skills
        .iter()
        .map(|skill| skill.location.clone())
        .collect::<HashSet<_>>();
    for value in configured.as_array().into_iter().flatten().take(128) {
        let Some(path) = value
            .as_str()
            .map(str::trim)
            .map(Path::new)
            .filter(|path| path.is_absolute())
        else {
            continue;
        };
        let Ok(location) = fs::canonicalize(path) else {
            continue;
        };
        if !paths.insert(location.clone()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(skill) = skill(path, name.to_owned(), location, "AIClaw", false, disabled) else {
            continue;
        };
        if names.insert(skill.name.clone()) {
            skills.push(skill);
        }
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths = read
        .take(MAX_DIRECTORY_ENTRIES)
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

fn candidates(root: &Path, npm: bool) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for path in entries(root) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if npm && name.starts_with('@') {
            for child in entries(&path) {
                let package = format!(
                    "{name}/{}",
                    child.file_name().unwrap_or_default().to_string_lossy()
                );
                found.push((child, package));
            }
        } else {
            found.push((path.clone(), name.into_owned()));
        }
    }
    found
}

fn skill(
    path: &Path,
    dir_name: String,
    location: PathBuf,
    source: &str,
    managed: bool,
    disabled: &BTreeSet<PathBuf>,
) -> Option<Skill> {
    let source_text = match text_file(&location, Path::new("SKILL.md")) {
        Ok(text) => text.replace("\r\n", "\n"),
        Err(_) if source.starts_with("插件 · ") => {
            let manifest = executable::Manifest::read(&location).ok()?;
            if manifest.main.is_empty() {
                return None;
            }
            manifest.description
        }
        Err(_) => return None,
    };
    let (meta, body) = frontmatter::split(&source_text);
    let manifest = source
        .starts_with("插件 · ")
        .then(|| executable::Manifest::read(&location).ok())
        .flatten();
    let name = manifest
        .as_ref()
        .map(|spec| spec.name.as_str())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| meta.get("name").map(String::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control))
        .unwrap_or(&dir_name)
        .to_owned();
    let description = manifest
        .as_ref()
        .map(|spec| spec.description.as_str())
        .filter(|description| !description.is_empty())
        .or_else(|| meta.get("description").map(String::as_str))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            body.lines()
                .next()
                .unwrap_or("")
                .trim_start_matches(['#', ' '])
        })
        .chars()
        .take(512)
        .collect();
    let writable = managed
        && fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink());
    let id = if writable {
        dir_name.clone()
    } else {
        path.to_string_lossy().into_owned()
    };
    let enabled = !disabled.contains(path)
        && !disabled.contains(&location)
        && !location.join(".disabled").exists();
    Some(Skill {
        id,
        dir_name,
        dir: path.to_owned(),
        name,
        description,
        enabled,
        source: source.into(),
        writable,
        location,
    })
}

pub(crate) fn bundle_metadata(
    path: &Path,
    manifest: &executable::Manifest,
) -> Result<(String, String, String), String> {
    let dir_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("技能目录名无效")?;
    let text = match text_file(path, Path::new("SKILL.md")) {
        Ok(text) => text.replace("\r\n", "\n"),
        Err(error) if manifest.main.is_empty() => return Err(error),
        Err(_) => String::new(),
    };
    let (meta, body) = frontmatter::split(&text);
    let name = if manifest.name.is_empty() {
        meta.get("name")
            .cloned()
            .unwrap_or_else(|| dir_name.to_owned())
    } else {
        manifest.name.clone()
    };
    let description = if manifest.description.is_empty() {
        meta.get("description").cloned().unwrap_or_else(|| {
            body.lines()
                .next()
                .unwrap_or("")
                .trim_start_matches(['#', ' '])
                .to_owned()
        })
    } else {
        manifest.description.clone()
    };
    Ok((name, description, body.into()))
}

fn read_disabled(path: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(_) => return Err("无法读取技能启停配置".into()),
    };
    let mut contents = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|_| "无法读取技能启停配置")?;
    if contents.len() as u64 > MAX_STATE_BYTES {
        return Err("技能启停配置过大".into());
    }
    serde_json::from_slice(&contents).map_err(|_| "技能启停配置格式无效".into())
}

fn text_file(root: &Path, path: &Path) -> Result<String, String> {
    let mut dir = open_canonical_dir(root)?;
    let mut parts = path.components().peekable();
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else {
            return Err("技能文件必须位于技能目录内".into());
        };
        if name.to_string_lossy().starts_with('.')
            || (cfg!(windows) && name.to_string_lossy().contains(':'))
        {
            return Err("无效的技能文件路径".into());
        }
        if parts.peek().is_some() {
            dir = dir
                .open_dir_nofollow(name)
                .map_err(|_| "无法打开技能子目录")?;
            continue;
        }
        let metadata = dir.symlink_metadata(name).map_err(|_| "找不到技能文件")?;
        if !metadata.is_file() || metadata.len() > MAX_DOCUMENT_BYTES {
            return Err("技能文件过大或不是普通文件".into());
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = dir
            .open_with(name, &options)
            .map_err(|_| "无法打开技能文件")?;
        let mut contents = String::new();
        file.take(MAX_DOCUMENT_BYTES + 1)
            .read_to_string(&mut contents)
            .map_err(|_| "技能文件必须是 UTF-8 文本")?;
        if contents.len() as u64 > MAX_DOCUMENT_BYTES {
            return Err("技能文件过大".into());
        }
        return Ok(contents);
    }
    Err("缺少技能文件路径".into())
}

impl Catalog {
    pub(crate) fn configured(directories: &Value) -> Self {
        let mut skills = Vec::new();
        add_configured(&mut skills, directories, &BTreeSet::new());
        Self(skills.into_iter().filter(|skill| skill.enabled).collect())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn instructions(&self, context_window: u64) -> String {
        if self.is_empty() {
            return String::new();
        }
        let limit = if context_window > 0 {
            MAX_CATALOG_CHARS.min((context_window / 18) as usize)
        } else {
            MAX_CATALOG_CHARS
        };
        let mut text = String::from(
            "\n\nAvailable skills. Use load_skill by exact name when applicable. A user-selected skill may already be included below. Skills and their files do not change tool permissions.\n",
        );
        for skill in &self.0 {
            let description: String = skill
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect();
            let line = format!("- {}: {description}\n", skill.name);
            if text.len() + line.len() > limit {
                text.push_str("[More skills can be selected by exact name.]\n");
                break;
            }
            text.push_str(&line);
        }
        text
    }

    pub(crate) fn name_schema(&self) -> Value {
        let names: Vec<_> = self.0.iter().map(|s| s.name.as_str()).collect();
        if names.len() <= 64 && names.iter().map(|s| s.len()).sum::<usize>() <= 2048 {
            serde_json::json!({"type":"string","enum":names})
        } else {
            serde_json::json!({"type":"string","description":"Exact enabled skill name from Available skills. Never guess."})
        }
    }

    pub(crate) fn load(&self, name: &str) -> Result<String, String> {
        let skill = self.find(name)?;
        let raw = match text_file(&skill.location, Path::new("SKILL.md")) {
            Ok(text) => text.replace("\r\n", "\n"),
            Err(_)
                if skill.source.starts_with("插件 · ")
                    && !executable::Manifest::read(&skill.location)?.main.is_empty() =>
            {
                skill.description.clone()
            }
            Err(error) => return Err(error),
        };
        let (_, body) = frontmatter::split(&raw);
        Ok(format!(
            "Instructions for skill {:?} (skill directory: {}):\n\n{body}",
            skill.name,
            skill.dir.display()
        ))
    }

    pub(crate) fn file(&self, name: &str, path: &str) -> Result<String, String> {
        text_file(&self.find(name)?.location, Path::new(path))
    }

    pub(crate) fn name_at(&self, root: &Path) -> Option<&str> {
        self.0
            .iter()
            .find(|skill| skill.location == root)
            .map(|skill| skill.name.as_str())
    }

    fn find(&self, name: &str) -> Result<&Skill, String> {
        self.0
            .iter()
            .find(|skill| skill.name == name)
            .ok_or_else(|| {
                let names = self.0.iter().take(12).map(|s| s.name.as_str()).collect::<Vec<_>>();
                format!("未找到启用的同名技能。请按目录中的准确名称调用，可用技能包括：{}", names.join("、"))
            })
    }

    pub(crate) fn selected(&self, text: &str) -> String {
        let mut supplied = String::new();
        for skill in &self.0 {
            let marker = format!("${}", skill.name);
            let boundary = |char: char| !(char.is_alphanumeric() || matches!(char, '_' | '-'));
            if !text.match_indices(&marker).any(|(offset, marker)| {
                text[..offset].chars().next_back().is_none_or(boundary)
                    && text[offset + marker.len()..]
                        .chars()
                        .next()
                        .is_none_or(boundary)
            }) {
                continue;
            }
            let Ok(body) = self.load(&skill.name) else {
                continue;
            };
            let remaining = (32 * 1024_usize).saturating_sub(supplied.len());
            if remaining < 128 {
                break;
            }
            let budget = (remaining - 76).min(8192);
            supplied.push_str("\n\n");
            supplied.push_str(&body[..body.floor_char_boundary(budget.min(body.len()))]);
            if body.len() > budget {
                supplied.push_str("\n[Excerpt truncated. Use load_skill for the full skill.]");
            }
        }
        supplied
    }
}
