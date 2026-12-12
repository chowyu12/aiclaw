use std::{
    collections::{HashSet, VecDeque},
    path::{Component, Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use cap_std::fs::{File, Metadata};
use rusqlite::OptionalExtension;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    Dir, FollowSymlinks, OpenOptions, OpenOptionsFollowExt, OpenOptionsSyncExt, Read, Workspace,
};
use crate::session_store::has_column;
use serde_json::{Value, json};

const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_MEDIA_BYTES: usize = 24 * 1024 * 1024;
const MAX_LIST: usize = 1000;
const MAX_SEARCH: usize = 5000;
const MAX_MATCHES: usize = 200;
const MAX_OUTPUT_PATHS: usize = 128;
const SEARCH_SKIP: &[&str] = &[".git", "node_modules", "dist", "build", "release"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    name: String,
    path: String,
    absolute_path: PathBuf,
    directory: bool,
}

pub(crate) fn dispatch(
    home: &Path,
    app_db: Option<&Path>,
    additional: &[PathBuf],
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    let session = params["sessionId"].as_str().ok_or("需要会话 ID")?;
    let workspace = session_workspace(home, app_db, session)?;
    if method == "files/existingOutputs" {
        let paths = params["paths"].as_array().ok_or("文件列表无效")?;
        let paths = &paths[..MAX_OUTPUT_PATHS.min(paths.len())];
        let mut outputs: HashSet<_> = workspace
            .as_ref()
            .map_or_else(Vec::new, |workspace| workspace.existing_outputs(paths))
            .into_iter()
            .collect();
        let additional_paths = paths
            .iter()
            .filter_map(Value::as_str)
            .filter(|path| !outputs.contains(path));
        let external = crate::changes::existing_external_outputs(
            home,
            app_db,
            additional,
            session,
            additional_paths,
        );
        outputs.extend(external);
        let ordered: Vec<_> = paths
            .iter()
            .filter_map(Value::as_str)
            .filter(|path| outputs.remove(path))
            .collect();
        return Ok(json!(ordered));
    }
    let workspace = workspace.ok_or("请先设置可访问的会话工作区。")?;
    let path = params["path"].as_str().ok_or("文件路径无效")?;
    match method {
        "files/browse" => workspace.browse(path, params["query"].as_str().unwrap_or_default()),
        "files/preview" => workspace.preview(path, params["version"].as_str()),
        "files/media" => workspace.media(path),
        _ => Err("未知的工作区文件操作".into()),
    }
}

pub(crate) fn open_target(
    home: &Path,
    app_db: Option<&Path>,
    session: &str,
    path: &str,
) -> Result<(PathBuf, bool), String> {
    let workspace =
        session_workspace(home, app_db, session)?.ok_or("请先设置可访问的会话工作区。")?;
    workspace.open_target(path)
}

impl Workspace {
    pub(crate) fn open_target(&self, path: &str) -> Result<(PathBuf, bool), String> {
        let relative = self.file_path(path)?;
        let info = self.entry_metadata(&relative)?;
        let absolute = self.root.join(relative);
        let extension = extension(&absolute);
        let safe_association = info.is_file()
            && !executable(&info)
            && (media_mime(&extension).is_some()
                || matches!(
                    extension.as_str(),
                    "pdf"
                        | "doc"
                        | "docx"
                        | "xls"
                        | "xlsx"
                        | "ppt"
                        | "pptx"
                        | "odt"
                        | "ods"
                        | "odp"
                        | "rtf"
                        | "txt"
                        | "md"
                        | "markdown"
                        | "csv"
                        | "tsv"
                ));
        Ok((absolute, safe_association))
    }

    pub(crate) fn output_is_file(&self, path: &str) -> bool {
        self.file_path(path)
            .and_then(|path| self.entry_metadata(&path))
            .is_ok_and(|info| info.is_file())
    }
}

pub(crate) fn session_workspace(
    home: &Path,
    app_db: Option<&Path>,
    session: &str,
) -> Result<Option<Workspace>, String> {
    Ok(Workspace::open(
        &session_workdir(home, session)?,
        home,
        app_db,
    ))
}

pub(crate) fn session_workdir(home: &Path, session: &str) -> Result<String, String> {
    use rusqlite::{Connection, OpenFlags};
    use std::time::Duration;

    let database =
        Connection::open_with_flags(home.join("sessions.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| "无法读取会话工作区")?;
    database
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| "无法读取会话工作区")?;
    let query = if has_column(&database, "archived_at").map_err(|_| "无法读取会话工作区")?
    {
        "SELECT workdir FROM sessions WHERE id=? AND archived_at=0"
    } else {
        "SELECT workdir FROM sessions WHERE id=?"
    };
    database
        .query_row(query, [session], |row| row.get(0))
        .optional()
        .map_err(|_| "无法读取会话工作区")?
        .ok_or_else(|| "找不到可用的会话".into())
}

impl Workspace {
    fn file_path(&self, raw: &str) -> Result<PathBuf, String> {
        let input = Path::new(raw);
        if raw.trim().is_empty() {
            return Err("路径是空的".into());
        }
        let relative = if input.is_absolute() {
            input
                .strip_prefix(&self.root)
                .map_err(|_| "文件必须位于当前工作区内。")?
        } else {
            input
        };
        let mut normalized = PathBuf::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => normalized.push(name),
                Component::CurDir => {}
                Component::ParentDir if normalized.pop() => {}
                _ => return Err("文件必须位于当前工作区内。".into()),
            }
        }
        self.relative(normalized.to_str().ok_or("文件路径不是 UTF-8")?)?;
        Ok(normalized)
    }

    fn browse(&self, path: &str, query: &str) -> Result<Value, String> {
        if Path::new(path).is_absolute() {
            return Err("文件浏览路径无效。".into());
        }
        let start = self.file_path(if path.is_empty() { "." } else { path })?;
        let directory = self.open_dir(&start)?;
        let needle = query.trim().to_lowercase();
        let (entries, truncated) = if needle.is_empty() {
            let mut entries = Vec::new();
            let mut truncated = false;
            for (index, child) in directory
                .entries()
                .map_err(|_| "无法列出工作区文件")?
                .enumerate()
            {
                if index == MAX_LIST {
                    truncated = true;
                    break;
                }
                if let Ok(child) = child
                    && let Some(entry) = self.entry(&start, child)
                {
                    entries.push(entry);
                }
            }
            entries.sort_by(|a, b| b.directory.cmp(&a.directory).then(a.name.cmp(&b.name)));
            (entries, truncated)
        } else {
            self.search(start, directory, &needle)?
        };
        Ok(json!({"root":self.root,"entries":entries,"truncated":truncated}))
    }

    fn search(
        &self,
        start: PathBuf,
        root: Dir,
        needle: &str,
    ) -> Result<(Vec<Entry>, bool), String> {
        let mut queue = VecDeque::from([(start, Some(root))]);
        let mut matches = Vec::new();
        let mut scanned = 0;
        'search: while let Some((path, initial)) = queue.pop_front() {
            let Ok(directory) = initial.map(Ok).unwrap_or_else(|| self.open_dir(&path)) else {
                continue;
            };
            let Ok(children) = directory.entries() else {
                continue;
            };
            for child in children {
                scanned += 1;
                if scanned > MAX_SEARCH {
                    break 'search;
                }
                let Ok(child) = child else {
                    continue;
                };
                let Some(entry) = self.entry(&path, child) else {
                    continue;
                };
                if entry.directory {
                    if !SEARCH_SKIP.contains(&entry.name.as_str()) {
                        queue.push_back((path.join(&entry.name), None));
                    }
                } else if entry.path.to_lowercase().contains(needle) {
                    matches.push(entry);
                }
            }
        }
        let rank = |entry: &Entry| {
            let name = entry.name.to_lowercase();
            if name == needle {
                2
            } else if name.contains(needle) {
                1
            } else {
                0
            }
        };
        matches.sort_by(|a, b| rank(b).cmp(&rank(a)).then(a.path.cmp(&b.path)));
        let truncated = scanned > MAX_SEARCH || matches.len() > MAX_MATCHES;
        matches.truncate(MAX_MATCHES);
        Ok((matches, truncated))
    }

    fn entry(&self, dir: &Path, child: cap_std::fs::DirEntry) -> Option<Entry> {
        let name = child.file_name().into_string().ok()?;
        let candidate = dir.join(&name);
        let relative = self.relative(candidate.to_str()?).ok()?;
        let kind = child.file_type().ok()?;
        if !kind.is_file() && !kind.is_dir() {
            return None;
        }
        Some(Entry {
            name,
            path: relative
                .components()
                .map(|part| part.as_os_str().to_str().expect("validated UTF-8 path"))
                .collect::<Vec<_>>()
                .join("/"),
            absolute_path: self.root.join(relative),
            directory: kind.is_dir(),
        })
    }

    fn entry_metadata(&self, relative: &Path) -> Result<Metadata, String> {
        if relative.as_os_str().is_empty() {
            return self
                .directory
                .dir_metadata()
                .map_err(|_| "无法读取工作区信息".into());
        }
        let (parent, name) = split(relative)?;
        let metadata = self
            .open_dir(parent)?
            .symlink_metadata(name)
            .map_err(|_| "找不到工作区文件")?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err("该路径不是普通文件或目录".into());
        }
        Ok(metadata)
    }

    pub(crate) fn open_binary_file(&self, raw: &str) -> Result<File, String> {
        self.open_file(&self.file_path(raw)?)
    }

    fn open_file(&self, relative: &Path) -> Result<File, String> {
        let (parent, name) = split(relative)?;
        let directory = self.open_dir(parent)?;
        let meta = directory
            .symlink_metadata(name)
            .map_err(|_| "找不到工作区文件")?;
        if !meta.is_file() {
            return Err("这不是一个普通文件".into());
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No).nonblock(true);
        directory
            .open_with(name, &options)
            .map_err(|_| "无法读取工作区文件".into())
    }

    fn preview(&self, path: &str, version: Option<&str>) -> Result<Value, String> {
        let relative = self.file_path(path)?;
        if self.entry_metadata(&relative)?.is_dir() {
            return Ok(Value::Null);
        }
        let data = bounded(
            self.open_file(&relative)?,
            MAX_TEXT_BYTES,
            "文件超过 512 KB，无法在应用内预览。",
        )?;
        if data.contains(&0) {
            return Err("这个文件不是 UTF-8 文本，无法预览。".into());
        }
        let content =
            std::str::from_utf8(&data).map_err(|_| "这个文件不是 UTF-8 文本，无法预览。")?;
        let hash = STANDARD.encode(Sha256::digest(&data));
        if version == Some(hash.as_str()) {
            return Ok(json!(false));
        }
        Ok(
            json!({"path":self.root.join(relative),"content":content.strip_prefix('\u{feff}').unwrap_or(content),"version":hash}),
        )
    }

    fn media(&self, path: &str) -> Result<Value, String> {
        let relative = self.file_path(path)?;
        let ext = extension(&relative);
        let mime = media_mime(&ext).ok_or("不支持在应用内预览此媒体格式")?;
        let data = bounded(
            self.open_file(&relative)?,
            MAX_MEDIA_BYTES,
            "文件超过 24 MiB，无法在应用内预览。",
        )?;
        if !valid_media(&ext, &data) {
            return Err("媒体内容与文件格式不一致".into());
        }
        let uri = format!("data:{mime};base64,{}", STANDARD.encode(data));
        let kind = if mime.starts_with("image/") {
            "image"
        } else {
            "audio"
        };
        Ok(json!({"kind":kind,"dataUrl":uri}))
    }

    fn existing_outputs<'a>(&self, paths: &'a [Value]) -> Vec<&'a str> {
        let mut seen = HashSet::new();
        paths
            .iter()
            .take(MAX_OUTPUT_PATHS)
            .filter_map(Value::as_str)
            .filter(|path| seen.insert(*path) && self.output_is_file(path))
            .collect()
    }
}

fn split(path: &Path) -> Result<(&Path, &std::ffi::OsStr), String> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| "这不是一个文件".into())
}

fn bounded(file: File, limit: usize, oversized: &str) -> Result<Vec<u8>, String> {
    let meta = file.metadata().map_err(|_| "无法读取工作区文件信息")?;
    if !meta.is_file() {
        return Err("这不是一个普通文件".into());
    }
    if meta.len() > limit as u64 {
        return Err(oversized.into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取工作区文件")?;
    if bytes.len() > limit {
        return Err(oversized.into());
    }
    Ok(bytes)
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

#[cfg(unix)]
fn executable(info: &Metadata) -> bool {
    use cap_std::fs::PermissionsExt;
    info.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &Metadata) -> bool {
    false
}

fn media_mime(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "m4a" | "mp4" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        _ => return None,
    })
}

pub(crate) fn valid_media(extension: &str, bytes: &[u8]) -> bool {
    match extension {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "mp3" => {
            bytes.starts_with(b"ID3")
                || matches!(bytes, [0xff, second, ..] if second & 0xe0 == 0xe0)
        }
        "aac" => matches!(bytes, [0xff, second, ..] if second & 0xf6 == 0xf0),
        "m4a" | "mp4" => bytes.get(4..8) == Some(b"ftyp"),
        "ogg" | "opus" => bytes.starts_with(b"OggS"),
        "webm" => bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        "flac" => bytes.starts_with(b"fLaC"),
        _ => false,
    }
}
