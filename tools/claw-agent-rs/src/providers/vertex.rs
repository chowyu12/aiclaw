use std::{path::Path, process::Stdio, time::Duration};

use url::Url;

pub(crate) fn uses_adc(kind: &str) -> bool {
    matches!(kind, "vertex" | "vertex-claude")
}

// A short-lived Google credential must only be sent to the official Vertex endpoint.
pub(crate) fn validate_base(kind: &str, url: &Url) -> Result<(), String> {
    let path: Vec<_> = url
        .path()
        .trim_end_matches('/')
        .trim_start_matches('/')
        .split('/')
        .collect();
    let project_ok = |project: &str| {
        (6..=30).contains(&project.len())
            && project.as_bytes()[0].is_ascii_lowercase()
            && project
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && project
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    let valid_path = match path.as_slice() {
        [
            "v1",
            "projects",
            project,
            "locations",
            "global",
            "endpoints",
            "openapi",
        ] if kind == "vertex" => project_ok(project),
        ["v1", "projects", project, "locations", "global"] if kind == "vertex-claude" => {
            project_ok(project)
        }
        _ => false,
    };
    if url.scheme() != "https"
        || url.host_str() != Some("aiplatform.googleapis.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !valid_path
    {
        return Err("Google Vertex AI 需要有效的 Google Cloud 项目和官方全局端点".into());
    }
    Ok(())
}

pub(crate) async fn access_token() -> Result<String, String> {
    let executable = if cfg!(target_os = "macos") {
        // Finder launches often omit Homebrew's binary directories from PATH.
        ["/opt/homebrew/bin/gcloud", "/usr/local/bin/gcloud"]
            .into_iter()
            .find(|candidate| Path::new(candidate).is_file())
            .unwrap_or("gcloud")
    } else if cfg!(windows) {
        "gcloud.cmd"
    } else {
        "gcloud"
    };
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(executable)
            .args([
                "auth",
                "application-default",
                "print-access-token",
                "--quiet",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "读取 Google Cloud 凭据超时")?
    .map_err(|_| "未找到 Google Cloud CLI，请安装 gcloud 后配置应用默认凭据")?;
    if result.status.success()
        && let Ok(token) = std::str::from_utf8(&result.stdout)
    {
        let token = token.trim();
        if !token.is_empty()
            && token.len() <= 8192
            && token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Ok(token.to_owned());
        }
    }
    Err("无法读取 Google Cloud 应用默认凭据，请运行 gcloud auth application-default login".into())
}
