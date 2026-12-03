use super::{BINDGEN, Result, WASM_TARGET, output};
use flate2::{Compression, GzBuilder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tar::{Builder, Header};

#[derive(Default)]
pub(super) struct Inputs {
    ids: BTreeSet<String>,
    pub executable: Option<PathBuf>,
}
pub(super) fn capture(command: &mut Command) -> Result<Inputs> {
    let mut child = command
        .arg("--message-format=json-render-diagnostics")
        .stdout(Stdio::piped())
        .spawn()?;
    let mut inputs = Inputs::default();
    let records = (|| -> Result<()> {
        for line in BufReader::new(child.stdout.take().ok_or("missing Cargo output")?).lines() {
            let message: Value = serde_json::from_str(&line?)?;
            if message["reason"] == "compiler-artifact" {
                inputs.ids.insert(field(&message, "package_id")?.into());
                if message["target"]["name"] == "tenon"
                    && let Some(path) = message["executable"].as_str()
                {
                    inputs.executable = Some(path.into());
                }
            }
        }
        Ok(())
    })();
    if !child.wait()?.success() {
        return Err(format!("{command:?} failed").into());
    }
    records?;
    Ok(inputs)
}
pub(super) struct Build<'a> {
    pub root: &'a Path,
    pub dist: &'a Path,
    pub binary: &'a Path,
    pub profile: &'a str,
    pub cargo: &'a OsStr,
    pub native: &'a Inputs,
    pub wasm: &'a Inputs,
    pub elapsed: Duration,
}
fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("missing {key} in Cargo metadata").into())
}
fn hash_file(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}
fn command_line(command: &mut Command) -> Result<String> {
    Ok(String::from_utf8(output(command)?.stdout)?.trim().into())
}
fn provenance(root: &Path) -> Result<Value> {
    // CI checks out a GitHub-provided archive for SHA-256 repositories.
    if root.join(".git").exists() {
        let commit = command_line(Command::new("git").args(["rev-parse", "HEAD"]))?;
        let dirty = !command_line(Command::new("git").args([
            "status",
            "--porcelain",
            "--untracked-files=normal",
        ]))?
        .is_empty();
        return Ok(json!({"kind":"git","commit":commit,"dirty":dirty}));
    }
    let sha = env::var("GITHUB_SHA")
        .ok()
        .filter(|x| matches!(x.len(), 40 | 64) && x.bytes().all(|b| b.is_ascii_hexdigit()));
    let archive = env::var_os("RUNNER_TEMP")
        .map(PathBuf::from)
        .map(|p| p.join("source.tar.gz"))
        .filter(|p| p.is_file())
        .map(|p| hash_file(&p))
        .transpose()?;
    Ok(
        json!({"kind":"source-archive","reported_commit":sha,"dirty":Value::Null,"archive_sha256":archive}),
    )
}
fn archive_checksum<'a>(lock: &'a toml::Value, p: &Value) -> Result<Option<&'a str>> {
    let Some(source) = p["source"].as_str() else {
        return Ok(None);
    };
    let name = field(p, "name")?;
    let version = field(p, "version")?;
    let record = lock["package"]
        .as_array()
        .ok_or("invalid lockfile")?
        .iter()
        .find(|r| {
            r["name"].as_str() == Some(name)
                && r["version"].as_str() == Some(version)
                && r.get("source").and_then(|v| v.as_str()) == Some(source)
        })
        .ok_or("compiled package missing from lockfile")?;
    Ok(record.get("checksum").and_then(|v| v.as_str()))
}
fn notice_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "LICENSE",
        "LICENCE",
        "COPYING",
        "NOTICE",
        "COPYRIGHT",
        "AUTHORS",
        "CREDITS",
        "UNLICENSE",
    ]
    .iter()
    .any(|prefix| {
        upper == *prefix
            || upper
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with(['.', '-', '_']))
    }) || upper.ends_with(".LICENSE")
}
fn notices(
    dir: &Path,
    root: &Path,
    in_licenses: bool,
    files: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let ty = entry.file_type()?;
        let path = entry.path();
        if ty.is_dir() {
            if name.starts_with('.') || name == "target" {
                continue;
            }
            notices(
                &path,
                root,
                in_licenses
                    || matches!(
                        name.to_ascii_lowercase().as_str(),
                        "license" | "licenses" | "licences"
                    ),
                files,
            )?;
        } else if (ty.is_file() || ty.is_symlink())
            && (in_licenses || notice_name(&name))
            && path.is_file()
        {
            let resolved = path.canonicalize()?;
            if !resolved.starts_with(root) {
                return Err(format!("notice outside crate: {path:?}").into());
            }
            files.insert(path);
        }
    }
    Ok(())
}
struct Inventory {
    components: Vec<Value>,
    notices: Vec<u8>,
    undocumented: Vec<String>,
}
fn inventory(build: &Build<'_>, meta: &Value, lock: &toml::Value) -> Result<Inventory> {
    let mut inventory = Inventory {
        components: vec![],
        notices: b"Tenon distribution: compiled Cargo inputs and upstream notices\n".to_vec(),
        undocumented: vec![],
    };
    let mut packages = BTreeMap::new();
    for pkg in meta["packages"]
        .as_array()
        .ok_or("invalid package metadata")?
    {
        packages.insert(field(pkg, "id")?, pkg);
    }
    let mut ids = build.native.ids.union(&build.wasm.ids).collect::<Vec<_>>();
    ids.sort_by_key(|id| {
        packages
            .get(id.as_str())
            .map(|p| (p["name"].as_str(), p["version"].as_str()))
    });
    for id in ids {
        let pkg = *packages
            .get(id.as_str())
            .ok_or("compiled package missing from metadata")?;
        let name = field(pkg, "name")?;
        let version = field(pkg, "version")?;
        let src = pkg["source"].as_str();
        let reference = if src.is_some() {
            format!("pkg:cargo/{name}@{}", version.replace('+', "%2B"))
        } else {
            format!("tenon-workspace:{name}@{version}")
        };
        let mut scopes = Vec::new();
        if build.native.ids.contains(id) {
            scopes.push("native");
        }
        if build.wasm.ids.contains(id) {
            scopes.push("embedded-wasm");
        }
        let mut component = json!({"type":"library","bom-ref":reference,"name":name,"version":version,
            "properties":[{"name":"tenon:compiled-for","value":scopes.join(",")}]});
        if src == Some("registry+https://github.com/rust-lang/crates.io-index") {
            component["purl"] = json!(reference);
        }
        if let Some(checksum) = archive_checksum(lock, pkg)? {
            component["hashes"] = json!([{"alg":"SHA-256","content":checksum}]);
        }
        let license = pkg["license"].as_str().filter(|l| !l.is_empty());
        if let Some(license) = license {
            component["licenses"] = json!([{"expression":license.replace('/'," OR ")}]);
        }
        let root = Path::new(field(pkg, "manifest_path")?)
            .parent()
            .ok_or("missing manifest directory")?
            .canonicalize()?;
        let mut files = BTreeSet::new();
        let notice_root = if src.is_some() {
            notices(&root, &root, false, &mut files)?;
            root.as_path()
        } else {
            files.insert(build.root.join("LICENSE"));
            build.root
        };
        if let Some(path) = pkg["license_file"].as_str() {
            let path = root.join(path).canonicalize()?;
            if !path.starts_with(&root) {
                return Err(format!("license path outside {name}").into());
            }
            files.insert(path);
        }
        let handle = &mut inventory.notices;
        writeln!(
            handle,
            "\n====================\n{name} {version}\nDeclared license: {}\nCompiled for: {}",
            license.unwrap_or("not declared"),
            scopes.join(", ")
        )?;
        if let Some(repo) = pkg["repository"].as_str() {
            writeln!(handle, "Repository: {repo}")?;
        }
        if files.is_empty() {
            writeln!(handle, "No notice file identified in the package.")?;
            inventory.undocumented.push(format!("{name}@{version}"));
        }
        for path in files {
            let file = path
                .strip_prefix(notice_root)?
                .to_str()
                .ok_or("invalid notice path")?;
            let bytes = fs::read(&path)?;
            writeln!(handle, "\n--- {file} ---")?;
            handle.write_all(&bytes)?;
            writeln!(handle)?;
        }
        inventory.components.push(component);
    }
    Ok(inventory)
}
fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut out = fs::File::create(path)?;
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}
fn member(
    archive: &mut Builder<impl Write>,
    name: &str,
    reader: impl Read,
    len: u64,
    mode: u32,
) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_size(len);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    archive.append_data(&mut header, format!("tenon/{name}"), reader)?;
    Ok(())
}
fn add_directory(
    root: &Path,
    relative: &Path,
    files: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            add_directory(root, &path, files)?;
        } else if ty.is_file() {
            files.insert(
                path.to_str().ok_or("invalid packaged path")?.into(),
                entry.path(),
            );
        } else {
            return Err(
                format!("unexpected link or device in distribution input: {path:?}").into(),
            );
        }
    }
    Ok(())
}
pub(super) fn package(build: Build<'_>) -> Result<PathBuf> {
    let meta: Value = serde_json::from_slice(
        &output(Command::new(build.cargo).args([
            "metadata",
            "--offline",
            "--locked",
            "--format-version",
            "1",
        ]))?
        .stdout,
    )?;
    let lockfile = build.root.join("Cargo.lock");
    let lock: toml::Value = toml::from_str(&fs::read_to_string(&lockfile)?)?;
    let app = meta["packages"]
        .as_array()
        .and_then(|ps| {
            ps.iter()
                .find(|p| p["name"] == "tenon" && p["source"].is_null())
        })
        .ok_or("tenon package missing")?;
    let version = field(app, "version")?;
    let license = field(app, "license")?;
    let rustc = command_line(
        Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())).arg("-vV"),
    )?;
    let host = rustc
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .ok_or("rustc host missing")?;
    let binary_hash = hash_file(build.binary)?;
    let inventory = inventory(&build, &meta, &lock)?;
    let out = build.dist.join("packages").join(build.profile).join(host);
    fs::create_dir_all(&out)?;
    let stage = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(&out)?;
    let path = stage.path();
    let component = json!({"type":"application","bom-ref":"tenon-distribution","name":"tenon","version":version,"licenses":[{"expression":license}],"hashes":[{"alg":"SHA-256","content":binary_hash}],"properties":[{"name":"tenon:target","value":host}]});
    write_json(
        &path.join("SBOM.cdx.json"),
        &json!({"bomFormat":"CycloneDX","specVersion":"1.6","version":1,"metadata":{
        "component":component,"tools":{"components":[{"type":"application","name":"rustc","version":rustc.lines().next()},{"type":"application","name":"wasm-bindgen-cli","version":BINDGEN}]}
    },"components":inventory.components}),
    )?;
    fs::write(path.join("THIRD-PARTY-NOTICES.txt"), inventory.notices)?;
    let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    write_json(
        &path.join("BUILD-EVIDENCE.json"),
        &json!({
            "schema_version":1,"package":"tenon","version":version,"profile":build.profile,"native_target":host,"browser_target":WASM_TARGET,
            "source":provenance(build.root)?,"rustc":rustc,"cargo":command_line(Command::new(build.cargo).arg("--version"))?,
            "wasm_bindgen":BINDGEN,"cargo_lock_sha256":hash_file(&lockfile)?,"executable_sha256":binary_hash,
            "built_at_unix_seconds":epoch,"build_elapsed_millis":build.elapsed.as_millis(),
            "native_compiler_packages":build.native.ids.len(),"wasm_compiler_packages":build.wasm.ids.len(),
            "packages_without_notice_files":inventory.undocumented,"signature":"external","vulnerability_triage":"not recorded by the build"
        }),
    )?;
    let mut files = BTreeMap::from([
        ("tenon".into(), build.binary.into()),
        ("README.md".into(), build.root.join("README.md")),
        ("Cargo.lock".into(), lockfile),
    ]);
    let rust_root = command_line(
        Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--print", "sysroot"]),
    )?;
    let rust_notice = Path::new(&rust_root).join("share/doc/rust/COPYRIGHT-library.html");
    if !rust_notice.is_file() {
        return Err("Rust standard-library copyright notice missing from toolchain".into());
    }
    files.insert("licenses/rust/COPYRIGHT-library.html".into(), rust_notice);
    files.insert(
        "specification/RELEASE-CONTRACT.md".into(),
        build.root.join("specification/RELEASE-CONTRACT.md"),
    );
    for dir in ["docs", "specification/examples", "examples/contracts"] {
        add_directory(build.root, Path::new(dir), &mut files)?;
    }
    for name in [
        "BUILD-EVIDENCE.json",
        "SBOM.cdx.json",
        "THIRD-PARTY-NOTICES.txt",
    ] {
        files.insert(name.into(), path.join(name));
    }
    for entry in fs::read_dir(build.root)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "invalid filename")?;
        if entry.file_type()?.is_file() && notice_name(&name) {
            files.insert(name, entry.path());
        }
    }
    let archive_name = format!("tenon-{version}-{host}-{}.tar.gz", build.profile);
    let gzip = GzBuilder::new().mtime(0).write(
        fs::File::create(path.join(&archive_name))?,
        Compression::fast(),
    );
    let mut archive = Builder::new(gzip);
    let mut manifest = String::new();
    for (name, file) in files {
        manifest.push_str(&format!("{}  {name}\n", hash_file(&file)?));
        let input = fs::File::open(file)?;
        let len = input.metadata()?.len();
        member(
            &mut archive,
            &name,
            input,
            len,
            if name == "tenon" { 0o755 } else { 0o644 },
        )?;
    }
    member(
        &mut archive,
        "FILES.sha256",
        manifest.as_bytes(),
        manifest.len() as u64,
        0o644,
    )?;
    archive.into_inner()?.finish()?;
    let listed = [
        archive_name.as_str(),
        "BUILD-EVIDENCE.json",
        "SBOM.cdx.json",
        "THIRD-PARTY-NOTICES.txt",
    ];
    let mut sums = String::new();
    for name in listed {
        sums.push_str(&format!("{}  {name}\n", hash_file(&path.join(name))?));
    }
    fs::write(path.join("SHA256SUMS"), sums)?;
    // Publish the manifest last. Readers fail verification if interrupted midway.
    for name in listed.into_iter().chain(["SHA256SUMS"]) {
        fs::rename(path.join(name), out.join(name))?;
    }
    Ok(out)
}
