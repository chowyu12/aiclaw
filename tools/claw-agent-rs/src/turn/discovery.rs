//! Per-turn projection of the already permission-filtered native tool catalog.
//! Search only changes what schemas the next sample sees. It never invokes a tool.
use crate::code_mode::Catalog;
use serde_json::{Value, json};
use std::collections::HashSet;

pub(super) struct Discovery {
    catalog: Catalog,
    loaded: HashSet<String>,
}

pub(super) fn office(name: &str) -> bool {
    matches!(
        name,
        "read_office" | "write_docx" | "edit_docx" | "write_xlsx" | "write_pptx"
    )
}

// Compute hints once per inventory, not once per tool. Keep identifiers
// intact so password, user-agent and message_id never match word/agent/mail.
fn prefetch<'a>(
    text: &'a str,
    goal: bool,
    previous_office: bool,
    referenced: bool,
    small_mcp: bool,
) -> impl Fn(&str) -> bool + 'a {
    let terms = text
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .filter(|word| !word.is_empty());
    let mut words = HashSet::new();
    let mut previous = "";
    let mut setup = false;
    for term in terms {
        setup |= previous == "set" && term == "up";
        previous = term;
        words.insert(term);
    }
    let has = |terms: &str| {
        terms.split_ascii_whitespace().any(|term| {
            if term.is_ascii() {
                words.contains(term)
            } else {
                text.contains(term)
            }
        })
    };
    let docs = previous_office
        || has("docx xlsx pptx ppt word excel powerpoint office 文档 表格 幻灯片 演示文稿");
    let agents = has(
        "agent agents sub-agent sub-agents subagent subagents delegate 子任务 委派 协作 并行 智能体",
    );
    let goals = goal || has("goal 目标");
    let threads = has("thread conversation 会话 对话");
    let memory = has("remember 记住 记忆");
    let config = has("config settings mcp 设置 配置") || setup;
    let schedules = has("schedule 定时 计划任务 提醒");
    let mail = has("mail email 邮件 邮箱") || (words.contains("send") && words.contains("message"));
    let browser = has("browser page http https 浏览器 网页");
    let computer =
        has("computer window desktop screenshot click 窗口 桌面 画面 电脑 截图 点击 单击 打开设置");
    move |name| {
        if words.contains(name) {
            return true;
        }
        match name {
            n if office(n) => docs,
            "spawn_agent" | "list_agent_models" | "list_agents" | "wait_agent" | "send_message"
            | "followup_task" | "interrupt_agent" => agents,
            "create_goal" | "update_goal" | "get_goal" => goals,
            "list_threads" | "read_thread" => threads || (referenced && name == "read_thread"),
            "remember" => memory,
            "app_configure" | "app_config_list" => config,
            n if n.starts_with("schedule_") => schedules,
            n if n.starts_with("email_") => mail,
            n if n.starts_with("browser_") => browser,
            n if n.starts_with("computer_") => computer,
            n if n.starts_with("mcp__") => small_mcp,
            n if n.starts_with("skill__") => n
                .trim_start_matches("skill__")
                .rsplit_once('_')
                .is_some_and(|(skill, _)| {
                    !skill.is_empty() && text.contains(&skill.to_lowercase())
                }),
            _ => true,
        }
    }
}

impl Discovery {
    pub(super) fn new(
        definitions: Vec<Value>,
        text: &str,
        goal: bool,
        previous_office: bool,
        referenced: bool,
        previous: Option<&Self>,
    ) -> Self {
        let request = text.to_lowercase();
        // For a small MCP catalog an extra discovery round can cost more than the schemas.
        let mut mcp = definitions
            .iter()
            .filter(|d| d["name"].as_str().is_some_and(|n| n.starts_with("mcp__")));
        let small_mcp = mcp.clone().take(4).count() < 4
            && mcp
                .try_fold(4096usize, |left, d| left.checked_sub(d.to_string().len()))
                .is_some();
        let eager = prefetch(&request, goal, previous_office, referenced, small_mcp);
        let loaded = definitions
            .iter()
            .filter_map(|d| d["name"].as_str())
            .filter(|n| eager(n) || previous.is_some_and(|old| old.loaded.contains(*n)))
            .map(str::to_owned)
            .collect();
        let catalog = Catalog::new(definitions, |_| false);
        Self { catalog, loaded }
    }

    pub(super) fn visible(&self) -> Vec<Value> {
        let mut tools: Vec<_> = self
            .catalog
            .entries()
            .filter(|d| d["name"].as_str().is_some_and(|n| self.loaded.contains(n)))
            .cloned()
            .collect();
        tools.push(json!({"name":"tool_search","description":"Load more tools by English keywords (Office, email, browser, computer, agent, goal, schedule, memory, threads, config, MCP, skills). Call matches next round. Repeat for more.",
            "parameters":{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":8}},"required":["query"],"additionalProperties":false}}));
        tools.push(json!({"name":"tool_describe","description":"Load one tool by exact name. Its schema appears in the next tool list.",
            "parameters":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"],"additionalProperties":false}}));
        tools
    }

    pub(super) fn for_mcp_call(&self, hits: &[String]) -> Vec<Value> {
        self.visible()
            .into_iter()
            .filter(|tool| {
                let name = tool["name"].as_str().unwrap_or_default();
                hits.iter().any(|hit| hit == name)
                    || matches!(
                        name,
                        "tool_search" | "tool_describe" | "ask_user" | "read_tool_output"
                    )
            })
            .collect()
    }

    pub(super) fn has_match(&self, query: &str) -> bool {
        self.catalog.has_match(query)
    }

    pub(super) fn lookup(&self, name: &str, input: &Value) -> Result<Vec<String>, String> {
        self.catalog.lookup(name, input, &self.loaded)
    }

    pub(super) fn activate(&mut self, names: Vec<String>) -> bool {
        let before = self.loaded.len();
        self.loaded.extend(names);
        self.loaded.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definitions(names: &[&str]) -> Vec<Value> {
        names.iter().map(|name| json!({"name":name,"description":"fixture","parameters":{"type":"object","properties":{}}})).collect()
    }

    fn has(index: &Discovery, name: &str) -> bool {
        index.visible().iter().any(|tool| tool["name"] == name)
    }

    #[test]
    fn both_projections_share_aliases_and_query_limits() {
        let index = Discovery::new(
            definitions(&["write_docx", "email_list"]),
            "",
            false,
            false,
            false,
            None,
        );
        for (query, expected) in [("文档", "write_docx"), ("邮箱", "email_list")] {
            let input = json!({"query":query});
            assert!(index.has_match(query));
            assert_eq!(index.lookup("tool_search", &input).unwrap(), [expected]);
            let output = index
                .catalog
                .discover("tool_search", &input)
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&output).unwrap()["tools"][0]["rawName"],
                expected
            );
        }
        for query in [" ".to_string(), "a".repeat(513)] {
            let input = json!({"query":query});
            assert!(index.lookup("tool_search", &input).is_err());
            assert!(
                index
                    .catalog
                    .discover("tool_search", &input)
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn native_lookup_is_scoped_idempotent_and_uses_raw_names() {
        let tools = definitions(&["read_file", "email_list", "email_read", "skill__Report_42"]);
        let mut d = Discovery::new(tools.clone(), "", false, false, false, None);
        assert!(has(&d, "read_file") && !has(&d, "email_list"));
        assert!(d.lookup("tool_search", &json!({"query":" "})).is_err());
        assert!(
            d.lookup("tool_search", &json!({"query":"x".repeat(513)}))
                .is_err()
        );
        for missing in [
            "email_send",
            "skill__report_42",
            "run_command",
            "tool_search",
        ] {
            assert!(
                d.lookup("tool_describe", &json!({"name":missing}))
                    .unwrap()
                    .is_empty()
            );
        }
        let first = d
            .lookup("tool_search", &json!({"query":"邮件","limit":1}))
            .unwrap();
        assert_eq!(first, ["email_list"]);
        assert!(d.activate(first.clone()));
        assert!(!d.activate(first));
        assert_eq!(
            d.lookup("tool_search", &json!({"query":"email"})).unwrap(),
            ["email_read"]
        );
        assert_eq!(
            d.lookup("tool_describe", &json!({"name":"skill__Report_42"}))
                .unwrap(),
            ["skill__Report_42"]
        );
        assert_eq!(
            d.visible()
                .iter()
                .filter(|tool| tool["name"] == "email_list")
                .count(),
            1
        );
        assert!(!has(
            &Discovery::new(tools, "", false, false, false, None),
            "email_list"
        ));
    }

    #[test]
    fn mcp_refresh_replaces_schemas_and_cannot_restore_removed_tools() {
        let mut tools = definitions(&["mcp__a", "mcp__b", "mcp__c", "mcp__d"]);
        let mut d = Discovery::new(tools.clone(), "", false, false, false, None);
        assert!(!has(&d, "mcp__a"));
        let hits = d
            .lookup("tool_search", &json!({"query":"mcp","limit":2}))
            .unwrap();
        assert_eq!(hits, ["mcp__a", "mcp__b"]);
        d.activate(hits);
        tools[0]["name"] = json!("mcp__new");
        tools[1]["description"] = json!("updated");
        let refreshed = Discovery::new(tools, "", false, false, false, Some(&d));
        assert!(!has(&refreshed, "mcp__a") && !has(&refreshed, "mcp__new"));
        assert!(
            refreshed
                .visible()
                .iter()
                .any(|d| d["name"] == "mcp__b" && d["description"] == "updated")
        );
        assert!(
            refreshed
                .lookup("tool_describe", &json!({"name":"mcp__a"}))
                .unwrap()
                .is_empty()
        );
        let mut small = definitions(&["mcp__a"]);
        assert!(has(
            &Discovery::new(small.clone(), "", false, false, false, None),
            "mcp__a"
        ));
        small[0]["description"] = json!("x".repeat(4097));
        assert!(!has(
            &Discovery::new(small, "", false, false, false, None),
            "mcp__a"
        ));
    }

    #[test]
    fn remote_sample_keeps_discovery_and_does_not_mutate_normal_tools() {
        let tools = definitions(&[
            "read_file",
            "ask_user",
            "read_tool_output",
            "mcp__a",
            "mcp__b",
        ]);
        let d = Discovery::new(tools, "", false, false, false, None);
        let names: Vec<_> = d
            .for_mcp_call(&["mcp__a".into()])
            .into_iter()
            .map(|t| t["name"].clone())
            .collect();
        assert_eq!(
            names,
            [
                "ask_user",
                "read_tool_output",
                "mcp__a",
                "tool_search",
                "tool_describe"
            ]
        );
        assert!(has(&d, "read_file") && has(&d, "mcp__b"));
    }

    #[test]
    fn compound_identifiers_and_explicit_names_do_not_expand_unrelated_groups() {
        let tools = definitions(&[
            "spawn_agent",
            "list_agents",
            "write_docx",
            "email_list",
            "email_read",
            "app_configure",
        ]);
        let d = Discovery::new(
            tools.clone(),
            "password user-agent message_id email_read asset update",
            false,
            false,
            false,
            None,
        );
        assert!(has(&d, "email_read"));
        assert!(!has(&d, "app_configure"));
        for name in ["email_list", "write_docx", "spawn_agent", "list_agents"] {
            assert!(!has(&d, name));
        }
        for request in ["Use a sub-agent.", "subagent", "并行委派"] {
            let d = Discovery::new(tools.clone(), request, false, false, false, None);
            assert!(has(&d, "spawn_agent") && has(&d, "list_agents"));
        }
    }

    #[test]
    fn desktop_path_is_a_model_choice_and_not_a_keyword_permission() {
        let names = ["computer_run_task", "computer_act", "computer_observe"];
        for request in [
            "打开设置并关闭通知",
            "点击输入框",
            "Click Search once. Do not type.",
            "从桌面切换应用",
        ] {
            let d = Discovery::new(definitions(&names), request, false, false, false, None);
            assert!(names.iter().all(|n| has(&d, n)));
        }
        let d = Discovery::new(definitions(&names), "help", false, false, false, None);
        assert!(!has(&d, "computer_run_task"));
        assert_eq!(
            d.lookup("tool_search", &json!({"query":"computer"}))
                .unwrap()
                .len(),
            3
        );
        let limited = super::super::desktop_task::route(definitions(&names), false);
        let d = Discovery::new(limited, "computer_run_task", false, false, false, Some(&d));
        assert!(
            d.lookup("tool_describe", &json!({"name":"computer_run_task"}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn current_work_prefetches_available_tools_only() {
        let tools = definitions(&[
            "read_thread",
            "update_goal",
            "read_office",
            "computer_click",
            "write_docx",
        ]);
        let d = Discovery::new(tools, "查看窗口", true, true, true, None);
        for name in [
            "read_thread",
            "update_goal",
            "read_office",
            "computer_click",
            "write_docx",
        ] {
            assert!(has(&d, name));
        }
        assert!(!has(&d, "create_goal"));
    }
}
