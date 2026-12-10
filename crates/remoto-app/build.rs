fn main() {
    let version = std::env::var("REMOTO_BUILD_VERSION")
        .ok()
        .map(|s| s.trim().trim_start_matches('v').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=REMOTO_APP_VERSION={version}");
    println!("cargo:rerun-if-env-changed=REMOTO_BUILD_VERSION");

    #[cfg(target_os = "windows")]
    {
        let manifest = std::path::Path::new("app.manifest")
            .canonicalize()
            .expect("app.manifest not found");
        println!("cargo:rerun-if-changed=app.manifest");
        println!("cargo:rustc-link-arg-bin=RemotoControl=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=RemotoControl=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
