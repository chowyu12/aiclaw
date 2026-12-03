fn main() {
    tauri_plugin::Builder::new(&["dictate"])
        .android_path("android")
        .ios_path("ios")
        .build();
}
