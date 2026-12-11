use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use super::{Workspace, under};

const MAX_ROWS: usize = 300;
const MAX_OUTPUT: usize = 2 * 1024 * 1024;
const MAX_PATCH: usize = 60_000;
const UNREADABLE: &str = "Git 工作区不可读取。";
const INVALID_PATH: &str = "Git 文件路径无效。";

struct Output {
    bytes: Vec<u8>,
    status: Option<i32>,
    error: Vec<u8>,
    truncated: bool,
}

async fn git(
    directory: &Path,
    args: &[&str],
    overrides: &[String],
    input: &[u8],
    limit: usize,
) -> Result<Output, String> {
    let mut command = Command::new("git");
    command
        .current_dir(directory)
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(overrides)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .get(..4)
            .is_some_and(|key| key.eq_ignore_ascii_case("GIT_"))
        {
            command.env_remove(key);
        }
    }
    // A partial clone must not fetch missing blobs or start a credential helper
    // just because the user opened the review panel.
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "");
    #[cfg(windows)]
    command.creation_flags(0x08000000);

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "未安装 Git 或系统找不到 git 命令。"
        } else {
            UNREADABLE
        }
    })?;
    let mut stdout = child.stdout.take().unwrap().take((limit + 1) as u64);
    let mut stderr = child.stderr.take().unwrap().take(16 * 1024);
    let stdin = child.stdin.take();
    timeout(Duration::from_secs(8), async {
        let (received, diagnostics, _) = tokio::join!(
            async move {
                let mut bytes = Vec::new();
                stdout.read_to_end(&mut bytes).await.map(|_| bytes)
            },
            async move {
                let mut error = Vec::new();
                stderr.read_to_end(&mut error).await.map(|_| error)
            },
            async {
                if let Some(mut stdin) = stdin {
                    let _ = stdin.write_all(input).await;
                }
            }
        );
        let mut bytes = received.map_err(|_| UNREADABLE)?;
        let error = diagnostics.map_err(|_| UNREADABLE)?;
        let truncated = bytes.len() > limit;
        let status = if truncated {
            bytes.truncate(limit);
            let _ = child.kill().await;
            None
        } else {
            child.wait().await.map_err(|_| UNREADABLE)?.code()
        };
        Ok(Output {
            bytes,
            status,
            error,
            truncated,
        })
    })
    .await
    .map_err(|_| "Git 工作区读取超时。")?
}

impl Output {
    fn complete(self) -> Result<Vec<u8>, String> {
        if self.status == Some(0) && !self.truncated {
            Ok(self.bytes)
        } else {
            Err(UNREADABLE.into())
        }
    }
}

struct Filters {
    names: HashSet<String>,
    overrides: Vec<String>,
}

impl Filters {
    async fn load(root: &Path) -> Result<Self, String> {
        let output = git(
            root,
            &[
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\..*\.(clean|process|required)$",
            ],
            &[],
            &[],
            MAX_OUTPUT,
        )
        .await?;
        let mut names = HashSet::new();
        let mut overrides = Vec::new();
        if output.status != Some(1) {
            for key in output
                .complete()?
                .split(|byte| *byte == 0)
                .filter(|key| !key.is_empty())
            {
                let key = std::str::from_utf8(key).map_err(|_| UNREADABLE)?;
                let (driver, _) = key
                    .strip_prefix("filter.")
                    .and_then(|key| key.rsplit_once('.'))
                    .ok_or(UNREADABLE)?;
                if driver.is_empty() || driver.contains(['=', '\r', '\n']) {
                    return Err(UNREADABLE.into());
                }
                if names.insert(driver.to_owned()) {
                    for setting in ["process=", "clean=", "required=false"] {
                        overrides.extend(["-c".into(), format!("filter.{driver}.{setting}")]);
                    }
                }
            }
        }
        Ok(Self { names, overrides })
    }

    async fn active<'a>(
        &self,
        root: &Path,
        paths: impl Iterator<Item = &'a str>,
    ) -> Result<HashSet<String>, String> {
        if self.names.is_empty() {
            return Ok(HashSet::new());
        }
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        if input.is_empty() {
            return Ok(HashSet::new());
        }
        let values = git(
            root,
            &["check-attr", "-z", "--stdin", "filter"],
            &self.overrides,
            &input,
            MAX_OUTPUT,
        )
        .await?
        .complete()?;
        let values = values.split(|byte| *byte == 0).collect::<Vec<_>>();
        Ok(values
            .chunks_exact(3)
            .filter_map(|parts| {
                let driver = std::str::from_utf8(parts[2]).ok()?;
                let path = std::str::from_utf8(parts[0]).ok()?;
                (parts[1] == b"filter" && self.names.contains(driver)).then(|| path.to_owned())
            })
            .collect())
    }
}

fn allowed(workspace: &Workspace, path: &Path) -> bool {
    !workspace.protected.iter().any(|root| under(path, root))
}

fn candidate(workspace: &Workspace, root: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty()
        || name.contains('\0')
        || name.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.eq_ignore_ascii_case(".git")
        })
        || cfg!(windows) && name.contains(['\\', ':'])
        || !Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let path = root.join(name);
    (under(&path, &workspace.root) && allowed(workspace, &path)).then_some(path)
}

fn validate_parent(workspace: &Workspace, path: &Path) -> Result<(), String> {
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|path| under(path, &workspace.root))
    {
        match parent.canonicalize() {
            Ok(canonical)
                if under(&canonical, &workspace.root) && allowed(workspace, &canonical) =>
            {
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => break,
        }
    }
    Err(INVALID_PATH.into())
}

pub(crate) async fn review(workspace: Workspace, request: &Value) -> Result<Value, String> {
    let root = git(
        &workspace.root,
        &["rev-parse", "--show-toplevel"],
        &[],
        &[],
        MAX_OUTPUT,
    )
    .await?;
    if root.status == Some(128)
        && String::from_utf8_lossy(&root.error).contains("not a git repository")
    {
        return Ok(json!({"kind":"no-repo"}));
    }
    let root = String::from_utf8(root.complete()?).map_err(|_| UNREADABLE)?;
    let root = Path::new(
        root.strip_suffix("\r\n")
            .or_else(|| root.strip_suffix('\n'))
            .unwrap_or(&root),
    )
    .canonicalize()
    .map_err(|_| UNREADABLE)?;
    if !under(&workspace.root, &root) || !allowed(&workspace, &root) {
        return Err(UNREADABLE.into());
    }
    let filters = Filters::load(&root).await?;
    match request["kind"].as_str() {
        Some("status") => {
            let body = git(
                &workspace.root,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--no-renames",
                    "--ignore-submodules=dirty",
                    "--",
                    ".",
                ],
                &filters.overrides,
                &[],
                MAX_OUTPUT,
            )
            .await?
            .complete()?;
            let mut entries = body.split(|byte| *byte == 0).filter_map(|row| {
                let name = std::str::from_utf8(row.get(3..)?).ok()?;
                let path = candidate(&workspace, &root, name)?;
                validate_parent(&workspace, &path).ok()?;
                Some((row[0] as char, row[1] as char, name))
            });
            let shown: Vec<_> = entries.by_ref().take(MAX_ROWS).collect();
            let truncated = entries.next().is_some();
            let filtered = filters
                .active(
                    &root,
                    shown
                        .iter()
                        .filter(|(_, worktree, _)| !matches!(worktree, ' ' | '?'))
                        .map(|(_, _, name)| *name),
                )
                .await?;
            let entries: Vec<_> = shown.into_iter().map(|(index, worktree, path)| {
                let conflict = matches!((index, worktree), ('D','D') | ('A','U') | ('U','D') | ('U','A') | ('D','U') | ('A','A') | ('U','U'));
                json!({"index":index,"worktree":worktree,"path":path,"conflict":conflict,"worktreeUnverified":filtered.contains(path)})
            }).collect();
            Ok(json!({"kind":"status","entries":entries,"truncated":truncated}))
        }
        Some("diff") => {
            let name = request["path"].as_str().ok_or(INVALID_PATH)?;
            let path = candidate(&workspace, &root, name).ok_or(INVALID_PATH)?;
            validate_parent(&workspace, &path)?;
            let mut args = vec!["diff"];
            match request["group"].as_str() {
                Some("staged") => args.push("--cached"),
                Some("unstaged") => {}
                Some("conflict") => args.push("--cc"),
                _ => return Err(INVALID_PATH.into()),
            }
            if request["group"] != "staged"
                && filters
                    .active(&root, std::iter::once(name))
                    .await?
                    .contains(name)
            {
                return Ok(json!({"kind":"unverifiable"}));
            }
            args.extend([
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=dirty",
                "--",
                name,
            ]);
            let mut output = git(&root, &args, &filters.overrides, &[], MAX_PATCH).await?;
            if !output.truncated && output.status != Some(0) {
                return Err(UNREADABLE.into());
            }
            if output.truncated
                && let Err(error) = std::str::from_utf8(&output.bytes)
                && error.error_len().is_none()
            {
                output.bytes.truncate(error.valid_up_to());
            }
            Ok(
                json!({"kind":"diff","patch":String::from_utf8_lossy(&output.bytes),"truncated":output.truncated}),
            )
        }
        _ => Err(UNREADABLE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn workspace_git_review_bounds_diffs_and_disables_filters() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("repo");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let run = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "core.autocrlf", "false"]);
        fs::write(root.join(".gitattributes"), "filtered.txt filter=fixture\n").unwrap();
        fs::write(nested.join("filtered.txt"), "base\n").unwrap();
        fs::write(nested.join("large.txt"), "base\n").unwrap();
        fs::write(root.join("outside.txt"), "base\n").unwrap();
        run(&["add", "."]);
        fs::write(nested.join("filtered.txt"), "modified fixture\n").unwrap();
        fs::write(nested.join("large.txt"), "界".repeat(120_000) + "\n").unwrap();
        fs::write(root.join("outside.txt"), "outside the workspace\n").unwrap();
        run(&[
            "config",
            "filter.fixture.clean",
            "echo triggered > filter-ran; cat",
        ]);
        run(&["config", "filter.fixture.required", "true"]);
        let index = fs::read(root.join(".git/index")).unwrap();
        let workspace = || {
            Workspace::open(nested.to_str().unwrap(), &fixture.path().join("app"), None).unwrap()
        };
        let status = review(workspace(), &json!({"kind":"status"}))
            .await
            .unwrap();
        let entries = status["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .any(|entry| entry["path"] == "nested/filtered.txt"
                    && entry["worktreeUnverified"] == true)
        );
        let diff = |group, path| json!({"kind":"diff","group":group,"path":path});
        let staged = review(workspace(), &diff("staged", "nested/filtered.txt"))
            .await
            .unwrap();
        assert!(staged["patch"].as_str().unwrap().contains("+base"));
        assert_eq!(
            review(workspace(), &diff("unstaged", "nested/filtered.txt"))
                .await
                .unwrap(),
            json!({"kind":"unverifiable"})
        );
        let patch = review(workspace(), &diff("unstaged", "nested/large.txt"))
            .await
            .unwrap();
        assert_eq!(patch["truncated"], true);
        let text = patch["patch"].as_str().unwrap();
        assert!(
            text.contains("-base\n+界") && text.len() <= MAX_PATCH && !text.contains('\u{fffd}')
        );
        for path in ["outside.txt", "nested/../outside.txt", ".git/config"] {
            assert!(review(workspace(), &diff("unstaged", path)).await.is_err());
        }
        assert!(!root.join("filter-ran").exists());
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    }
}
