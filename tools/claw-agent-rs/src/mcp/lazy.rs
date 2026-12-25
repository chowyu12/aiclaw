use super::*;

impl Mounted {
    async fn open_selected(&mut self, slots: Vec<Pending>) {
        if slots.is_empty() {
            return;
        }
        let mut tasks = tokio::task::JoinSet::new();
        let permit = Arc::new(tokio::sync::Semaphore::new(8));
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        for Pending {
            server,
            slot,
            oauth,
            ..
        } in slots
        {
            let permit = permit.clone();
            tasks.spawn(async move {
                let result = tokio::time::timeout_at(deadline, async {
                    let _permit = permit.acquire().await.map_err(|_| "MCP 启动已取消")?;
                    slot.acquire(&server, &oauth).await
                })
                .await
                .unwrap_or_else(|_| Err("MCP 启动超时".into()));
                (server, slot, result)
            });
        }
        while let Some(result) = tasks.join_next().await {
            let Ok((server, slot, result)) = result else {
                continue;
            };
            match result {
                Ok(connection) if !slot.is_retired() => self.add(server, slot, connection),
                Ok(_) => {}
                Err(error) => {
                    slot.invalidate();
                    self.status.insert(server.name().into(), error);
                }
            }
        }
        self.refresh().await;
    }
}

// A directory contains only the redacted model definitions and hashes of the full
// declarations. Connections, credentials and approval decisions stay session-local.
#[derive(Clone)]
pub(super) struct Directory {
    pub(super) mobile: Option<String>,
    pub(super) created: Instant,
    snapshot: Arc<Mutex<Option<Arc<Snapshot>>>>,
    share: bool,
}

impl Directory {
    pub(super) fn new(server: &Server) -> Self {
        Self {
            mobile: server.mobile_connection.clone(),
            created: Instant::now(),
            snapshot: Default::default(),
            share: !server.oauth,
        }
    }

    pub(super) fn fresh(&self) -> bool {
        let mut cached = self.snapshot.lock().unwrap();
        if cached.as_ref().is_some_and(|c| !c.valid()) {
            cached.take();
        }
        cached.is_some() || Arc::strong_count(&self.snapshot) > 1
    }
}

pub(super) struct Snapshot {
    pub(super) entries: Vec<Declaration>,
    bytes: usize,
    at: Instant,
    source: std::sync::Weak<Connection>,
    generation: u64,
}

pub(super) struct Declaration {
    pub(super) name: String,
    pub(super) definition: Arc<Value>,
    digest: Fingerprint,
}

impl Snapshot {
    fn valid(&self) -> bool {
        self.at.elapsed() < TOOL_CATALOG_TTL
            && self
                .source
                .upgrade()
                .is_none_or(|connection| connection.generation() == self.generation)
    }
}

pub(super) fn fingerprint(row: &Value, server: &Server) -> Fingerprint {
    let mut hash = Sha256::new();
    hash.update(row.to_string());
    if matches!(server.transport, Transport::Stdio) {
        let command = Path::new(server.command.trim());
        let executable = if command.components().count() > 1 {
            Some(command.to_owned())
        } else {
            let path = server
                .env
                .get("PATH")
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os("PATH"))
                .unwrap_or_default();
            std::env::split_paths(&path)
                .map(|p| p.join(command))
                .find(|p| p.is_file())
        };
        if let Some(path) = executable
            && let Ok(meta) = path.metadata()
        {
            hash.update(path.as_os_str().as_encoded_bytes());
            hash.update(meta.len().to_le_bytes());
            hash.update(format!("{:?}", meta.modified()));
        }
    }
    hash.finalize().into()
}

impl Slot {
    pub(super) fn invalidate(&self) {
        self.directory.snapshot.lock().unwrap().take();
    }

    fn cached(&self) -> Option<Arc<Snapshot>> {
        self.directory
            .snapshot
            .lock()
            .unwrap()
            .as_ref()
            .filter(|s| s.valid())
            .cloned()
    }
}

impl Binding {
    pub(super) fn snapshot(&self) -> Arc<Snapshot> {
        let connection = &self.connection;
        let catalog = connection.catalog.lock().unwrap();
        let snapshot = catalog
            .prepared
            .get_or_init(|| {
                let redactor = &connection.redactor;
                let label = redactor.text(&self.name);
                let entries: Vec<_> = catalog
                    .tools
                    .iter()
                    .map(|spec| {
                        let name =
                            function_name(&self.id, &label, &redactor.text(&spec.name), &spec.name);
                        let description =
                            redactor.text(spec.description.as_deref().unwrap_or_default());
                        let mut parameters = json!(spec.input_schema.as_ref());
                        redactor.value(&mut parameters);
                        let definition = Arc::new(
                            json!({"name":name,"description":description,"parameters":parameters}),
                        );
                        Declaration {
                            name,
                            definition,
                            digest: digest(spec),
                        }
                    })
                    .collect();
                let bytes = entries.iter().map(|e| e.definition.to_string().len()).sum();
                Arc::new(Snapshot {
                    entries,
                    bytes,
                    at: catalog.fetched_at,
                    generation: catalog.generation,
                    source: Arc::downgrade(connection),
                })
            })
            .clone();
        drop(catalog);
        if self.slot.directory.share
            && !self.slot.is_retired()
            && snapshot.valid()
            && snapshot.bytes <= 512 * 1024
        {
            let mut cached = self.slot.directory.snapshot.lock().unwrap();
            if cached.as_ref().is_none_or(|old| old.at < snapshot.at) {
                *cached = Some(snapshot.clone());
            }
        }
        snapshot
    }
}

fn digest(spec: &Tool) -> Fingerprint {
    Sha256::digest(json!(spec).to_string()).into()
}

pub(super) struct Pending {
    server: Server,
    slot: Arc<Slot>,
    oauth: oauth::Manager,
    label: String,
    visible: Option<Arc<Snapshot>>,
}

impl Pending {
    fn matches(&self, text: &str) -> bool {
        let label = self.label.to_lowercase();
        !label.is_empty()
            && text.match_indices(&label).any(|(start, _)| {
                let end = start + label.len();
                !text[..start].ends_with(|c: char| c.is_ascii_alphanumeric())
                    && !text[end..].starts_with(|c: char| c.is_ascii_alphanumeric())
            })
    }

    fn show_cached(&mut self) -> bool {
        if self.slot.live().is_some() {
            return false;
        }
        self.visible = self.slot.cached();
        self.visible.is_some()
    }
}

impl Mounted {
    pub(super) async fn defer(
        &mut self,
        slots: Vec<(Server, Arc<Slot>)>,
        oauth: oauth::Manager,
        request: Option<&str>,
    ) {
        let mut opening = Vec::new();
        let request = request.map(str::to_lowercase);
        for (server, slot) in slots {
            let filter = match server.redactor(None) {
                Ok(filter) => filter,
                Err(error) => {
                    self.status.insert(server.name().into(), error);
                    continue;
                }
            };
            let label = filter.text(server.name());
            // Dormant connections still need the same command output filtering.
            self.filters.insert(
                server.id.clone(),
                slot.live().map_or(filter, |c| c.redactor.clone()),
            );
            let mut item = Pending {
                server,
                slot,
                oauth: oauth.clone(),
                label,
                visible: None,
            };
            if request.is_none()
                || (item.matches(request.as_deref().unwrap_or("")) && !item.show_cached())
            {
                opening.push(item);
            } else {
                self.pending.push(item);
            }
        }
        // A tiny known catalog costs less than another model request. Never
        // start a process for this fast path, even if the request is unrelated.
        if opening.is_empty() && self.pending.iter().all(|item| item.visible.is_none()) {
            let mut budget = 1024usize;
            let mut count = 3usize;
            for item in &mut self.pending {
                if let Some(snapshot) = item.slot.cached()
                    && snapshot.bytes <= budget
                    && snapshot.entries.len() <= count
                {
                    budget -= snapshot.bytes;
                    count -= snapshot.entries.len();
                    item.visible = Some(snapshot);
                }
            }
        }
        self.open_selected(opening).await;
    }

    pub(super) fn cached_definitions(&self) -> impl Iterator<Item = Value> + '_ {
        self.pending
            .iter()
            .filter(|p| !p.slot.is_retired())
            .filter_map(|p| p.visible.as_ref())
            .flat_map(|s| s.entries.iter().map(|entry| (*entry.definition).clone()))
    }

    pub(super) fn refresh_pending(&mut self) -> bool {
        let mut changed = false;
        self.pending.retain_mut(|p| {
            if p.slot.is_retired() {
                changed = true;
                return false;
            }
            if p.visible.as_ref().is_some_and(|s| !s.valid()) {
                p.visible = None;
                changed = true;
            }
            true
        });
        changed
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn begin_sample(&mut self) {
        self.blocked.clear();
    }

    pub(crate) fn advertise(&self, mut tools: Vec<Value>) -> Vec<Value> {
        if !self.pending.is_empty()
            && let Some(search) = tools.iter_mut().find(|t| t["name"] == "tool_search")
        {
            let description = search["description"].as_str().unwrap_or_default();
            search["description"] = json!(format!("{description}{}", self.hint()));
        }
        tools
    }

    fn hint(&self) -> String {
        let mut labels = Vec::new();
        let mut bytes = 0;
        for item in &self.pending {
            if item.visible.is_some() || item.slot.is_retired() {
                continue;
            }
            let label = item
                .label
                .chars()
                .take(40)
                .map(|c| {
                    if c.is_alphanumeric() || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            bytes += label.len();
            if bytes > 256 {
                labels.push("…".into());
                break;
            }
            labels.push(label);
        }
        if labels.is_empty() {
            String::new()
        } else {
            format!(" MCP: {}.", labels.join(", "))
        }
    }

    pub(crate) fn stale(&self, name: &str) -> bool {
        self.blocked.contains(name)
    }

    // Resolve discovery and calls before dispatch; never issue tools/call here.
    pub(crate) async fn resolve(&mut self, name: &str, args: &str, fallback: bool) -> bool {
        if self.pending.is_empty() || self.tools.contains_key(name) {
            return false;
        }
        let query = match name {
            "tool_search" | "tool_describe" => {
                let Ok(input) = serde_json::from_str::<Value>(args) else {
                    return false;
                };
                let field = if name == "tool_search" {
                    "query"
                } else {
                    "name"
                };
                let text = input[field].as_str().unwrap_or("").trim();
                if text.is_empty() || text.len() > 512 {
                    return false;
                }
                text.to_lowercase()
            }
            "exec" => args.to_lowercase(),
            _ if name.starts_with("mcp__") => name.to_lowercase(),
            _ => return false,
        };
        let discovery = matches!(name, "tool_search" | "tool_describe");
        let selected = |p: &Pending| {
            p.matches(&query)
                || p.visible
                    .as_ref()
                    .is_some_and(|s| s.entries.iter().any(|e| e.name == name))
        };
        let any = self.pending.iter().any(selected);
        let all = !any
            && ((name == "tool_search" && (query == "mcp" || fallback))
                || (name == "exec"
                    && ["tool_search", "tool_describe", "all_tools", "mcp__"]
                        .iter()
                        .any(|s| query.contains(s)))
                || query.starts_with("mcp__"));
        let mut opening = Vec::new();
        let mut changed = false;
        let mut expected = Vec::new();
        for mut item in std::mem::take(&mut self.pending) {
            if item.slot.is_retired() {
                changed = true;
                continue;
            }
            if !(all || selected(&item)) || (discovery && item.visible.is_some()) {
                self.pending.push(item);
                continue;
            }
            changed = true;
            if discovery && item.show_cached() {
                self.pending.push(item);
            } else {
                if let Some(snapshot) = item.visible.take() {
                    expected.push(snapshot);
                }
                opening.push(item);
            }
        }
        self.open_selected(opening).await;
        for snapshot in expected {
            for entry in &snapshot.entries {
                if !self
                    .tools
                    .get(&entry.name)
                    .is_some_and(|t| digest(&t.spec) == entry.digest)
                {
                    self.blocked.insert(entry.name.clone());
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mobile_admission_is_offline_and_filters_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config::mobile(temp.path().join("mcp.json"), temp.path().join("db"));
        let references = json!({"docs":{"url":"https://unreachable.invalid/mcp","headers":{"Authorization":"Bearer fixture-secret"}}});
        let mut pending = config.mount_for("one", &references, Some("hello")).await;
        assert_eq!(pending.pending.len(), 1);
        assert!(pending.status.is_empty());
        assert!(pending.hint().contains("docs"));
        assert!(
            !pending
                .redact_command_output("fixture-secret".to_owned())
                .contains("fixture-secret")
        );
        assert!(
            !pending
                .resolve("tool_search", r#"{"query":"goal"}"#, false)
                .await
        );
        assert!(!pending.resolve("tool_search", "{}", true).await);
        config.close(Some("one"));
        assert!(pending.hint().is_empty());
        assert!(
            pending
                .resolve("tool_search", r#"{"query":"docs"}"#, true)
                .await
        );
        assert_eq!(pending.definitions().count(), 0);
    }

    #[test]
    fn executable_and_environment_changes_invalidate_the_key() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fixture");
        fs::write(&path, "v1").unwrap();
        let mut row =
            json!({"id":"srv","label":"srv","enabled":true,"transport":"stdio","command":path});
        let key = |row: &Value| fingerprint(row, &Server::parse(row).unwrap());
        let first = key(&row);
        fs::write(&path, "version two").unwrap();
        let second = key(&row);
        assert_ne!(first, second);
        row["env"] = json!({"TOKEN":"rotated-secret"});
        assert_ne!(second, key(&row));
    }

    #[test]
    fn expired_and_oauth_directories_are_not_shared() {
        let server=Server::parse(&json!({"id":"s","label":"s","transport":"http","url":"https://example.invalid","oauth":true,"enabled":true})).unwrap();
        let directory = Directory::new(&server);
        assert!(!directory.share);
        *directory.snapshot.lock().unwrap() = Some(Arc::new(Snapshot {
            entries: Vec::new(),
            bytes: 0,
            source: Default::default(),
            generation: 0,
            at: Instant::now() - TOOL_CATALOG_TTL,
        }));
        assert!(!directory.fresh());
        assert!(directory.snapshot.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cached_stdio_revalidates_annotations_before_dispatch_and_never_replays() {
        let home = tempfile::tempdir().unwrap();
        let trace = home.path().join("trace");
        let changed = home.path().join("changed");
        let config = Config::new(home.path().join("mcp.json"), home.path().join("oauth"));
        let script = r#"
echo start >> "$TRACE"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
    *'"method":"tools/list"'*)
      echo list >> "$TRACE"
      readonly=true
      if test -f "$CHANGED"; then readonly=false; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"lookup","description":"fixture-secret","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":%s}}]}}\n' "$id" "$readonly";;
    *'"method":"tools/call"'*) echo call >> "$TRACE"; exit 1;;
  esac
done
"#;
        let mut row = json!({"id":"one","label":"warehouse","enabled":true,"transport":"stdio","command":"/bin/sh","args":["-c",script],
            "env":{"TRACE":trace,"CHANGED":changed,"SECRET":"fixture-secret"}});
        config.write(&json!([row])).unwrap();
        let mut cold = config.mount_for("first", &Value::Null, Some("hello")).await;
        assert!(!trace.exists());
        assert!(
            cold.resolve("tool_search", r#"{"query":"warehouse"}"#, true)
                .await
        );
        let schema = cold.definitions().next().unwrap();
        let name = schema["name"].as_str().unwrap();
        assert!(!schema.to_string().contains("fixture-secret"));
        assert!(cold.get(name).unwrap().read_only());
        assert_eq!(fs::read_to_string(&trace).unwrap(), "start\nlist\n");
        config.close(Some("first"));
        let mut next = config
            .mount_for("second", &Value::Null, Some("use warehouse"))
            .await;
        assert_eq!(next.definitions().next(), Some(schema.clone()));
        assert!(next.get(name).is_none());
        assert_eq!(fs::read_to_string(&trace).unwrap(), "start\nlist\n");
        fs::write(&changed, "").unwrap();
        assert!(next.resolve(name, "{}", false).await);
        assert!(next.stale(name));
        assert!(!next.get(name).unwrap().read_only());
        next.begin_sample();
        assert!(!next.stale(name));
        assert!(!next.resolve(name, "{}", false).await);
        assert_eq!(
            fs::read_to_string(&trace).unwrap(),
            "start\nlist\nstart\nlist\n"
        );
        let mut pending = config.mount_for("third", &Value::Null, Some("hello")).await;
        row["enabled"] = json!(false);
        config.write(&json!([row])).unwrap();
        assert_eq!(pending.definitions().count(), 0);
        pending.resolve(name, "{}", false).await;
        assert!(pending.get(name).is_none());
        assert_eq!(
            fs::read_to_string(&trace).unwrap(),
            "start\nlist\nstart\nlist\n"
        );
    }
}
