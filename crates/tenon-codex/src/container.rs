//! Linux x86-64 local OCI profile. The model companion must have only loopback.
use crate::{Error, IsolationBackend, PinEvidence, SCHEMA_SHA256, VERSION};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::process::Command;

pub const ROOT_IMAGE: &str = "docker.io/library/busybox@sha256:5624bb6777cf469b1fb50ae3f981b15d2715ee2fffaf20b9998cfb7843726835";
pub const LINUX_BINARY: &str = "d4ecbfd77bf580de8e10c5c6f1044939e85f239338cb47b865bfae282d664dcc";
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Companion {
    pub id: String,
    pub port: u16,
    pub model: String,
}
impl Companion {
    pub fn valid(&self) -> bool {
        self.id.len() == 64
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && self.port > 0
            && !self.model.is_empty()
            && self.model.len() <= 256
            && !self.model.chars().any(char::is_control)
    }
}
/// Verify the immutable executable profile while copying the exact opened bytes.
fn copy_pinned_binary(path: &Path, output: &mut impl Write) -> Result<(), Error> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| Error::UnsupportedBinary)?;
    let mut input = File::from(fd);
    let meta = input.metadata().map_err(|_| Error::UnsupportedBinary)?;
    const LIMIT: u64 = 512 << 20;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(Error::UnsupportedBinary);
    }
    let mut total = 0u64;
    let mut hash = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|_| Error::UnsupportedBinary)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > LIMIT {
            return Err(Error::UnsupportedBinary);
        }
        hash.update(&buf[..n]);
        output.write_all(&buf[..n]).map_err(|_| Error::Path)?;
    }
    if format!("{:x}", hash.finalize()) != LINUX_BINARY {
        return Err(Error::UnsupportedBinary);
    }
    Ok(())
}

pub fn verify_linux_binary(path: &Path) -> Result<(), Error> {
    copy_pinned_binary(path, &mut std::io::sink())
}

pub struct Container {
    files: tempfile::TempDir,
    binary: PathBuf,
    companion: Companion,
    name: String,
    seconds: u32,
}
impl Container {
    pub fn new(path: &Path, companion: Companion, seconds: u32) -> Result<Self, Error> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(Error::NoIsolation);
        }
        if !companion.valid() || !(1..=3600).contains(&seconds) {
            return Err(Error::Path);
        }
        let files = tempfile::tempdir().map_err(|_| Error::Path)?;
        let binary = files.path().join("codex");
        let mut out = File::create_new(&binary).map_err(|_| Error::Path)?;
        copy_pinned_binary(path, &mut out)?;
        out.set_permissions(fs::Permissions::from_mode(0o555))
            .map_err(|_| Error::Path)?;
        drop(out);
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| Error::Transport)?;
        let name = format!("tenon-codex-{:032x}", u128::from_be_bytes(random));
        let value = Self {
            files,
            binary,
            companion,
            name,
            seconds,
        };
        value.check_companion()?;
        Ok(value)
    }
    fn docker(&self) -> std::process::Command {
        local_command(self.files.path())
    }
    fn run(&self, args: &[&str]) -> Result<String, Error> {
        control(self.files.path(), args)
    }
    fn check_companion(&self) -> Result<(), Error> {
        // Docker's inspect template receives null for unset CapAdd, PidMode and
        // optional flags. Preserve JSON types rather than applying len to null.
        let fields = r#"{"id":{{json .Id}},"running":{{json .State.Running}},"network":{{json .HostConfig.NetworkMode}},"privileged":{{json .HostConfig.Privileged}},"read_only":{{json .HostConfig.ReadonlyRootfs}},"mounted":{{if .Mounts}}true{{else}}false{{end}},"networks":{{len .NetworkSettings.Networks}},"cap_add":{{if .HostConfig.CapAdd}}true{{else}}false{{end}},"cap_drop":{{json .HostConfig.CapDrop}},"security":{{json .HostConfig.SecurityOpt}},"pid":{{json .HostConfig.PidMode}},"ipc":{{json .HostConfig.IpcMode}}}"#;
        let raw = self
            .run(&[
                "inspect",
                "--type",
                "container",
                "--format",
                fields,
                &self.companion.id,
            ])
            .map_err(|_| Error::Profile("cannot inspect the local companion"))?;
        let p: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|_| Error::Profile("invalid Docker inspection response"))?;
        if p["id"] != self.companion.id || p["running"] != true {
            return Err(Error::Profile("companion instance is absent or stopped"));
        }
        if p["network"] != "none"
            || p["networks"] != 1
            || !matches!(p["pid"].as_str(), None | Some("" | "private"))
            || !matches!(p["ipc"].as_str(), Some("private" | "none"))
        {
            return Err(Error::Profile(
                "companion requires private process and IPC namespaces with network none",
            ));
        }
        if p["privileged"] != false
            || p["read_only"] != true
            || p["mounted"] != false
            || p["cap_add"] != false
        {
            return Err(Error::Profile(
                "companion has mounts, writable root or excess privilege",
            ));
        }
        if !p["cap_drop"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|s| matches!(s.as_str(), Some("ALL" | "CAP_ALL")))
        }) || !p["security"].as_array().is_some_and(|items| {
            items.iter().any(|s| {
                matches!(
                    s.as_str(),
                    Some("no-new-privileges" | "no-new-privileges=true" | "no-new-privileges:true")
                )
            })
        }) {
            return Err(Error::Profile(
                "companion requires capability drop ALL and no-new-privileges",
            ));
        }
        Ok(())
    }
    fn create(&self, workspace: &Path) -> Result<(), Error> {
        self.check_companion()?;
        let workspace = workspace
            .to_str()
            .filter(|s| !s.contains([',', '"', '\n']))
            .ok_or(Error::Path)?;
        let bin = self
            .binary
            .to_str()
            .filter(|s| !s.contains([',', '"', '\n']))
            .ok_or(Error::Path)?;
        let binary = format!("type=bind,src={bin},dst=/codex,readonly,bind-recursive=disabled");
        let workspace =
            format!("type=bind,src={workspace},dst=/workspace,readonly,bind-recursive=disabled");
        self.run(&[
            "create",
            "--pull",
            "never",
            "--platform",
            "linux/amd64",
            "--name",
            &self.name,
            "--interactive",
            "--rm",
            "--read-only",
            "--user",
            "65534:65534",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "512m",
            "--memory-swap",
            "512m",
            "--pids-limit",
            "96",
            "--cpus",
            "1",
            "--ulimit",
            "nofile=256:256",
            "--log-driver",
            "none",
            "--network",
            &format!("container:{}", self.companion.id),
            "--ipc",
            "private",
            "--mount",
            &workspace,
            "--mount",
            &binary,
            "--tmpfs",
            "/state:rw,noexec,nosuid,nodev,size=64m,mode=0700,uid=65534,gid=65534",
            "--tmpfs",
            "/tmp:rw,noexec,nosuid,nodev,size=32m,mode=1777",
            "--env",
            "HOME=/state",
            "--env",
            "CODEX_HOME=/state",
            "--workdir",
            "/workspace",
            "--entrypoint",
            "/bin/timeout",
            ROOT_IMAGE,
            "-s",
            "KILL",
            &(self.seconds + 5).to_string(),
            "/codex",
            "app-server",
            "--listen",
            "stdio://",
        ])?;
        Ok(())
    }
}
impl IsolationBackend for Container {
    fn evidence(&self) -> Result<PinEvidence, Error> {
        Ok(PinEvidence {
            version: VERSION.into(),
            schema_sha256: SCHEMA_SHA256.into(),
            executable_sha256: LINUX_BINARY.into(),
        })
    }
    fn confined_command(&self, _: &Path, _: &Path) -> Result<Command, Error> {
        Err(Error::NoIsolation)
    }
    fn app_server(&self, workspace: &Path, _: &Path) -> Result<Command, Error> {
        self.create(workspace)?;
        let mut c = Command::from(self.docker());
        c.args(["start", "--attach", "--interactive", &self.name]);
        Ok(c)
    }
    fn visible_paths(&self, _: &Path, _: &Path) -> (PathBuf, PathBuf) {
        ("/workspace".into(), "/state".into())
    }
    fn process_instance(&self) -> Option<&str> {
        self.name.strip_prefix("tenon-codex-")
    }
    fn model_route(&self) -> Option<(&str, u16)> {
        Some((&self.companion.model, self.companion.port))
    }
}
impl Drop for Container {
    fn drop(&mut self) {
        let _ = self.run(&["rm", "--force", &self.name]);
    }
}
pub fn local_command(config: &Path) -> std::process::Command {
    let mut c = std::process::Command::new("/usr/bin/docker");
    c.env_clear()
        .arg("--host")
        .arg("unix:///var/run/docker.sock")
        .arg("--config")
        .arg(config);
    c
}
pub fn control(config: &Path, args: &[&str]) -> Result<String, Error> {
    let file = tempfile::tempfile().map_err(|_| Error::Transport)?;
    let mut child = local_command(config)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(file.try_clone().map_err(|_| Error::Transport)?)
        .spawn()
        .map_err(|_| Error::NoIsolation)?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|_| Error::Transport)? {
            if !status.success() {
                return Err(Error::NoIsolation);
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Timeout);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    use std::io::Seek;
    let mut file = file;
    file.rewind().map_err(|_| Error::Transport)?;
    let mut result = String::new();
    file.take(4097)
        .read_to_string(&mut result)
        .map_err(|_| Error::Transport)?;
    if result.len() > 4096 {
        return Err(Error::Limit);
    }
    Ok(result.trim().into())
}
