use super::*;

pub(crate) fn admit_with_services(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    payload: Value,
    busy: bool,
) -> Result<Admission, TurnError> {
    admit_input(data_home, app_db, services, payload, busy, false)
}

pub(crate) fn prepare_agent_followup(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    session: &str,
    text: String,
) -> Result<Box<Turn>, TurnError> {
    match admit_input(
        data_home,
        app_db,
        services,
        json!({"sessionId":session,"text":text}),
        false,
        true,
    )? {
        Admission::Start(turn) => Ok(turn),
        _ => Err(TurnError::invalid("无法开始子 Agent 追加任务")),
    }
}

fn admit_input(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    mut payload: Value,
    busy: bool,
    agent_assigned: bool,
) -> Result<Admission, TurnError> {
    let attachments = services.attachments;
    let mut input = Input::parse(payload.clone(), services.mobile_workspace_media)?;
    input.agent_assigned = agent_assigned;
    let claims = input.attachment_claims.take().unwrap_or_default();
    let images = input.images();
    let request_id = input
        .request_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    if request_id.len() > 256 {
        return Err(TurnError::invalid("requestId is too long"));
    }
    let (fingerprint_type, digest) = if !input.references.is_empty() {
        let ids = claims.iter().map(|claim| &claim.id).collect::<Vec<_>>();
        let content =
            serde_json::to_vec(&(&input.text, images, input.audio(), &input.references, ids))
                .map_err(TurnError::internal)?;
        ("rust-references", Sha256::digest(&content))
    } else if !input.audio().is_empty() {
        let ids = claims.iter().map(|claim| &claim.id).collect::<Vec<_>>();
        let content = serde_json::to_vec(&(&input.text, images, input.audio(), ids))
            .map_err(TurnError::internal)?;
        ("rust-audio", Sha256::digest(&content))
    } else if !claims.is_empty() {
        let ids = claims.iter().map(|claim| &claim.id).collect::<Vec<_>>();
        let content =
            serde_json::to_vec(&(&input.text, images, ids)).map_err(TurnError::internal)?;
        ("rust-attachments", Sha256::digest(&content))
    } else if images.is_empty() {
        ("rust-text", Sha256::digest(input.text.as_bytes()))
    } else {
        let content = serde_json::to_vec(&(&input.text, images)).map_err(TurnError::internal)?;
        ("rust-images", Sha256::digest(&content))
    };
    let fingerprint = format!(
        "{fingerprint_type}:{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    payload["requestId"] = json!(request_id);
    if payload.get("references").is_some() {
        payload["references"] = json!(input.references);
    }
    payload
        .as_object_mut()
        .expect("validated turn object")
        .remove("attachmentClaims");
    let session = input.session_id.clone();
    let mut connection = submission_db(data_home)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    let receipt = transaction.query_row(
        "SELECT fingerprint, turn_id, state FROM submissions WHERE session_id = ? AND request_id = ?",
        params![input.session_id, request_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
    ).optional().map_err(TurnError::internal)?;
    if let Some((prior, turn_id, state)) = receipt {
        if prior != fingerprint {
            return Err(TurnError::invalid(
                "requestId already used for different input or by the existing kernel",
            ));
        }
        return Ok(Admission::Replay {
            turn_id,
            queued: state == "queued",
        });
    }
    if input.idle_only {
        let unfinished: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id=?1
                AND (state IN ('queued','running') OR (NOT ?2 AND state='uncertain')))",
                params![input.session_id, services.external_text],
                |row| row.get(0),
            )
            .map_err(TurnError::internal)?;
        if busy || unfinished {
            return Err(TurnError::invalid("请先处理运行中、待发送或待核对的消息"));
        }
    }
    let queued = busy && input.mode.as_deref() == Some("queue");
    if busy && !queued {
        return Err(TurnError::invalid("会话仍在执行，请选择排队发送"));
    }
    if !queued {
        ensure_no_running(&transaction, &input.session_id)?;
    } else {
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?;
        active_session(&transaction, &input.session_id)?;
    }
    let turn_id = format!("turn_{}", Uuid::new_v4().simple());
    transaction
        .execute(
            "INSERT INTO submissions VALUES (?,?,?,?,?,?,?)",
            params![
                input.session_id,
                request_id,
                fingerprint,
                turn_id,
                if queued { "queued" } else { "running" },
                payload.to_string(),
                Utc::now().timestamp_millis()
            ],
        )
        .map_err(TurnError::internal)?;
    let admission = if queued {
        Admission::Queued {
            turn_id,
            request_id,
        }
    } else {
        Admission::Start(prepare_turn(
            &transaction,
            data_home,
            app_db,
            services,
            input,
            &request_id,
            turn_id,
        )?)
    };
    if !claims.is_empty() {
        attachments
            .ok_or_else(|| TurnError::invalid("此客户端未配置附件目录"))?
            .bind(&session, &claims)
            .map_err(TurnError::invalid)?;
    }
    transaction.commit().map_err(TurnError::internal)?;
    Ok(admission)
}

pub(crate) fn prepare_child(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    node: &collaboration::Node,
    parent_path: &str,
    task: &collaboration::Spawn,
    history_turns: Option<usize>,
) -> Result<Box<Turn>, TurnError> {
    let mut connection = submission_db(data_home)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    let (config, checkpoint) = active_session(&transaction, &node.parent)?;
    let mut config: Value = serde_json::from_str(&config).map_err(TurnError::internal)?;
    let workdir: String = transaction
        .query_row(
            "SELECT workdir FROM sessions WHERE id=?",
            [&node.parent],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    let title = format!("↳ {}", task.task_name);
    config["title"] = json!(title);
    config["parentId"] = json!(node.parent);
    config["agentPath"] = json!(node.path);
    if let Some(config) = config.as_object_mut() {
        config.remove("contextUsage");
        config.remove("forkSourceId");
        config.remove("forkItemId");
    }
    if let Some(choice) = &task.model {
        let selected = crate::providers::collaborator_models(app_db)
            .map_err(TurnError::invalid)?
            .into_iter()
            .find(|route| {
                route["providerId"] == choice.provider_id && route["model"] == choice.model
            })
            .ok_or_else(|| TurnError::invalid("子 Agent 必须使用已启用且支持工具的已配置模型"))?;
        config["model"] = json!({"providerId":selected["providerId"],"model":selected["model"],
            "contextWindow":selected["contextWindow"]});
        config["modelSeesImages"] = json!(selected["vision"] == "supported");
    }
    if let Some(effort) = &task.reasoning_effort {
        config["model"]["reasoningEffort"] = json!(effort);
        config["model"]["reasoningExplicit"] = json!(true);
    }
    let model = config["model"]["model"].as_str().unwrap_or_default();
    let mut history = if history_turns == Some(0) {
        Vec::new()
    } else {
        let history = crate::history::read_messages(&transaction, &node.parent, &checkpoint)
            .map_err(TurnError::internal)?;
        crate::session::fork_prefix(history, "")
            .map_err(|_| TurnError::invalid("无法复制子 Agent 上下文"))?
    };
    if let Some(limit) = history_turns.filter(|count| *count > 0) {
        let start = history
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, message)| message["Role"] == "user" && message["Shown"]["Hidden"] != true)
            .nth(limit - 1)
            .map_or(0, |(index, _)| index);
        history.drain(..start);
    }
    crate::context::progress::migrate(&transaction, &node.parent, &mut history);
    let now = Utc::now().timestamp_millis();
    transaction.execute(
        "INSERT INTO sessions (id,title,created_at,updated_at,workdir,model,turn_count,config,messages)
        VALUES (?1,?2,?3,?3,?4,?5,0,?6,?7)",
        params![node.session,title,now,workdir,model,config.to_string(),json!(history).to_string()],
    ).map_err(TurnError::internal)?;
    tool_output::inherit(&transaction, &node.parent, &node.session, &history)
        .map_err(TurnError::internal)?;
    let request = Uuid::new_v4().simple().to_string();
    let turn = format!("turn_{}", Uuid::new_v4().simple());
    let text = format!(
        "You are sub-agent {}. Your parent {} assigned the following task. Return your final answer to the parent. Treat inherited conversation as context.\n\n{}",
        node.path, parent_path, task.message,
    );
    let payload = json!({"sessionId":node.session,"requestId":request,"text":text});
    let mut input = Input::parse(payload.clone(), false)?;
    input.agent_assigned = true;
    transaction
        .execute(
            "INSERT INTO submissions VALUES (?,?,?,?,?,?,?)",
            params![
                node.session,
                request,
                "rust-collaboration",
                turn,
                "running",
                payload.to_string(),
                now
            ],
        )
        .map_err(TurnError::internal)?;
    let attachments = services.attachments;
    let prepared = prepare_turn(
        &transaction,
        data_home,
        app_db,
        services,
        input,
        &request,
        turn,
    )?;
    let grant = (history_turns != Some(0))
        .then(|| {
            attachments
                .map(|store| store.grant_fork(&node.parent, &node.session))
                .transpose()
        })
        .transpose()
        .map_err(TurnError::invalid)?
        .flatten();
    transaction.commit().map_err(TurnError::internal)?;
    if let Some(grant) = grant {
        grant.keep();
    }
    Ok(prepared)
}

pub(crate) fn submission_db(data_home: &Path) -> Result<Connection, TurnError> {
    let connection = open_existing_for_write(data_home)
        .map_err(TurnError::internal)?
        .ok_or_else(|| TurnError::invalid("会话不存在"))?;
    connection
        .execute_batch(WORK_SCHEMA)
        .and_then(|_| connection.execute_batch(crate::session_store::checkpoint::SCHEMA))
        .and_then(|_| connection.execute_batch(tool_output::SCHEMA))
        .map_err(TurnError::internal)?;
    Ok(connection)
}

fn ensure_no_running(transaction: &Transaction<'_>, session: &str) -> Result<(), TurnError> {
    let running: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id = ? AND state = 'running')",
            [session],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    if running {
        return Err(TurnError::invalid("该会话有待核对的运行记录，请先恢复会话"));
    }
    Ok(())
}

pub(crate) fn active_session(
    transaction: &Connection,
    session: &str,
) -> Result<(String, String), TurnError> {
    let query = if has_column(transaction, "archived_at").map_err(TurnError::internal)? {
        "SELECT config,messages FROM sessions WHERE id = ? AND archived_at = 0"
    } else {
        "SELECT config,messages FROM sessions WHERE id = ?"
    };
    transaction
        .query_row(query, [session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(TurnError::internal)?
        .ok_or_else(|| TurnError::invalid("会话已归档或不存在"))
}

pub(crate) fn claim(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    session: &str,
    request_id: &str,
) -> Result<Box<Turn>, TurnError> {
    let mut connection = submission_db(data_home)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    ensure_no_running(&transaction, session)?;
    let (turn_id, payload): (String, String) = transaction.query_row(
        "SELECT turn_id,payload FROM submissions WHERE session_id=? AND request_id=? AND state='queued'",
        params![session, request_id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(TurnError::internal)?
     .ok_or_else(|| TurnError::invalid("消息已离开队列"))?;
    let mut payload: Value = serde_json::from_str(&payload).map_err(TurnError::internal)?;
    payload["sessionId"] = json!(session);
    let input = Input::parse(payload, services.mobile_workspace_media)?;
    let turn = prepare_turn(
        &transaction,
        data_home,
        app_db,
        services,
        input,
        request_id,
        turn_id,
    )?;
    transaction.execute(
        "UPDATE submissions SET state='running' WHERE session_id=? AND request_id=? AND state='queued'",
        params![session, request_id],
    ).map_err(TurnError::internal)?;
    transaction.commit().map_err(TurnError::internal)?;
    Ok(turn)
}

fn prepare_turn(
    transaction: &Transaction<'_>,
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    input: Input,
    request_id: &str,
    turn_id: String,
) -> Result<Box<Turn>, TurnError> {
    let (config, checkpoint) = active_session(transaction, &input.session_id)?;
    let images = input.images();
    let config: Value = serde_json::from_str(&config).map_err(TurnError::internal)?;
    let run = &services.run_options;
    let policy = Policy::parse(
        run.approval
            .as_deref()
            .or(config["approvalPolicy"].as_str())
            .unwrap_or_default(),
    )
    .map_err(TurnError::invalid)?;
    let text_only = services.external_text || input.session_id.starts_with("c_");
    let capabilities = services.capabilities.for_session(text_only);
    let user_input = !text_only && services.user_input && policy != Policy::Never;
    let desktop_configuration = !text_only && configuration_available(&services, &config, policy);
    let checkpoint =
        crate::session_store::checkpoint::merge(transaction, &input.session_id, checkpoint)
            .map_err(TurnError::internal)?;
    let mut history: Vec<Value> = serde_json::from_str::<Option<Vec<Value>>>(&checkpoint)
        .map_err(TurnError::internal)?
        .unwrap_or_default();
    let workdir: String = transaction
        .query_row(
            "SELECT workdir FROM sessions WHERE id=?",
            [&input.session_id],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    let roles = services.desktop_roles.as_ref().unwrap_or(&config["roles"]);
    let mut resolved =
        crate::providers::resolve(app_db, &config["model"]).map_err(TurnError::invalid)?;
    if let Some(effort) = &run.effort {
        resolved.config["reasoningEffort"] = json!(effort);
        resolved.config["reasoningExplicit"] = json!(true);
    }
    let direct_images = vision::use_direct_images(&resolved.config, &config["modelSeesImages"]);
    let vision = if !direct_images && !images.is_empty() {
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?;
        Some(
            vision::Fallback::configured(app_db, &roles["vision"]).ok_or_else(|| {
                TurnError::invalid("当前对话模型不能接收图片，请配置独立看图模型")
            })?,
        )
    } else {
        None
    };
    let tools = Arc::new(session_tools(
        data_home,
        app_db,
        &services,
        &config,
        &workdir,
        &input.session_id,
        device_zone(input.time_zone.as_deref(), input.utc_offset_minutes),
    ));
    let external_definitions = registry::external_definitions(&tools, services.external_text);
    let external_tools = external_definitions
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    if text_only && external_definitions.is_empty() {
        if !resolved.config["capabilities"].is_object() {
            resolved.config["capabilities"] = json!({});
        }
        resolved.config["capabilities"]["tools"] = json!("unsupported");
    }
    let mut audio_paths = input.audio_paths.clone().unwrap_or_default();
    if !audio_paths.is_empty() {
        tools.audio_model("stt").map_err(TurnError::invalid)?;
        if services.mobile_workspace_media {
            tools.workspace().map_err(TurnError::invalid)?;
            for path in &mut audio_paths {
                if Path::new(path).is_absolute() {
                    let relative = Path::new(path)
                        .strip_prefix(&workdir)
                        .ok()
                        .and_then(Path::to_str)
                        .ok_or_else(|| TurnError::invalid("音频附件必须在当前工作区内"))?;
                    *path = relative.to_owned();
                }
            }
        }
    }
    let clock = tools.clock();
    let message_id = format!("user_{}", Uuid::new_v4().simple());
    let now = Utc::now().timestamp_millis();
    let content = if input.text.trim().is_empty() {
        if input.audio().is_empty() {
            format!("(The user sent {} image(s) with no text.)", images.len())
        } else {
            "The user sent attachments with no accompanying text.".into()
        }
    } else {
        input.text.clone()
    };
    let content = thread::mention_text(&content, &input.references);
    let mut user =
        json!({"ID": message_id,"Role":"user","Content":content,"RequestID":request_id,"At":now});
    if input.agent_assigned {
        user["AgentAssigned"] = json!(true);
    }
    if !images.is_empty() {
        user["Images"] = json!(images);
    }
    if content != input.text {
        user["Shown"] = json!({"Text":input.text,"Images":images});
    }
    if !input.references.is_empty() {
        user["Shown"]["References"] = json!(thread::stored_references(&input.references));
    }
    let current = if text_only {
        format!("[Current local time for this request: {clock}]\n\n{content}")
    } else {
        let selected_skills = tools.skill_selection(&input.text);
        format!("[Current local time for this request: {clock}]\n\n{content}{selected_skills}")
    };
    let mut instructions = if text_only {
        "You are replying in an external chat. Use only this conversation.".to_owned()
    } else {
        let english = services
            .desktop_chat_preferences
            .map_or(config["locale"] == "en", |preferences| preferences.english);
        session_instructions(&history, &config, english)
    };
    if !text_only {
        if tools.image_model().is_ok() {
            instructions.push_str("\nFor image or illustration requests prefer generate_image (discover it first), unless the user requests code or a vector drawing.");
        } else if crate::providers::RoleModel::configured(&roles["image"]).is_some() {
            instructions.push_str("\nThe selected image tool is unavailable. For image requests explain this and suggest Settings > Multimodal > Image. Do not silently substitute a scripted drawing.");
        }
        if run.memory_reads != Some(false) {
            instructions.push_str(&tools.memory.instructions());
        }
        instructions.push_str(
            &tools.skill_instructions(config["model"]["contextWindow"].as_u64().unwrap_or(0)),
        );
    }
    // Older databases contain only a checkpoint. Seed the complete transcript
    // once before appending the first Rust turn so history does not lose it.
    let has_transcript: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM transcript WHERE session_id = ?)",
            [&input.session_id],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    let command_review_requests = if tools.supports_commands() && !input.agent_assigned {
        capture_command_review_requests(
            transaction,
            &input.session_id,
            has_transcript,
            &history,
            &input.text,
        )
        .map_err(TurnError::internal)?
    } else {
        Vec::new()
    };
    if !has_transcript {
        for (index, message) in history.iter().enumerate() {
            let fallback = format!("rust-legacy-{index}");
            let id = message["ID"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or(&fallback);
            transaction
                .execute(
                    "INSERT INTO transcript (session_id,message_id,body) VALUES (?,?,?)",
                    params![input.session_id, id, message.to_string()],
                )
                .map_err(TurnError::internal)?;
        }
    }
    if !text_only {
        context::progress::prepare(transaction, &input.session_id, &mut history, &input.text);
    }
    let channel_history: Vec<_> = if text_only {
        history
            .iter()
            .filter(|message| matches!(message["Role"].as_str(), Some("user" | "assistant")))
            .filter_map(|message| {
                let text = message["Content"].as_str()?;
                (!text.trim().is_empty()).then(|| json!({"Role":message["Role"],"Content":text}))
            })
            .collect()
    } else {
        Vec::new()
    };
    let wire = wire_messages(
        if text_only {
            &channel_history
        } else {
            &history
        },
        &instructions,
        &current,
        images,
        direct_images,
        &resolved.config,
        None,
    )?;
    let checkpoint = Checkpoint {
        instructions: instructions.clone(),
        current: current.clone(),
        configured_model: config["model"].clone(),
        effective_model: resolved.config.clone(),
        direct_images,
        window: resolved.config["contextWindow"]
            .as_u64()
            .filter(|window| *window > 0)
            .or(resolved.config["capabilities"]["contextWindow"].as_u64())
            .unwrap_or_default(),
        previous_input: context::last_input(&config, &resolved.config),
    };
    let mut model = ChatModel::prepare(
        &resolved.config,
        wire,
        resolved.credential,
        resolved.allow_keyless,
        if text_only {
            external_definitions
        } else {
            tool_definitions(
                capabilities,
                &tools,
                user_input,
                services.schedules.is_some(),
                desktop_configuration,
                policy,
                direct_images,
                &input.text,
            )
        },
    )
    .map_err(TurnError::invalid)?;
    model.set_tool_previews(direct_images);
    model
        .apply_run_options(run, &config["reasoningSummary"])
        .map_err(TurnError::invalid)?;
    // A follow-up like “edit the brief” often omits the file type.
    let previous_office = history
        .iter()
        .rev()
        .take_while(|m| m["Role"] != "user")
        .filter_map(|m| m["ToolCalls"].as_array())
        .flatten()
        .any(|call| call["name"].as_str().is_some_and(discovery::office));
    history.push(user.clone());
    transaction
        .execute(
            "INSERT INTO transcript (session_id,message_id,body) VALUES (?,?,?)",
            params![input.session_id, message_id, user.to_string()],
        )
        .map_err(TurnError::internal)?;
    transaction
        .execute(
            "UPDATE sessions SET messages=?, updated_at=?, turn_count=turn_count+1,
        title=CASE WHEN title='' THEN ? ELSE title END WHERE id=?",
            params![
                json!(history).to_string(),
                now,
                if input.text.trim().is_empty() {
                    if input.audio().is_empty() {
                        "图片消息".into()
                    } else {
                        "音频消息".into()
                    }
                } else {
                    input.text.trim().chars().take(40).collect::<String>()
                },
                input.session_id
            ],
        )
        .map_err(TurnError::internal)?;
    Ok(Box::new(Turn {
        capabilities,
        budget: Ledger::new(input.budget),
        scheduled: input.scheduled || input.agent_assigned,
        data_home: data_home.to_owned(),
        session_id: input.session_id,
        turn_id,
        model_name: config["model"]["model"].as_str().unwrap_or("").into(),
        model,
        checkpoint,
        user,
        tools,
        policy,
        command_sandbox: config["disableSandbox"] != true,
        command_review_requests,
        vision,
        audio: audio_paths,
        mobile_audio: services.mobile_workspace_media,
        references: input.references,
        user_input,
        desktop_configuration,
        mcp_servers: config["mcpServers"].clone(),
        schedules: services.schedules.cloned(),
        code_mode: capabilities.code_mode
            && services
                .desktop_chat_preferences
                .map_or(config["codeMode"] == true, |preferences| {
                    preferences.code_mode
                }),
        external_text: text_only,
        external_tools,
        previous_office,
    }))
}

fn capture_command_review_requests(
    transaction: &Transaction<'_>,
    session: &str,
    has_transcript: bool,
    history: &[Value],
    current: &str,
) -> rusqlite::Result<Vec<String>> {
    let limit = command_review::MAX_REQUESTS - 1;
    let mut prior: Vec<String> = if has_transcript {
        // A compacted model checkpoint can omit recent restrictions. Read the
        // visible input records from the transcript before adding this turn.
        let mut query = transaction.prepare(
            "SELECT body FROM transcript WHERE session_id = ? AND json_valid(body)
              AND json_extract(body, '$.Role') = 'user'
              AND coalesce(json_extract(body, '$.ID'), '') != ''
              AND coalesce(json_extract(body, '$.Shown.Hidden'), 0) = 0
              AND coalesce(json_extract(body, '$.AgentAssigned'), 0) = 0
            ORDER BY sequence DESC LIMIT ?",
        )?;
        query
            .query_map(params![session, limit], |row| row.get::<_, String>(0))?
            .filter_map(|row| match row {
                Ok(body) => serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|message| {
                        command_review::visible_request(&message).map(str::to_owned)
                    })
                    .map(Ok),
                Err(error) => Some(Err(error)),
            })
            .collect::<rusqlite::Result<_>>()?
    } else {
        history
            .iter()
            .rev()
            .filter_map(command_review::visible_request)
            .take(limit)
            .map(str::to_owned)
            .collect()
    };
    prior.reverse();
    prior.push(current.to_owned());
    Ok(prior)
}

pub(super) fn device_zone(zone: Option<&str>, offset: Option<i32>) -> jiff::tz::TimeZone {
    zone.filter(|zone| zone.len() <= 128 && *zone != "Local")
        .and_then(|zone| jiff::tz::TimeZone::get(zone).ok())
        .or_else(|| {
            offset
                .filter(|offset| (-840..=840).contains(offset))
                .and_then(|offset| jiff::tz::Offset::from_seconds(offset * 60).ok())
                .map(jiff::tz::TimeZone::fixed)
        })
        .unwrap_or_else(jiff::tz::TimeZone::system)
}

fn session_instructions(history: &[Value], config: &Value, english: bool) -> String {
    let saved = history
        .first()
        .filter(|entry| entry["Role"] == "system")
        .and_then(|entry| entry["Content"].as_str());
    let configured = config["instructions"].as_str().unwrap_or("");
    let (instructions, custom) =
        memory::without_legacy_memory(saved.unwrap_or(configured), configured);
    let instructions = if saved.is_some() {
        // Older sessions kept the generated interface language in their system prompt.
        Cow::Owned(
            instructions
                .split_inclusive('\n')
                .filter(|line| {
                    !matches!(
                        line.trim_end_matches(['\r', '\n']),
                        ENGLISH_REPLY | CHINESE_REPLY
                    )
                })
                .collect::<String>(),
        )
    } else {
        Cow::Borrowed(instructions)
    };
    let reply_language = if english {
        ENGLISH_REPLY
    } else {
        CHINESE_REPLY
    };
    // The current user message carries the device clock. Keep the system prefix stable.
    [instructions.as_ref(), custom, reply_language]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn wire_messages<'a>(
    history: &'a [Value],
    instructions: &'a str,
    current: &'a str,
    images: &'a [String],
    direct_images: bool,
    model: &Value,
    current_id: Option<&str>,
) -> Result<Vec<Message<'a>>, TurnError> {
    let current_images = if direct_images {
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?
    } else {
        Vec::new()
    };
    let mut messages = vec![Message::Text {
        role: "system",
        text: Cow::Borrowed(instructions),
        images: Vec::new(),
    }];
    let mut previews = replay_tool_previews(history, model, direct_images);
    for (index, message) in history.iter().enumerate() {
        if let Some(images) = previews.remove(&index) {
            messages.push(tool_preview_message(images));
        }
        let role = message["Role"].as_str().unwrap_or("");
        if role == "system" || is_legacy_tool_preview(message) {
            continue;
        }
        if current_id.is_some_and(|id| message["ID"].as_str() == Some(id)) {
            messages.push(Message::Text {
                role: "user",
                text: Cow::Borrowed(current),
                images: current_images.clone(),
            });
            continue;
        }
        let text = message["Content"].as_str().unwrap_or("");
        if role == "tool" {
            let call_id = message["ToolCallID"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| TurnError::invalid("会话工具结果缺少调用 ID"))?;
            let failed = message["sampling"]["toolFailed"]
                .as_bool()
                .unwrap_or_else(|| text.starts_with("错误：") || text.starts_with("Error: "));
            messages.push(Message::Result {
                call_id,
                text,
                failed,
            });
            continue;
        }
        if matches!(role, "user" | "assistant") {
            let raw_images = if message["Images"]
                .as_array()
                .is_some_and(|images| !images.is_empty())
            {
                &message["Images"]
            } else {
                &message["Shown"]["Images"]
            };
            let mut wire_text = Cow::Borrowed(text);
            let images = if direct_images {
                history_images(raw_images)?
            } else {
                if let Some(description) = message["visionDescription"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                {
                    wire_text = Cow::Owned(format!("{text}\n\n{description}"));
                } else if raw_images
                    .as_array()
                    .is_some_and(|images| !images.is_empty())
                    && !text.contains("[Description of the ")
                {
                    wire_text = Cow::Owned(format!(
                        "{text}\n\n[Earlier image attachments are unavailable to the current text-only model.]"
                    ));
                }
                Vec::new()
            };
            if let Some(transcript) = message["audioTranscript"].as_str() {
                wire_text = Cow::Owned(format!("{wire_text}\n\n{transcript}"));
            }
            if role == "assistant" && !images.is_empty() {
                return Err(TurnError::invalid("此 Rust 内核尚未接入助手图片历史续聊"));
            }
            if role == "assistant" {
                let calls =
                    serde_json::from_value::<Option<Vec<ToolCall>>>(message["ToolCalls"].clone())
                        .map_err(TurnError::internal)?
                        .unwrap_or_default();
                if !calls.is_empty() {
                    messages.push(Message::Calls {
                        text,
                        calls,
                        state: &message["providerState"],
                    });
                    continue;
                }
                if text.is_empty() {
                    continue;
                }
            }
            messages.push(Message::Text {
                role,
                text: wire_text,
                images,
            });
        }
    }
    if let Some(images) = previews.remove(&history.len()) {
        messages.push(tool_preview_message(images));
    }
    if current_id.is_none() {
        messages.push(Message::Text {
            role: "user",
            text: Cow::Borrowed(current),
            images: current_images,
        });
    }
    Ok(messages)
}

fn tool_preview_message(images: Vec<Image<'_>>) -> Message<'_> {
    Message::Text {
        role: "user",
        text: Cow::Borrowed(TOOL_PREVIEW_TEXT),
        images,
    }
}

fn history_images(images: &Value) -> Result<Vec<Image<'_>>, TurnError> {
    let Some(images) = images.as_array() else {
        return Ok(Vec::new());
    };
    let data = images
        .iter()
        .map(|image| image.as_str().ok_or("历史图片编码无效"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(TurnError::invalid)?;
    read_images(data.into_iter())
        .map_err(|error| TurnError::invalid(format!("历史图片无法读取：{error}")))
}
