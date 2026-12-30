//! Only load the native component shipped in AIClaw's resource directory.
//! Swift metadata and system callbacks can outlive an operation. Keep the
//! library mapped until process exit, and clear all target state on interruption.
use aiclaw_app_server::computer::NativeFreefall;
use serde_json::{Value, json};
use std::{
    ffi::{CString, c_char},
    path::PathBuf,
};

type Request = unsafe extern "C" fn(i32, *const c_char, *mut u8, i32) -> i32;
#[cfg(target_os = "macos")]
const LIB: &str = "libAIClawFreefall.dylib";
#[cfg(target_os = "linux")]
const LIB: &str = "libaiclaw_freefall.so";
#[cfg(windows)]
const LIB: &str = "aiclaw_freefall.dll";

pub struct Embedded {
    library: Result<Request, String>,
}
impl Embedded {
    pub fn new(resources: Option<PathBuf>) -> Self {
        // A missing or incompatible optional component must not abort app startup.
        Self {
            library: Self::load(resources),
        }
    }
    fn load(resources: Option<PathBuf>) -> Result<Request, String> {
        #[cfg(target_os = "macos")]
        if objc2_foundation::NSProcessInfo::processInfo()
            .operatingSystemVersion()
            .majorVersion
            < 14
        {
            return Err("Freefall 需要 macOS 14 或更高版本。".into());
        }
        // SAFETY: fixed ABI, bundled absolute path only. Never search PATH.
        let call = unsafe {
            let path = resources
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("freefall").join(LIB))
                .ok_or("无法加载内置 Freefall，请检查系统版本和安装包。")?;
            let lib = libloading::Library::new(path)
                .map_err(|_| "无法加载内置 Freefall，请检查系统版本和安装包。")?;
            let call = *lib
                .get::<Request>(b"aiclaw_freefall_v1\0")
                .map_err(|_| "内置 Freefall 版本不匹配")?;
            std::mem::forget(lib);
            call
        };
        Ok(call)
    }
    #[cfg(target_os = "macos")]
    pub fn request_permission(&self) -> Result<(), String> {
        self.call(4, "", &mut []).map(|_| ())
    }

    fn call(&self, op: i32, arg: &str, data: &mut [u8]) -> Result<usize, String> {
        let request = self.library.clone()?;
        let arg = CString::new(arg).map_err(|_| "操作参数无效")?;
        // SAFETY: arguments remain valid for the synchronous call. Only
        // capture (1, 5) writes the output buffer. Status (0) returns flags.
        let result = unsafe { request(op, arg.as_ptr(), data.as_mut_ptr(), data.len() as i32) };
        match result {
            -5 => Err("支持 Linux X11，暂不支持 Wayland。".into()),
            -1 => Err("请为 AIClaw 开启辅助功能和屏幕录制权限。".into()),
            -2 => Err("无法读取目标应用，请确认应用正在运行且有可见窗口。".into()),
            -3 => Err("目标应用已变化或操作已停止，请重新观察。".into()),
            n if n >= 0 && (op == 0 || n as usize <= data.len()) => Ok(n as usize),
            _ => Err("Freefall 拒绝或未能完成后台操作，请重新观察。".into()),
        }
    }
}
impl NativeFreefall for Embedded {
    fn stabilize_capture(&self) -> bool {
        cfg!(target_os = "macos")
    }
    fn status(&self) -> Value {
        match self.call(0, "", &mut []) {
            Ok(bits) => {
                let mac = cfg!(target_os = "macos");
                let ready = !mac || bits & 3 == 3;
                json!({"available":ready,"loaded":true,"accessibility":mac.then_some(bits&1!=0),"screenCapture":mac.then_some(bits&2!=0),
                    "message":if ready{"内置 Freefall 已就绪。仅在批准后读取指定应用。"}else{"请为 AIClaw 开启辅助功能和屏幕录制权限。"}})
            }
            Err(error) => json!({"loaded":false,"available":false,"message":error}),
        }
    }
    fn capture(&self, app: &str) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; 16 << 20];
        let len = self.call(1, app, &mut bytes)?;
        bytes.truncate(len);
        Ok(bytes)
    }
    #[cfg(target_os = "macos")]
    fn task_capture(&self, app: &str) -> Result<(Vec<u8>, Vec<Value>), String> {
        let mut bytes = vec![0; 16 << 20];
        let len = self.call(5, app, &mut bytes)?;
        bytes.truncate(len);
        let invalid = "无效的 Freefall 控件数据";
        let size =
            u32::from_le_bytes(bytes.get(24..28).ok_or(invalid)?.try_into().unwrap()) as usize;
        if size > 512 * 1024 {
            return Err(invalid.into());
        }
        let rows: Vec<Value> = serde_json::from_slice(bytes.get(28..28 + size).ok_or(invalid)?)
            .map_err(|_| invalid)?;
        if rows.len() > 80 {
            return Err(invalid.into());
        }
        bytes.drain(24..28 + size);
        Ok((bytes, rows))
    }
    fn apply(&self, line: &str) -> Result<(), String> {
        self.call(2, line, &mut []).map(|_| ())
    }
    fn cancel(&self) {
        if self.library.is_ok() {
            let _ = self.call(3, "", &mut []);
        }
    }
}
