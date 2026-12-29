use std::fs;

use super::*;

fn tools(workspace: &Path, home: &Path) -> Tools {
    Tools::new(
        jiff::tz::TimeZone::UTC,
        workspace.to_str().unwrap(),
        home,
        None,
        None,
        skills::Catalog::configured(&Value::Null),
        &Value::Null,
    )
}

fn call(tools: &Tools, name: &str, args: Value) -> Result<String, String> {
    tools.execute(
        &ToolCall {
            id: "fixture".into(),
            name: name.into(),
            arguments: args.to_string(),
        },
        &CancellationToken::new(),
        false,
    )
}

#[test]
fn desktop_external_reads_cover_files_directories_and_reusable_search_paths() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent");
    let project = temp.path().join("project");
    let library = temp.path().join("library");
    for path in [&home, &project, &library] {
        fs::create_dir(path).unwrap();
    }
    fs::write(project.join("local.txt"), "local marker").unwrap();
    let notes = library.join("notes.txt");
    fs::write(&notes, "external marker").unwrap();
    let private = library.join("private.txt");
    fs::write(&private, "private marker").unwrap();
    let doc = library.join("report.docx");
    let office = attachments::OfficeWrite::parse(
        "write_docx",
        &json!({"path":doc,"content":"# Outside report"}).to_string(),
    )
    .unwrap();
    fs::write(&doc, office.render(None).unwrap()).unwrap();
    let image = library.join("preview.png");
    image::RgbImage::from_pixel(2, 2, image::Rgb([40, 128, 220]))
        .save(&image)
        .unwrap();
    let audio = library.join("recording.wav");
    fs::write(&audio, b"RIFF\x04\0\0\0WAVE").unwrap();

    let sandbox = tools(&project, &home);
    assert!(call(&sandbox, "read_file", json!({"path":notes})).is_err());
    let desktop = sandbox.with_external_files(&home, None, &[private.clone()]);
    assert!(
        call(
            &desktop,
            "read_file",
            json!({"path":"../library/notes.txt"})
        )
        .unwrap()
        .contains("external marker")
    );
    let list = call(&desktop, "list_dir", json!({"path":library})).unwrap();
    assert!(list.contains("notes.txt"));
    assert!(!list.contains("private.txt"));
    assert!(call(&desktop, "read_file", json!({"path":private})).is_err());
    let matches = call(
        &desktop,
        "search_files",
        json!({"path":library,"pattern":"marker"}),
    )
    .unwrap();
    let absolute = fs::canonicalize(&notes).unwrap();
    assert_eq!(
        matches,
        format!("{}:1: external marker", absolute.display())
    );
    assert_eq!(
        call(
            &desktop,
            "search_files",
            json!({"path":notes,"pattern":"marker"})
        )
        .unwrap(),
        matches,
    );
    assert_eq!(
        call(&desktop, "search_files", json!({"pattern":"marker"})).unwrap(),
        "local.txt:1: local marker",
    );
    assert!(
        call(&desktop, "read_office", json!({"path":doc}))
            .unwrap()
            .contains("Outside report")
    );
    assert!(
        !desktop
            .view_image(&json!({"path":image}).to_string())
            .unwrap()
            .base64
            .is_empty()
    );
    assert!(desktop.read_audio(audio.to_str().unwrap()).is_ok());
}

#[cfg(unix)]
#[test]
fn desktop_external_aliases_respect_original_and_resolved_protected_paths() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input");
    let private = temp.path().join("private");
    for path in [&input, &private] {
        fs::create_dir(path).unwrap();
    }
    let secret = private.join("credential.txt");
    fs::write(&secret, "sensitive").unwrap();
    let allowed = input.join("allowed.txt");
    fs::write(&allowed, "ordinary file").unwrap();
    let private_link = temp.path().join("private-alias");
    std::os::unix::fs::symlink(&private, &private_link).unwrap();
    let leaf_link = input.join("linked.txt");
    std::os::unix::fs::symlink(&secret, &leaf_link).unwrap();
    let desktop = tools(&input, temp.path()).with_external_files(
        &temp.path().join("agent"),
        None,
        &[private_link.clone()],
    );
    assert!(
        call(
            &desktop,
            "read_file",
            json!({"path":private_link.join("credential.txt")})
        )
        .is_err()
    );
    assert!(call(&desktop, "read_file", json!({"path":secret})).is_err());
    assert!(call(&desktop, "read_file", json!({"path":leaf_link})).is_err());
    assert!(
        call(&desktop, "read_file", json!({"path":allowed}))
            .unwrap()
            .contains("ordinary file")
    );
}

#[test]
fn model_pages_resume_on_utf8_boundaries_and_respect_explicit_limits() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("project");
    fs::create_dir(&work).unwrap();
    let tools = tools(&work, &temp.path().join("private"));
    let rows = format!("{}\n", "中文".repeat(90)).repeat(50);
    fs::write(work.join("log.txt"), format!("skip\n{rows}")).unwrap();
    let mut args = json!({"path":"log.txt","offset":2});
    let mut result = String::new();
    loop {
        let page: Value = serde_json::from_str(&call(&tools, "read_file", args).unwrap()).unwrap();
        let text = page["text"].as_str().unwrap();
        assert!(!text.is_empty());
        if result.is_empty() {
            assert_eq!(text.len(), 8190);
        }
        result.push_str(text);
        let Some(next) = page["nextByteOffset"].as_u64() else { break };
        assert_eq!(next as usize, 5 + result.len());
        args = json!({"path":"log.txt","byte_offset":next});
    }
    assert_eq!(result, rows);
    let explicit = call(&tools, "read_file", json!({"path":"log.txt","offset":2,"limit":30})).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&explicit).unwrap()["text"], &rows[..30 * 541]);
    let search = json!({"pattern":"中文"});
    let hits = call(&tools, "search_files", search.clone()).unwrap();
    assert_eq!(hits.matches("log.txt:").count(), 20);
    assert!(hits.contains("上限"));
    let more = call(&tools, "search_files", json!({"pattern":"中文","max_results":30})).unwrap();
    assert_eq!(more.matches("log.txt:").count(), 30);
    for (name, input) in [("read_file", json!({"path":"log.txt"})), ("search_files", search)] {
        let nested = tools.execute(
            &ToolCall { id: "nested".into(), name: name.into(), arguments: input.to_string() },
            &CancellationToken::new(),
            true,
        ).unwrap();
        if name == "read_file" {
            assert_eq!(serde_json::from_str::<Value>(&nested).unwrap()["text"], format!("skip\n{rows}"));
        } else {
            assert_eq!(nested.matches("log.txt:").count(), 50);
        }
    }
}

#[test]
fn image_tool_catalog_excludes_stale_subscription_and_disabled_roles() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("app")).unwrap();
    let db = temp.path().join("app/providers.db");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.execute_batch("CREATE TABLE providers (id INTEGER, type TEXT, enabled INTEGER);
        INSERT INTO providers VALUES (1,'openai-compatible',0),(2,'chatgpt-plan',1),
          (3,'github-copilot',1),(4,'openai-compatible',1);").unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    for id in 1..=5 {
        let tools = Tools::new(
            jiff::tz::TimeZone::UTC, root.to_str().unwrap(), &temp.path().join("home"),
            Some(&db), None, skills::Catalog::configured(&Value::Null),
            &json!({"image":{"providerId":id,"model":"fixture"}}),
        );
        assert_eq!(tools.definitions(false).iter().any(|d| d["name"]=="generate_image"),id==4);
    }
}
