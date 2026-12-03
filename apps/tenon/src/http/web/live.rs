use super::super::runs::Caller;
use super::{Api, ApiError, Page, Result, Session, form, html, page, random, unavailable};
use askama::Template;
use axum::{
    Extension,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::{Deserialize, Serialize};
use tenon_core::{Counter, RunId, SessionId, WorkspaceId};
use tenon_i18n::Locale;
use tenon_protocol::RunState;
use tenon_runtime::{
    config::Provider,
    runs::{RunView, StartRun, StartSession},
};

pub(super) struct LiveRun {
    locale: Locale,
    pub model: String,
    pub agent: String,
    pub verification: Option<tenon_runtime::workflow::verify::PendingVerification>,
    pub report: Option<String>,
    pub activity: Vec<Activity>,
    pub attachments: Vec<tenon_store::uploads::FileInfo>,
    pub id: String,
    pub session: String,
    pub state: String,
    pub seq: u64,
    pub generation: u64,
    pub key: String,
    pub approval_key: String,
    pub approval: Option<Approval>,
    pub can_cancel: bool,
    pub observe: bool,
    pub user: String,
    pub answer: String,
}
impl LiveRun {
    pub(super) fn load_verification(
        &mut self,
        store: &tenon_store::Store,
        run: &RunId,
    ) -> Result<()> {
        if matches!(self.state.as_str(), "running" | "awaiting_approval") {
            self.verification = tenon_runtime::workflow::pending_reviews(store, run)
                .map_err(|_| unavailable())?
                .verification;
        }
        if let Some(report) = store
            .latest_verification_report(run)
            .map_err(|_| unavailable())?
        {
            use tenon_protocol::record::{Verdict, VerificationResult};
            let report: VerificationResult =
                serde_json::from_value(report).map_err(|_| unavailable())?;
            let (mut pass, mut fail, mut inconclusive) = (0, 0, 0);
            for criterion in report.criteria {
                match criterion.status {
                    Verdict::Pass => pass += 1,
                    Verdict::Fail => fail += 1,
                    Verdict::Inconclusive => inconclusive += 1,
                }
            }
            self.report = Some(format!(
                "{} {pass}, {} {fail}, {} {inconclusive}",
                self.locale.text("Criteria passed:", "Critères réussis :"),
                self.locale.text("failed:", "échoués :"),
                self.locale.text("inconclusive:", "indéterminés :")
            ));
        }
        Ok(())
    }
    pub(super) fn label(&self) -> &str {
        self.locale.run_state(&self.state)
    }
    pub(super) fn new(view: RunView, locale: Locale) -> Result<Self> {
        let state = serde_json::to_value(view.state).map_err(|_| unavailable())?;
        let can_cancel = matches!(
            view.state,
            RunState::Queued | RunState::Running | RunState::AwaitingApproval | RunState::Verifying
        );
        Ok(Self {
            locale,
            model: String::new(),
            agent: String::new(),
            verification: None,
            report: None,
            activity: Vec::new(),
            attachments: vec![],
            id: view.id.as_str().into(),
            session: view.session_id.as_str().into(),
            state: state.as_str().ok_or_else(unavailable)?.into(),
            seq: view.last_seq.get(),
            generation: view.generation.get(),
            key: random()?,
            approval_key: random()?,
            approval: None,
            can_cancel,
            observe: !matches!(
                view.state,
                RunState::Succeeded | RunState::Cancelled | RunState::Failed
            ),
            user: String::new(),
            answer: String::new(),
        })
    }
}
#[derive(Serialize)]
pub(super) struct Activity {
    pub label: &'static str,
    pub tone: &'static str,
    pub reason: String,
    pub seq: u64,
    pub at: String,
}
pub(super) fn activity(
    store: &tenon_store::Store,
    run: &RunId,
    last: Counter,
    locale: Locale,
) -> Result<Vec<Activity>> {
    let after =
        Counter::try_from(last.get().saturating_sub(40).to_string()).map_err(|_| unavailable())?;
    let mut rows = Vec::new();
    for e in store
        .events_after(run, after, 40)
        .map_err(|_| unavailable())?
    {
        let phase = e.data.get("to").and_then(|v| v.as_str()).unwrap_or("");
        let reason = e.data.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        let (label, tone) = match (e.kind.as_str(), phase) {
            ("run.transition", "queued") => (locale.text("Queued", "Mise en file"), ""),
            ("run.transition", "running") => {
                (locale.text("Run in progress", "Exécution en cours"), "")
            }
            ("run.transition", "succeeded") => {
                (locale.text("Run completed", "Exécution terminée"), "done")
            }
            ("run.transition", "cancelled") => {
                (locale.text("Run cancelled", "Exécution annulée"), "")
            }
            ("run.transition", "failed") => {
                (locale.text("Run failed", "Échec de l’exécution"), "wait")
            }
            ("run.transition", "blocked_unknown") => (
                locale.text("Outcome needs reconciliation", "Résultat à réconcilier"),
                "wait",
            ),
            ("effect.transition", "awaiting_approval") => (
                locale.text("Approval required", "Approbation requise"),
                "wait",
            ),
            ("effect.transition", "succeeded") if reason == "workspace_read_result" => {
                (locale.text("File read", "Fichier lu"), "done")
            }
            ("effect.transition", "succeeded") if reason == "native_write_result" => {
                (locale.text("File written", "Fichier écrit"), "done")
            }
            ("effect.transition", "succeeded") => (
                locale.text("Operation completed", "Opération terminée"),
                "done",
            ),
            ("effect.transition", "failed" | "unsent" | "unknown") => (
                locale.text("Operation interrupted", "Opération interrompue"),
                "wait",
            ),
            ("approval.decision", _) => (
                locale.text("Decision recorded", "Décision enregistrée"),
                "done",
            ),
            ("node.transition", _) => (locale.text("Task transition", "Transition de tâche"), ""),
            ("verification.result", _) => (
                locale.text("Verification recorded", "Vérification enregistrée"),
                "done",
            ),
            ("workspace.checkpoint", _) => (
                locale.text("Checkpoint saved", "Checkpoint enregistré"),
                "done",
            ),
            _ => continue,
        };
        rows.push(Activity {
            label,
            tone,
            reason: if reason.is_empty() {
                e.kind
            } else {
                reason.into()
            },
            seq: e.seq.get(),
            at: e.at,
        });
    }
    if rows.len() > 12 {
        rows.drain(..rows.len() - 12);
    }
    Ok(rows)
}

pub(super) async fn activity_view(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
) -> Result<axum::Json<serde_json::Value>> {
    let locale = session.navigation.locale;
    api.operator(Some(Extension(session)), move |db| {
        let auth =
            tenon_runtime::runs::Authority::local(db).map_err(super::super::runs::failure)?;
        let view = db
            .run_view(&auth, &id)
            .map_err(super::super::runs::failure)?;
        let rows = activity(db, &id, view.last_seq, locale)?;
        let mut live = LiveRun::new(view, locale)?;
        live.load_verification(db, &id)?;
        let check = live.verification.as_ref().map(|v| serde_json::json!({
            "checkpoint":v.checkpoint,"correction":v.correction,"sequence":live.seq.to_string()
        }));
        Ok(axum::Json(
            serde_json::json!({"items":rows,"label":live.label(),"state":live.state,"verification":check,"report":live.report}),
        ))
    })
    .await
}
struct Profile {
    name: String,
    model: String,
    provider: &'static str,
    upstream: String,
}
fn profiles(api: &Api) -> Vec<Profile> {
    let Some(config) = api.config() else {
        return vec![];
    };
    let cfg = config.config();
    cfg.agents
        .iter()
        .filter_map(|(name, a)| {
            let m = cfg.models.get(&a.model)?;
            let provider = match m.kind {
                Provider::Mlx => "MLX",
                Provider::Openrouter => "OpenRouter",
                Provider::Codex => return None,
            };
            tenon_runtime::chat::supports_session_tools(a, m).then(|| Profile {
                name: name.clone(),
                model: a.model.clone(),
                provider,
                upstream: m.model.clone(),
            })
        })
        .collect()
}
pub(super) fn agents(api: &Api) -> Vec<String> {
    profiles(api).into_iter().map(|p| p.name).collect()
}
pub(super) fn session_agents(api: &Api, preferred: Option<(String, String)>) -> Vec<String> {
    let mut available = profiles(api);
    if let Some((name, model)) = preferred
        && let Some(i) = available
            .iter()
            .position(|p| p.name == name && p.model == model)
    {
        available[..=i].rotate_right(1);
    }
    available.into_iter().map(|p| p.name).collect()
}
struct WorkspaceChoice {
    id: String,
    label: String,
}
#[derive(Template)]
#[template(path = "new-session.html")]
struct NewSession<'a> {
    page: Page<'a>,
    workspaces: Vec<WorkspaceChoice>,
    next: String,
    profiles: Vec<Profile>,
    models: Vec<(String, String)>,
    key: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspacePage {
    after: Option<WorkspaceId>,
}
pub(super) async fn new_session(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    axum::extract::Query(query): axum::extract::Query<WorkspacePage>,
) -> Result<Response> {
    let mut rows = api
        .query(move |db| {
            db.workspace_records(query.after.as_ref(), 101)
                .map_err(|_| unavailable())
        })
        .await?;
    let more = rows.len() > 100;
    rows.truncate(100);
    let workspaces = rows
        .into_iter()
        .map(|v| {
            Ok(WorkspaceChoice {
                id: v["id"].as_str().ok_or_else(unavailable)?.into(),
                label: v["definition"]["label"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .into(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let next = if more {
        workspaces.last().map(|w| w.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    let profiles = profiles(&api);
    let mut seen = std::collections::BTreeSet::new();
    let models = profiles
        .iter()
        .filter(|p| seen.insert(p.model.clone()))
        .map(|p| (p.model.clone(), format!("{} · {}", p.provider, p.upstream)))
        .collect();
    html(&NewSession {
        page: page(
            session
                .navigation
                .locale
                .text("New session", "Nouvelle session"),
            "sessions",
            &session,
        ),
        workspaces,
        profiles,
        models,
        next,
        key: random()?,
    })
}
#[derive(Template)]
#[template(path = "action-error.html")]
struct ActionError<'a> {
    page: Page<'a>,
    message: &'a str,
    back: &'a str,
}
fn action_message(locale: Locale, error: &ApiError) -> &'static str {
    // Service reasons and wire codes stay intact. Only their browser presentation varies.
    let model_mismatch = "Choisissez le modèle configuré pour ce profil d’agent.";
    if error.2 == model_mismatch {
        return locale.text(
            "Choose the model configured for this agent profile.",
            model_mismatch,
        );
    }
    let french = match error.2 {
        "Choose a configured text agent." => "Choisissez un agent de texte configuré.",
        "Choose UTF-8 text files" => "Sélectionnez des fichiers texte UTF-8.",
        "This gate is no longer awaiting that decision." => {
            "Cette étape n’attend plus cette décision."
        }
        "This verification checkpoint changed. Reload the inspector." => {
            "Le point de vérification a changé. Rechargez l’inspecteur."
        }
        "invalid session title" => "Le titre de la session est invalide.",
        "unknown agent profile" => "Le profil d’agent est inconnu.",
        "unknown model profile" => "Le profil de modèle est inconnu.",
        "agent and input are required" => "L’agent et le message sont obligatoires.",
        "invalid or duplicate attachment name" => {
            "Le nom de la pièce jointe est invalide ou dupliqué."
        }
        "attachment must be UTF-8 text" => "La pièce jointe doit être du texte UTF-8.",
        "invalid idempotency key" => "La clé d’idempotence est invalide.",
        "idempotency key already used for another request" => {
            "La clé d’idempotence a déjà servi pour une autre requête."
        }
        "stale expected sequence" => "La séquence a changé. Rechargez la page.",
        "run already terminal" => "L’exécution est déjà terminée.",
        "stale approval" | "stale native tool approval" => {
            "L’approbation a changé. Rechargez la page."
        }
        "approval expired, revoked or stale" => {
            "L’approbation a expiré, a été révoquée ou a changé."
        }
        "native tool approval expired" => "L’approbation de l’outil a expiré.",
        "installed tool revision changed" => "La révision de l’outil installé a changé.",
        _ => match error.1 {
            "denied" => "L’opération est refusée.",
            "not_found" => "L’enregistrement est introuvable.",
            "unavailable" => "Le runtime est occupé ou indisponible.",
            "queue_full" => "La file d’exécution est pleine.",
            "too_large" => "La requête dépasse la limite configurée.",
            "outcome_unknown" => "Le résultat externe doit être réconcilié.",
            "conflict" => "L’état a changé. Rechargez la page avant de réessayer.",
            "invalid_request" => "Les données de la requête sont invalides.",
            _ => "Le service n’a pas pu terminer cette opération.",
        },
    };
    locale.text(error.2, french)
}
pub(super) fn present(error: ApiError, session: &Session, back: &str) -> Result<Response> {
    let mut response = html(&ActionError {
        page: page(
            session
                .navigation
                .locale
                .text("Action unavailable", "Action indisponible"),
            "sessions",
            session,
        ),
        message: action_message(session.navigation.locale, &error),
        back,
    })?;
    *response.status_mut() = error.0;
    Ok(response)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    #[serde(default)]
    csrf: String,
    key: String,
    workspace_id: WorkspaceId,
    title: String,
    agent: String,
    model: String,
}
pub(super) async fn create(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Result<Response> {
    let data: Create = form(request, 8192).await?;
    api.require_current(&session, &data.csrf)?;
    let req = StartSession {
        workspace_id: data.workspace_id,
        title: (!data.title.trim().is_empty()).then_some(data.title),
    };
    match api
        .run_service(Caller::browser(session.clone()), move |s| {
            s.start_profiled_session(req, &data.key, &data.agent, &data.model)
        })
        .await
    {
        Ok(view) => Ok(Redirect::to(&format!("/sessions/{}", view.id.as_str())).into_response()),
        Err(e) => present(e, &session, "/sessions/-/new"),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    #[serde(default)]
    csrf: String,
    key: String,
    agent: String,
    input: String,
}
async fn composer(
    api: &Api,
    session: &Session,
    request: Request,
) -> Result<(Message, Vec<tenon_store::uploads::TextUpload>)> {
    use axum::{
        body::{Body, to_bytes},
        extract::{FromRequest, Multipart},
        http::header,
    };
    use tenon_store::uploads::{FILE_BYTES, FILES, TOTAL_BYTES, TextUpload};
    let mime = super::single(request.headers(), &header::CONTENT_TYPE)?
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if !mime.eq_ignore_ascii_case("multipart/form-data") {
        return Ok((
            form(request, api.0.body_limit * 3 + 2048).await?,
            Vec::new(),
        ));
    }
    let (parts, body) = request.into_parts();
    let wire = to_bytes(body, api.0.body_limit.min(4 * 65536 + TOTAL_BYTES) + 8192)
        .await
        .map_err(|_| super::workflows::too_large())?;
    let mut multipart = Multipart::from_request(Request::from_parts(parts, Body::from(wire)), api)
        .await
        .map_err(|_| super::invalid())?;
    let mut values = std::collections::BTreeMap::new();
    let mut uploads = Vec::new();
    let mut total = 0;
    while let Some(field) = multipart.next_field().await.map_err(|_| super::invalid())? {
        let name = field.name().ok_or_else(super::invalid)?.to_owned();
        if name == "attachments" {
            let filename = field.file_name().ok_or_else(super::invalid)?.to_owned();
            let mime = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .split(';')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !mime.starts_with("text/")
                && !matches!(
                    mime.as_str(),
                    "application/json" | "application/octet-stream"
                )
            {
                return Err(ApiError(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "attachment_type",
                    session.navigation.locale.text(
                        "Choose UTF-8 text files",
                        "Sélectionnez des fichiers texte UTF-8",
                    ),
                ));
            }
            let bytes = field.bytes().await.map_err(|_| super::invalid())?;
            if filename.is_empty() && bytes.is_empty() {
                continue;
            }
            total += bytes.len();
            if uploads.len() >= FILES || bytes.len() > FILE_BYTES || total > TOTAL_BYTES {
                return Err(super::workflows::too_large());
            }
            let text = String::from_utf8(bytes.to_vec()).map_err(|_| {
                ApiError(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "attachment_encoding",
                    session.navigation.locale.text(
                        "Choose UTF-8 text files",
                        "Sélectionnez des fichiers texte UTF-8",
                    ),
                )
            })?;
            uploads.push(TextUpload {
                name: filename,
                text,
            });
        } else {
            if !matches!(name.as_str(), "csrf" | "key" | "agent" | "input")
                || field.file_name().is_some()
                || values.contains_key(&name)
            {
                return Err(super::invalid());
            }
            let bytes = field.bytes().await.map_err(|_| super::invalid())?;
            if bytes.len()
                > if name == "input" {
                    api.0.body_limit
                } else {
                    512
                }
            {
                return Err(super::workflows::too_large());
            }
            let value = String::from_utf8(bytes.to_vec()).map_err(|_| super::invalid())?;
            if name == "csrf" {
                api.require_current(session, &value)?;
            }
            values.insert(name, value);
        }
    }
    let mut take = |k| values.remove(k).ok_or_else(super::invalid);
    Ok((
        Message {
            csrf: take("csrf")?,
            key: take("key")?,
            agent: take("agent")?,
            input: take("input")?,
        },
        uploads,
    ))
}

pub(super) async fn send(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<SessionId>,
    request: Request,
) -> Result<Response> {
    let (data, uploads) = composer(&api, &session, request).await?;
    api.require_current(&session, &data.csrf)?;
    let back = format!("/sessions/{}", id.as_str());
    if !agents(&api).contains(&data.agent) {
        return present(
            ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "agent",
                "Choose a configured text agent.",
            ),
            &session,
            &back,
        );
    }
    let submitted_key = data.key.clone();
    let req = StartRun {
        session_id: id,
        agent: data.agent,
        input: data.input,
        contract_revision: None,
    };
    match api
        .run_service(Caller::browser(session.clone()), move |s| {
            s.start_uploaded_run(req, &data.key, &uploads)
        })
        .await
    {
        Ok(run) => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("run", run.id.as_str())
                .append_pair("sent", &submitted_key)
                .finish();
            Ok(Redirect::to(&format!("{back}?{query}")).into_response())
        }
        Err(e) => present(e, &session, &back),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    #[serde(default)]
    csrf: String,
    key: String,
    expected_seq: Counter,
}
pub(super) async fn cancel(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    let data: Control = form(request, 4096).await?;
    api.require_current(&session, &data.csrf)?;
    let url = format!("/runs/{}", id.as_str());
    match api
        .run_service(Caller::browser(session.clone()), move |s| {
            s.cancel(&id, data.expected_seq, &data.key)
        })
        .await
    {
        Ok(_) => Ok(Redirect::to(&url).into_response()),
        Err(e) => present(e, &session, &url),
    }
}

#[derive(Serialize)]
pub(super) struct Preview {
    pub seal: String,
    pub path: String,
    pub lines: Vec<DiffLine>,
    pub notice: String,
    pub stale: bool,
}

#[derive(Serialize)]
pub(super) struct DiffLine {
    pub class: &'static str,
    pub text: String,
}

fn preview(
    store: &tenon_store::Store,
    run: &RunId,
    seal: &str,
    path: &str,
    locale: Locale,
) -> Preview {
    use tenon_runtime::checkpoints::{self, Error};
    let mut p = Preview {
        seal: seal.into(),
        path: path.into(),
        lines: vec![],
        notice: String::new(),
        stale: false,
    };
    match checkpoints::pending_write_diff(store, run, seal) {
        Ok(text) if text == "No text changes." => {
            p.notice = locale
                .text("The content is unchanged.", "Le contenu restera identique.")
                .into()
        }
        Ok(text) => {
            if text.lines().count() > 240 {
                p.notice=locale.text("Preview limited to 240 lines. The sealed proposal contains the complete content.", "Aperçu limité à 240 lignes. Le contenu complet figure dans la proposition scellée.").into();
            }
            p.lines = text
                .lines()
                .take(240)
                .map(|line| DiffLine {
                    class: if line.starts_with('-') {
                        "minus"
                    } else if line.starts_with('+') {
                        "plus"
                    } else {
                        "context"
                    },
                    text: line.into(),
                })
                .collect();
        }
        Err(Error::Invalid("binary content")) => p.notice = locale
            .text(
                "The original contains non-text bytes. See the sealed proposal.",
                "L’original contient des octets non textuels. Consultez la proposition scellée.",
            )
            .into(),
        Err(_) => {
            p.stale = true;
            p.notice=locale.text("The original is unavailable or its digest changed. A new proposal is required.", "L’original est indisponible ou son empreinte a changé. Une nouvelle proposition est nécessaire.").into();
        }
    }
    p
}

pub(super) struct Approval {
    pub id: String,
    pub seal: String,
    pub seq: String,
    pub description: String,
    pub preview: Option<Preview>,
}
pub(super) fn approval(
    store: &mut tenon_store::Store,
    id: &RunId,
    locale: Locale,
) -> Result<Option<Approval>> {
    tenon_runtime::plugin_tools::pending_approval(store,id).map_err(super::super::runs::failure)?.map(|p|{
        let get=|k:&str|p[k].as_str().map(str::to_owned).ok_or_else(unavailable);
        let seal=get("seal")?;
        let diff=if p["effect"]["operation"]=="workspace.write"{
            let path=p["input"]["path"].as_str().ok_or_else(unavailable)?;
            Some(preview(store,id,&seal,path,locale))
        }else{None};
        Ok(Approval{id:get("approval_id")?,seal,seq:get("expected_seq")?,preview:diff,
            description:serde_json::to_string_pretty(&serde_json::json!({"effect":p["effect"],"input":p["input"],"limits":p["limits"]})).map_err(|_|unavailable())?})
    }).transpose()
}
pub(super) async fn review_diff(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path((id, seal)): Path<(RunId, String)>,
) -> Result<axum::Json<Preview>> {
    let locale = session.navigation.locale;
    api.operator(Some(Extension(session)), move |db| {
        let item = approval(db, &id, locale)?
            .filter(|v| v.seal == seal)
            .and_then(|v| v.preview)
            .ok_or_else(super::not_found)?;
        Ok(axum::Json(item))
    })
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    #[serde(default)]
    csrf: String,
    key: String,
    expected_seq: Counter,
    approval_id: String,
    seal: String,
    decision: tenon_runtime::plugin_tools::ApprovalChoice,
    #[serde(default)]
    session_id: Option<SessionId>,
}
pub(super) async fn decide(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
    req: Request,
) -> Result<Response> {
    let form: Decision = form(req, 4096).await?;
    api.require_current(&session, &form.csrf)?;
    let back = form
        .session_id
        .as_ref()
        .map(|sid| format!("/sessions/{}?run={}", sid.as_str(), id.as_str()))
        .unwrap_or_else(|| format!("/runs/{}", id.as_str()));
    let req = tenon_runtime::plugin_tools::ApproveRequest {
        expected_seq: form.expected_seq,
        approval_id: form.approval_id,
        seal: form.seal,
        decision: form.decision,
    };
    match api
        .operator(Some(Extension(session.clone())), move |db| {
            if let Some(sid) = form.session_id {
                let auth = tenon_runtime::runs::Authority::local(db)
                    .map_err(super::super::runs::failure)?;
                if db
                    .run_view(&auth, &id)
                    .map_err(super::super::runs::failure)?
                    .session_id
                    != sid
                {
                    return Err(super::not_found());
                }
            }
            tenon_runtime::plugin_tools::decide_run(db, &id, &req, &form.key)
                .map_err(super::super::runs::failure)
        })
        .await
    {
        Ok(_) => Ok(Redirect::to(&back).into_response()),
        Err(e) => present(e, &session, &back),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowDecision {
    csrf: String,
    node: String,
    ordinal: u8,
    generation: Counter,
    granted: bool,
}

pub(super) async fn workflow_decision(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    use tenon_runtime::workflow::{Error, GateDecision, advance_with_config};
    let decision: WorkflowDecision = form(request, 4096).await?;
    api.require_current(&session, &decision.csrf)?;
    let back = format!("/runs/{}", id.as_str());
    let settings = api.clone();
    match api
        .operator(Some(Extension(session.clone())), move |db| {
            let config = settings.config();
            advance_with_config(
                db,
                &id,
                Some(GateDecision {
                    node: &decision.node,
                    generation: decision.generation,
                    ordinal: decision.ordinal,
                    granted: decision.granted,
                }),
                config.as_deref(),
            )
            .map_err(|e| match e {
                Error::Stale => ApiError(
                    StatusCode::CONFLICT,
                    "stale_gate",
                    "This gate is no longer awaiting that decision.",
                ),
                Error::Denied => super::super::denied(),
                _ => unavailable(),
            })
        })
        .await
    {
        Ok(_) => Ok(Redirect::to(&back).into_response()),
        Err(error) => present(error, &session, &back),
    }
}
