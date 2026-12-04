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
/// Read the loader requirements from the executable produced by the native linker.
fn native_abi(binary: &Path, host: &str) -> Result<Value> {
    if host.ends_with("-apple-darwin") {
        let loads = command_line(Command::new("otool").arg("-l").arg(binary))?;
        let minimum = loads
            .lines()
            .find_map(|line| line.trim().strip_prefix("minos "))
            .or_else(|| {
                loads
                    .split_once("cmd LC_VERSION_MIN_MACOSX")
                    .and_then(|(_, tail)| {
                        tail.lines()
                            .find_map(|line| line.trim().strip_prefix("version "))
                    })
            })
            .ok_or("Mach-O deployment target missing")?;
        let links = command_line(Command::new("otool").arg("-L").arg(binary))?;
        let libs: Vec<_> = links
            .lines()
            .skip(1)
            .filter_map(|line| line.trim().split_once(" (").map(|(lib, _)| lib))
            .collect();
        if libs.is_empty() {
            return Err("Mach-O shared library list missing".into());
        }
        return Ok(json!({"format":"Mach-O","minimum_macos":minimum,"needed":libs}));
    }
    if host == "x86_64-unknown-linux-gnu" {
        let entries = command_line(
            Command::new("readelf")
                .env("LC_ALL", "C")
                .args(["-W", "-d"])
                .arg(binary),
        )?;
        let libs: Vec<_> = entries
            .lines()
            .filter(|l| l.contains("(NEEDED)"))
            .filter_map(|line| line.split_once('[')?.1.split_once(']').map(|(lib, _)| lib))
            .collect();
        let versions = command_line(
            Command::new("readelf")
                .env("LC_ALL", "C")
                .args(["-W", "--version-info"])
                .arg(binary),
        )?;
        let glibc = versions
            .split_whitespace()
            .filter_map(|word| word.strip_prefix("GLIBC_"))
            .filter_map(|value| {
                value
                    .split('.')
                    .map(str::parse::<u32>)
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .ok()
            })
            .max()
            .ok_or("glibc symbol version requirement missing")?;
        let minimum = glibc
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".");
        if libs.is_empty() {
            return Err("ELF shared library list missing".into());
        }
        return Ok(
            json!({"format":"ELF","maximum_required_glibc_symbol_version":minimum,"needed":libs}),
        );
    }
    Ok(Value::Null)
}
fn archive_dirty(root: &Path, archive: &Path) -> Result<bool> {
    use std::{os::unix::fs::PermissionsExt, path::Component};
    let mut tracked = BTreeSet::new();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(archive)?));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_dir() || kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let mut parts = path.components();
        let prefix = parts.next();
        let relative = parts.as_path();
        if !matches!(prefix, Some(Component::Normal(_)))
            || relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|p| matches!(p, Component::Normal(_)))
            || !entry.header().entry_type().is_file()
            || !tracked.insert(relative.to_owned())
        {
            return Err("unexpected GitHub source archive entry".into());
        }
        let file = root.join(relative);
        let Ok(meta) = fs::symlink_metadata(&file) else {
            return Ok(true);
        };
        if !meta.is_file()
            || meta.len() != entry.size()
            || (meta.permissions().mode() & 0o100 != 0) != (entry.header().mode()? & 0o100 != 0)
        {
            return Ok(true);
        }
        let mut digest = Sha256::new();
        io::copy(&mut entry, &mut digest)?;
        if format!("{:x}", digest.finalize()) != hash_file(&file)? {
            return Ok(true);
        }
    }
    if tracked.is_empty() {
        return Err("empty source archive".into());
    }
    // The two root directories ignored by the distributed .gitignore contain build/runtime outputs.
    let mut directories = vec![PathBuf::new()];
    while let Some(dir) = directories.pop() {
        for item in fs::read_dir(root.join(&dir))? {
            let item = item?;
            let path = dir.join(item.file_name());
            let ty = item.file_type()?;
            if ty.is_dir() {
                if path != Path::new("target") && path != Path::new(".tenon") {
                    directories.push(path);
                }
            } else if !ty.is_file() || !tracked.contains(&path) {
                return Ok(true);
            }
        }
    }
    Ok(false)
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
        .filter(|p| p.is_file());
    let digest = archive.as_deref().map(hash_file).transpose()?;
    let dirty = archive
        .as_deref()
        .map(|path| archive_dirty(root, path))
        .transpose()?;
    Ok(json!({"kind":"source-archive","reported_commit":sha,"dirty":dirty,"archive_sha256":digest}))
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
// Some published registry archives omit their repository-level license. Match the
// exact upstream revision recorded by Cargo so a dependency update triggers review.
fn repository_notice(
    root: &Path,
    license: Option<&str>,
) -> Result<Option<(&'static str, &'static str)>> {
    let vcs = root.join(".cargo_vcs_info.json");
    if !vcs.is_file() {
        return Ok(None);
    }
    let metadata: Value = serde_json::from_slice(&fs::read(vcs)?)?;
    Ok(match (metadata["git"]["sha1"].as_str(), license) {
        (
            Some("0a4c15b6890cc1aaa28d97e1a560b2dbd21dbd6d"),
            Some("Apache-2.0 WITH LLVM-exception"),
        ) => Some((
            "https://github.com/bytecodealliance/wasmtime/blob/0a4c15b6890cc1aaa28d97e1a560b2dbd21dbd6d/LICENSE",
            include_str!("../notices/wasmtime.LICENSE"),
        )),
        (Some("d74c030d9dc4f3cae02146d1f497ff62726ef09a"), Some("MIT")) => Some((
            "https://github.com/Nugine/simd/blob/d74c030d9dc4f3cae02146d1f497ff62726ef09a/LICENSE",
            include_str!("../notices/simd.LICENSE"),
        )),
        (Some("608a28be9c1caece320005387e659b1a9e55c096"), Some("MIT")) => Some((
            "https://github.com/Stranger6667/jsonschema/blob/608a28be9c1caece320005387e659b1a9e55c096/LICENSE",
            include_str!("../notices/jsonschema.LICENSE"),
        )),
        _ => None,
    })
}
struct Inventory {
    components: Vec<Value>,
    notices: Vec<u8>,
    undocumented: Vec<String>,
    repository_notices: BTreeMap<String, Value>,
}
fn inventory(build: &Build<'_>, meta: &Value, lock: &toml::Value) -> Result<Inventory> {
    let mut inventory = Inventory {
        components: vec![],
        notices: b"Tenon distribution: compiled Cargo inputs and upstream notices\n".to_vec(),
        undocumented: vec![],
        repository_notices: BTreeMap::new(),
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
            if let Some((url, text)) = repository_notice(&root, license)? {
                writeln!(handle, "\n--- {url} ---")?;
                handle.write_all(text.as_bytes())?;
                inventory.repository_notices.insert(
                    format!("{name}@{version}"),
                    json!({"source":url, "sha256":format!("{:x}",Sha256::digest(text.as_bytes()))}),
                );
            } else {
                writeln!(handle, "No notice file identified in the package.")?;
                inventory.undocumented.push(format!("{name}@{version}"));
            }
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
    let members = meta["workspace_members"]
        .as_array()
        .ok_or("missing workspace members")?;
    if meta["packages"]
        .as_array()
        .ok_or("missing Cargo package list")?
        .iter()
        .any(|pkg| members.contains(&pkg["id"]) && pkg["version"].as_str() != Some(version))
    {
        return Err("workspace package version differs from the executable".into());
    }
    let license = field(app, "license")?;
    let rustc = command_line(
        Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())).arg("-vV"),
    )?;
    let host = rustc
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .ok_or("rustc host missing")?;
    let binary_hash = hash_file(build.binary)?;
    let cli_version = command_line(Command::new(build.binary).arg("--version"))?;
    if cli_version != format!("tenon {version}") {
        return Err("packaged executable disagrees with Cargo package version".into());
    }
    let inventory = inventory(&build, &meta, &lock)?;
    if build.profile == "release" && !inventory.undocumented.is_empty() {
        return Err(format!(
            "missing upstream notices for {}",
            inventory.undocumented.join(", ")
        )
        .into());
    }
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
            "cli_version":cli_version,"native_abi":native_abi(build.binary, host)?, "packages_without_notice_files":inventory.undocumented,
            "repository_notices":inventory.repository_notices,"signature":"external","vulnerability_triage":"not recorded by the build"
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
    for dir in ["docs", "specification", "examples/contracts"] {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn archive_source_comparison_checks_content_mode_and_untracked_inputs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("checkout");
        fs::create_dir(&root)?;
        let source = root.join("input");
        let archive = tmp.path().join("source.tar.gz");
        let gzip = GzBuilder::new().write(fs::File::create(&archive)?, Compression::fast());
        let mut tar = Builder::new(gzip);
        member(&mut tar, "input", &b"abc"[..], 3, 0o644)?;
        tar.into_inner()?.finish()?;
        fs::write(&source, b"abc")?;
        fs::create_dir(root.join("target"))?;
        fs::write(root.join("target/output"), b"ignored build output")?;
        assert!(!archive_dirty(&root, &archive)?);
        fs::write(&source, b"def")?;
        assert!(archive_dirty(&root, &archive)?);
        fs::write(&source, b"abc")?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755))?;
        assert!(archive_dirty(&root, &archive)?);
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644))?;
        fs::write(root.join("unexpected"), b"untracked source")?;
        assert!(archive_dirty(&root, &archive)?);
        Ok(())
    }
}
