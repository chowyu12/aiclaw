use std::ffi::{c_char, CStr, CString};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, Manager};

static APP: OnceLock<AppHandle> = OnceLock::new();

extern "C" {
    fn MobileStart(
        home: *const c_char,
        cache: *const c_char,
        version: *const c_char,
        sink: extern "C" fn(*const c_char),
    ) -> *mut c_char;
    fn MobileSend(frame: *const c_char) -> *mut c_char;
    fn MobileStop();
    fn MobileReleaseURL(
        tag: *const c_char,
        backup: libc::c_int,
        url: *mut *mut c_char,
    ) -> *mut c_char;
    fn MobileReleaseTag(tag: *mut *mut c_char) -> *mut c_char;
}

extern "C" fn receive(value: *const c_char) {
    if let Some(app) = APP.get() {
        let frame = unsafe { CStr::from_ptr(value) }.to_string_lossy();
        let _ = app.emit_to("main", "kernel-frame", frame.as_ref());
    }
}

fn result(error: *mut c_char) -> Result<(), String> {
    if error.is_null() {
        return Ok(());
    }
    let message = unsafe { CStr::from_ptr(error) }
        .to_string_lossy()
        .into_owned();
    unsafe { libc::free(error.cast()) };
    Err(message)
}

#[tauri::command]
async fn kernel_start(app: AppHandle) -> Result<String, String> {
    let root = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    let home = root.join("private");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;
    let home = CString::new(home.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let cache = app.path().app_cache_dir().map_err(|e| e.to_string())?;
    let cache = CString::new(cache.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let version = CString::new(app.package_info().version.to_string()).unwrap();
    APP.get_or_init(|| app.clone());
    result(unsafe { MobileStart(home.as_ptr(), cache.as_ptr(), version.as_ptr(), receive) })?;
    Ok(workspace.to_string_lossy().into_owned())
}

#[tauri::command]
async fn kernel_send(frame: String) -> Result<(), String> {
    let frame = CString::new(frame).map_err(|e| e.to_string())?;
    result(unsafe { MobileSend(frame.as_ptr()) })
}

#[tauri::command]
async fn import_file(app: AppHandle, name: String, encoded: String) -> Result<String, String> {
    use base64::Engine;
    use std::io::Write;
    const LIMIT: usize = 25 * 1024 * 1024;
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || encoded.len() > LIMIT.div_ceil(3) * 4
    {
        return Err("Invalid file name or size".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("File exceeds 25 MiB".into());
    }
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("workspace");
    let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
    temp.write_all(&bytes).map_err(|e| e.to_string())?;
    let path = std::path::Path::new(&name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut candidate = name.clone();
    for index in 2..10000 {
        match temp.persist_noclobber(dir.join(&candidate)) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                temp = e.file;
                candidate = format!("{stem} ({index}){extension}");
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("同名附件过多".into())
}

fn workspace_dir(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("workspace"))
}

#[tauri::command]
async fn workspace_files(app: AppHandle) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(workspace_dir(&app)?).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && entry.file_type().map_err(|e| e.to_string())?.is_file() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[tauri::command]
async fn export_file(app: AppHandle, name: String) -> Result<bool, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use tauri_plugin_dialog::DialogExt;
    use tauri_plugin_fs::FsExt;
    let path = std::path::Path::new(&name);
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid filename")?;
    let mut source = if name.starts_with("generated/") {
        open_generated(&app, &name)?.0
    } else {
        if name.starts_with('.') || filename != name {
            return Err("Invalid workspace filename".into());
        }
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(workspace_dir(&app)?.join(path))
            .map_err(|e| e.to_string())?
    };
    if !source.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Expected a file".into());
    }
    let Some(destination) = app
        .dialog()
        .file()
        .set_file_name(filename)
        .blocking_save_file()
    else {
        return Ok(false);
    };
    let mut options = tauri_plugin_fs::OpenOptions::new();
    options.read(false).write(true).create(true).truncate(true);
    let mut dest = app
        .fs()
        .open(destination, options)
        .map_err(|e| e.to_string())?;
    std::io::copy(&mut source, &mut dest).map_err(|e| e.to_string())?;
    dest.sync_all().map_err(|e| e.to_string())?;
    Ok(true)
}

#[tauri::command]
async fn import_skill(app: AppHandle, text: String) -> Result<String, String> {
    use std::io::Write;
    if text.len() > 256 * 1024 || text.trim().is_empty() {
        return Err("技能为空或超过 256 KiB".into());
    }
    let root = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("private/skills");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let dir = tempfile::Builder::new()
        .prefix("skill-")
        .tempdir_in(root)
        .map_err(|e| e.to_string())?;
    let mut file = std::fs::File::create(dir.path().join("SKILL.md")).map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(dir.keep().to_string_lossy().into_owned())
}

fn open_generated(app: &AppHandle, name: &str) -> Result<(std::fs::File, &'static str), String> {
    use std::os::unix::{
        fs::OpenOptionsExt,
        io::{AsRawFd, FromRawFd},
    };
    let leaf = name
        .strip_prefix("generated/")
        .ok_or("Invalid media path")?;
    if leaf.starts_with('.') || leaf.contains('/') {
        return Err("Invalid media name".into());
    }
    let mime = match leaf.rsplit('.').next() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        _ => return Err("Unsupported media".into()),
    };
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(workspace_dir(&app)?.join("generated"))
        .map_err(|e| e.to_string())?;
    let leaf = CString::new(leaf).map_err(|e| e.to_string())?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    const MAX: u64 = 24 * 1024 * 1024;
    if !meta.is_file() || meta.len() > MAX {
        return Err("媒体文件过大或不可用".into());
    }
    Ok((file, mime))
}

#[tauri::command]
async fn generated_media(app: AppHandle, name: String) -> Result<String, String> {
    use base64::Engine;
    use std::io::Read;
    const MAX: u64 = 24 * 1024 * 1024;
    let (file, mime) = open_generated(&app, &name)?;
    let mut bytes = Vec::new();
    file.take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX {
        return Err("媒体文件过大".into());
    }
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

#[tauri::command]
async fn latest_release_tag() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let mut tag = std::ptr::null_mut();
        result(unsafe { MobileReleaseTag(&mut tag) })?;
        let version = unsafe { CStr::from_ptr(tag) }
            .to_string_lossy()
            .into_owned();
        unsafe { libc::free(tag.cast()) };
        Ok(version)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn open_release_page(app: AppHandle, tag: String, backup: bool) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let url = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let tag = CString::new(tag).map_err(|e| e.to_string())?;
        let mut url = std::ptr::null_mut();
        result(unsafe { MobileReleaseURL(tag.as_ptr(), i32::from(backup), &mut url) })?;
        let value = unsafe { CStr::from_ptr(url) }
            .to_string_lossy()
            .into_owned();
        unsafe { libc::free(url.cast()) };
        Ok(value)
    })
    .await
    .map_err(|e| e.to_string())??;
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::mobile_entry_point]
pub fn run() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_device_permissions::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            open_release_page,
            latest_release_tag,
            import_skill,
            generated_media,
            kernel_start,
            kernel_send,
            import_file,
            workspace_files,
            export_file
        ])
        .build(tauri::generate_context!())
        .expect("mobile app initialization failed")
        .run(|_, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                unsafe { MobileStop() }
            }
        });
}
