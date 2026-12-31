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

fn eager(name: &str, request: &str, goal: bool, small_mcp: bool) -> bool {
    let asks = |words: &[&str]| words.iter().any(|word| request.contains(word));
    match name {
        n if office(n) => asks(&[
            "word",
            "excel",
            "powerpoint",
            "docx",
            "xlsx",
            "ppt",
            "office",
            "文档",
            "表格",
            "幻灯片",
            "演示文稿",
        ]),
        "spawn_agent" | "list_agent_models" | "list_agents" | "wait_agent" | "send_message"
        | "followup_task" | "interrupt_agent" => asks(&[
            "agent",
            "delegate",
            "子任务",
            "委派",
            "协作",
            "并行",
            "智能体",
        ]),
        "create_goal" | "update_goal" | "get_goal" => goal || asks(&["goal", "目标"]),
        "list_threads" | "read_thread" => asks(&["thread", "conversation", "会话", "对话"]),
        "remember" => asks(&["remember", "记住", "记忆"]),
        "app_configure" | "app_config_list" => {
            asks(&["config", "set up", "settings", "mcp", "设置", "配置"])
        }
        n if n.starts_with("schedule_") => asks(&["schedule", "定时", "计划任务", "提醒"]),
        n if n.starts_with("email_") => asks(&["mail", "message", "邮件", "邮箱"]),
        n if n.starts_with("browser_") => asks(&["browser", "page", "http", "浏览器", "网页"]),
        n if n.starts_with("computer_") => asks(&[
            "computer", "window", "desktop", "窗口", "桌面", "画面", "电脑",
        ]),
        n if n.starts_with("mcp__") => small_mcp,
        n if n.starts_with("skill__") => n
            .trim_start_matches("skill__")
            .rsplit_once('_')
            .is_some_and(|(skill, _)| !skill.is_empty() && request.contains(&skill.to_lowercase())),
        // Keep core tools, attachment handlers and recovery controls directly callable.
        _ => true,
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
        // Project a confidently routed desktop action on the first sample,
        // even when the request does not literally say “desktop”.
        let desktop = definitions.iter().any(|d| {
            matches!(
                d["name"].as_str(),
                Some("computer_run_task" | "computer_act" | "computer_observe")
            )
        }) && super::desktop_task::classify(&request)
            != super::desktop_task::Route::Choice;
        let loaded = definitions
            .iter()
            .filter_map(|d| d["name"].as_str())
            .filter(|n| {
                (desktop && n.starts_with("computer_"))
                    || (referenced && *n == "read_thread")
                    || (previous_office && office(n))
                    || eager(n, &request, goal, small_mcp)
                    || previous.is_some_and(|old| old.loaded.contains(*n))
            })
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
        let describe = name == "tool_describe";
        let field = if describe { "name" } else { "query" };
        let query = input[field].as_str().unwrap_or("").trim();
        if query.is_empty() || query.len() > 512 {
            return Err("请输入工具名称或搜索关键词".into());
        }
        let limit = input["limit"].as_u64().unwrap_or(3).clamp(1, 8) as usize;
        if describe {
            return Ok(self
                .catalog
                .contains(query)
                .then(|| query.to_owned())
                .into_iter()
                .collect());
        }
        let query = query.to_lowercase();
        let query = match query.as_str() {
            "office" | "办公" => "read_office write_docx write_xlsx write_pptx edit_docx",
            "skills" => "skill",
            "threads" => "thread",
            "邮件" | "邮箱" => "email",
            "浏览器" => "browser",
            "电脑" | "桌面" => "computer",
            "子代理" | "智能体" => "agent",
            "目标" => "goal",
            "计划任务" | "定时任务" => "schedule",
            "记忆" | "memory" => "remember",
            "会话" => "thread",
            "配置" => "config",
            "文档" | "word" => "docx",
            "表格" | "excel" => "xlsx",
            "幻灯片" | "powerpoint" => "pptx",
            _ => &query,
        };
        let mut matches = self.catalog.native_matches(query, limit, &self.loaded);
        if matches.is_empty() {
            // Small remote catalogs can become visible during this very search.
            matches = self
                .catalog
                .native_matches(query, limit, &HashSet::new())
                .into_iter()
                .filter(|name| name.starts_with("mcp__"))
                .collect();
        }
        Ok(matches)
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
    fn routing_reaches_the_first_model_sample() {
        let request = "打开设置并关闭通知";
        let tools = crate::turn::desktop_task::route(
            definitions(&["computer_run_task", "computer_act", "computer_observe"]),
            request,
            true,
        );
        let d = Discovery::new(tools, request, false, false, false, None);
        assert!(has(&d, "computer_run_task") && !has(&d, "computer_act"));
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
