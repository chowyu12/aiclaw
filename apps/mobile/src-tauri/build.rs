fn main() {
    let target = std::env::var("TARGET").unwrap();
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let archive = root.join("native").join(&target);
    println!(
        "cargo:rerun-if-changed={}",
        archive
            .join(if target.contains("android") {
                "libagent.so"
            } else {
                "libagent.a"
            })
            .display()
    );
    println!("cargo:rustc-link-search=native={}", archive.display());
    let kind = if target.contains("android") {
        "dylib"
    } else {
        "static"
    };
    println!("cargo:rustc-link-lib={kind}=agent");
    if target.contains("apple-ios") {
        println!("cargo:rustc-link-lib=resolv");
        println!("cargo:rustc-link-lib=framework=Security");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
    tauri_build::build()
}
