use tauri::{
    plugin::{Builder, TauriPlugin},
    Runtime,
};

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_device_permissions);

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("device-permissions")
        .setup(|_, _api| {
            #[cfg(target_os = "android")]
            _api.register_android_plugin("com.aiclaw.permissions", "DevicePermissionsPlugin")?;
            #[cfg(target_os = "ios")]
            _api.register_ios_plugin(init_plugin_device_permissions)?;
            Ok(())
        })
        .build()
}
