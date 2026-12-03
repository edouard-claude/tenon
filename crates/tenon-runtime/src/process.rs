//! Fenced execution of explicitly registered BusyBox read-only commands.
use crate::selected_files::{self, Files};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::Stdio,
    sync::Mutex,
    time::{Duration, SystemTime},
};
use tenon_codex::container::{ROOT_IMAGE, control, local_command};
use tenon_core::{Counter, WorkspaceId};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_store::{
    Store,
    commands::{Profile, Program, base_receipt},
    plugin_effects::Step,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};
#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid command profile, arguments or limits")]
    Invalid,
    #[error("supervised command requires a current owner grant and isolated Linux runtime")]
    Denied,
    #[error("command status or descendant quiescence is unknown")]
    Unknown,
    #[error("supervised command failed, expired or was cancelled")]
    Failed,
    #[error("command store unavailable")]
    Store(#[from] tenon_store::Error),
}
impl Error {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Invalid | Self::Store(tenon_store::Error::Invalid) => 2,
            Self::Denied | Self::Store(tenon_store::Error::Stale) => 3,
            Self::Unknown => 5,
            _ => 4,
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    image: String,
    epoch: String,
    files: Files,
}
fn time(at: SystemTime) -> String {
    DateTime::<Utc>::from(at).to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn validate(
    profile: &Profile,
    cwd: &str,
    argv: &[String],
    timeout: u32,
) -> Result<Vec<String>, Error> {
    if argv.is_empty()
        || argv.len() > 32
        || timeout < 50
        || timeout > profile.max_timeout_ms
        || !(cwd == "." || selected_files::safe(cwd))
    {
        return Err(Error::Invalid);
    }
    let files = match profile.program {
        Program::WordCount if matches!(argv[0].as_str(), "-c" | "-l" | "-w") => &argv[1..],
        Program::WordCount | Program::Sha256 => argv,
        Program::Sleep => {
            if argv.len() != 1
                || argv[0].len() > 2
                || !argv[0].bytes().all(|b| b.is_ascii_digit())
                || !argv[0].parse::<u8>().is_ok_and(|i| (1..=60).contains(&i))
                || cwd != "."
            {
                return Err(Error::Invalid);
            }
            return Ok(vec![]);
        }
    };
    if files.is_empty() {
        return Err(Error::Invalid);
    }
    files
        .iter()
        .map(|f| {
            if f.starts_with('-') || !selected_files::safe(f) || f.len() > 512 {
                return Err(Error::Invalid);
            }
            Ok(if cwd == "." {
                f.clone()
            } else {
                format!("{cwd}/{f}")
            })
        })
        .collect()
}
pub struct Proposal<'a> {
    pub workspace: &'a WorkspaceId,
    pub command: &'a str,
    pub cwd: &'a str,
    pub argv: &'a [String],
    pub timeout_ms: u32,
    pub ttl_seconds: u32,
}
pub fn prepare(db: &mut Store, p: Proposal<'_>) -> Result<Value, Error> {
    if !(1..=3600).contains(&p.ttl_seconds) {
        return Err(Error::Invalid);
    }
    let entry = db.command(p.command)?;
    if !entry.enabled {
        return Err(Error::Denied);
    }
    let profile: Profile =
        serde_json::from_slice(&db.read_artifact(&entry.revision)?).map_err(|_| Error::Invalid)?;
    let files = validate(&profile, p.cwd, p.argv, p.timeout_ms)?;
    let (root, files) = selected_files::capture(db, p.workspace, &files)?;
    let policy = Policy {
        image: ROOT_IMAGE.into(),
        epoch: entry.epoch,
        files,
    };
    let policy_ref = db
        .put_artifact(
            "application/json",
            &serde_jcs::to_vec(&policy).map_err(|_| Error::Invalid)?,
        )?
        .digest;
    let e = Effect {
        version: 1,
        principal: db.owner_id()?,
        workspace_id: p.workspace.clone(),
        workspace_revision: root,
        run_id: format!("run_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?,
        generation: Counter::default().next().ok_or(Error::Invalid)?,
        effect_id: format!("fx_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?,
        operation: Operation::Process {
            command_id: p.command.into(),
            argv: p.argv.to_vec(),
            cwd: p.cwd.into(),
            timeout_ms: p.timeout_ms,
        },
        adapter_id: p.command.into(),
        adapter_revision: entry.revision,
        policy_revision: policy_ref,
        capabilities: vec!["process_run".into()],
        expires_at: time(SystemTime::now() + Duration::from_secs(p.ttl_seconds.into())),
        idempotency: Idempotency::Opaque,
    };
    let seal = SealedEffect::prepare(&e, 8192).map_err(|_| Error::Invalid)?;
    db.prepare_command(&seal, &policy.epoch)?;
    Ok(
        json!({"seal":seal.digest(),"effect":e,"profile":profile,"scope":policy,"state":"awaiting_approval"}),
    )
}
pub(crate) fn read(db: &Store, digest: &str) -> Result<SealedEffect, Error> {
    let seal = SealedEffect::verify_json(&db.read_artifact(digest)?, digest, 8192)
        .map_err(|_| Error::Invalid)?;
    if !matches!(seal.effect().operation, Operation::Process { .. })
        || seal.effect().principal != db.owner_id()?
    {
        return Err(Error::Denied);
    }
    Ok(seal)
}
pub fn decide(
    db: &mut Store,
    digest: &str,
    decision: crate::plugin_tools::Decision,
) -> Result<Value, Error> {
    use crate::plugin_tools::Decision::*;
    let seal = read(db, digest)?;
    db.plugin_step(
        &seal,
        match decision {
            Grant => Step::Grant,
            Deny => Step::Deny,
            Revoke => Step::Revoke,
        },
    )?;
    Ok(db.plugin_effect_state(&seal)?)
}
pub fn status(db: &Store, digest: &str) -> Result<Value, Error> {
    let seal = read(db, digest)?;
    let state = db.plugin_effect_state(&seal)?;
    let receipt: Option<Value> = state["receipt_ref"]
        .as_str()
        .map(|s| serde_json::from_slice(&db.read_artifact(s)?).map_err(|_| Error::Invalid))
        .transpose()?;
    Ok(json!({"effect":seal.effect(),"transition":state,"receipt":receipt}))
}
struct Lease<'a> {
    config: &'a Path,
    id: String,
    removed: bool,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if !self.removed {
            let _ = control(self.config, &["rm", "--force", &self.id]);
        }
    }
}
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}
async fn capture(mut pipe: impl AsyncRead + Unpin, limit: usize) -> std::io::Result<Capture> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let take = n.min(limit - bytes.len());
        bytes.extend_from_slice(&buf[..take]);
        truncated |= take < n;
    }
    Ok(Capture { bytes, truncated })
}
#[derive(Default)]
struct Outcome {
    exit: Option<i32>,
    stdout: Option<Capture>,
    stderr: Option<Capture>,
    reason: &'static str,
    quiescent: bool,
    claimed: bool,
}
fn settle(
    db: &mut Store,
    seal: &SealedEffect,
    disposition: &str,
    out: Outcome,
) -> Result<Value, Error> {
    let mut receipt = base_receipt(seal, disposition, &time(SystemTime::now()));
    receipt["exit_status"] = json!(out.exit);
    receipt["reason"] = json!(out.reason);
    receipt["quiescent"] = json!(out.quiescent);
    receipt["truncated"] = json!(
        out.stdout.as_ref().is_some_and(|c| c.truncated)
            || out.stderr.as_ref().is_some_and(|c| c.truncated)
    );
    for (field, capture) in [("stdout_ref", out.stdout), ("stderr_ref", out.stderr)] {
        if let Some(capture) = capture {
            receipt[field] = json!(
                db.put_artifact("application/octet-stream", &capture.bytes)?
                    .digest
            );
        }
    }
    let digest = db
        .put_artifact(
            "application/json",
            &serde_jcs::to_vec(&receipt).map_err(|_| Error::Failed)?,
        )?
        .digest;
    db.plugin_step(
        seal,
        match disposition {
            "unknown" => Step::Unknown(&digest),
            "unsent" if out.claimed => Step::CommandNeverStarted(&digest),
            "unsent" => Step::Unsent(&digest),
            "succeeded" => Step::Succeeded(&digest),
            _ => Step::Failed(&digest),
        },
    )?;
    Ok(json!({"receipt_ref":digest,"receipt":receipt}))
}
fn create<'a>(
    config: &'a Path,
    root: &Path,
    seal: &SealedEffect,
    p: &Profile,
) -> Result<Lease<'a>, Error> {
    let Operation::Process {
        argv,
        cwd,
        timeout_ms,
        ..
    } = &seal.effect().operation
    else {
        return Err(Error::Denied);
    };
    let path = root
        .to_str()
        .filter(|s| !s.contains([',', '"', '\n']))
        .ok_or(Error::Denied)?;
    let mount = format!("type=bind,src={path},dst=/workspace,readonly,bind-recursive=disabled");
    let deadline = (timeout_ms.div_ceil(1000) + 2).to_string();
    let name = format!("tenon-command-{}", seal.digest());
    let cwd = if cwd == "." {
        "/workspace".into()
    } else {
        format!("/workspace/{cwd}")
    };
    let binary = match p.program {
        Program::WordCount => "/bin/wc",
        Program::Sha256 => "/bin/sha256sum",
        Program::Sleep => "/bin/sleep",
    };
    let mut cmd = vec![
        "create",
        "--pull",
        "never",
        "--platform",
        "linux/amd64",
        "--name",
        &name,
        "--network",
        "none",
        "--ipc",
        "private",
        "--read-only",
        "--user",
        "65534:65534",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--memory",
        "64m",
        "--memory-swap",
        "64m",
        "--cpus",
        "1",
        "--pids-limit",
        "16",
        "--ulimit",
        "nofile=64:64",
        "--log-driver",
        "none",
        "--mount",
        &mount,
        "--workdir",
        &cwd,
        "--entrypoint",
        "/bin/timeout",
        ROOT_IMAGE,
        "-s",
        "KILL",
        &deadline,
        binary,
    ];
    cmd.extend(argv.iter().map(String::as_str));
    let id = control(config, &cmd).map_err(|_| Error::Denied)?;
    Ok(Lease {
        config,
        id,
        removed: false,
    })
}
fn current(db: &Store, seal: &SealedEffect, policy: &Policy) -> Result<bool, Error> {
    let e = seal.effect();
    let c = db.command(&e.adapter_id)?;
    let state = db.run_projection(&e.run_id)?;
    Ok(c.enabled
        && c.revision == e.adapter_revision
        && c.epoch == policy.epoch
        && state.generation == e.generation
        && state.attempt_active
        && !state.cancel_requested
        && e.expires_at > time(SystemTime::now()))
}
pub async fn dispatch(db: &Mutex<Store>, digest: &str) -> Result<Value, Error> {
    use tokio::process::Command;
    let lock = || db.lock().map_err(|_| Error::Failed);
    let tmp = tempfile::tempdir().map_err(|_| Error::Failed)?;
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).map_err(|_| Error::Failed)?;
    let (seal, p, policy, timeout) = {
        let db = lock()?;
        let seal = read(&db, digest)?;
        let e = seal.effect();
        match db.plugin_effect_state(&seal)?["to"].as_str() {
            Some("authorized") => {}
            Some("unknown" | "dispatching") => return Err(Error::Unknown),
            _ => return Err(Error::Denied),
        }
        let p: Profile = serde_json::from_slice(&db.read_artifact(&e.adapter_revision)?)
            .map_err(|_| Error::Invalid)?;
        let policy: Policy = serde_json::from_slice(&db.read_artifact(&e.policy_revision)?)
            .map_err(|_| Error::Invalid)?;
        let Operation::Process {
            argv,
            cwd,
            timeout_ms,
            ..
        } = &e.operation
        else {
            return Err(Error::Invalid);
        };
        let timeout = *timeout_ms;
        let files = validate(&p, cwd, argv, timeout)?;
        if policy.image != ROOT_IMAGE
            || files.len() != policy.files.len()
            || files.iter().any(|f| !policy.files.contains_key(f))
        {
            return Err(Error::Denied);
        }
        selected_files::stage(&db, &policy.files, &root)?;
        (seal, p, policy, timeout)
    };
    let unsent = |why, claimed| -> Result<Value, Error> {
        settle(
            &mut *lock()?,
            &seal,
            "unsent",
            Outcome {
                reason: why,
                claimed,
                quiescent: true,
                ..Default::default()
            },
        )?;
        Err(Error::Denied)
    };
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || !current(&*lock()?, &seal, &policy)?
    {
        return unsent("profile_unavailable_or_revoked", false);
    }
    let claim = lock()?.plugin_step(&seal, Step::Claim);
    if let Err(error) = claim {
        match lock()?.plugin_effect_state(&seal)?["to"].as_str() {
            Some("authorized") => {}
            Some("dispatching" | "unknown") => return Err(Error::Unknown),
            _ => return Err(error.into()),
        }
        return unsent("authority_lost_before_claim", false);
    }
    let mut lease = match create(tmp.path(), &root, &seal, &p) {
        Ok(lease) => lease,
        Err(_) => return unsent("container_not_started", true),
    };
    if !current(&*lock()?, &seal, &policy)? {
        return unsent("authority_expired_before_start", true);
    }
    let mut child = match Command::from(local_command(tmp.path()))
        .args(["start", "--attach", &lease.id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return unsent("launcher_not_started", true),
    };
    let stdout = child.stdout.take().ok_or(Error::Unknown)?;
    let stderr = child.stderr.take().ok_or(Error::Unknown)?;
    let out = tokio::spawn(capture(stdout, p.max_output_bytes as usize));
    let err = tokio::spawn(capture(stderr, p.max_output_bytes as usize));
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout.into());
    let reason = loop {
        tokio::select! {
            _=child.wait()=>break "exit",
            _=tokio::time::sleep_until(deadline)=>break "timeout",
            _=tokio::time::sleep(Duration::from_millis(50))=>{if !current(&*lock()?,&seal,&policy)? {break "cancelled_or_expired";}}
        }
    };
    if reason != "exit" {
        let _ = control(tmp.path(), &["kill", &lease.id]);
    }
    let state = control(
        tmp.path(),
        &[
            "inspect",
            "--format",
            "{{.State.Status}} {{.State.ExitCode}}",
            &lease.id,
        ],
    )
    .ok();
    let exit = state
        .as_deref()
        .and_then(|s| s.strip_prefix("exited "))
        .and_then(|s| s.parse::<i32>().ok());
    let removed = control(tmp.path(), &["rm", "--force", &lease.id]).is_ok();
    lease.removed = removed;
    let quiescent = exit.is_some() || removed;
    let _ = child.start_kill();
    let collected = tokio::time::timeout(Duration::from_secs(2), async {
        Some((out.await.ok()?.ok()?, err.await.ok()?.ok()?))
    })
    .await
    .ok()
    .flatten();
    let (stdout, stderr) = match collected {
        Some((out, err)) => (Some(out), Some(err)),
        None => (None, None),
    };
    let disposition = if !quiescent || stdout.is_none() || (reason == "exit" && exit.is_none()) {
        "unknown"
    } else if reason == "exit" && exit == Some(0) {
        "succeeded"
    } else {
        "failed"
    };
    let value = settle(
        &mut *lock()?,
        &seal,
        disposition,
        Outcome {
            exit,
            stdout,
            stderr,
            reason,
            quiescent,
            claimed: true,
        },
    )
    .map_err(|_| Error::Unknown)?;
    match disposition {
        "succeeded" => Ok(value),
        "unknown" => Err(Error::Unknown),
        _ => Err(Error::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_arguments_select_only_the_files_under_the_sealed_working_directory() {
        let mut profile = Profile {
            program: Program::WordCount,
            max_timeout_ms: 2000,
            max_output_bytes: 1024,
        };
        let args = ["-c".to_owned(), "file name.txt".to_owned()];
        assert_eq!(
            validate(&profile, "d", &args, 2000).unwrap(),
            ["d/file name.txt"]
        );
        for path in [
            "/outside",
            "../outside",
            "d/./file",
            "d//file",
            "d/.secret",
            "-",
        ] {
            assert!(validate(&profile, ".", &[path.to_owned()], 2000).is_err());
        }
        assert!(validate(&profile, ".", &args, 2001).is_err());
        profile.program = Program::Sha256;
        assert!(validate(&profile, ".", &args, 2000).is_err());
        profile.program = Program::Sleep;
        for arg in ["", "61", "1;echo", "-1"] {
            assert!(validate(&profile, ".", &[arg.to_owned()], 100).is_err());
        }
    }

    #[tokio::test]
    async fn capture_drains_and_reports_each_streams_bound() {
        let data = vec![99u8; 10000];
        let captured = capture(data.as_slice(), 16).await.unwrap();
        assert_eq!(captured.bytes, &data[..16]);
        assert!(captured.truncated);
        assert!(!capture(&data[..16], 16).await.unwrap().truncated);
    }
}
