use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::oneshot,
};

use super::{Catalog, text_file};
use crate::{desktop_plugins, desktop_plugins::Installed};

const MAX_INPUT: usize = 256 * 1024;
const MAX_OUTPUT: usize = 256 * 1024;
const MAX_TOOLS: usize = 32;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Manifest {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) version: String,
    pub(crate) author: String,
    pub(crate) main: String,
    pub(crate) permissions: Vec<String>,
    pub(crate) config: Value,
    tools: Vec<Tool>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq)]
struct Tool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    parameters: Value,
}

impl Manifest {
    pub(crate) fn parse(root: &Path, raw: Value) -> Result<Self, String> {
        if raw.is_null() {
            return Ok(Self::default());
        }
        let mut spec: Self = serde_json::from_value(raw.clone()).map_err(|_| "技能清单无效")?;
        spec.permissions = desktop_plugins::normalize_permissions(&raw["permissions"])?;
        if !spec.config.is_null() {
            desktop_plugins::settings::definitions(&json!({"config":spec.config}))?;
        }
        if !spec.main.is_empty() {
            if !spec
                .permissions
                .iter()
                .any(|permission| permission == "process.execute")
            {
                return Err("可执行技能须声明 process.execute 权限".into());
            }
            spec.entry(root)?;
        }
        if spec.tools.len() > MAX_TOOLS || spec.main.is_empty() && !spec.tools.is_empty() {
            return Err("技能工具数量或入口无效".into());
        }
        let mut names = std::collections::HashSet::new();
        for tool in &spec.tools {
            if tool.name.is_empty()
                || tool.name.len() > 96
                || tool.name.chars().any(char::is_control)
                || !names.insert(&tool.name)
                || !tool.parameters.is_null()
                    && (!tool.parameters.is_object()
                        || tool
                            .parameters
                            .get("type")
                            .is_some_and(|kind| kind != "object"))
            {
                return Err("技能工具名称或参数定义无效".into());
            }
        }
        Ok(spec)
    }

    pub(crate) fn read(root: &Path) -> Result<Self, String> {
        let text = text_file(root, Path::new("manifest.json"))?;
        let raw = serde_json::from_str(&text).map_err(|_| "技能清单无效")?;
        Self::parse(root, raw)
    }

    pub(crate) fn tool_definitions(&self) -> Value {
        json!(self.tools)
    }

    fn entry(&self, root: &Path) -> Result<(&'static str, PathBuf), String> {
        let main = Path::new(&self.main);
        if main
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err("技能入口必须位于技能目录内".into());
        }
        let interpreter = match main.extension().and_then(|part| part.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("js") => "node",
            Some(ext) if ext.eq_ignore_ascii_case("py") => "python3",
            _ => return Err("技能入口必须是 JavaScript 或 Python 文件".into()),
        };
        text_file(root, main)?;
        Ok((interpreter, root.join(main)))
    }
}

#[derive(Default)]
pub(crate) struct Tools(Vec<Binding>);

#[derive(Clone)]
pub(crate) struct Binding {
    id: String,
    plugin: String,
    skill: String,
    root: PathBuf,
    installed_path: PathBuf,
    manifest: Manifest,
    tool: Tool,
}

impl Tools {
    pub(crate) fn discover(db: &Path, skills: &Catalog) -> Self {
        let Ok(installed) = Installed::read(db) else {
            return Self::default();
        };
        let Some(managed_root) = db
            .parent()
            .and_then(|path| std::fs::canonicalize(path).ok())
            .map(|path| path.join("plugins"))
        else {
            return Self::default();
        };
        let mut bindings = Vec::new();
        for entry in installed.skills {
            if !entry.location.starts_with(&managed_root) {
                continue;
            }
            let Some(skill) = skills.name_at(&entry.location) else {
                continue;
            };
            let Ok(manifest) = Manifest::read(&entry.location) else {
                continue;
            };
            if !record_matches(db, &entry.plugin_uuid, &entry.path, &manifest) {
                continue;
            }
            for tool in &manifest.tools {
                bindings.push(Binding {
                    id: tool_id(&entry.plugin_uuid, skill, &tool.name),
                    plugin: entry.plugin_uuid.clone(),
                    skill: skill.to_owned(),
                    root: entry.location.clone(),
                    installed_path: entry.path.clone(),
                    manifest: manifest.clone(),
                    tool: tool.clone(),
                });
            }
        }
        bindings.sort_by(|a, b| a.id.cmp(&b.id));
        bindings.truncate(64);
        Self(bindings)
    }

    pub(crate) fn definitions(&self) -> impl Iterator<Item = Value> + '_ {
        self.0.iter().map(|binding| {
            let mut parameters = binding.tool.parameters.clone();
            if parameters.is_null() {
                parameters = json!({"type":"object","properties":{}});
            } else if parameters.get("type").is_none() {
                parameters["type"] = json!("object");
            }
            json!({
                "name":binding.id,
                "description":format!("{}. {} ({}). Runs an installed skill script.",binding.skill,binding.tool.description,binding.tool.name),
                "parameters":parameters
            })
        })
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Binding> {
        self.0.iter().find(|binding| binding.id == name)
    }
}

fn record_matches(db: &Path, uuid: &str, path: &Path, manifest: &Manifest) -> bool {
    let Ok(Some(record)) = desktop_plugins::executable_record(db, uuid, path) else {
        return false;
    };
    record["main"] == manifest.main
        && normalized_config(&record["config"]) == normalized_config(&manifest.config)
        && desktop_plugins::normalize_permissions(&record["permissions"])
            .is_ok_and(|permissions| permissions == manifest.permissions)
        && serde_json::from_value::<Vec<Tool>>(record["tools"].clone())
            .is_ok_and(|tools| tools == manifest.tools)
}

fn normalized_config(config: &Value) -> Value {
    config
        .as_object()
        .filter(|map| map.is_empty())
        .map_or_else(|| config.clone(), |_| Value::Null)
}

fn tool_id(owner: &str, skill: &str, tool: &str) -> String {
    let digest = Sha256::digest(format!("{owner}\0{skill}\0{tool}"));
    let name: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(28)
        .collect();
    let suffix = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("skill__{name}_{suffix}")
}

pub(crate) enum RunError {
    Stopped,
    Failed(String),
}

impl Binding {
    pub(crate) fn title(&self) -> String {
        format!("运行技能 · {} / {}", self.skill, self.tool.name)
    }

    pub(crate) fn detail(&self, input: &str) -> String {
        let input = &input[..input.floor_char_boundary(input.len().min(4096))];
        format!(
            "{}\n权限：{}\n{}",
            self.root.join(&self.manifest.main).display(),
            self.manifest.permissions.join("、"),
            input,
        )
    }

    pub(crate) async fn run(
        &self,
        db: &Path,
        arguments: Value,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, RunError> {
        let fail = RunError::Failed;
        let installed = Installed::read(db).map_err(fail)?;
        if !installed
            .skills
            .iter()
            .any(|entry| entry.plugin_uuid == self.plugin && entry.location == self.root)
            || !record_matches(db, &self.plugin, &self.installed_path, &self.manifest)
            || Manifest::read(&self.root).map_err(fail)? != self.manifest
        {
            return Err(fail("技能已停用或发生变更，请重新发起调用".into()));
        }
        let (interpreter, entry) = self.manifest.entry(&self.root).map_err(fail)?;
        let config =
            desktop_plugins::settings::skill_values(db, &self.plugin, &self.manifest.config)
                .map_err(fail)?;
        let input = serde_json::to_vec(
            &json!({"tool":self.tool.name,"arguments":arguments,"config":config.values}),
        )
        .map_err(|_| fail("技能参数无法编码".into()))?;
        if input.len() > MAX_INPUT {
            return Err(fail("技能参数过大".into()));
        }
        let redactor = redactor(&config.secrets).map_err(fail)?;
        let mut command = Command::new(interpreter);
        command
            .arg(entry)
            .current_dir(&self.root)
            .env_clear()
            .envs(std::env::vars_os().filter(|(key, _)| inherited(key)))
            .env("AICLAW_SKILL_DIR", &self.root)
            .env(
                "AICLAW_SKILL_PERMISSIONS",
                self.manifest.permissions.join(","),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            return Err(RunError::Stopped);
        }
        let mut child = command.spawn().map_err(|error| {
            fail(match error.kind() {
                std::io::ErrorKind::NotFound => format!("找不到技能运行环境 {interpreter}"),
                _ => "无法启动技能脚本".into(),
            })
        })?;
        let result = tokio::select! {
            biased;
            _ = stop => Err(RunError::Stopped),
            result = tokio::time::timeout(Duration::from_secs(30), complete(&mut child, &input)) =>
                result.map_err(|_| fail("技能脚本运行超时".into())).and_then(|value| value.map_err(fail)),
        };
        if result.is_err() {
            let _ = child.kill().await;
        }
        result.map(|text| match redactor {
            Some((redactor, count)) => redactor.replace_all(&text, &vec!["[REDACTED]"; count]),
            None => text,
        })
    }
}

fn inherited(key: &std::ffi::OsStr) -> bool {
    let names = ["PATH", "LANG", "LC_ALL"];
    names.iter().any(|name| key.eq_ignore_ascii_case(*name))
        || cfg!(windows) && key.eq_ignore_ascii_case("SystemRoot")
}

async fn complete(child: &mut Child, input: &[u8]) -> Result<String, String> {
    let mut writer = child.stdin.take().ok_or("无法打开技能输入")?;
    let reader = child.stdout.take().ok_or("无法打开技能输出")?;
    let send = async move {
        writer
            .write_all(input)
            .await
            .map_err(|_| "无法传递技能参数")
    };
    let receive = async move {
        let mut bytes = Vec::new();
        reader
            .take((MAX_OUTPUT + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "无法读取技能输出")?;
        if bytes.len() > MAX_OUTPUT {
            return Err("技能输出超过限制");
        }
        Ok(bytes)
    };
    let (_, bytes) = tokio::try_join!(send, receive)?;
    if !child
        .wait()
        .await
        .map_err(|_| "无法等待技能脚本")?
        .success()
    {
        return Err("技能脚本执行失败".into());
    }
    String::from_utf8(bytes)
        .map(|text| text.trim().to_owned())
        .map_err(|_| "技能输出不是 UTF-8".into())
}

fn redactor(values: &[String]) -> Result<Option<(aho_corasick::AhoCorasick, usize)>, String> {
    if values.is_empty() {
        return Ok(None);
    }
    let encoded = values
        .iter()
        .filter_map(|value| {
            let string = serde_json::to_string(value).ok()?;
            Some(string[1..string.len() - 1].to_owned())
        })
        .collect::<Vec<_>>();
    let mut patterns: Vec<&str> = values
        .iter()
        .map(String::as_str)
        .chain(encoded.iter().map(String::as_str))
        .collect();
    patterns.sort_unstable();
    patterns.dedup();
    let matcher = aho_corasick::AhoCorasick::builder()
        .match_kind(aho_corasick::MatchKind::LeftmostLongest)
        .build(&patterns)
        .map_err(|_| "无法过滤技能输出中的凭据")?;
    Ok(Some((matcher, patterns.len())))
}
