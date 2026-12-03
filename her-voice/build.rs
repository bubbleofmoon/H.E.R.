use std::path::PathBuf;

fn main() {
    let silk_root = PathBuf::from("vendor/silk");
    let src_dir = silk_root.join("src");
    let interface_dir = silk_root.join("interface");

    println!("cargo:rerun-if-changed={}", src_dir.display());
    println!("cargo:rerun-if-changed={}", interface_dir.display());

    let mut c_files: Vec<PathBuf> = std::fs::read_dir(&src_dir)
        .expect("read vendor/silk/src")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("c"))
        .collect();
    c_files.sort();
    assert!(!c_files.is_empty(), "no C sources found in vendor/silk/src");

    let mut build = cc::Build::new();
    build
        .include(&interface_dir)
        .include(&src_dir)
        .define("NO_ASSERTS", None)
        .warnings(false);

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        build.define("_CRT_SECURE_NO_DEPRECATE", None);
    }

    for file in &c_files {
        build.file(file);
    }

    build.compile("silk_v3");
}
