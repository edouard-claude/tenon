mod evidence;
use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const BINDGEN: &str = "0.2.130";
const WASM_TARGET: &str = "wasm32-unknown-unknown";

fn success(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(format!("{command:?} exited with {status}").into());
    }
    Ok(())
}
fn output(command: &mut Command) -> Result<Output> {
    let out = command.output()?;
    if !out.status.success() {
        return Err(format!("{command:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(out)
}
fn hashed(dir: &Path, bytes: &[u8], ext: &str) -> Result<String> {
    let name = format!("{:x}.{ext}", Sha256::digest(bytes));
    fs::write(dir.join(&name), bytes)?;
    Ok(name)
}
fn main() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let dev = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["dist"] => false,
        ["dist", "--dev"] => true,
        _ => return Err("usage: cargo xtask dist [--dev]".into()),
    };
    let started = std::time::Instant::now();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace");
    env::set_current_dir(root)?;
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let metadata = output(Command::new(&cargo).args([
        "metadata",
        "--offline",
        "--locked",
        "--no-deps",
        "--format-version",
        "1",
    ]))?;
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout)?;
    let target = PathBuf::from(
        metadata["target_directory"]
            .as_str()
            .ok_or("missing Cargo target dir")?,
    );
    let cli = env::var_os("WASM_BINDGEN").unwrap_or_else(|| OsString::from("wasm-bindgen"));
    let version = output(Command::new(&cli).arg("--version"))
        .map_err(|e| format!("Install wasm-bindgen-cli {BINDGEN} or set WASM_BINDGEN: {e}"))?;
    if String::from_utf8(version.stdout)?.trim() != format!("wasm-bindgen {BINDGEN}") {
        return Err(format!("wasm-bindgen-cli {BINDGEN} required").into());
    }
    let profile = if dev { "debug" } else { "release" };
    let build = |package: &str| {
        let mut cmd = Command::new(&cargo);
        cmd.args(["build", "--offline", "--locked", "-p", package]);
        if !dev {
            cmd.arg("--release");
        }
        cmd
    };
    let dist = target.join("dist");
    fs::create_dir_all(&dist)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dist.join(".pack.lock"))?;
    lock.lock()?;
    let wasm_inputs = evidence::capture(build("tenon-web").args(["--target", WASM_TARGET]))?;
    let stage = tempfile::Builder::new()
        .prefix("tenon-assets-")
        .tempdir_in(&target)?;
    success(
        Command::new(cli)
            .args([
                "--target",
                "web",
                "--no-typescript",
                "--out-name",
                "console",
                "--out-dir",
            ])
            .arg(stage.path())
            .arg(
                target
                    .join(WASM_TARGET)
                    .join(profile)
                    .join("tenon_web.wasm"),
            ),
    )?;
    let wasm = hashed(
        stage.path(),
        &fs::read(stage.path().join("console_bg.wasm"))?,
        "wasm",
    )?;
    let generated =
        fs::read_to_string(stage.path().join("console.js"))?.replace("console_bg.wasm", &wasm);
    let module = hashed(stage.path(), generated.as_bytes(), "js")?;
    let bootstrap = hashed(
        stage.path(),
        format!("import init from './{module}';\nawait init();\n").as_bytes(),
        "js",
    )?;
    fs::write(
        stage.path().join("manifest"),
        format!("{bootstrap}\n{module}\n{wasm}\n"),
    )?;
    let native_inputs = evidence::capture(build("tenon").env("TENON_WEB_ASSETS", stage.path()))?;
    let binary = format!("tenon{}", env::consts::EXE_SUFFIX);
    let output = dist.join(&binary);
    let staged = tempfile::NamedTempFile::new_in(&dist)?;
    fs::copy(
        native_inputs
            .executable
            .as_ref()
            .ok_or("Cargo did not emit the Tenon executable")?,
        staged.path(),
    )?;
    staged.persist(&output)?;
    let package = evidence::package(evidence::Build {
        root,
        dist: &dist,
        binary: &output,
        profile,
        cargo: &cargo,
        native: &native_inputs,
        wasm: &wasm_inputs,
        elapsed: started.elapsed(),
    })?;
    println!(
        "{} ({profile}, embedded WASM)\nDistribution evidence: {}",
        output.display(),
        package.display()
    );
    Ok(())
}
