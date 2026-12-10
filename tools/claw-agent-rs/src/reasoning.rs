use serde_json::Value;

pub(crate) fn wire_effort(
    model: &Value,
    effort: &str,
    explicit: bool,
) -> Result<Option<String>, String> {
    if !matches!(
        effort,
        "" | "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
    ) {
        return Err(format!("不支持的推理强度：{effort}"));
    }
    if effort.is_empty() {
        return Ok(None);
    }
    let reasoning = model["capabilities"]["reasoning"].as_str().unwrap_or("");
    let levels = model["capabilities"]["reasoningEfforts"]
        .as_str()
        .unwrap_or("");
    let accepts = levels.is_empty() || levels.split(',').any(|level| level == effort);
    let protocol = model["apiProtocol"].as_str().unwrap_or("");
    if !explicit
        && (reasoning != "supported" || !accepts || protocol == "gemini" && levels.is_empty())
    {
        return Ok(None);
    }
    if reasoning == "unsupported" || !accepts {
        return Err(format!("该模型不支持推理强度：{effort}"));
    }
    let extended = matches!(effort, "minimal" | "xhigh" | "max" | "ultra");
    let supported_protocol = matches!(protocol, "" | "chat-completions" | "responses")
        || protocol == "anthropic-messages" && matches!(effort, "max" | "xhigh")
        || protocol == "gemini" && effort == "minimal";
    if extended && (!supported_protocol || levels.is_empty()) {
        if !explicit {
            return Ok(None);
        }
        return Err("该模型路由未声明支持此推理强度".into());
    }
    Ok(Some(effort.to_owned()))
}
