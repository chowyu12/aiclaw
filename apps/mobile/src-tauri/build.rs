fn main() {
    let target = std::env::var("TARGET").unwrap();
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let archive = root.join("native").join(target);
    println!(
        "cargo:rerun-if-changed={}",
        archive.join("libagent.a").display()
    );
    println!("cargo:rustc-link-search=native={}", archive.display());
    println!("cargo:rustc-link-lib=static=agent");
    tauri_build::build()
}
