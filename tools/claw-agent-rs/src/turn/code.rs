use super::*;

pub(super) fn parallel_code_read(name: &str, mounted: &Mounted, direct_images: bool) -> bool {
    match name {
        "current_time" | "list_dir" | "read_file" | "search_files" | "read_office"
        | "read_tool_output" | "web_search" | "list_threads" | "read_thread" | "load_skill"
        | "read_skill_file" | "read_attachment" | "get_goal" | "schedule_list" => true,
        // A text-only session may call a separately billed vision model.
        "view_image" => direct_images,
        _ => mounted.get(name).is_some_and(MountedTool::parallel_read),
    }
}

impl CodeEvidence {
    pub(super) fn record_child(&mut self, mut tool: ToolResult) -> Result<String, String> {
        tool.collect(
            &mut self.accounting,
            &mut self.extra_tokens,
            &mut self.previews,
        );
        let mut child = tool.record["sampling"].clone();
        self.child_fingerprints.push(tool.fingerprint);
        if let Some(id) = tool.retained {
            let name = child["toolName"].as_str().unwrap_or("tool");
            self.retained.push((name.to_owned(), id));
        }
        for field in ["toolArgs", "toolResult"] {
            if let Some(text) = child[field].as_str().filter(|text| text.len() > 8192) {
                child[field] = json!(format!("{}…", &text[..text.floor_char_boundary(8192)]));
            }
        }
        if let Some(content) = tool.record.get("outputContent") {
            child["content"] = content.clone();
        }
        // Nonzero command statuses are data for the script, not JS exceptions.
        let failed = tool.failed && child["exitCode"].is_null();
        self.children.push(child);
        if failed {
            Err(tool.output)
        } else {
            Ok(tool.output)
        }
    }
}

pub(super) async fn run_parallel_code_reads(
    calls: Vec<code_mode::Invocation>,
    context: &ToolContext<'_>,
    cell_deadline: tokio::time::Instant,
    stop: &mut oneshot::Receiver<()>,
    interrupted: &mut bool,
    sequence: &mut u64,
    emit: &(dyn Fn(&str, Value) + Sync),
    evidence: &mut CodeEvidence,
) -> (Vec<Result<String, String>>, bool) {
    let mut cancel = Vec::with_capacity(calls.len());
    let pending = calls
        .into_iter()
        .map(|invocation| {
            let (sender, mut child_stop) = oneshot::channel();
            cancel.push(sender);
            let mut child_sequence = *sequence;
            *sequence += 1;
            async move {
                let child = ToolCall {
                    id: format!("code_{}", Uuid::new_v4().simple()),
                    name: invocation.name,
                    arguments: invocation.arguments,
                };
                let mut child_interrupted = false;
                Box::pin(run_tool(
                    &child,
                    context,
                    &mut child_stop,
                    &mut child_interrupted,
                    &mut child_sequence,
                    emit,
                    true,
                ))
                .await
            }
        })
        .collect::<Vec<_>>();
    let mut pending = Box::pin(futures_util::future::join_all(pending));
    let mut expired = false;
    let completed = tokio::select! {
        biased;
        _ = &mut *stop => {
            *interrupted = true;
            for sender in cancel { let _ = sender.send(()); }
            pending.await
        }
        _ = tokio::time::sleep_until(cell_deadline) => {
            expired = true;
            for sender in cancel { let _ = sender.send(()); }
            pending.await
        }
        result = &mut pending => result,
    };
    (
        completed
            .into_iter()
            .map(|tool| evidence.record_child(tool))
            .collect(),
        expired,
    )
}

pub(super) fn code_title(call: &ToolCall) -> Option<String> {
    if call.name != "exec" {
        return None;
    }
    serde_json::from_str::<Value>(&call.arguments).ok()?["title"]
        .as_str()
        .map(|title| title.chars().take(120).collect())
}

pub(super) async fn run_code(
    call: &ToolCall,
    context: &ToolContext<'_>,
    stop: &mut oneshot::Receiver<()>,
    interrupted: &mut bool,
    sequence: &mut u64,
    emit: &(dyn Fn(&str, Value) + Sync),
    evidence: &mut CodeEvidence,
) -> Result<String, String> {
    let code = context.code.as_ref().ok_or("当前会话未启用 Code Mode")?;
    let (id, mut cell, limits, until_complete) = match call.name.as_str() {
        "exec" => {
            let input =
                serde_json::from_str(&call.arguments).map_err(|_| "无效的 Code Mode 参数")?;
            let (id, cell, limits) = code.cells.lock().unwrap().start(
                input,
                code.catalog.clone(),
                code.state.clone(),
            )?;
            (id, cell, limits, false)
        }
        "wait" => {
            let input: code_mode::Wait =
                serde_json::from_str(&call.arguments).map_err(|_| "无效的 Code Mode 等待参数")?;
            let limits = input.limits()?;
            let cell = code
                .cells
                .lock()
                .unwrap()
                .take(&input.cell_id)
                .ok_or("此轮中找不到运行中的 Code Mode 脚本")?;
            if input.terminate {
                cell.stop().await;
                return Ok("Code Mode 脚本已停止".into());
            }
            (input.cell_id, cell, limits, input.until_complete)
        }
        _ => return Err("Code Mode 已启用，请通过 exec 中的 tools 调用工具".into()),
    };
    let deadline = if until_complete {
        cell.deadline()
    } else {
        (tokio::time::Instant::now() + limits.wait).min(cell.deadline())
    };
    let mut output = String::new();
    let mut media = Vec::new();
    let mut truncated = false;
    let result = loop {
        let event = tokio::select! {
            biased;
            _ = &mut *stop => {
                *interrupted = true;
                cell.stop().await;
                return Err("已中断".into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                if tokio::time::Instant::now() >= cell.deadline() {
                    cell.stop().await;
                    return Err("Code Mode 脚本达到运行时限".into());
                }
                code.cells.lock().unwrap().insert(id.clone(), cell);
                break None;
            },
            event = cell.events.recv() => event,
        };
        match event {
            Some(code_mode::Event::Output {
                text,
                truncated: worker_truncated,
            }) => {
                if !truncated {
                    let keep = text.floor_char_boundary(
                        text.len()
                            .min(tool_output::RETAINED_BYTES.saturating_sub(output.len())),
                    );
                    output.push_str(&text[..keep]);
                    truncated = worker_truncated || keep < text.len();
                }
            }
            Some(code_mode::Event::Media(item)) => {
                media.push(item);
                // Return media to the caller before a cell can block on its observation quota.
                if until_complete {
                    code.cells.lock().unwrap().insert(id.clone(), cell);
                    break None;
                }
            }
            Some(code_mode::Event::Yield) if until_complete => continue,
            Some(code_mode::Event::Yield) => {
                code.cells.lock().unwrap().insert(id.clone(), cell);
                break None;
            }
            Some(code_mode::Event::Finished(result)) => {
                cell.join().await;
                break Some(result);
            }
            Some(code_mode::Event::Invoke {
                name,
                arguments,
                reply,
            }) => {
                if !code.catalog.contains(&name) {
                    let _ = reply.send(Err("此工具在当前会话中已停用".into()));
                    continue;
                }
                let child = ToolCall {
                    id: format!("code_{}", Uuid::new_v4().simple()),
                    name,
                    arguments,
                };
                let (abort_child, mut child_stop) = oneshot::channel();
                let mut child_interrupted = false;
                let mut expired = false;
                let tool = {
                    let mut pending = Box::pin(run_tool(
                        &child,
                        context,
                        &mut child_stop,
                        &mut child_interrupted,
                        sequence,
                        emit,
                        true,
                    ));
                    tokio::select! {
                        biased;
                        _ = &mut *stop => {
                            *interrupted = true;
                            let _ = abort_child.send(());
                            pending.await
                        }
                        _ = tokio::time::sleep_until(cell.deadline()) => {
                            expired = true;
                            let _ = abort_child.send(());
                            pending.await
                        }
                        tool = &mut pending => tool,
                    }
                };
                let outcome = evidence.record_child(tool);
                if *interrupted {
                    cell.stop().await;
                    return Err("已中断".into());
                }
                if expired {
                    cell.stop().await;
                    break Some(Err("Code Mode 脚本达到运行时限".into()));
                }
                let _ = reply.send(outcome);
            }
            Some(code_mode::Event::InvokeBatch { calls, reply }) => {
                if calls
                    .iter()
                    .any(|call| !code.catalog.parallel_read(&call.name))
                {
                    let _ = reply.send(vec![
                        Err("并行工具已停用或需要单独调用".into());
                        calls.len()
                    ]);
                    continue;
                }
                let (results, expired) = run_parallel_code_reads(
                    calls,
                    context,
                    cell.deadline(),
                    stop,
                    interrupted,
                    sequence,
                    emit,
                    evidence,
                )
                .await;
                if *interrupted {
                    cell.stop().await;
                    return Err("已中断".into());
                }
                if expired {
                    cell.stop().await;
                    break Some(Err("Code Mode 脚本达到运行时限".into()));
                }
                let _ = reply.send(results);
            }
            None => {
                cell.join().await;
                break Some(Err("Code Mode 执行进程意外终止".into()));
            }
        }
    };
    let mut stable = output.clone();
    for (_, id) in &evidence.retained {
        stable = stable.replace(id, "<retained>");
    }
    let signature = limits::fingerprint(&(stable, &evidence.child_fingerprints));
    let (mut output, saved) = tokio::select! {
        biased;
        _ = &mut *stop => {
            *interrupted = true;
            return Err("已中断".into());
        }
        preview = tool_output::preview(
            context.data_home, context.session_id, output, limits.bytes, !truncated, false,
        ) => preview,
    };
    evidence.code_output = saved;
    if result.as_ref().is_some_and(Result::is_ok) {
        evidence.code_fingerprint = Some(signature);
    }
    for (name, id) in &evidence.retained {
        if !output.contains(id) {
            use std::fmt::Write as _;
            let _ = write!(
                output,
                "\nRetained {name} output: output_id={id}. Use read_tool_output to recover omitted content."
            );
        }
    }
    let media_error = match collect_code_media(context, media, evidence, &mut output, stop).await {
        Ok(()) => None,
        Err(ToolError::Canceled) => {
            *interrupted = true;
            return Err("已中断".into());
        }
        Err(ToolError::Declined) => Some("用户拒绝保存 Code Mode 媒体".into()),
        Err(ToolError::Failed(error)) => Some(error),
    };
    if result.is_none() {
        let _ = std::fmt::Write::write_fmt(
            &mut output,
            format_args!("\nScript running with cell ID {id}. Use wait to continue."),
        );
    }
    let result = media_error.map_or_else(|| result.unwrap_or(Ok(())), Err);
    match result {
        Ok(()) => Ok(output.trim().to_owned()),
        Err(error) if output.trim().is_empty() => Err(error),
        Err(error) => Err(format!("{}\n{error}", output.trim_end())),
    }
}

pub(super) async fn collect_code_media(
    context: &ToolContext<'_>,
    media: Vec<code_mode::QueuedMedia>,
    evidence: &mut CodeEvidence,
    output: &mut String,
    stop: &mut oneshot::Receiver<()>,
) -> Result<(), ToolError> {
    let mut media_bytes = 0;
    for item in media {
        let tools = context.tools.clone();
        let mut job = tokio::task::spawn_blocking(move || item.media.resolve(&tools));
        let (kind, data, hint) = tokio::select! {
            biased;
            _ = &mut *stop => { job.abort(); return Err(ToolError::Canceled); }
            result = &mut job => result
                .map_err(|_| ToolError::Failed("无法读取 Code Mode 媒体".into()))?
                .map_err(ToolError::Failed)?,
        };
        media_bytes += data.encoded_bytes();
        if media_bytes > code_mode::MAX_OBSERVATION_BYTES {
            return Err(ToolError::Failed("Code Mode 媒体输出超过 16 MiB".into()));
        }
        let preview =
            !kind.is_audio() && evidence.previews.len() < 2 && data.bytes.len() <= 4 * 1024 * 1024;
        let url = data.data_url();
        if let Some(prefix) = kind.artifact() {
            let path = context.save_code_media(prefix, data, stop).await?;
            use std::fmt::Write as _;
            let _ = write!(output, "\n{prefix} output: {path}");
            if !hint.is_empty() {
                let _ = write!(output, "\n{hint}");
            }
            evidence.artifacts.push(path);
        }
        if preview && let Some((_, encoded)) = url.split_once(',') {
            evidence.previews.push(encoded.to_owned());
        }
        evidence
            .content
            .push(json!({"type":kind,"url":url,"hint":hint}));
    }
    Ok(())
}
