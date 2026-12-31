use super::*;

pub(crate) fn context_tools(
    data_home: &Path,
    app_db: Option<&Path>,
    services: &Services<'_>,
    config: &Value,
    workdir: &str,
    session: &str,
) -> Vec<Value> {
    let policy = Policy::parse(config["approvalPolicy"].as_str().unwrap_or_default())
        .unwrap_or(Policy::OnWrite);
    let tools = session_tools(
        data_home,
        app_db,
        services,
        config,
        workdir,
        session,
        device_zone(None, None),
    );
    let external = services.external_text || session.starts_with("c_");
    if external {
        return external_definitions(&tools, services.external_text);
    }
    let code_enabled = services.capabilities.code_mode
        && services
            .desktop_chat_preferences
            .map_or(config["codeMode"] == true, |preferences| {
                preferences.code_mode
            });
    if code_enabled {
        let mut visible = code_mode::Catalog::definitions();
        visible.push(context::archive_definition());
        return visible;
    }
    tool_definitions(
        None,
        services.capabilities,
        &tools,
        services.user_input && policy != Policy::Never,
        services.schedules.is_some(),
        !services.external_text
            && !session.starts_with("c_")
            && configuration_available(services, config, policy),
        policy,
        vision::use_direct_images(config, &config["modelSeesImages"]),
        "",
    )
}

pub(super) fn configuration_available(
    services: &Services<'_>,
    config: &Value,
    policy: Policy,
) -> bool {
    services.desktop_configuration
        && services.schedules.is_some()
        && config["enableAppConfig"] != false
        && policy != Policy::Never
}

pub(super) fn session_tools(
    data_home: &Path,
    app_db: Option<&Path>,
    services: &Services<'_>,
    config: &Value,
    workdir: &str,
    session: &str,
    zone: jiff::tz::TimeZone,
) -> Tools {
    let mut tools = Tools::new(
        zone,
        workdir,
        data_home,
        app_db,
        services
            .attachments
            .map(|store| (store.clone(), session.into())),
        match services.skills {
            Some(store) => store.catalog(workdir, &config["skillDirs"]),
            None => skills::Catalog::configured(&config["skillDirs"]),
        },
        services.desktop_roles.as_ref().unwrap_or(&config["roles"]),
    )
    .with_mailbox(
        services
            .desktop_mail
            .and_then(mail::Desktop::mailbox)
            .or_else(|| {
                services
                    .mail
                    .filter(|_| config["enableEmail"] == true)
                    .and_then(mail::Settings::mailbox)
            }),
    )
    .with_host_attachments(services.mobile_workspace_media && config["enableAttachments"] == true)
    .with_protected_paths(services.protected_paths);
    if services.run_options.web_search == Some(false) {
        tools.disable_search();
    }
    if services.capabilities.shell && !services.external_text && !session.starts_with("c_") {
        tools = tools.with_external_files(data_home, app_db, services.protected_paths);
    }
    if !services.external_text && !session.starts_with("c_") {
        tools.browser = services.browser.filter(|host| host.enabled()).cloned();
        tools.computer = services.computer.filter(|host| host.enabled()).cloned();
    }
    tools
}

#[derive(Clone)]
pub(super) struct BaseTools {
    definitions: Vec<Value>,
    host_index: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn tool_definitions(
    cached: Option<&std::sync::OnceLock<BaseTools>>,
    capabilities: RuntimeCapabilities,
    tools: &Tools,
    user_input: bool,
    schedules: bool,
    desktop_configuration: bool,
    policy: Policy,
    direct_images: bool,
    request: &str,
) -> Vec<Value> {
    // MCP refreshes can change live host capabilities. Reuse only the
    // turn-local definitions whose inputs are fixed at admission.
    let build = || {
        let mut definitions = tools.definitions(user_input);
        let host_index = definitions.len();
        definitions.push(tool_output::definition());
        definitions.push(context::archive_definition());
        if policy != Policy::Never {
            definitions.extend(tools.skill_tools.definitions());
            if tools.supports_commands() {
                definitions.push(command_tool::definition());
                definitions.extend(collaboration::definitions());
            }
        }
        if tools.mailbox.is_some() {
            definitions.extend(mail::definitions(
                tools.workspace().is_ok(),
                policy != Policy::Never,
            ));
        }
        definitions.extend(goal::definitions(policy != Policy::Never));
        if schedules {
            definitions.extend(schedule::definitions(policy != Policy::Never));
        }
        if desktop_configuration {
            definitions.extend(app_config::definitions(tools.app_db_path().is_some()));
        }
        BaseTools {
            definitions,
            host_index,
        }
    };
    let BaseTools {
        mut definitions,
        host_index,
    } = match cached {
        Some(base) => base.get_or_init(build).clone(),
        None => build(),
    };
    let mut dynamic = Vec::new();
    if let Some(host) = tools.browser.as_ref().filter(|host| host.enabled()) {
        dynamic.extend(browser::definitions(
            policy != Policy::Never,
            host.supports_capture(),
            host.extension_selected(),
        ));
    }
    if policy != Policy::Never
        && let Some(host) = tools.computer.as_ref().filter(|host| host.enabled())
    {
        dynamic.extend(desktop_task::route(host.tools(), request, direct_images));
    }
    definitions.splice(host_index..host_index, dynamic);
    definitions.retain(|tool| {
        tool["name"]
            .as_str()
            .is_some_and(|name| capabilities.allows(name))
    });
    definitions
}

pub(super) fn external_definitions(tools: &Tools, enabled: bool) -> Vec<Value> {
    if !enabled {
        return Vec::new();
    }
    tools
        .definitions(false)
        .into_iter()
        .filter(|tool| {
            matches!(
                tool["name"].as_str(),
                Some("web_search" | "read_attachment")
            )
        })
        .collect()
}
