//! Host support is an upper bound. Session policy, configured providers,
//! workspace access, plugin state and per-action approval still apply.
use super::Runtime;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeCapabilities {
    pub filesystem: bool,
    pub shell: bool,
    pub browser: bool,
    pub desktop_control: bool,
    pub mcp: bool,
    pub skills: bool,
    pub schedules: bool,
    pub channels: bool,
    pub code_mode: bool,
    pub multimodal: bool,
}

impl Default for RuntimeCapabilities {
    fn default() -> Self {
        // The shared kernel supports workspace files, configured skill
        // directories, embedded Code Mode and model media without host hooks.
        Self {
            filesystem: true,
            shell: false,
            browser: false,
            desktop_control: false,
            mcp: false,
            skills: true,
            schedules: false,
            channels: false,
            code_mode: true,
            multimodal: true,
        }
    }
}

impl Runtime {
    pub fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            shell: self.desktop_configuration
                && !cfg!(any(target_os = "android", target_os = "ios")),
            browser: self.browser.is_some(),
            desktop_control: self.computer.is_some(),
            mcp: self.mcp.is_some(),
            schedules: self.schedules.is_some(),
            channels: self.channels.is_some(),
            ..Default::default()
        }
        .for_session(self.external_text)
    }
}

impl RuntimeCapabilities {
    pub(crate) fn for_session(self, external: bool) -> Self {
        if !external {
            return self;
        }
        Self {
            filesystem: false,
            shell: false,
            browser: false,
            desktop_control: false,
            mcp: false,
            skills: false,
            schedules: false,
            channels: self.channels,
            code_mode: false,
            multimodal: false,
        }
    }

    pub(crate) fn allows(&self, name: &str) -> bool {
        match name {
            "list_dir" | "read_file" | "search_files" | "read_office" | "write_file"
            | "edit_file" | "write_docx" | "edit_docx" | "write_xlsx" | "write_pptx" => {
                self.filesystem
            }
            "run_command" => self.shell,
            "exec" | "wait" => self.code_mode,
            "load_skill" | "read_skill_file" => self.skills,
            "view_image" | "generate_image" | "speak" | "transcribe_audio" => self.multimodal,
            _ if crate::collaboration::matches(name) => self.shell,
            _ if name.starts_with("browser_") => self.browser,
            _ if name.starts_with("computer_") => self.desktop_control,
            _ if name.starts_with("schedule_") => self.schedules,
            _ if name.starts_with("mcp__") => self.mcp,
            _ if name.starts_with("skill__") => self.skills,
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_matrix_and_channel_restrictions() {
        let home = tempfile::tempdir().unwrap();
        let runtime = || Runtime::new(home.path().to_owned(), Some(home.path().join("app.db")));
        let desktop = runtime()
            .with_desktop_configuration()
            .with_schedules(home.path().join("jobs"))
            .capabilities();
        let mobile = runtime().with_mobile_services().capabilities();
        let cli = runtime()
            .with_cli_mcp_config(home.path().join("config"))
            .capabilities();
        assert!(desktop.schedules);
        assert_eq!(
            desktop.shell,
            !cfg!(any(target_os = "android", target_os = "ios"))
        );
        for host in [mobile, cli] {
            assert!(host.mcp && host.allows("mcp__server__read"));
            assert!(!host.allows("run_command") && !host.allows("spawn_agent"));
            assert!(!host.allows("computer_act") && !host.allows("browser_snapshot"));
        }
        for host in [mobile, cli, desktop] {
            assert!(host.allows("read_file") && host.allows("exec"));
            let channel = host.for_session(true);
            for name in [
                "read_file",
                "exec",
                "run_command",
                "generate_image",
                "schedule_list",
                "mcp__server__read",
            ] {
                assert!(!channel.allows(name));
            }
        }
    }
}
