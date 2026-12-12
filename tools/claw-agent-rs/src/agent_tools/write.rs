use std::{
    ffi::OsStr,
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
};

use cap_std::fs::Permissions;
#[cfg(unix)]
use cap_std::fs::{OpenOptionsExt, PermissionsExt};

use super::{
    Dir, DirExt, FollowSymlinks, OpenOptions, OpenOptionsFollowExt, OpenOptionsSyncExt, Workspace,
};
use crate::attachments;
use serde::Deserialize;

const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
const CHANGED: &str = "文件已有其他改动，请重新读取后再操作";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_text: String,
    new_text: String,
}

pub(crate) struct WritePlan {
    pub path: String,
    pub cwd: String,
    pub before: Option<Vec<u8>>,
    pub content: Vec<u8>,
    pub mode: u32,
    pub binary: bool,
}

impl Workspace {
    pub(crate) fn plan_write(&self, name: &str, args: &str) -> Result<WritePlan, String> {
        match name {
            "edit_file" => self.prepare_edit(args),
            "write_file" => self.prepare_write(args),
            "write_docx" | "edit_docx" | "write_xlsx" | "write_pptx" => {
                self.prepare_office_write(name, args)
            }
            _ => Err("未知的文件写入工具".into()),
        }
    }

    pub(super) fn prepare_write(&self, args: &str) -> Result<WritePlan, String> {
        let args: WriteArgs = serde_json::from_str(args).map_err(|_| "无效的文件写入参数")?;
        validate_text(&args.content)?;
        let mut plan = self.plan(&args.path, false)?;
        plan.content = args.content.into_bytes();
        Ok(plan)
    }

    pub(super) fn prepare_edit(&self, args: &str) -> Result<WritePlan, String> {
        let args: EditArgs = serde_json::from_str(args).map_err(|_| "无效的文件编辑参数")?;
        if args.old_text.is_empty() {
            return Err("old_text 不能为空".into());
        }
        let mut plan = self.plan(&args.path, false)?;
        let before = plan.before.as_deref().ok_or("要修改的文件不存在")?;
        let before = std::str::from_utf8(before).map_err(|_| "原文件不是 UTF-8 文本")?;
        let mut matches = before.match_indices(&args.old_text);
        let (start, _) = matches.next().ok_or("文件中找不到 old_text")?;
        if matches.next().is_some() {
            return Err("old_text 在文件中出现多次，请补充上下文".into());
        }
        let mut content = before.to_owned();
        content.replace_range(start..start + args.old_text.len(), &args.new_text);
        validate_text(&content)?;
        plan.content = content.into_bytes();
        Ok(plan)
    }

    pub(super) fn prepare_office_write(&self, tool: &str, args: &str) -> Result<WritePlan, String> {
        let request = attachments::OfficeWrite::parse(tool, args)?;
        let mut plan = self.plan(request.path(), true)?;
        plan.content = request.render(plan.before.as_deref())?;
        if plan.content.len() > MAX_SNAPSHOT_BYTES {
            return Err("生成的 Office 文件超过 4 MiB 的撤销快照上限".into());
        }
        Ok(plan)
    }

    fn plan(&self, path: &str, binary: bool) -> Result<WritePlan, String> {
        let relative = self.relative(path)?;
        path_parts(relative)?;
        let absolute = self.root.join(relative.components().collect::<PathBuf>());
        let path = absolute.to_str().ok_or("文件路径不是 UTF-8")?.to_owned();
        let existing = if binary {
            self.snapshot_bytes(&path)?
        } else {
            self.snapshot(&path)?
                .map(|(text, mode)| (text.into_bytes(), mode))
        };
        let (before, mode) = existing.map_or((None, 0o644), |(bytes, mode)| (Some(bytes), mode));
        Ok(WritePlan {
            path,
            cwd: self.root.to_string_lossy().into(),
            before,
            content: Vec::new(),
            mode,
            binary,
        })
    }

    pub(crate) fn snapshot(&self, path: &str) -> Result<Option<(String, u32)>, String> {
        self.snapshot_bytes(path)?
            .map(|(bytes, mode)| {
                let text = String::from_utf8(bytes).map_err(|_| "原文件不是 UTF-8 文本")?;
                validate_text(&text)?;
                Ok((text, mode))
            })
            .transpose()
    }

    pub(crate) fn snapshot_bytes(&self, path: &str) -> Result<Option<(Vec<u8>, u32)>, String> {
        let (parent, name) = path_parts(self.relative(path)?)?;
        let Some(directory) = self.write_parent(parent, false, || false)? else {
            return Ok(None);
        };
        snapshot_at(&directory, name)
    }

    pub(crate) fn replace(
        &self,
        path: &str,
        expected: Option<&str>,
        text: Option<&str>,
        mode: u32,
        stopped: impl Fn() -> bool,
    ) -> Result<(), String> {
        if let Some(text) = text {
            validate_text(text)?;
        }
        self.replace_bytes(
            path,
            expected.map(str::as_bytes),
            text.map(str::as_bytes),
            mode,
            stopped,
        )
    }

    pub(crate) fn replace_bytes(
        &self,
        path: &str,
        expected: Option<&[u8]>,
        bytes: Option<&[u8]>,
        mode: u32,
        stopped: impl Fn() -> bool,
    ) -> Result<(), String> {
        if stopped() {
            return Err("已中断".into());
        }
        let (parent, name) = path_parts(self.relative(path)?)?;
        let create = expected.is_none() && bytes.is_some();
        let directory = self
            .write_parent(parent, create, &stopped)?
            .ok_or(CHANGED)?;
        let current = snapshot_at(&directory, name)?;
        if current.as_ref().map(|(bytes, _)| bytes.as_slice()) != expected {
            return Err(CHANGED.into());
        }
        if current.as_ref().is_some_and(|(_, mode)| mode & 0o222 == 0) {
            return Err("原文件为只读".into());
        }
        if let Some(bytes) = bytes {
            if bytes.len() > MAX_SNAPSHOT_BYTES {
                return Err("文件超过 4 MiB 的撤销快照上限".into());
            }
            let temporary = format!(".aiclaw-write-{}.tmp", uuid::Uuid::new_v4().simple());
            let mut options = OpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            #[cfg(unix)]
            options.mode(if current.is_some() {
                0o600
            } else {
                mode & 0o777
            });
            let mut stage = directory
                .open_with(&temporary, &options)
                .map_err(|_| "无法创建写入暂存文件")?;
            let result = (|| {
                stage.write_all(bytes).map_err(|_| "无法写入暂存文件")?;
                set_mode(&stage, mode, current.is_some())?;
                stage.sync_all().map_err(|_| "无法同步暂存文件")?;
                drop(stage);
                if stopped() {
                    return Err("已中断".into());
                }
                if snapshot_at(&directory, name)? != current {
                    return Err(CHANGED.into());
                }
                if current.is_some() {
                    directory
                        .rename(&temporary, &directory, name)
                        .map_err(|_| "无法替换文件")?;
                } else {
                    directory
                        .hard_link(&temporary, &directory, name)
                        .map_err(|_| "无法新建文件，目标可能已存在")?;
                }
                Ok(())
            })();
            let _ = directory.remove_file(&temporary);
            result
        } else {
            if stopped() {
                return Err("已中断".into());
            }
            directory
                .remove_file(name)
                .map_err(|_| "无法撤销新建文件".into())
        }
    }

    pub(crate) fn check_generated_dir(&self) -> Result<(), String> {
        let parent = self.relative("generated")?;
        self.write_parent(parent, false, || false).map(|_| ())
    }

    pub(crate) fn save_generated_media(
        &self,
        kind: &str,
        extension: &str,
        bytes: &[u8],
        stopped: impl Fn() -> bool,
    ) -> Result<String, String> {
        let name = format!(
            "{kind}-{}-{}.{extension}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            uuid::Uuid::new_v4().simple()
        );
        self.save_binary_output(&format!("generated/{name}"), bytes, stopped)
    }

    pub(crate) fn save_binary_output(
        &self,
        path: &str,
        bytes: &[u8],
        stopped: impl Fn() -> bool,
    ) -> Result<String, String> {
        if stopped() {
            return Err("已中断".into());
        }
        let relative = self.relative(path)?;
        let (parent, name) = path_parts(relative)?;
        let directory = self
            .write_parent(parent, true, &stopped)?
            .ok_or("无法打开生成目录")?;
        let temporary = format!(".aiclaw-output-{}.tmp", uuid::Uuid::new_v4().simple());
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        options.mode(0o644);
        let mut file = directory
            .open_with(&temporary, &options)
            .map_err(|_| "无法创建媒体暂存文件")?;
        let result = (|| {
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| "无法保存生成的媒体文件")?;
            drop(file);
            if stopped() {
                return Err("已中断".into());
            }
            directory
                .hard_link(&temporary, &directory, name)
                .map_err(|_| "无法写入生成的媒体文件")?;
            Ok::<(), String>(())
        })();
        let _ = directory.remove_file(&temporary);
        result.map(|()| relative.to_string_lossy().into_owned())
    }

    fn write_parent(
        &self,
        path: &Path,
        create: bool,
        stopped: impl Fn() -> bool,
    ) -> Result<Option<Dir>, String> {
        let mut dir = self.directory.try_clone().map_err(|_| "无法打开工作区")?;
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            dir = match dir.open_dir_nofollow(name) {
                Ok(child) => child,
                Err(error) if error.kind() == ErrorKind::NotFound && create => {
                    if stopped() {
                        return Err("已中断".into());
                    }
                    match dir.create_dir(name) {
                        Ok(()) => {}
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                        Err(_) => return Err("无法创建父目录".into()),
                    }
                    dir.open_dir_nofollow(name)
                        .map_err(|_| "无法打开写入父目录")?
                }
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err("无法打开写入父目录，符号链接不可访问".into()),
            };
        }
        Ok(Some(dir))
    }
}

fn path_parts(path: &Path) -> Result<(&Path, &OsStr), String> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| "请指定工作区内的文件路径".into())
}

fn snapshot_at(dir: &Dir, name: &OsStr) -> Result<Option<(Vec<u8>, u32)>, String> {
    match dir.symlink_metadata(name) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err("只支持普通文件，符号链接不可访问".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("无法读取原文件信息".into()),
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No).nonblock(true);
    let file = dir
        .open_with(name, &options)
        .map_err(|_| "无法读取原文件")?;
    let metadata = file.metadata().map_err(|_| "无法读取原文件信息")?;
    if !metadata.is_file() || metadata.len() > MAX_SNAPSHOT_BYTES as u64 {
        return Err("原文件不是可保存快照的普通文件，或文件超过 4 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_SNAPSHOT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取原文件")?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err("原文件超过 4 MiB 的撤销快照上限".into());
    }
    Ok(Some((bytes, mode_of(metadata.permissions()))))
}

fn validate_text(text: &str) -> Result<(), String> {
    if text.len() > MAX_SNAPSHOT_BYTES || text.contains('\0') {
        return Err("可写入的文本不能含空字节或超过 4 MiB".into());
    }
    Ok(())
}

#[cfg(unix)]
fn mode_of(permissions: Permissions) -> u32 {
    permissions.mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(permissions: Permissions) -> u32 {
    if permissions.readonly() { 0o444 } else { 0o644 }
}

#[cfg(unix)]
fn set_mode(file: &cap_std::fs::File, mode: u32, existed: bool) -> Result<(), String> {
    if existed {
        file.set_permissions(Permissions::from_mode(mode & 0o777))
            .map_err(|_| "无法保留原文件权限")?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_: &cap_std::fs::File, mode: u32, existed: bool) -> Result<(), String> {
    if existed && mode & 0o200 == 0 {
        return Err("原文件为只读".into());
    }
    Ok(())
}
