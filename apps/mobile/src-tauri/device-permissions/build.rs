fn main() {
    tauri_plugin::Builder::new(&[
        "dictate",
        "record",
        "minimize",
        "speak",
        "silence",
        "inbox",
        "sharedfile",
        "ackshare",
    ])
    .android_path("android")
    .ios_path("ios")
    .build();
}
