use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=TENON_WEB_ASSETS");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let mut entries = String::new();
    let mut bootstrap = String::new();
    if let Some(assets) = env::var_os("TENON_WEB_ASSETS") {
        let assets = Path::new(&assets);
        let manifest = assets.join("manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        let manifest = fs::read_to_string(manifest).expect("read packaged asset manifest");
        let names = manifest.lines().collect::<Vec<_>>();
        assert_eq!(names.len(), 3, "bootstrap, bindings and WASM required");
        for (name, extension) in names.into_iter().zip(["js", "js", "wasm"]) {
            let (digest, ext) = name.split_once('.').expect("content-hashed filename");
            assert_eq!(ext, extension);
            assert!(
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            );
            let source = assets.join(name);
            println!("cargo:rerun-if-changed={}", source.display());
            fs::copy(source, out.join(name)).expect("copy packaged asset");
            let path = format!("/assets/{name}");
            if bootstrap.is_empty() {
                bootstrap = path.clone();
            }
            let mime = if ext == "wasm" {
                "application/wasm"
            } else {
                "text/javascript"
            };
            entries.push_str(&format!(
                "({path:?}, {mime:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{name}\"))),\n"
            ));
        }
    }
    fs::write(out.join("web_assets.rs"),format!("const BOOTSTRAP:&str = {bootstrap:?};\nconst EMBEDDED: &[(&str,&str,&[u8])] = &[{entries}];\n")).expect("write web asset table");
}
