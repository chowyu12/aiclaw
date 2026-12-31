use super::*;

pub(super) async fn run_tool(
    call: &ToolCall,
    context: &ToolContext<'_>,
    stop: &mut oneshot::Receiver<()>,
    interrupted: &mut bool,
    sequence: &mut u64,
    emit: &(dyn Fn(&str, Value) + Sync),
    nested: bool,
) -> ToolResult {
    *sequence += 1;
    let seq = *sequence;
    let id = format!("tool_{}", Uuid::new_v4().simple());
    let started_at = Utc::now().timestamp_millis();
    let clock = Instant::now();
    let mut item = json!({"id":id,"kind":"toolCall","callId":call.id,"toolName":call.name,"toolArgs":call.arguments,"seq":seq,"startedAt":started_at});
    emit("item/started", json!({"item":item}));
    if !*interrupted && !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        *interrupted = true;
    }
    let attempted = !*interrupted;
    let mut outcome = None;
    let mut evidence = CodeEvidence::default();
    let mut activate = Vec::new();
    let mut complete_output = true;
    let mut context_changed = false;
    let result = if *interrupted {
        Err("已中断".into())
    } else if let Some(reason) = context.budget.stopped() {
        Err(reason.to_string())
    } else if !context.capabilities.allows(&call.name) {
        Err(format!("当前客户端未启用此工具：{}", call.name))
    } else if context.mcp.stale(&call.name) {
        Err("MCP 工具声明已更新或不可用，请根据最新目录重新选择工具".into())
    } else if !nested && call.name == "context_archive" {
        context::archive(context.data_home, context.session_id, &call.arguments).map(
            |(output, changed)| {
                context_changed = changed;
                output
            },
        )
    } else if call.name == "read_tool_output" {
        let data_home = context.data_home.to_owned();
        let session = context.session_id.to_owned();
        let arguments = call.arguments.clone();
        let mut job = tokio::task::spawn_blocking(move || {
            tool_output::read(&data_home, &session, &arguments)
        });
        tokio::select! {
            biased;
            _ = &mut *stop => {
                job.abort();
                *interrupted = true;
                Err("已中断".into())
            }
            result = &mut job => result.unwrap_or_else(|_| Err("无法读取已保留的输出".into())),
        }
    } else if !nested && matches!(call.name.as_str(), "tool_search" | "tool_describe") {
        serde_json::from_str::<Value>(&call.arguments)
            .map_err(|_| "无效的工具查询参数".to_owned())
            .and_then(|input| {
                if let Some(code) = &context.code {
                    code.catalog
                        .discover(&call.name, &input)
                        .ok_or("未知的工具查询")?
                } else if let Some(index) = &context.discovery {
                    activate = index.lookup(&call.name, &input)?;
                    Ok(json!({"loaded":activate}).to_string())
                } else {
                    Err("当前会话不支持工具查询".into())
                }
            })
    } else if !nested && context.code.is_some() {
        if let Some(title) = code_title(call) {
            item["title"] = json!(title);
        }
        let child_emit = |method: &str, mut params: Value| {
            if let Some(item) = params.get_mut("item") {
                item["parentId"] = json!(id);
            }
            emit(method, params);
        };
        run_code(
            call,
            context,
            stop,
            interrupted,
            sequence,
            &child_emit,
            &mut evidence,
        )
        .await
    } else if matches!(
        call.name.as_str(),
        "create_goal" | "get_goal" | "update_goal"
    ) {
        match context.goal_tool(call, stop).await {
            Ok(goal) => {
                if call.name != "get_goal" {
                    emit("session/workUpdated", json!({"goal":goal}));
                }
                Ok(json!(goal).to_string())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if matches!(
        call.name.as_str(),
        "schedule_create" | "schedule_delete" | "schedule_list" | "schedule_report"
    ) {
        match context.schedule_tool(call, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if matches!(call.name.as_str(), "app_config_list" | "app_configure") {
        match context.configure_app(call, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => {
                unreachable!("configuration cancellation returns a receipt")
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "ask_user" {
        match context.ask_user(&call.arguments, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
            Err(ToolError::Declined) => unreachable!("a question does not need approval"),
        }
    } else if matches!(
        call.name.as_str(),
        "write_file" | "edit_file" | "write_docx" | "edit_docx" | "write_xlsx" | "write_pptx"
    ) {
        match context.write(call, stop).await {
            Ok((text, path)) => {
                evidence.artifacts.push(path);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "view_image" {
        match context
            .view_workspace_image(&call.arguments, &mut evidence, stop)
            .await
        {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
            Err(ToolError::Declined) => {
                unreachable!("workspace image reads do not request approval")
            }
        }
    } else if call.name == "generate_image" {
        match context.generate_image(&call.arguments, stop).await {
            Ok((path, image)) => {
                let text = format!("已生成并保存到 {path}。");
                evidence.artifacts.push(path);
                evidence.previews.extend(image);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断，已发出的画图请求可能已经产生费用".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if matches!(call.name.as_str(), "speak" | "transcribe_audio") {
        match context.run_audio(call, stop).await {
            Ok((text, path)) => {
                evidence.artifacts.extend(path);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("语音请求已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "remember" {
        match context.remember(&call.arguments, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(action) = browser::parse(&call.name, &call.arguments)
        && context.tools.browser.is_some()
    {
        match context.run_browser(action, &mut evidence, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了浏览器操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断浏览器操作".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(host) = &context.tools.computer
        && let Some(action) = host.parse(&call.name, &call.arguments)
    {
        let controlling = action
            .as_ref()
            .is_ok_and(|action| action.execution_phase() == computer::ActivityPhase::Controlling);
        match context
            .run_computer(host, action, &mut evidence, stop)
            .await
        {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err(if controlling {
                    "用户拒绝操作电脑窗口"
                } else {
                    "用户拒绝读取电脑状态"
                }
                .into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err(if controlling {
                    "电脑窗口操作已停止"
                } else {
                    "已停止读取电脑状态"
                }
                .into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "web_search" {
        tokio::select! {
            biased;
            _ = &mut *stop => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            result = context.tools.search_web(&call.arguments) => result,
        }
    } else if mail::is_tool(&call.name) {
        match context.mail_tool(&call.name, &call.arguments, stop).await {
            Ok((text, path)) => {
                evidence.artifacts.extend(path);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("邮件操作已中断。若已发起发送，请先核对结果。".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "read_attachment"
        && let Some(attachments) = context.attachments
    {
        match attachments
            .read(
                context.session_id,
                &context.approval.turn,
                &call.arguments,
                stop,
                &*context.notify,
            )
            .await
        {
            Ok(result) => result,
            Err(WaitError::Stopped) => {
                *interrupted = true;
                outcome = Some("canceled");
                Err("已中断".into())
            }
            Err(WaitError::TimedOut) => Err("手机端附件读取超时".into()),
            Err(WaitError::Unavailable) => Err("手机端无法读取此附件".into()),
        }
    } else if matches!(call.name.as_str(), "list_threads" | "read_thread") {
        let active = context.active_thread.clone();
        let home = context.data_home.to_owned();
        let session = context.session_id.to_owned();
        let name = call.name.clone();
        let arguments = call.arguments.clone();
        let mut job = tokio::task::spawn_blocking(move || {
            thread::execute(&home, &session, &name, &arguments, |id| active(id))
        });
        tokio::select! {
            biased;
            _ = &mut *stop => {
                job.abort();
                *interrupted = true;
                Err("已中断".into())
            }
            result = &mut job => result.unwrap_or_else(|_| Err("无法读取会话".into())),
        }
    } else if collaboration::matches(&call.name) {
        match context.collaboration_tool(call, stop).await {
            Ok(output) => Ok(output.to_string()),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => Err("当前会话不支持子 Agent".into()),
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "run_command" {
        match context
            .run_command(&call.arguments, &mut evidence, stop, emit)
            .await
        {
            Ok(output) => {
                complete_output = output.complete;
                if let Some(code) = output.exit_code {
                    item["exitCode"] = json!(code);
                }
                if output.timed_out {
                    Err(output.text)
                } else {
                    Ok(output.text)
                }
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("命令已中断，请核对可能已经发生的改动".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(tool) = context.tools.skill_tools.get(&call.name) {
        match context.run_skill_tool(tool, &call.arguments, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("技能脚本已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(tool) = context.mcp.get(&call.name) {
        match context
            .call_mcp(tool, &call.arguments, nested, stop, &|message| {
                emit("item/progress", json!({"itemId":id,"message":message}));
            })
            .await
        {
            Ok(output) => {
                complete_output = output.complete;
                if output.failed {
                    Err(output.text)
                } else {
                    Ok(output.text)
                }
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("MCP 调用已中断，已发出的请求结果待核对".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else {
        let input = ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        };
        let tools = context.tools.clone();
        let cancellation = CancellationToken::new();
        let worker_token = cancellation.clone();
        let _cancel_on_drop = cancellation.drop_guard();
        let mut job =
            tokio::task::spawn_blocking(move || tools.execute(&input, &worker_token, nested));
        tokio::select! {
            biased;
            _ = &mut *stop => {
                *interrupted = true;
                job.abort();
                Err("已中断".into())
            }
            result = &mut job => result.unwrap_or_else(|_| Err("工具执行失败".into())),
        }
    };
    if !*interrupted && !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        *interrupted = true;
    }
    // Preserve stdout/stderr for commands such as grep while reporting their real
    // status to the timeline and the no-progress guard, including Code Mode.
    let code_tool =
        !nested && context.code.is_some() && matches!(call.name.as_str(), "exec" | "wait");
    let failed = result.is_err()
        || item["exitCode"].as_i64().is_some_and(|code| code != 0)
        || (code_tool
            && !evidence.children.is_empty()
            && evidence
                .children
                .iter()
                .all(|child| child["toolFailed"] == true));
    if *interrupted && failed && outcome.is_none() && !nested && context.code.is_some() {
        outcome = Some("canceled");
    }
    let output = result.unwrap_or_else(|error| format!("错误：{error}"));
    let sources = if code_tool {
        let mut seen = std::collections::HashSet::new();
        evidence
            .children
            .iter()
            .filter_map(|child| child["sources"].as_array())
            .flatten()
            .filter(|source| source["url"].as_str().is_some_and(|url| seen.insert(url)))
            .cloned()
            .collect()
    } else if failed {
        Vec::new()
    } else {
        crate::history::sources(&call.name, &output, None)
    };
    // Compare original results, not generated output handles or clipped previews.
    let fingerprint = evidence
        .code_fingerprint
        .unwrap_or_else(|| limits::fingerprint(&output));
    let preview_limit = if nested {
        code_mode::TOOL_RESULT_BYTES
    } else if call.name == "run_command" {
        8 * 1024
    } else {
        tool_output::PREVIEW_BYTES
    };
    let (output, retained) = if nested
        && call.name != "read_tool_output"
        && complete_output
        && (tool_output::PREVIEW_BYTES + 1..=preview_limit).contains(&output.len())
    {
        tool_output::preserve_code_result(context.data_home, context.session_id, output).await
    } else if call.name != "read_tool_output"
        && (nested || context.code.is_none())
        && (!complete_output || output.len() > preview_limit)
    {
        let bytes = if nested { 4096 } else { preview_limit };
        tool_output::preview(
            context.data_home,
            context.session_id,
            output,
            bytes,
            complete_output,
            !nested && call.name == "run_command",
        )
        .await
    } else {
        (output, None)
    };
    item["toolResult"] = json!(output);
    item["toolFailed"] = json!(failed);
    if let Some(outcome) = outcome {
        item["approvalOutcome"] = json!(outcome);
    }
    let elapsed = clock.elapsed().as_millis() as i64;
    item["durationMs"] = json!(elapsed);
    let mut record =
        json!({"ID":id,"Role":"tool","Content":output,"ToolCallID":call.id,"At":started_at});
    let handles: Vec<_> = retained
        .iter()
        .chain(&evidence.code_output)
        .chain(evidence.retained.iter().map(|(_, id)| id))
        .collect();
    if !handles.is_empty() {
        record["retainedOutputs"] = json!(handles);
    }
    if !evidence.artifacts.is_empty() {
        item["artifacts"] = json!(evidence.artifacts);
        record["artifacts"] = item["artifacts"].clone();
    }
    if !evidence.content.is_empty() {
        item["content"] = json!(evidence.content);
    }
    if code_tool || !sources.is_empty() {
        record["sources"] = json!(sources);
        if !sources.is_empty() {
            item["sources"] = record["sources"].clone();
        }
    }
    emit("item/completed", json!({"item":item}));
    if let Some(content) = item.as_object_mut().and_then(|item| item.remove("content")) {
        record["outputContent"] = content;
    }
    if !evidence.children.is_empty() {
        item["codeChildren"] = json!(evidence.children);
    }
    record["sampling"] = item;
    let usage = attempted.then(|| usage::Event {
        at: started_at,
        operation: usage::Operation::Tool {
            name: call.name.clone(),
            source: context
                .mcp
                .get(&call.name)
                .map_or_else(|| "builtin".into(), MountedTool::usage_source),
        },
        detail: if call.name == "load_skill" {
            serde_json::from_str::<Value>(&call.arguments)
                .ok()
                .and_then(|args| args["name"].as_str().map(|name| name.trim().to_owned()))
                .unwrap_or_default()
        } else {
            String::new()
        },
        failed,
        duration_ms: elapsed,
    });
    ToolResult {
        failed,
        fingerprint,
        activate,
        record,
        output,
        retained,
        previews: evidence.previews,
        usage,
        child_usage: evidence.accounting,
        extra_tokens: evidence.extra_tokens,
        context_changed,
    }
}
