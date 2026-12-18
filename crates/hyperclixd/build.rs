use std::{env, fs, path::PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let locales_dir = manifest_dir
        .join("../../ui/src/locales")
        .canonicalize()
        .expect("locate ui/src/locales");

    println!("cargo:rerun-if-changed={}", locales_dir.display());

    let mut files: Vec<(String, PathBuf)> = fs::read_dir(&locales_dir)
        .expect("read ui/src/locales")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            let code = path.file_stem()?.to_str()?.to_owned();
            Some((code, path))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::from("pub const LOCALE_FILES: &[(&str, &str)] = &[\n");
    for (code, path) in &files {
        println!("cargo:rerun-if-changed={}", path.display());
        let escaped = path
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        out.push_str(&format!("    ({code:?}, include_str!(\"{escaped}\")),\n"));
    }
    out.push_str("];\n");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("tray_locales.rs"), out).expect("write tray_locales.rs");
}
