use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use super::{Provider, mutations, open, open_credential, read_provider};

const MODELS_DEV: &str = "https://models.dev/api.json";
const LITELLM_CDN: &str =
    "https://cdn.jsdelivr.net/gh/BerriAI/litellm@main/model_prices_and_context_window.json";
const LITELLM_RAW: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_BYTES: usize = 64 * 1024 * 1024;

static CACHE: Mutex<Option<(Instant, Arc<Catalog>)>> = Mutex::const_new(None);

#[derive(Clone, Copy, Default, PartialEq)]
struct Entry {
    roles: [bool; 4],
    context: u64,
    non_chat: bool,
    reasoning: bool,
    tools: bool,
}

impl Entry {
    fn merge(&mut self, other: Self) {
        for (role, added) in self.roles.iter_mut().zip(other.roles) {
            *role |= added;
        }
        self.context = self.context.max(other.context);
        self.non_chat |= other.non_chat;
        self.reasoning |= other.reasoning;
        self.tools |= other.tools;
    }

    fn roles(self) -> [bool; 4] {
        let mut roles = self.roles;
        roles[0] &= !self.non_chat;
        roles
    }

    fn capabilities(self) -> Value {
        let roles = self.roles();
        let mut result = Map::new();
        for (capability, supported) in [
            ("vision", roles[0]),
            ("audioInput", roles[1]),
            ("reasoning", self.reasoning),
            ("tools", self.tools),
        ] {
            if supported {
                result.insert(capability.into(), json!("supported"));
            }
        }
        if self.context > 0 {
            result.insert("contextWindow".into(), json!(self.context));
        }
        Value::Object(result)
    }
}

#[derive(Default)]
struct Catalog {
    entries: HashMap<String, Entry>,
    note: String,
}

fn model_suffix(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

impl Catalog {
    fn add(&mut self, model: &str, entry: Entry) {
        let key = model.trim().to_lowercase();
        if key.is_empty() {
            return;
        }
        let suffix = model_suffix(&key).trim();
        if suffix != key && !suffix.is_empty() {
            self.entries.entry(suffix.into()).or_default().merge(entry);
        }
        self.entries.entry(key).or_default().merge(entry);
    }

    fn lookup(&self, model: &str) -> Option<Entry> {
        let key = model.trim().to_lowercase();
        self.entries
            .get(&key)
            .or_else(|| self.entries.get(model_suffix(&key).trim()))
            .copied()
    }

    fn merge_models_dev(&mut self, data: &Map<String, Value>) {
        for provider in data.values() {
            let Some(models) = provider["models"].as_object() else {
                continue;
            };
            for (key, model) in models.iter().filter(|(_, model)| model.is_object()) {
                let input = &model["modalities"]["input"];
                let output = &model["modalities"]["output"];
                let entry = Entry {
                    roles: [
                        has_modality(input, "image"),
                        has_modality(input, "audio"),
                        has_modality(output, "audio"),
                        has_modality(output, "image"),
                    ],
                    context: model["limit"]["context"].as_u64().unwrap_or(0),
                    reasoning: model["reasoning"] == true,
                    tools: model["tool_call"] == true,
                    ..Entry::default()
                };
                if entry == Entry::default() {
                    continue;
                }
                self.add(key, entry);
                if let Some(id) = model["id"].as_str() {
                    self.add(id, entry);
                }
            }
        }
    }

    fn merge_litellm(&mut self, data: &Map<String, Value>) {
        for (name, model) in data {
            if name == "sample_spec" || !model.is_object() {
                continue;
            }
            let mode = model["mode"].as_str().unwrap_or("").to_ascii_lowercase();
            let (non_chat, roles) = match mode.as_str() {
                "image_generation" | "image_edit" => (true, [false, false, false, true]),
                "audio_speech" => (true, [false, false, true, false]),
                "audio_transcription" => (true, [false, true, false, false]),
                "video_generation" | "embedding" | "rerank" | "moderation" | "completion" => {
                    (true, [false; 4])
                }
                _ => (
                    false,
                    [
                        model["supports_vision"] == true,
                        model["supports_audio_input"] == true,
                        model["supports_audio_output"] == true,
                        false,
                    ],
                ),
            };
            let entry = Entry {
                roles,
                non_chat,
                context: model["max_input_tokens"].as_u64().unwrap_or(0),
                reasoning: model["supports_reasoning"] == true,
                tools: model["supports_function_calling"] == true,
            };
            if entry != Entry::default() {
                self.add(name, entry);
            }
        }
    }
}

fn has_modality(value: &Value, modality: &str) -> bool {
    value.as_array().is_some_and(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .any(|item| item.eq_ignore_ascii_case(modality))
    })
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Map<String, Value>, String> {
    let mut response = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| "连接失败")?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "读取失败")? {
        if raw.len() + chunk.len() > MAX_BYTES {
            return Err("目录超过 64 MiB".into());
        }
        raw.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&raw).map_err(|_| "目录格式错误".into())
}

async fn load() -> Result<Arc<Catalog>, String> {
    let mut cache = CACHE.lock().await;
    if let Some((saved, catalog)) = cache.as_ref() {
        if saved.elapsed() < CACHE_TTL {
            return Ok(catalog.clone());
        }
    }
    let client = crate::http_client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|_| "无法初始化公共模型目录客户端")?;
    let (models_dev, litellm) = tokio::join!(download(&client, MODELS_DEV), async {
        match download(&client, LITELLM_CDN).await {
            Ok(data) => Ok(data),
            Err(cdn) => download(&client, LITELLM_RAW)
                .await
                .map_err(|raw| format!("{cdn} / {raw}")),
        }
    });
    let mut catalog = Catalog::default();
    let mut warnings = Vec::new();
    match models_dev {
        Ok(data) => catalog.merge_models_dev(&data),
        Err(error) => warnings.push(format!("models.dev：{error}")),
    }
    match litellm {
        Ok(data) => catalog.merge_litellm(&data),
        Err(error) => warnings.push(format!("LiteLLM：{error}")),
    }
    if catalog.entries.is_empty() {
        return Err(format!("公共模型目录无可用数据 {}", warnings.join("；")));
    }
    catalog.note = warnings.join("；");
    let catalog = Arc::new(catalog);
    if warnings.is_empty() {
        *cache = Some((Instant::now(), catalog.clone()));
    }
    Ok(catalog)
}

pub(crate) async fn auto_mark(app_db: Option<PathBuf>, id: i64) -> Result<Value, String> {
    let path = app_db.ok_or("模型服务配置库未启用")?;
    let db = path.clone();
    let (previous, credential) = tokio::task::spawn_blocking(move || {
        let provider = get_provider(&open(&db)?, id)?;
        let credential = open_credential(&db, &provider.stored_key)?;
        Ok::<_, String>((provider, credential))
    })
    .await
    .map_err(|_| "读取模型服务配置失败")??;
    let catalog = load().await?;
    tokio::task::spawn_blocking(move || save(&path, previous, &credential, &catalog))
        .await
        .map_err(|_| "保存公共模型能力失败")?
}

fn get_provider(db: &Connection, id: i64) -> Result<Provider, String> {
    db.query_row("SELECT * FROM providers WHERE id=?", [id], read_provider)
        .optional()
        .map_err(|_| "读取模型服务配置失败")?
        .ok_or_else(|| format!("模型服务不存在（id={id}）"))
}

fn has_role_hint(model: &str) -> bool {
    let name = model_suffix(model).to_lowercase();
    [
        "-tts",
        "tts-",
        "speech-0",
        "text-to-speech",
        "-asr",
        "asr-",
        "whisper",
        "transcribe",
        "speech-to-text",
        "-image",
        "image-",
        "imagen",
        "dall-e",
        "flux",
        "wan2",
        "stable-diffusion",
        "z-image",
        "-vl",
        "vision",
    ]
    .iter()
    .any(|hint| name.contains(hint))
}

fn save(
    path: &Path,
    previous: Provider,
    credential: &str,
    catalog: &Catalog,
) -> Result<Value, String> {
    let mut db = mutations::open_write(path, false)?;
    let save_error = |_| "保存公共模型能力失败".to_owned();
    let changed = || "模型服务配置已变化，请重新检测模型能力".to_owned();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(save_error)?;
    let mut current = get_provider(&tx, previous.id).map_err(|_| changed())?;
    let current_key = open_credential(path, &current.stored_key).map_err(|_| changed())?;
    if current != previous || current_key != credential {
        return Err(changed());
    }
    mutations::ensure_columns(&tx)?;

    let mut matched = 0;
    let mut unmatched = 0;
    let mut guessed = 0;
    let mut supplemental = Map::new();
    for model in &mut current.models {
        let (name, context, mut roles) = mutations::split_model(model);
        if let Some(entry) = catalog.lookup(name) {
            matched += 1;
            for (role, added) in roles.iter_mut().zip(entry.roles()) {
                *role |= added;
            }
            supplemental.insert(name.into(), entry.capabilities());
            *model = mutations::format_model(name.into(), context.max(entry.context), roles);
        } else if has_role_hint(name) {
            guessed += 1;
        } else {
            unmatched += 1;
        }
    }
    let mut metadata = current.catalog_metadata(credential);
    metadata["supplemental"] = Value::Object(supplemental);
    metadata["supplementalAt"] = json!(Utc::now().timestamp_millis());
    tx.execute(
        "UPDATE providers SET models=?, model_metadata=? WHERE id=?",
        params![
            json!(current.models).to_string(),
            metadata.to_string(),
            current.id
        ],
    )
    .map_err(save_error)?;
    tx.commit().map_err(save_error)?;
    current.metadata = metadata;
    Ok(json!({
        "provider": current.public_view(path),
        "matched": matched,
        "unmatched": unmatched,
        "guessed": guessed,
        "note": catalog.note,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marking_preserves_saved_models_endpoint_metadata_and_user_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let provider = mutations::create(
            Some(&path),
            json!({
                "name":"Fixture","baseUrl":"https://example.com/v1","apiKey":"fixture-secret",
                "models":["proxy/chat@4000","paint","speak","listen","legacy-whisper","named-private"],
                "capabilityOverrides":{"proxy/chat":{"tools":"unsupported"}}
            }),
        )
        .unwrap();
        let id = provider["id"].as_i64().unwrap();
        let db = open(&path).unwrap();
        let before = get_provider(&db, id).unwrap();
        let mut metadata = before.catalog_metadata("fixture-secret");
        metadata["models"] = json!({"proxy/chat":{"vision":"unsupported"}});
        mutations::open_write(&path, false)
            .unwrap()
            .execute(
                "UPDATE providers SET model_metadata=? WHERE id=?",
                params![metadata.to_string(), id],
            )
            .unwrap();

        let mut catalog = Catalog::default();
        let models_dev = json!({"vendor":{"models":{
            "chat": {"id":"vendor/chat","modalities":{"input":["image"]},"limit":{"context":2000}},
            "paint": {"modalities":{"input":["image"]}},
            "named-private": {}
        }}});
        catalog.merge_models_dev(models_dev.as_object().unwrap());
        let litellm = json!({
            "vendor/chat": {"supports_function_calling":true,"supports_reasoning":true,"max_input_tokens":3000},
            "paint": {"mode":"image_edit","supports_vision":true},
            "speak": {"mode":"audio_speech"},
            "listen": {"mode":"audio_transcription"}
        });
        catalog.merge_litellm(litellm.as_object().unwrap());

        assert!(save(&path, before, "fixture-secret", &catalog).is_err());
        let previous = get_provider(&db, id).unwrap();
        let result = save(&path, previous, "fixture-secret", &catalog).unwrap();
        assert_eq!(result["matched"], 4);
        assert_eq!(result["guessed"], 1);
        assert_eq!(result["unmatched"], 1);
        assert_eq!(
            result["provider"]["models"],
            json!([
                "proxy/chat#vision@4000",
                "paint#image",
                "speak#tts",
                "listen#stt",
                "legacy-whisper",
                "named-private"
            ])
        );
        let route = &result["provider"]["modelRoutes"]["proxy/chat"];
        assert_eq!(route["capabilities"]["vision"], "unsupported");
        assert_eq!(route["evidence"]["vision"]["source"], "endpoint");
        assert_eq!(route["capabilities"]["reasoning"], "supported");
        assert_eq!(route["evidence"]["reasoning"]["source"], "public-catalog");
        assert_eq!(route["capabilities"]["tools"], "unsupported");
        assert_eq!(route["evidence"]["tools"]["source"], "user");
        assert_eq!(
            result["provider"]["modelRoutes"]["listen"]["capabilities"]["audioInput"],
            "supported"
        );
        assert!(!result.to_string().contains("fixture-secret"));
        assert_eq!(
            get_provider(&db, id).unwrap().metadata["models"],
            metadata["models"]
        );
    }

    #[tokio::test]
    #[ignore = "reaches public model catalogs"]
    async fn live_public_catalog_sync_marks_configured_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let provider = mutations::create(
            Some(&path),
            json!({
                "name":"Fixture","baseUrl":"https://example.com/v1","apiKey":"fixture-secret",
                "models":["gpt-4o","whisper-1","tts-1","dall-e-3"]
            }),
        )
        .unwrap();
        let result = auto_mark(Some(path), provider["id"].as_i64().unwrap())
            .await
            .unwrap();
        assert_eq!(result["note"], "");
        assert_eq!(result["matched"], 4);
        for (model, role) in ["vision", "stt", "tts", "image"].iter().enumerate() {
            let mark = result["provider"]["models"][model].as_str().unwrap();
            assert!(mark.contains(role), "{mark} should have role {role}");
        }
    }
}
