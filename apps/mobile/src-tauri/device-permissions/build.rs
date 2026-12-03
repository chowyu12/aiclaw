fn main() {
    tauri_plugin::Builder::new(&["dictate", "minimize"])
        .android_path("android")
        .ios_path("ios")
        .build();
}
