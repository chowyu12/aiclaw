fn main() {
    tauri_plugin::Builder::new(&["dictate", "minimize", "speak", "silence", "inbox", "sharedfile", "ackshare"])
        .android_path("android")
        .ios_path("ios")
        .build();
}
