use crate::{
    call,
    options::{Mode, Options},
    terminal::{Console, safe},
};
use aiclaw_app_server::runtime::Runtime;
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Write},
    path::Path,
};

pub fn config(path: &Path) -> Result<Value, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(json!({})),
        Err(error) => return Err(format!("read CLI config: {error}")),
    };
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| "CLI config must be a JSON object")?;
    if !value.is_object() {
        return Err("CLI config must be a JSON object".into());
    }
    Ok(value)
}

fn catalog(runtime: &Runtime) -> Result<Vec<Value>, String> {
    Ok(call(runtime, "provider/list", json!({}))?["providers"]
        .as_array()
        .cloned()
        .unwrap_or_default())
}

fn models(provider: &Value) -> impl Iterator<Item = &str> {
    provider["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|entry| entry.split('#').next().unwrap_or_default().trim())
        .filter(|entry| !entry.is_empty())
}

fn usable(provider: &Value) -> bool {
    provider["enabled"] == true
        && (provider["apiKeySet"] == true || provider["apiKeyOptional"] == true)
}

pub fn choose_model(
    runtime: &Runtime,
    options: &Options,
    preferred: &Value,
) -> Result<Value, String> {
    if options.provider == 0 {
        let endpoint = env::var("AICLAW_BASE_URL").unwrap_or_default();
        let model = if options.model.is_empty() {
            env::var("AICLAW_MODEL").unwrap_or_default()
        } else {
            options.model.clone()
        };
        if !endpoint.trim().is_empty() && !model.trim().is_empty() {
            return Ok(json!({"model":model.trim(),"baseUrl":endpoint.trim()}));
        }
    }
    if options.app_db.is_none() {
        return Err(
            "set AICLAW_MODEL and AICLAW_BASE_URL when running without a model database".into(),
        );
    }
    let providers = catalog(runtime)?;
    let find = |id, model: &str| {
        providers
            .iter()
            .filter(|row| usable(row) && (id == 0 || row["id"] == id))
            .find_map(|row| {
                let name = if id > 0 && !model.is_empty() {
                    model
                } else {
                    models(row).find(|name| model.is_empty() || *name == model)?
                };
                Some(json!({"providerId":row["id"],"model":name}))
            })
    };
    if options.provider == 0 && options.model.is_empty() {
        let id = preferred["providerId"].as_i64().unwrap_or_default();
        let model = preferred["model"].as_str().unwrap_or_default();
        if id > 0 && !model.is_empty() && find(id, model).is_some() {
            let mut selected = preferred.clone();
            selected
                .as_object_mut()
                .expect("validated CLI config")
                .remove("mcpServers");
            return Ok(selected);
        }
    }
    find(options.provider, &options.model)
        .ok_or_else(|| "no matching model; configure one with aiclaw providers add".into())
}

pub async fn run(runtime: &Runtime, options: &Options, out: &Console) -> Result<(), String> {
    let action = options.args.first().map(String::as_str).unwrap_or_default();
    if options.mode == Mode::Config && options.args.as_slice() == ["show"] {
        let state = config(&options.config)?;
        return out.event(json!({
            "config":options.config,"provider_db":options.app_db.as_deref().unwrap_or(Path::new("")),
            "session_db":options.home.join("sessions.db"),"provider_id":state["providerId"].as_i64().unwrap_or_default(),
            "model":state["model"].as_str().unwrap_or_default()
        })).await;
    }
    if options.mode == Mode::Providers && action == "add" && options.args.len() == 2 {
        let key = env::var("AICLAW_LLM_KEY").unwrap_or_default();
        let models = options
            .models
            .split(',')
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .collect::<Vec<_>>();
        if models.is_empty() {
            return Err("--models requires at least one model ID".into());
        }
        let provider = call(
            runtime,
            "provider/create",
            json!({
                "name":options.args[1],"type":options.provider_type,"baseUrl":options.base_url,
                "apiKey":key.trim(),"models":models,"apiProtocol":options.api_protocol,
            }),
        )?;
        return out
            .write(
                false,
                format!(
                    "{}\t{}\n",
                    provider["id"],
                    safe(provider["name"].as_str().unwrap_or_default())
                ),
            )
            .await;
    }
    if options.args.len() != 1 {
        return Err(
            "use providers list, providers add, models list, models use or config show".into(),
        );
    }
    match (options.mode, action) {
        (Mode::Providers, "list") => {
            for provider in catalog(runtime)? {
                out.write(
                    false,
                    format!(
                        "{}\t{}\t{}\tenabled={}\tkey_set={}\n",
                        provider["id"],
                        safe(provider["name"].as_str().unwrap_or_default()),
                        safe(provider["type"].as_str().unwrap_or_default()),
                        provider["enabled"],
                        provider["apiKeySet"]
                    ),
                )
                .await?;
            }
            Ok(())
        }
        (Mode::Models, "list") => {
            for provider in catalog(runtime)? {
                for name in models(&provider) {
                    out.write(false, format!("{}\t{}\n", provider["id"], safe(name)))
                        .await?;
                }
            }
            Ok(())
        }
        (Mode::Models, "use") => {
            if options.provider <= 0 || options.model.trim().is_empty() {
                return Err("use aiclaw models use --provider ID --model MODEL".into());
            }
            if !catalog(runtime)?.iter().any(|row| {
                row["id"] == options.provider
                    && usable(row)
                    && models(row).any(|model| model == options.model)
            }) {
                return Err("model is not configured on an enabled provider".into());
            }
            let mut state = config(&options.config)?;
            state["providerId"] = json!(options.provider);
            state["model"] = json!(options.model);
            save(&options.config, &state).map_err(|error| format!("save CLI config: {error}"))?;
            out.write(
                false,
                format!("{}\t{}\n", options.provider, safe(&options.model)),
            )
            .await
        }
        _ => {
            Err("use providers list, providers add, models list, models use or config show".into())
        }
    }
}

fn save(path: &Path, config: &Value) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    crate::options::private_dir(directory)?;
    let mut draft = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut draft, config)?;
    writeln!(draft)?;
    draft.as_file().sync_all()?;
    draft.persist(path)?;
    Ok(())
}
