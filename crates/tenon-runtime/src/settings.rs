//! Conditional settings publication. SQLite records intent before atomic TOML replacement.
//! Store ownership serializes a home. A file lock additionally serializes Tenon writers
//! sharing one configuration file across homes.
use crate::config::ConfigRevision;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
};
use tenon_store::{
    Store,
    settings::{SettingsIntent, SettingsReply},
};
use thiserror::Error;
const MAX: usize = 4 << 20;

#[derive(Debug, Error)]
pub enum Error {
    #[error("resource not found")]
    NotFound,
    #[error("resource revision changed")]
    Precondition,
    #[error("key reused or concurrent external settings change")]
    Conflict,
    #[error("settings are busy or the selected file is unavailable")]
    Unavailable,
    #[error("settings violate the configuration contract")]
    Invalid,
    #[error("settings exceed 4 MiB")]
    Size,
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
}
type Result<T> = std::result::Result<T, Error>;
#[derive(Clone, Copy)]
pub enum Resource<'a> {
    Settings,
    Agent(&'a str),
    Model(&'a str),
}
impl Resource<'_> {
    fn location(self) -> Option<(&'static str, String)> {
        match self {
            Self::Settings => None,
            Self::Agent(n) => Some(("agents", n.into())),
            Self::Model(n) => Some(("models", n.into())),
        }
    }
}
pub struct View {
    pub body: Value,
    pub revision: String,
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn canonical(v: &Value) -> Result<Vec<u8>> {
    serde_jcs::to_vec(v).map_err(|_| Error::Invalid)
}
fn validate(raw: &Value, path: &Path) -> Result<ConfigRevision> {
    ConfigRevision::from_document(path, raw.clone()).map_err(|_| Error::Invalid)
}
fn document(path: &Path) -> Result<(String, Value)> {
    let mut text = String::new();
    let file = File::open(path).map_err(|_| Error::Unavailable)?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(Error::Unavailable);
    }
    file.take(MAX as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| Error::Unavailable)?;
    if text.len() > MAX {
        return Err(Error::Size);
    }
    let raw = toml::from_str(&text).map_err(|_| Error::Invalid)?;
    validate(&raw, path)?;
    Ok((text, raw))
}
pub fn default_path(home: &Path) -> PathBuf {
    home.join("tenon.toml")
}
pub fn ensure_default(home: &Path) -> Result<PathBuf> {
    let path = default_path(home);
    if path.try_exists().map_err(|_| Error::Unavailable)? {
        return Ok(path);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)
        .map_err(|_| Error::Unavailable)?;
    let mut tmp = tempfile::NamedTempFile::new_in(home).map_err(|_| Error::Unavailable)?;
    tmp.write_all(include_bytes!("default-settings.toml"))
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| Error::Unavailable)?;
    match tmp.persist_noclobber(&path) {
        Ok(_) => sync_dir(home)?,
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(Error::Unavailable),
    }
    Ok(path)
}
fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|_| Error::Unavailable)
}
fn view(raw: &Value, which: Resource<'_>) -> Result<View> {
    let Some((group, id)) = which.location() else {
        return Ok(View {
            body: raw.clone(),
            revision: hash(&canonical(raw)?),
        });
    };
    let def = raw[group].get(&id).ok_or(Error::NotFound)?;
    let revision = hash(&canonical(def)?);
    Ok(View {
        body: json!({"id":id,"revision":revision,"definition":def,"status":"configured"}),
        revision,
    })
}
pub fn get(path: &Path, which: Resource<'_>) -> Result<View> {
    view(&document(path)?.1, which)
}
pub fn active_view(cfg: &ConfigRevision, which: Resource<'_>) -> Result<View> {
    view(cfg.document(), which)
}
fn lock(path: &Path) -> Result<(String, PathBuf, File)> {
    let path = path.canonicalize().map_err(|_| Error::Unavailable)?;
    let scope = hash(path.as_os_str().as_bytes());
    let side = path.with_file_name(format!(".tenon-settings-{scope}.lock"));
    use rustix::fs::{Mode, OFlags, open};
    let file: File = open(
        side,
        OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|_| Error::Unavailable)?
    .into();
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(Error::Unavailable);
    }
    file.try_lock().map_err(|_| Error::Unavailable)?;
    Ok((format!("settings-pending/{scope}"), path, file))
}
fn materialize(store: &mut Store, scope: &str, path: &Path, intent: &SettingsIntent) -> Result<()> {
    let (current, _) = document(path)?;
    let hash_now = hash(current.as_bytes());
    if hash_now != intent.next {
        if hash_now != intent.previous {
            store.finish_settings(scope, intent, 409)?;
            return Err(Error::Conflict);
        }
        let raw = serde_json::from_slice(&store.read_artifact(&intent.settings_ref)?)
            .map_err(|_| Error::Unavailable)?;
        let bytes = render(&current, &raw, intent.resource.as_ref())?.into_bytes();
        if hash(&bytes) != intent.next {
            return Err(Error::Unavailable);
        }
        let dir = path.parent().ok_or(Error::Unavailable)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|_| Error::Unavailable)?;
        let perms = fs::metadata(path)
            .map_err(|_| Error::Unavailable)?
            .permissions();
        temp.write_all(&bytes)
            .and_then(|_| temp.as_file().set_permissions(perms))
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| Error::Unavailable)?;
        temp.persist(path).map_err(|_| Error::Unavailable)?;
    }
    sync_dir(path.parent().ok_or(Error::Unavailable)?)?;
    store.finish_settings(scope, intent, intent.reply.status)?;
    Ok(())
}
fn recover_locked(store: &mut Store, scope: &str, path: &Path) -> Result<()> {
    if let Some(intent) = store.settings_pending(scope)? {
        match materialize(store, scope, path, &intent) {
            // A newer external revision consumed the pending request as a conflict.
            Err(Error::Conflict) => (),
            result => result?,
        }
    }
    Ok(())
}

/// Complete an interrupted file publication before accepting claims. No action is taken
/// if this home has no committed intent for the operator-selected configuration.
pub fn recover(store: &mut Store, path: &Path) -> Result<()> {
    let target = path.canonicalize().map_err(|_| Error::Unavailable)?;
    let scope = format!("settings-pending/{}", hash(target.as_os_str().as_bytes()));
    if store.settings_pending(&scope)?.is_none() {
        return Ok(());
    }
    let (scope, target, _guard) = lock(path)?;
    recover_locked(store, &scope, &target)
}
fn render(source: &str, raw: &Value, resource: Option<&(String, String)>) -> Result<String> {
    let output = if let Some((group, id)) = resource {
        let mut doc = source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| Error::Invalid)?;
        let wrap = json!({"replacement":&raw[group][id]});
        let mut incoming = toml::to_string(&wrap)
            .map_err(|_| Error::Invalid)?
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| Error::Invalid)?;
        doc[group.as_str()]
            .as_table_like_mut()
            .ok_or(Error::Invalid)?
            .insert(id, incoming.remove("replacement").ok_or(Error::Invalid)?);
        doc.to_string()
    } else {
        toml::to_string_pretty(raw).map_err(|_| Error::Invalid)?
    };
    if output.len() > MAX {
        return Err(Error::Size);
    }
    if toml::from_str::<Value>(&output).map_err(|_| Error::Invalid)? != *raw {
        return Err(Error::Invalid);
    }
    Ok(output)
}
pub fn put(
    store: &mut Store,
    path: &Path,
    resource: Resource<'_>,
    expected: Option<&str>,
    key: &str,
    body: Value,
) -> Result<View> {
    if !(22..=128).contains(&key.len()) || !key.bytes().all(|c| c.is_ascii_graphic() && c != b',') {
        return Err(Error::Invalid);
    }
    let (scope, target, _guard) = lock(path)?;
    recover_locked(store, &scope, &target)?;
    let location = resource.location();
    if location.as_ref().is_some_and(|(_, id)| {
        id.len() > 64
            || !id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    }) {
        return Err(Error::Invalid);
    }
    let op = format!(
        "settings-write/{}/{}",
        scope.rsplit('/').next().unwrap_or(""),
        location
            .as_ref()
            .map_or_else(|| "settings".to_owned(), |(g, n)| format!("{g}/{n}"))
    );
    let fingerprint = hash(&canonical(&json!([expected, &body]))?);
    if let Some((prior, reply)) = store.cached_settings(&op, key)? {
        if prior != fingerprint || reply.status == 409 {
            return Err(Error::Conflict);
        }
        return Ok(View {
            revision: reply.revision,
            body: serde_json::from_slice(&store.read_artifact(&reply.body_ref)?)
                .map_err(|_| Error::Unavailable)?,
        });
    }
    let (source, mut raw) = document(&target)?;
    let previous = match view(&raw, resource) {
        Ok(v) => Some(v.revision),
        Err(Error::NotFound) => None,
        Err(e) => return Err(e),
    };
    if previous.as_deref() != expected {
        return Err(Error::Precondition);
    }
    let location = location.map(|(group, id)| (group.to_owned(), id));
    if let Some((group, id)) = &location {
        raw[group][id] = body;
    } else {
        raw = body;
    }
    validate(&raw, path)?;
    let output = render(&source, &raw, location.as_ref())?;
    let view = view(&raw, resource)?;
    let reply = SettingsReply {
        status: 200,
        revision: view.revision.clone(),
        body_ref: store
            .put_artifact("application/json", &canonical(&view.body)?)?
            .digest,
    };
    let intent = SettingsIntent {
        operation: op,
        key: key.into(),
        fingerprint,
        previous: hash(source.as_bytes()),
        next: hash(output.as_bytes()),
        resource: location,
        settings_ref: store
            .put_artifact("application/json", &canonical(&raw)?)?
            .digest,
        reply,
    };
    store.stage_settings(&scope, &intent)?;
    materialize(store, &scope, &target, &intent)?;
    Ok(view)
}
