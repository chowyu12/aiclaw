use std::{
    fmt::Write,
    io::Read,
    path::{Path, PathBuf},
};

use globset::{GlobBuilder, GlobSet};
use regex::Regex;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::Workspace;

const MAX_ENTRIES: usize = 50_000;
const MAX_SCAN_BYTES: usize = 128 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_BYTES: usize = 60 * 1024;
const SKIP_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "vendor",
    "dist",
    "build",
    ".venv",
    "__pycache__",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SearchArgs {
    pattern: String,
    pub(super) path: Option<String>,
    glob: Option<String>,
    pub(super) max_results: Option<usize>,
}

impl Workspace {
    pub(super) fn search_contents(
        &self,
        args: SearchArgs,
        raw_path: &str,
        absolute_paths: bool,
        cancel: &CancellationToken,
    ) -> Result<String, String> {
        if args.pattern.len() > 4096 || args.glob.as_ref().is_some_and(|glob| glob.len() > 1024) {
            return Err("搜索表达式过长".into());
        }
        let expression =
            Regex::new(&args.pattern).map_err(|error| format!("正则表达式无效：{error}"))?;
        let pattern = args
            .glob
            .as_deref()
            .filter(|glob| !glob.is_empty())
            .map(|glob| {
                let pattern = GlobBuilder::new(glob).literal_separator(true).build()?;
                GlobSet::builder().add(pattern).build()
            })
            .transpose()
            .map_err(|error| format!("文件名通配符无效：{error}"))?;
        let root = self.relative(raw_path)?;
        let mut scan = Search {
            root,
            absolute_base: absolute_paths.then_some(self.root.as_path()),
            expression,
            pattern,
            remaining_entries: MAX_ENTRIES,
            remaining_bytes: MAX_SCAN_BYTES,
            remaining_results: args.max_results.unwrap_or(100).clamp(1, 1000),
            output: String::new(),
            truncated: false,
            cancel,
        };
        match self.open_dir(root) {
            Ok(_) => scan.walk(self)?,
            Err(_) => {
                let file = self.open_read_file(raw_path)?;
                let name = root.file_name().ok_or("无效的搜索路径")?;
                if scan.matches_name(name) {
                    scan.read_file(
                        file,
                        if absolute_paths {
                            root
                        } else {
                            Path::new(name)
                        },
                    )?;
                }
            }
        }
        if scan.output.is_empty() {
            scan.output.push_str("没有命中。\n");
        }
        if scan.truncated {
            scan.output
                .push_str("搜索已达到上限，请缩小目录或文件名范围。\n");
        }
        Ok(scan.output.trim_end().to_owned())
    }
}

struct Search<'a> {
    root: &'a Path,
    absolute_base: Option<&'a Path>,
    expression: Regex,
    pattern: Option<GlobSet>,
    remaining_entries: usize,
    remaining_bytes: usize,
    remaining_results: usize,
    output: String,
    truncated: bool,
    cancel: &'a CancellationToken,
}

impl Search<'_> {
    fn walk(&mut self, workspace: &Workspace) -> Result<(), String> {
        let mut pending = vec![(self.root.to_owned(), true)];
        while let Some((path, directory)) = pending.pop() {
            self.check_cancelled()?;
            if self.remaining_results == 0 || self.remaining_bytes == 0 {
                self.truncated = true;
                break;
            }
            if directory {
                self.queue_children(workspace, &path, &mut pending)?;
            } else if let Some(raw) = path.to_str()
                && let Ok(file) = workspace.open_read_file(raw)
            {
                let display = if self.absolute_base.is_some() {
                    path.as_path()
                } else {
                    path.strip_prefix(self.root).unwrap_or(&path)
                };
                self.read_file(file, display)?;
            }
            if self.output.len() >= MAX_OUTPUT_BYTES {
                self.truncated = true;
                break;
            }
        }
        Ok(())
    }

    fn queue_children(
        &mut self,
        workspace: &Workspace,
        path: &Path,
        pending: &mut Vec<(PathBuf, bool)>,
    ) -> Result<(), String> {
        let Ok(dir) = workspace.open_dir(path) else {
            return Ok(());
        };
        let Ok(entries) = dir.entries() else {
            return Ok(());
        };
        let start = pending.len();
        for child in entries {
            self.check_cancelled()?;
            let Some(remaining) = self.remaining_entries.checked_sub(1) else {
                self.truncated = true;
                break;
            };
            self.remaining_entries = remaining;
            let Ok(child) = child else { continue };
            let name = child.file_name();
            let Ok(kind) = child.file_type() else {
                continue;
            };
            let candidate = path.join(&name);
            if !candidate
                .to_str()
                .is_some_and(|raw| workspace.relative(raw).is_ok())
            {
                continue;
            }
            if kind.is_dir() {
                if !name
                    .to_str()
                    .is_some_and(|name| SKIP_DIRECTORIES.contains(&name))
                {
                    pending.push((candidate, true));
                }
            } else if kind.is_file() && self.matches_name(&name) {
                pending.push((candidate, false));
            }
        }
        pending[start..].sort_by(|a, b| b.0.cmp(&a.0));
        Ok(())
    }

    fn matches_name(&self, name: &std::ffi::OsStr) -> bool {
        self.pattern
            .as_ref()
            .is_none_or(|pattern| pattern.is_match(Path::new(name)))
    }

    fn read_file(&mut self, file: cap_std::fs::File, display: &Path) -> Result<(), String> {
        let absolute = self.absolute_base.map(|base| base.join(display));
        let display = absolute.as_deref().unwrap_or(display);
        let Ok(info) = file.metadata() else {
            return Ok(());
        };
        if info.len() > MAX_FILE_BYTES as u64 {
            return Ok(());
        }
        let limit = MAX_FILE_BYTES.min(self.remaining_bytes);
        let mut content = Vec::new();
        if file
            .take((limit + 1) as u64)
            .read_to_end(&mut content)
            .is_err()
        {
            return Ok(());
        }
        self.remaining_bytes = self.remaining_bytes.saturating_sub(content.len());
        if content.len() > limit {
            self.truncated |= limit < MAX_FILE_BYTES;
            return Ok(());
        }
        if content.contains(&0) {
            return Ok(());
        }
        let Ok(text) = std::str::from_utf8(&content) else {
            return Ok(());
        };
        for (index, line) in text.split('\n').enumerate() {
            self.check_cancelled()?;
            if !self.expression.is_match(line) {
                continue;
            }
            let line = line.trim();
            let end = line.floor_char_boundary(line.len().min(300));
            let suffix = if end < line.len() { "…" } else { "" };
            let record = format!(
                "{}:{}: {}{suffix}",
                display.display(),
                index + 1,
                &line[..end]
            );
            if self.remaining_results == 0
                || self.output.len() + record.len() + 1 > MAX_OUTPUT_BYTES
            {
                self.truncated = true;
                self.remaining_results = 0;
                break;
            }
            let _ = writeln!(self.output, "{record}");
            self.remaining_results -= 1;
        }
        Ok(())
    }

    fn check_cancelled(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            return Err("文件搜索已停止".into());
        }
        Ok(())
    }
}
