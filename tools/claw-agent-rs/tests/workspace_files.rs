use std::fs;

use aiclaw_app_server::runtime::Runtime;
use serde_json::{Value, json};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jR2kAAAAASUVORK5CYII=";

#[test]
fn desktop_files_browse_preview_and_resolve_within_the_session_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("project");
    let home = workspace.join("agent-private");
    for directory in [&home, &workspace.join("docs"), &workspace.join(".git")] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(workspace.join("docs/note.md"), "alpha").unwrap();
    fs::write(workspace.join("note.md"), "root note").unwrap();
    fs::write(workspace.join("other-note.txt"), "another").unwrap();
    fs::write(workspace.join(".git/note.md"), "git metadata").unwrap();
    fs::write(home.join("note.md"), "private application data").unwrap();
    fs::write(temp.path().join("outside.md"), "outside").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(temp.path(), workspace.join("escape")).unwrap();
    let runtime = Runtime::new(home, None);
    let session = call(
        &runtime,
        "session/start",
        json!({"workdir":workspace,"model":{"model":"test"}}),
    )["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let files = |method: &str, path: &str, query: &str| {
        call(
            &runtime,
            method,
            json!({"sessionId":session,"path":path,"query":query}),
        )
    };

    let root = fs::canonicalize(&workspace).unwrap();
    let listing = files("files/browse", "", "")["result"].clone();
    assert_eq!(listing["root"], json!(root));
    let names: Vec<_> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [".git", "docs", "note.md", "other-note.txt"]);
    assert_eq!(
        files("files/browse", "docs", "")["result"]["entries"][0]["path"],
        "docs/note.md"
    );
    let search = files("files/browse", "", "NOTE.MD")["result"].clone();
    assert_eq!(search["entries"].as_array().unwrap().len(), 2);
    assert_eq!(search["entries"][0]["path"], "docs/note.md");
    assert_eq!(search["entries"][1]["path"], "note.md");
    for path in [
        "../outside.md",
        "agent-private/note.md",
        "escape/outside.md",
    ] {
        assert!(files("files/preview", path, "")["error"].is_object());
    }
    assert!(files("files/browse", root.to_str().unwrap(), "")["error"].is_object());

    let preview = files("files/preview", "docs/../docs/note.md", "")["result"].clone();
    let path = root.join("docs/note.md");
    assert_eq!(preview["path"], json!(path));
    assert_eq!(preview["content"], "alpha");
    let recheck = || {
        call(
            &runtime,
            "files/preview",
            json!({"sessionId":session,"path":path,"version":preview["version"]}),
        )
    };
    assert_eq!(recheck()["result"], false);
    fs::write(&path, "omega").unwrap();
    assert_eq!(recheck()["result"]["content"], "omega");
    fs::write(workspace.join("binary.txt"), b"a\0b").unwrap();
    fs::write(workspace.join("large.txt"), vec![b'x'; 512 * 1024 + 1]).unwrap();
    for path in ["binary.txt", "large.txt"] {
        assert!(files("files/preview", path, "")["error"].is_object());
    }
    let outputs = call(
        &runtime,
        "files/existingOutputs",
        json!({"sessionId":session,
            "paths":["docs/note.md","docs","agent-private/note.md","../outside.md","docs/note.md"]
        }),
    );
    assert_eq!(outputs["result"], json!(["docs/note.md"]));

    let (target, open) = runtime
        .workspace_open_target(&session, "docs/note.md")
        .unwrap();
    assert_eq!(target, path);
    assert!(open);
    fs::write(workspace.join("script.command"), "#!/bin/sh\n").unwrap();
    assert!(
        !runtime
            .workspace_open_target(&session, "script.command")
            .unwrap()
            .1
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !runtime
                .workspace_open_target(&session, "docs/note.md")
                .unwrap()
                .1
        );
    }
    assert!(
        runtime
            .workspace_open_target(&session, "../outside.md")
            .is_err()
    );
    assert!(
        call(
            &runtime,
            "session/archive",
            json!({"sessionId":session,"archived":true})
        )["error"]
            .is_null()
    );
    assert!(files("files/preview", "docs/note.md", "")["error"].is_object());
}

#[test]
fn workspace_media_uses_verified_inline_types() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("project");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("photo.PNG"), STANDARD.decode(PNG).unwrap()).unwrap();
    fs::write(workspace.join("wrong.jpg"), STANDARD.decode(PNG).unwrap()).unwrap();
    fs::write(workspace.join("ignored.svg"), b"<svg/>").unwrap();
    fs::write(workspace.join("sound.wav"), b"RIFF\x04\x00\x00\x00WAVE").unwrap();
    let runtime = Runtime::new(temp.path().join("agent"), None);
    let session = call(
        &runtime,
        "session/start",
        json!({"workdir":workspace,"model":{"model":"test"}}),
    )["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let media = |path| {
        call(
            &runtime,
            "files/media",
            json!({"sessionId":session,"path":path}),
        )
    };
    assert_eq!(
        media("photo.PNG")["result"],
        json!({"kind":"image","dataUrl":format!("data:image/png;base64,{PNG}")})
    );
    assert_eq!(media("sound.wav")["result"]["kind"], "audio");
    assert!(media("wrong.jpg")["error"].is_object());
    assert!(media("ignored.svg")["error"].is_object());
}

fn call(runtime: &Runtime, method: &str, params: Value) -> Value {
    runtime
        .dispatch(
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
                .to_string()
                .as_bytes(),
        )
        .response
        .unwrap()
}
