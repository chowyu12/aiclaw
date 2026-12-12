use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
};

use tokio::process::Command;

const SEATBELT: &str = "/usr/bin/sandbox-exec";
pub(crate) const SUPPORTED: bool = cfg!(target_os = "macos");

pub(crate) struct Sandbox {
    profile: String,
    parameters: Vec<OsString>,
}

impl Sandbox {
    pub(crate) fn new(
        workspace: Option<&Path>,
        protected: &[PathBuf],
        grants: &[PathBuf],
    ) -> Result<Self, String> {
        if !Path::new(SEATBELT).is_file() {
            return Err("无法启动 macOS 命令沙箱".into());
        }
        let home = std::env::home_dir().and_then(|path| path.canonicalize().ok());
        let temp = std::env::temp_dir();
        let caches = ["GOCACHE", "GOMODCACHE"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from);
        let home_caches = home.iter().flat_map(|home| {
            [
                "go/pkg/mod",
                "Library/Caches",
                ".cache",
                ".npm",
                ".cargo/registry",
                ".gradle/caches",
                ".m2/repository",
                ".config/wecom",
            ]
            .into_iter()
            .map(|path| home.join(path))
        });
        let writable = [PathBuf::from("/private/tmp"), temp]
            .into_iter()
            .chain(caches)
            .chain(home_caches)
            .filter_map(|path| resolve_write_root(&path))
            .chain(
                workspace
                    .into_iter()
                    .chain(grants.iter().map(PathBuf::as_path))
                    .filter_map(|path| {
                        resolve_write_root(path).filter(|resolved| resolved == path)
                    }),
            )
            .collect::<BTreeSet<_>>();
        let credentials = protected
            .iter()
            .filter(|path| path.is_absolute())
            .cloned()
            .collect::<BTreeSet<_>>();
        Ok(Self::profile(writable, credentials, home.as_deref()))
    }

    fn profile(
        writable: BTreeSet<PathBuf>,
        protected: BTreeSet<PathBuf>,
        home: Option<&Path>,
    ) -> Self {
        let mut sandbox = Self {
            profile: "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n  (literal \"/dev/null\" \"/dev/stdout\" \"/dev/stderr\")\n".into(),
            parameters: Vec::new(),
        };
        for path in writable {
            let parameter = sandbox.parameter(&path);
            sandbox
                .profile
                .push_str(&format!("  (subpath {parameter})\n"));
        }
        sandbox.profile.push_str(")\n");

        if !protected.is_empty() {
            sandbox.profile.push_str("(deny file-read* file-write*\n");
            for path in protected {
                let parameter = sandbox.parameter(&path);
                sandbox
                    .profile
                    .push_str(&format!("  (subpath {parameter})\n"));
            }
            sandbox.profile.push_str(")\n");
        }
        if let Some(home) = home {
            let ssh = home.join(".ssh");
            for file in ["known_hosts", "known_hosts2", "config"] {
                let parameter = sandbox.parameter(&ssh.join(file));
                sandbox
                    .profile
                    .push_str(&format!("(allow file-read* (literal {parameter}))\n"));
            }
            let parameter = sandbox.parameter(&ssh);
            // Limit private key reads to the system SSH clients at fixed paths.
            for binary in [
                "/usr/bin/ssh",
                "/usr/bin/ssh-add",
                "/usr/libexec/ssh-keysign",
            ] {
                sandbox.profile.push_str(&format!(
                    "(allow file-read* (require-all (subpath {parameter}) (process-path \"{binary}\")))\n"
                ));
            }
        }
        sandbox
    }

    fn parameter(&mut self, path: &Path) -> String {
        let name = format!("PATH_{}", self.parameters.len());
        let mut argument = OsString::from(format!("-D{name}="));
        argument.push(path.as_os_str());
        self.parameters.push(argument);
        format!("(param \"{name}\")")
    }

    pub(crate) fn command(&self, script: &str) -> Command {
        let mut command = Command::new(SEATBELT);
        command
            .args(&self.parameters)
            .arg("-p")
            .arg(&self.profile)
            .args(["/bin/sh", "-c", script]);
        #[cfg(unix)]
        command.process_group(0);
        command
    }
}

fn resolve_write_root(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    // Resolve existing ancestors as well as the final directory, so tools may create
    // a cache directory on their first run and symlink aliases use the same rules.
    let mut parent = path;
    let resolved = loop {
        match parent.canonicalize() {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent = parent.parent()?;
            }
            Err(_) => return None,
        }
    };
    let path = resolved.join(path.strip_prefix(parent).ok()?);
    (path.parent().is_some()).then_some(path)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::command_tool;

    #[tokio::test]
    async fn seatbelt_enforces_workspace_grants_and_protected_paths() {
        let home = std::env::home_dir().unwrap();
        let fixture = tempfile::tempdir_in(home).unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let project = root.join("test \"quoted\" workspace");
        let outside = root.join("outside");
        let granted = root.join("granted");
        let credentials = project.join("credentials");
        for path in [&credentials, &outside, &granted] {
            std::fs::create_dir_all(path).unwrap();
        }
        let secret = credentials.join("secret");
        std::fs::write(&secret, "fixture secret").unwrap();
        std::os::unix::fs::symlink(&secret, project.join("alias")).unwrap();
        let sandbox = Sandbox::new(Some(&project), &[credentials], &[granted.clone()]).unwrap();
        let script = r#"
            printf allowed > output &&
            printf approved > ../granted/output &&
            cat ../granted/output &&
            ! (printf denied > ../outside/output) &&
            ! cat credentials/secret &&
            ! cat alias &&
            ! (printf invalid > credentials/secret)
        "#;
        let output = command_tool::configure(&mut sandbox.command(script), &project)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"approved");
        assert_eq!(std::fs::read(project.join("output")).unwrap(), b"allowed");
        assert!(!outside.join("output").exists());
        assert_eq!(std::fs::read(secret).unwrap(), b"fixture secret");
    }
}
