use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent_tools::Workspace;

const LIMIT: usize = 32 * 1024;
const EDITOR_LIMIT: usize = 512 * 1024;
const PROJECT_FILE: &str = ".aiclaw/memory.md";
const FILE: &str = "memory.md";
const CONFLICT: &str = "记忆已被其他操作修改，请刷新后再编辑。";
const HEADER: &str =
    "\nLong-term memory about the user and the current work (saved in earlier chats):\n";
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct Access {
    global: Option<PathBuf>,
    legacy_global: Option<PathBuf>,
    workdir: Option<PathBuf>,
    project: Option<Workspace>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Global,
    Workspace,
}

#[derive(Serialize)]
pub(crate) struct Document {
    path: PathBuf,
    content: String,
    exists: Option<bool>,
    error: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Save {
    scope: String,
    content: String,
    expected_content: String,
    expected_exists: bool,
}

#[derive(Deserialize)]
pub(crate) struct Remember {
    text: String,
    scope: Option<String>,
}

impl Access {
    pub(crate) fn new(data_home: &Path, app_db: Option<&Path>, workdir: &str) -> Self {
        let global = app_db
            .and_then(Path::parent)
            .filter(|path| !path.as_os_str().is_empty())
            .map(|parent| parent.join(FILE));
        let legacy_global = global
            .as_ref()
            .and_then(|_| data_home.parent())
            .filter(|_| {
                data_home
                    .file_name()
                    .is_some_and(|name| name == "agent-home")
            })
            .map(|parent| parent.join(FILE));
        let workdir_path = (!workdir.trim().is_empty()).then(|| PathBuf::from(workdir));
        let project = Workspace::open(workdir, data_home, app_db);
        Self {
            global,
            legacy_global,
            workdir: workdir_path,
            project,
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.global.is_some() || self.project.is_some()
    }

    pub(crate) fn documents(&self) -> Result<Value, String> {
        let global = self.document(Scope::Global)?;
        let workspace = self
            .workdir
            .as_ref()
            .map(|_| self.document(Scope::Workspace))
            .transpose()?;
        Ok(json!({"global":global,"workspace":workspace}))
    }

    fn document(&self, scope: Scope) -> Result<Document, String> {
        let path = match scope {
            Scope::Global => self.global.clone().ok_or("全局记忆文件未配置")?,
            Scope::Workspace => self
                .workdir
                .as_ref()
                .ok_or("请先选择一个工作区")?
                .join(PROJECT_FILE),
        };
        Ok(match self.read(scope) {
            Ok(content) => Document {
                path,
                exists: Some(content.is_some()),
                content: content.unwrap_or_default(),
                error: String::new(),
            },
            Err(error) => Document {
                path,
                exists: None,
                content: String::new(),
                error,
            },
        })
    }

    fn read(&self, scope: Scope) -> Result<Option<String>, String> {
        match scope {
            Scope::Workspace => {
                let target = self
                    .project
                    .as_ref()
                    .ok_or("无法访问所选工作区的记忆文件")?;
                snapshot(target, PROJECT_FILE)
            }
            Scope::Global => {
                let path = self.global.as_deref().ok_or("全局记忆文件未配置")?;
                let current = global_snapshot(path)?;
                if current.is_some() {
                    return Ok(current);
                }
                if let Some(legacy) = &self.legacy_global {
                    return global_snapshot(legacy);
                }
                Ok(None)
            }
        }
    }

    pub(crate) fn instructions(&self) -> String {
        let mut parts = Vec::new();
        for scope in [Scope::Global, Scope::Workspace] {
            let Ok(Some(text)) = self.read(scope) else {
                continue;
            };
            let text = text[..text.floor_char_boundary(text.len().min(LIMIT))].trim();
            if text.is_empty() {
                continue;
            }
            parts.push(match scope {
                Scope::Global => text.to_owned(),
                Scope::Workspace => format!("[Workspace memory]\n{text}"),
            });
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("{HEADER}{}\n", parts.join("\n\n"))
        }
    }

    pub(crate) fn save(&self, input: Save) -> Result<Document, String> {
        validate(&input.content, LIMIT)?;
        let scope = Scope::parse(&input.scope)?;
        let _guard = WRITE_LOCK.lock().unwrap();
        let expected = input
            .expected_exists
            .then_some(input.expected_content.as_str());
        self.replace(scope, expected, &input.content, || false)?;
        self.document(scope)
    }

    pub(crate) fn prepare(&self, args: &str) -> Result<(Scope, String), String> {
        let input: Remember = serde_json::from_str(args).map_err(|_| "记忆工具参数无效")?;
        let text = input.text.trim().to_owned();
        if text.is_empty() {
            return Err("记忆内容为空".into());
        }
        validate(&text, 2000)?;
        let scope = match input.scope.as_deref().unwrap_or_default().trim() {
            "" if self.project.is_some() => Scope::Workspace,
            "" => Scope::Global,
            scope => Scope::parse(scope)?,
        };
        match scope {
            Scope::Workspace if self.project.is_none() => {
                return Err("请先选择一个可访问的工作区".into());
            }
            Scope::Global if self.global.is_none() => return Err("全局记忆文件未配置".into()),
            _ => {}
        }
        Ok((scope, text))
    }

    pub(crate) fn remember(
        &self,
        scope: Scope,
        text: &str,
        date: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<String, String> {
        let _guard = WRITE_LOCK.lock().unwrap();
        if stopped() {
            return Err("已中断".into());
        }
        let current = self.read(scope)?;
        let old = current.as_deref().unwrap_or_default();
        if old.contains(text) {
            return Ok("这条记忆已经存在。".into());
        }
        let separator = if !old.is_empty() && !old.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let updated = format!("{old}{separator}- ({date}) {text}\n");
        validate(&updated, LIMIT)?;
        self.replace(scope, current.as_deref(), &updated, stopped)?;
        Ok(match scope {
            Scope::Workspace => "已记进这个工作区的记忆。",
            Scope::Global => "已记住（全局）。",
        }
        .into())
    }

    fn replace(
        &self,
        scope: Scope,
        expected: Option<&str>,
        content: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<(), String> {
        if stopped() {
            return Err("已中断".into());
        }
        if self.read(scope)?.as_deref() != expected {
            return Err(CONFLICT.into());
        }
        match scope {
            Scope::Workspace => self.project.as_ref().ok_or("请先选择一个工作区")?.replace(
                PROJECT_FILE,
                expected,
                Some(content),
                0o600,
                stopped,
            ),
            Scope::Global => {
                let path = self.global.as_deref().ok_or("全局记忆文件未配置")?;
                let parent = path.parent().ok_or("全局记忆目录无效")?;
                let actual = global_snapshot(path)?;
                if actual.is_some() && actual.as_deref() != expected {
                    return Err(CONFLICT.into());
                }
                fs::create_dir_all(parent).map_err(|_| "无法创建全局记忆目录")?;
                let parent = fs::canonicalize(parent).map_err(|_| "全局记忆目录无效")?;
                let dir = Workspace::open_memory_directory(&parent)?;
                dir.replace(FILE, actual.as_deref(), Some(content), 0o600, stopped)
            }
        }
    }
}

impl Scope {
    fn parse(text: &str) -> Result<Self, String> {
        if text.eq_ignore_ascii_case("workspace") {
            Ok(Self::Workspace)
        } else if text.eq_ignore_ascii_case("global") {
            Ok(Self::Global)
        } else {
            Err("记忆范围无效，请选择 workspace 或 global".into())
        }
    }
}

fn validate(content: &str, limit: usize) -> Result<(), String> {
    if content.len() > limit {
        return Err(format!("记忆不能超过 {limit} 字节，请先精简内容。"));
    }
    if content.contains('\0') {
        return Err("记忆不能包含空字符。".into());
    }
    Ok(())
}

fn global_snapshot(path: &Path) -> Result<Option<String>, String> {
    let parent = path.parent().ok_or("记忆目录无效")?;
    match fs::canonicalize(parent) {
        Ok(parent) => snapshot(&Workspace::open_memory_directory(&parent)?, FILE),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("无法打开记忆目录".into()),
    }
}

fn snapshot(directory: &Workspace, file: &str) -> Result<Option<String>, String> {
    let text = directory.snapshot(file)?.map(|(content, _)| content);
    if let Some(text) = &text
        && text.len() > EDITOR_LIMIT
    {
        return Err("记忆文件超过 512 KB，请先在本地精简。".into());
    }
    Ok(text)
}

pub(crate) fn without_legacy_memory<'a>(
    instructions: &'a str,
    configured: &'a str,
) -> (&'a str, &'a str) {
    if let Some((before, _)) = instructions.split_once(HEADER) {
        (before, configured)
    } else {
        (instructions, "")
    }
}

pub(crate) fn import(
    data_home: &Path,
    app_db: Option<&Path>,
    file: &Path,
) -> Result<Value, String> {
    let extension = file
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "md" | "markdown" | "txt") {
        return Err("请选择 UTF-8 文本或 Markdown 文件。".into());
    }
    let parent = file.parent().and_then(Path::to_str).ok_or("导入路径无效")?;
    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("导入文件名无效")?;
    let directory = Workspace::open(parent, data_home, app_db).ok_or("无法打开所选文件目录")?;
    let content = snapshot(&directory, name)?.ok_or("找不到所选文件")?;
    Ok(json!({"path":file,"content":content}))
}
