use std::ffi::{c_char, CStr, CString};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, Manager};

static APP: OnceLock<AppHandle> = OnceLock::new();

extern "C" {
    fn MobileStart(
        home: *const c_char,
        version: *const c_char,
        sink: extern "C" fn(*const c_char),
    ) -> *mut c_char;
    fn MobileSend(frame: *const c_char) -> *mut c_char;
    fn MobileStop();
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
    let version = CString::new(app.package_info().version.to_string()).unwrap();
    APP.get_or_init(|| app.clone());
    result(unsafe { MobileStart(home.as_ptr(), version.as_ptr(), receive) })?;
    Ok(workspace.to_string_lossy().into_owned())
}

#[tauri::command]
async fn kernel_send(frame: String) -> Result<(), String> {
    let frame = CString::new(frame).map_err(|e| e.to_string())?;
    result(unsafe { MobileSend(frame.as_ptr()) })
}

#[tauri::command]
async fn import_text(app: AppHandle, name: String, text: String) -> Result<(), String> {
    use std::io::Write;
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || text.len() > 2 * 1024 * 1024
    {
        return Err("Invalid file name or size".into());
    }
    let path = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("workspace")
        .join(name);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

#[tauri::mobile_entry_point]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            kernel_start,
            kernel_send,
            import_text
        ])
        .build(tauri::generate_context!())
        .expect("mobile app initialization failed")
        .run(|_, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                unsafe { MobileStop() }
            }
        });
}
