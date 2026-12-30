//! Stock client read routes over this gateway's profile and canonical transcript.
use super::*;
use auth::{Access, error, protected};
use axum::extract::Path as RoutePath;
use mercury_library::{ArchiveFilter, SessionQuery, SessionSource};

pub(super) fn profile_matches(shared: &Shared, profile: Option<&str>, allow_all: bool) -> bool {
    profile.is_none_or(|name| {
        matches!(name, "" | "current")
            || name == shared.profile_name
            || name == shared.profile_id
            || (allow_all && name == "all")
    })
}

pub(super) async fn profiles(access: Access, State(shared): State<Arc<Shared>>) -> Response {
    let revision = match profile_admission(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    // Counted as the profile list counts it: installed skills that are not turned off.
    let skill_count = mercury_engine::skill_catalog::status(shared.library.root())
        .map_or(0, |skills| skills.installed.difference(&skills.disabled).count());
    let provider = shared.provider();
    // A profile installed from a distribution names it; a damaged manifest is not a reason to fail
    // the listing, so it reads as a profile built by hand.
    let (distribution_name, distribution_version, distribution_source) =
        match mercury_library::distribution::Manifest::read(shared.library.root()) {
            Ok(Some(manifest)) => (json!(manifest.name), json!(manifest.version), json!(manifest.source)),
            _ => (Value::Null, Value::Null, Value::Null),
        };
    protected_read(&shared, access.member(), revision, json!({"profiles":[{
        "name":shared.profile_name,"path":shared.library.root(),"is_default":shared.profile_name=="default",
        "model":provider.model,"provider":provider_label(&provider),
        "has_env":!provider.api_key.is_empty(),"skill_count":skill_count,"gateway_running":true,
        "description":"","description_auto":false,"display_name":"","bot_title":"","ui_meta":{},
        "distribution_name":distribution_name,"distribution_version":distribution_version,"distribution_source":distribution_source,"has_alias":false
    }]}))
}

pub(super) async fn active(access: Access, State(shared): State<Arc<Shared>>) -> Response {
    let revision = match profile_admission(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    protected_read(&shared, access.member(), revision, json!({"active":shared.profile_name,"current":shared.profile_name}))
}

fn refusal() -> Response {
    error(StatusCode::FORBIDDEN, "This account cannot access that operation")
}

use crate::teams::general_scope;
use reliquary_governance::PolicyRevision;

fn profile_admission(shared: &Shared, access: &Access) -> Result<Option<PolicyRevision>, Response> {
    access.member().map(|actor| shared.member_scope_access(
        &actor, general_scope(actor.profile()), &["view_profile"],
    ).map_err(|_| refusal())).transpose()
}

fn member_revision(shared: &Shared, access: &Access) -> Result<Option<PolicyRevision>, Response> {
    access.member().map(|actor| shared.auth.teams.current(&actor).map_err(|_| refusal())).transpose()
}

fn protected_read(
    shared: &Shared, actor: Option<teams::PolicyActor>, revision: Option<PolicyRevision>, value: Value,
) -> Response {
    let Some(actor) = actor else { return protected(value) };
    shared.auth.teams.publish(&actor, &[], |current| {
        if Some(current) == revision { protected(value) } else { refusal() }
    }).unwrap_or_else(|_| refusal())
}

#[derive(Clone, Default, Deserialize)]
pub(super) struct ListQuery {
    profile: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    min_messages: Option<i64>,
    archived: Option<String>,
    order: Option<String>,
    source: Option<String>,
    sources: Option<String>,
    exclude_sources: Option<String>,
    cwd_prefix: Option<String>,
}

fn csv(value: Option<&str>) -> impl Iterator<Item = &str> {
    value
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn source_for(summary: &SessionSummary, settings: &Settings) -> String {
    // Stock clients name scheduled-job chats `cron`: the cron sidebar selects them by that name,
    // and recents leave them out by it.
    if settings.source == "scheduled" {
        "cron".into()
    } else if settings.source.is_empty() {
        match &summary.source {
            SessionSource::Upstream { .. } => "hermes",
            SessionSource::Native | SessionSource::LegacyRust => "rust",
        }
        .into()
    } else {
        settings.source.clone()
    }
}

/// A listed conversation before its transcript is read: everything the filters
/// and paging need comes from the catalog and its settings.
struct Candidate {
    summary: mercury_library::SessionSummary,
    settings: Settings,
    source: String,
    cwd: Option<PathBuf>,
    // Weak, so a listing never makes a chat look in use to close or delete.
    live: Option<std::sync::Weak<LiveSession>>,
}

/// Filter the catalog, then let `render` choose which candidates to show. Only
/// those transcripts are read, so a page costs its own rows, not the whole catalog.
async fn with_candidates(
    shared: &Arc<Shared>,
    query: &ListQuery,
    archive: ArchiveFilter,
    recent: bool,
    member: Option<teams::PolicyActor>,
    render: impl FnOnce(&Shared, Vec<Candidate>) -> Value + Send + 'static,
) -> Result<Value> {
    let live: HashMap<_, _> = shared.sessions.lock().await.iter()
        .map(|(id, session)| (id.clone(), Arc::downgrade(session)))
        .collect();
    let shared = Arc::clone(shared);
    let query = query.clone();
    tokio::task::spawn_blocking(move || {
        let candidates = candidates(&shared, &query, archive, recent, live, member)?;
        Ok(render(&shared, candidates))
    }).await?
}

fn candidates(
    shared: &Shared,
    query: &ListQuery,
    archive: ArchiveFilter,
    recent: bool,
    mut live: HashMap<String, std::sync::Weak<LiveSession>>,
    member: Option<teams::PolicyActor>,
) -> Result<Vec<Candidate>> {
    let snapshot = shared.library.catalog_snapshot()?;
    let project_paths: HashMap<_, _> = snapshot
        .projects()
        .iter()
        .map(|project| (project.id.clone(), project.path.clone()))
        .collect();
    let mut catalog = snapshot.list_sessions(&SessionQuery {
        archive,
        ..Default::default()
    })?;
    // The catalog already preserves pin ordering. Use a stable sort within the unpinned partition.
    if !recent {
        catalog.sort_by(|left, right| {
            right.pinned.cmp(&left.pinned).then_with(|| {
                if left.pinned && right.pinned {
                    std::cmp::Ordering::Equal
                } else {
                    right.created_at.cmp(&left.created_at)
                }
            })
        });
    }
    let sources: Vec<_> = csv(query.sources.as_deref()).collect();
    let excluded: Vec<_> = csv(query.exclude_sources.as_deref()).collect();
    let min_messages = query.min_messages.unwrap_or(0).max(0) as usize;
    let mut rows = Vec::new();
    for summary in catalog {
        if member.is_some_and(|actor| !shared.member_views_session(&actor, &summary)) {
            continue;
        }
        // One unreadable conversation is left out rather than failing the whole listing.
        let Ok(settings) = Settings::read(&summary.directory) else {
            continue;
        };
        let source = source_for(&summary, &settings);
        let source_match = if let Some(exact) = query.source.as_deref().filter(|s| !s.is_empty()) {
            exact == source
        } else {
            sources.is_empty() || sources.contains(&source.as_str())
        };
        if !source_match || excluded.contains(&source.as_str()) {
            continue;
        }
        let cwd = summary
            .project_id
            .as_ref()
            .and_then(|id| project_paths.get(id))
            .cloned()
            .or(settings.cwd.clone());
        if query
            .cwd_prefix
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|prefix| cwd.as_ref().is_none_or(|cwd| !cwd.starts_with(prefix)))
        {
            continue;
        }
        let live = live.remove(&summary.id);
        let session = live.as_ref().and_then(std::sync::Weak::upgrade);
        // Every turn is at least one message, so "any messages" needs only the turn count.
        let enough = match (min_messages, &session) {
            (0, _) => true,
            (_, Some(session)) => message_count(&lock(&session.view).history) >= min_messages,
            (1, None) => mercury_engine::conversation_turns(&summary.directory).is_ok_and(|turns| turns > 0),
            (_, None) => read_history(&summary.directory).is_ok_and(|history| message_count(&history) >= min_messages),
        };
        if enough {
            drop(session);
            rows.push(Candidate { summary, settings, source, cwd, live });
        }
    }
    Ok(rows)
}

/// The listing row for one candidate. A chat whose transcript cannot be read is listed as
/// unavailable: left out, it would make a page shorter than its total says and hide the chats after it.
fn row(shared: &Shared, candidate: &Candidate) -> Value {
    let Candidate { summary, settings, source, cwd, live } = candidate;
    let (history, running, unavailable, authority) = match live.as_ref().and_then(std::sync::Weak::upgrade) {
        Some(session) => {
            let view = lock(&session.view);
            (view.history.clone(), view.running, false, Some(view.authority.clone()))
        }
        None => match read_record(&summary.directory) {
            Ok(record) => (record.history, false, false, record.authority),
            Err(_) => (History::default(), false, true, None),
        },
    };
    let preview = history.turns.first().map(|t| shorten(&t.prompt, 160));
    let last_reply = visible_last_reply(&history, authority.as_ref());
    let tool_call_count = history
        .turns
        .iter()
        .flat_map(|turn| &turn.entries)
        .map(|entry| match entry {
            Entry::Assistant { calls, .. } => calls.len(),
            _ => 0,
        })
        .sum::<usize>();
    let usage = mercury_engine::usage::summary(&summary.directory).unwrap_or_default();
    let mut row = json!({
        "id":summary.id,"title":summary.title,"source":source,"profile":shared.profile_name,"unavailable":unavailable,
        "project_id":summary.project_id,"is_default_profile":shared.profile_name=="default",
        "started_at":epoch_time(&summary.created_at),"last_active":epoch_time(summary.recency()),
        // Stock clients require the billing keys even without a session price.
        "actual_cost_usd":null,"estimated_cost_usd":null,
        "billing_provider":null,"billing_base_url":null,"billing_mode":null,
        "cost_status":null,"cost_source":null,"pricing_version":null,
        "api_call_count":usage.metered_requests,
        "input_tokens":usage.total.input,"output_tokens":usage.total.output,
        "cache_read_tokens":usage.total.cache_read,"cache_write_tokens":usage.total.cache_write,
        "ended_at":null,"message_count":message_count(&history),"tool_call_count":tool_call_count,
        "preview":preview,"last_reply_preview":last_reply,"model":settings.model.clone().unwrap_or_else(|| shared.provider().model),
        "cwd":cwd,"is_active":running,"archived":summary.archived,"pinned":summary.pinned,
        "profile_name":shared.profile_name,"parent_session_id":summary.parent_id,
        "hidden":u8::from(summary.hidden),"unread":false,"rewind_count":0,
        "compression_fallback_streak":0,"compression_ineffective_count":0
    });
    // The Mobile decoder distinguishes absent keys from JSON null.
    for key in [
        "chat_id", "chat_type", "compression_failure_cooldown_until",
        "compression_failure_error", "compression_recovery_deadline", "display_name",
        "end_reason", "expiry_finalized", "git_branch", "git_metadata_generation", "git_repo_root",
        "handoff_error", "handoff_platform", "handoff_state", "last_activity_at",
        "last_activity_description", "last_activity_provenance", "last_read_at", "model_config",
        "origin_json", "reasoning_tokens", "session_key", "system_prompt", "system_prompt_hash",
        "thread_id", "title_source", "tool_names", "transport_profile", "user_id",
    ] {
        row[key] = Value::Null;
    }
    row
}

fn rows<'a>(shared: &Shared, page: impl IntoIterator<Item = &'a Candidate>) -> Vec<Value> {
    page.into_iter().map(|candidate| row(shared, candidate)).collect()
}

async fn list(shared: Arc<Shared>, query: ListQuery, aggregated: bool, access: Access) -> Response {
    let revision = match member_revision(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    let member = access.member();
    if !profile_matches(&shared, query.profile.as_deref(), aggregated) {
        return error(
            StatusCode::FORBIDDEN,
            "This gateway serves a different profile",
        );
    }
    let limit = query.limit.unwrap_or(20);
    if limit > if aggregated { 500 } else { 100 } {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Limit exceeds the maximum for this route",
        );
    }
    let offset = query.offset.unwrap_or(0);
    let archive = match query.archived.as_deref().unwrap_or("exclude") {
        "exclude" => ArchiveFilter::Active,
        "only" => ArchiveFilter::Archived,
        "include" => ArchiveFilter::All,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "archived must be one of: exclude, only, include",
            );
        }
    };
    let recent =
        match query
            .order
            .as_deref()
            .unwrap_or(if aggregated { "recent" } else { "created" })
        {
            "recent" => true,
            "created" => false,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "order must be one of: created, recent",
                );
            }
        };
    let listed = with_candidates(&shared, &query, archive, recent, member, move |shared, candidates| {
        let all: Vec<_> = candidates.iter().collect();
        json!({"total":all.len(),"sessions":rows(shared, pinned_page(&all, offset, limit))})
    }).await;
    let Ok(listed) = listed else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
    };
    let total = listed["total"].clone();
    let mut page = listed["sessions"].as_array().cloned().unwrap_or_default();
    if archive == ArchiveFilter::Archived {
        let pins = with_candidates(&shared, &query, ArchiveFilter::Active, recent, member, |shared, candidates| {
            json!(rows(shared, candidates.iter().filter(|candidate| candidate.summary.pinned)))
        }).await;
        let Ok(pins) = pins else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
        };
        page.extend(pins.as_array().cloned().unwrap_or_default());
    }
    let mut result =
        json!({"sessions":page,"total":total,"limit":limit,"offset":offset,"storage":{}});
    if aggregated {
        result["profile_totals"] = json!({&shared.profile_name:total});
        result["errors"] = json!([]);
    }
    protected_read(&shared, member, revision, result)
}

/// A page, plus the pinned rows just past its end on the first page.
fn pinned_page<'a>(rows: &[&'a Candidate], offset: usize, limit: usize) -> Vec<&'a Candidate> {
    let mut page: Vec<_> = rows.iter().skip(offset).take(limit).copied().collect();
    if offset == 0 && limit > 0 {
        page.extend(
            rows.iter()
                .skip(limit)
                .take_while(|row| row.summary.pinned)
                .copied(),
        );
    }
    page
}
pub(super) async fn sessions(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ListQuery>,
) -> Response {
    list(shared, query, false, access).await
}

pub(super) async fn profile_sessions(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ListQuery>,
) -> Response {
    list(shared, query, true, access).await
}

#[derive(Deserialize)]
pub(super) struct SidebarQuery {
    profile: Option<String>,
    recents_profile: Option<String>,
    recents_limit: Option<i64>,
    recents_exclude: Option<String>,
    cron_limit: Option<i64>,
    messaging_limit: Option<i64>,
    messaging_exclude: Option<String>,
}

pub(super) async fn sidebar(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<SidebarQuery>,
) -> Response {
    if !profile_matches(&shared, query.profile.as_deref(), true)
        || !profile_matches(&shared, query.recents_profile.as_deref(), true)
    {
        return error(
            StatusCode::FORBIDDEN,
            "This gateway serves a different profile",
        );
    }
    let q = ListQuery {
        min_messages: Some(1),
        ..Default::default()
    };
    let recents_excluded: Vec<String> = csv(query.recents_exclude.as_deref()).map(str::to_owned).collect();
    let messaging_excluded: Vec<String> = csv(query.messaging_exclude.as_deref()).map(str::to_owned).collect();
    let recents_limit = query.recents_limit.unwrap_or(20).clamp(1, 500) as usize;
    let cron_limit = query.cron_limit.unwrap_or(50).clamp(1, 500) as usize;
    let messaging_limit = query.messaging_limit.unwrap_or(100).clamp(1, 500) as usize;
    let revision = match member_revision(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    let member = access.member();
    let sidebar = with_candidates(&shared, &q, ArchiveFilter::Active, true, member, move |shared, candidates| {
        let bucket = |keep: &dyn Fn(&str) -> bool| -> Vec<&Candidate> {
            candidates.iter().filter(|c| keep(&c.source)).collect()
        };
        let recents = bucket(&|source| !recents_excluded.iter().any(|s| s == source));
        let cron = bucket(&|source| source == "cron");
        let messaging = bucket(&|source| !messaging_excluded.iter().any(|s| s == source));
        // The buckets overlap. Render each selected session once so its snapshot
        // is consistent across the response and its transcript is only read once.
        let mut rendered = HashMap::new();
        let mut render = |page: Vec<&Candidate>| -> Vec<Value> {
            page.into_iter().map(|candidate| {
                rendered.entry(candidate.summary.id.clone())
                    .or_insert_with(|| row(shared, candidate)).clone()
            }).collect()
        };
        let recent_rows = render(pinned_page(&recents, 0, recents_limit));
        let cron_rows = render(pinned_page(&cron, 0, cron_limit));
        let messaging_rows = render(pinned_page(&messaging, 0, messaging_limit));
        json!({
            "recents":{"sessions":recent_rows,
                "profiles_truncated":{&shared.profile_name:recents.len()>=recents_limit},"profiles_usage":{}},
            "cron":{"sessions":cron_rows},
            "messaging":{"sessions":messaging_rows,
                "total":messaging.len()},"errors":[],"storage":{}
        })
    }).await;
    match sidebar {
        Ok(sidebar) => protected_read(&shared, member, revision, sidebar),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable"),
    }
}

#[derive(Deserialize)]
pub(super) struct HistoryPath {
    session_id: String,
    message_id: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    profile: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    order: Option<String>,
    before_cursor: Option<String>,
    include_compacted: Option<bool>,
    tool_preview_chars: Option<usize>,
}

pub(super) async fn history(
    access: Access,
    State(shared): State<Arc<Shared>>,
    RoutePath(HistoryPath { session_id: requested, message_id }): RoutePath<HistoryPath>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if !profile_matches(&shared, query.profile.as_deref(), false) {
        return error(
            StatusCode::FORBIDDEN,
            "This gateway serves a different profile",
        );
    }
    let order = query.order.as_deref().unwrap_or(if query.limit.is_some() {
        "oldest"
    } else {
        "latest"
    });
    if !matches!(order, "oldest" | "latest") {
        return error(
            StatusCode::BAD_REQUEST,
            "order must be one of: oldest, latest",
        );
    }
    if query.tool_preview_chars == Some(0) {
        return error(
            StatusCode::BAD_REQUEST,
            "tool_preview_chars must be a positive integer",
        );
    }
    let member = access.member();
    let summary = if let Ok(summary) = shared.library.session(&requested) {
        summary
    } else {
        let Ok(rows) = shared.library.list_sessions(&SessionQuery {
            archive: ArchiveFilter::All,
            include_hidden: true,
            ..Default::default()
        }) else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
        };
        let mut matches = rows
            .into_iter()
            .filter(|row| row.id.starts_with(&requested) && member.is_none_or(|actor| shared.member_views_session(&actor, row)));
        match (matches.next(), matches.next()) {
            (Some(row), None) => row,
            _ => return error(StatusCode::NOT_FOUND, "Session not found"),
        }
    };
    let revision = if let Some(actor) = member {
        match shared.authorize_member_session(&actor, &summary, &["view_session"]) {
            Ok(revision) => Some(revision),
            Err(_) => return error(StatusCode::NOT_FOUND, "Session not found"),
        }
    } else { None };
    let id = summary.id;
    let limit = query.limit.unwrap_or(500).min(500);
    let offset = query.offset.unwrap_or(0);
    let scope = transcript_page::Scope {
        profile: &transcript_page::profile_key(&shared.library),
        session: &id,
        // Reads without a view flag have always included compacted rows.
        view: transcript_page::View::from_include_compacted(query.include_compacted.unwrap_or(true)),
    };
    let project = |mut message: Value| {
        message["id"] = message["row_id"].clone();
        message["session_id"] = json!(id);
        message["message_uid"] = message["message_id"].clone();
        message["active"] = json!(1);
        // Stock clients require this nullable key. Mercury keeps replay-only
        // context private and has no separate display-safe API sidecar.
        message["api_content"] = Value::Null;
        for key in ["codex_message_items", "codex_reasoning_items", "reasoning", "reasoning_content",
            "reasoning_details", "tool_call_id", "tool_calls", "tool_name", "token_count", "finish_reason",
            "platform_message_id", "display_kind", "display_metadata", "display_identity", "effect_disposition",
            "absorbed_message_uids", "tool_call_uids", "tool_call_uid"] {
            message.as_object_mut().expect("transcript row").entry(key).or_insert(Value::Null);
        }
        message["observed"] = json!(0);
        if message.get("timestamp").is_none() {
            message["timestamp"] = json!(epoch_time(&summary.created_at));
        }
        if let Some(name) = message.get("name").cloned() {
            message["tool_name"] = name;
        }
        message
    };
    let request = transcript_page::Request {
        latest: order == "latest",
        limit,
        offset,
        before_cursor: query.before_cursor.as_deref(),
    };
    let render = |history: &History, authority: Option<&Authority>| -> Result<Value, Response> {
        if let Some(row_id) = message_id {
            let Some(row) = transcript_page::single(history, authority, scope, row_id) else {
                return Err(error(StatusCode::NOT_FOUND, "Message not found"));
            };
            return Ok(json!({
                "session_id":id, "profile":shared.profile_name, "message":project(row)
            }));
        }
        let (transcript_page::Window { start, end, has_more, next_cursor }, mut messages) =
            match transcript_page::read(history, authority, scope, request) {
                Ok(page) => page,
                Err(detail) => return Err(error(StatusCode::BAD_REQUEST, detail)),
            };
        if let Some(limit) = query.tool_preview_chars {
            let first = transcript_page::hidden(history, scope.view) + start;
            tool_preview::bound_page(history, first, &mut messages, limit);
        }
        let page: Vec<_> = messages.into_iter().map(project).collect();
        Ok(json!({"session_id":id,"profile":shared.profile_name,"messages":page,
            "pagination":{"limit":limit,"offset":offset,"order":order,"returned":end-start,
                "has_more":has_more,"next_cursor":next_cursor}}),
        )
    };
    let live = shared.sessions.lock().await.get(&id).cloned();
    let body = if let Some(session) = live {
        let view = lock(&session.view);
        render(&view.history, Some(&view.authority))
    } else {
        let record = shared.library.session_dir(&id).and_then(|directory| read_record(&directory));
        let Ok(record) = record else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
        };
        render(&record.history, record.authority.as_ref())
    };
    match body {
        Ok(value) => protected_read(&shared, member, revision, value),
        Err(response) => response,
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;

    #[tokio::test]
    async fn profile_counts_compacted_turns_and_unavailable_rows_remain_visible() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let good = library.create_session(None,Some("Earlier healthy chat")).unwrap();
        let history = json!({"version":1,"turns":[turn("first"),turn("second")],"summary":{"through":1,"text":"first turn"}});
        mercury_engine::restore_conversation(&good.directory,history).unwrap();
        let later = library.create_session(None,Some("Latest chat")).unwrap();
        mercury_engine::restore_conversation(&later.directory,json!({"version":1,"turns":[turn("latest")]})).unwrap();
        library.set_session_flags(&later.id,None,Some(true)).unwrap();
        let config = || GatewayConfig::new(root.path(), Config { base_url:"http://127.0.0.1:1/v1".into(), model:"test".into(),api_key:String::new(), ..Default::default() });
        let gateway = Gateway::start(config()).await.unwrap();
        let get = async |path: &str| reqwest::Client::new().get(format!("{}{path}", gateway.http_url()))
            .bearer_auth(gateway.token()).send().await.unwrap().json::<Value>().await.unwrap();
        let profile = get("/api/profiles").await;
        assert_eq!(profile["profiles"][0]["distribution_name"], Value::Null, "a profile built by hand names no distribution");
        assert!(library.profiles().unwrap()[0].skill_count > 0);
        assert_eq!(profile["profiles"][0]["skill_count"],library.profiles().unwrap()[0].skill_count);
        let rows = get(&format!("/api/sessions/{}/messages",good.id)).await;
        assert_eq!(rows["messages"].as_array().unwrap().len(),4);
        for row in rows["messages"].as_array().unwrap() {
            for key in ["codex_message_items", "codex_reasoning_items", "reasoning_content", "tool_calls"] {
                assert_eq!(row.get(key), Some(&Value::Null), "{key}");
            }
            assert_eq!(row.get("api_content"), Some(&Value::Null));
        }
        let single = get(&format!("/api/sessions/{}/messages/1",good.id)).await;
        assert_eq!(single["message"].get("codex_message_items"), Some(&Value::Null));
        assert_eq!(single["message"].get("api_content"), Some(&Value::Null));
        assert_eq!(rows["messages"].as_array().unwrap().iter().filter(|row|row["compacted"]==1).count(),2);
        let active = format!("/api/sessions/{}/messages?limit=1&order=latest&include_compacted=false", good.id);
        let newest = get(&active).await;
        let cursor = newest["pagination"]["next_cursor"].as_str().unwrap();
        let earlier = get(&format!("{active}&before_cursor={cursor}")).await;
        assert_eq!(earlier["messages"][0]["row_id"], 3);
        assert_eq!(earlier["pagination"]["has_more"], false);
        assert_eq!(get(&format!("{active}&offset=2")).await["messages"], json!([]));
        let db=mercury_engine::db::open(root.path()).unwrap();
        let key = format!("sessions/{}",later.id);
        assert_eq!(db.execute("UPDATE conversations SET summary='{' WHERE id=?1",[key]).unwrap(),1);
        drop(db);
        let page = get("/api/sessions?limit=1").await;
        for key in [
            "actual_cost_usd", "estimated_cost_usd", "billing_provider", "billing_base_url",
            "billing_mode", "cost_status", "cost_source", "pricing_version",
        ] {
            assert_eq!(page["sessions"][0].get(key), Some(&Value::Null));
        }
        assert_eq!(page["total"],2);
        assert_eq!(page["sessions"][0]["id"],later.id);
        assert_eq!(page["sessions"][0]["unavailable"],true);
        assert_eq!(page["sessions"][0]["api_call_count"], 0);
        let sample = json!({"at_ms":1,"turn":0,"model":"fixture","route":"fixture",
            "input":5,"output":3,"cache_read":0,"cache_write":0});
        std::fs::write(good.directory.join("usage.jsonl"), format!("{sample}\n{sample}\n")).unwrap();
        let older = get("/api/sessions?limit=1&offset=1").await;
        let session = &older["sessions"][0];
        assert_eq!(session["id"], good.id);
        assert_eq!(session["api_call_count"], 2);
        assert_eq!(session["input_tokens"], 10);
        let sidebar = get("/api/profiles/sessions/sidebar").await;
        let home_row = sidebar["recents"]["sessions"].as_array().unwrap().iter()
            .find(|row| row["id"] == good.id).unwrap();
        assert_eq!(home_row["api_call_count"], 2);
        for key in ["billing_base_url", "chat_id", "system_prompt", "reasoning_tokens"] {
            assert_eq!(home_row.get(key), Some(&Value::Null));
        }
        assert_eq!(home_row["hidden"], 0);
        assert_eq!(home_row["compression_fallback_streak"], 0);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_listings_read_the_catalog_once_per_request() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let folder = root.path().join("Design");
        fs::create_dir(&folder).unwrap();
        let project = library
            .create_project(&folder, Some("Design work"), true)
            .unwrap();
        let chat = library
            .create_session(Some(&project.id), Some("Listed chat"))
            .unwrap();
        mercury_engine::restore_conversation(
            &chat.directory,
            json!({"version":1,"turns":[turn("hello")]}),
        )
        .unwrap();
        let config = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let mut gateway_config = GatewayConfig::new(root.path(), config);
        gateway_config.manual_memory_capture = true;
        let gateway = Gateway::start(gateway_config).await.unwrap();
        let root = gateway.shared.library.root().to_path_buf();
        let get = async |path: &str| {
            reqwest::Client::new()
                .get(format!("{}{path}", gateway.http_url()))
                .bearer_auth(gateway.token())
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };

        mercury_library::reset_catalog_read_count(&root);
        let page = get("/api/sessions").await;
        assert_eq!(page["total"], 1);
        assert_eq!(page["sessions"][0]["id"], chat.id);
        assert_eq!(
            mercury_library::catalog_read_count(&root),
            1,
            "session list"
        );

        mercury_library::reset_catalog_read_count(&root);
        let sidebar = get("/api/profiles/sessions/sidebar").await;
        assert_eq!(sidebar["recents"]["sessions"][0]["id"], chat.id);
        assert_eq!(
            mercury_library::catalog_read_count(&root),
            1,
            "sidebar"
        );

        mercury_library::reset_catalog_read_count(&root);
        let archived = get("/api/sessions?archived=only").await;
        assert_eq!(archived["total"], 0);
        assert_eq!(
            mercury_library::catalog_read_count(&root),
            2,
            "archived rows and active pins"
        );
        gateway.shutdown().await.unwrap();
    }

    fn turn(prompt: &str) -> mercury_engine::Turn {
        mercury_engine::Turn { message_times: vec![],
            prompt: prompt.into(), context: String::new(), attachments: vec![], model: "fixture".into(),
            entries: vec![Entry::Assistant { continuation: None, text: format!("re: {prompt}"), calls: vec![] }],
            status: mercury_engine::Status::Complete,
        }
    }

    #[tokio::test]
    async fn stock_sqlite_import_preserves_visible_rows_and_original_message_dates() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("source.db");
        let source = rusqlite::Connection::open(&source_path).unwrap();
        source.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL); INSERT INTO sessions VALUES ('original','cli',1600000000); CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL, tool_calls TEXT, tool_call_id TEXT, display_metadata TEXT, display_identity BLOB);").unwrap();
        for (id, role, content, timestamp) in [
            (1, "user", "Original question", Some(1_600_000_000.25)),
            (2, "assistant", "Checking", Some(1_600_000_001.5)),
            (3, "tool", "Recorded result", Some(1_600_000_002.75)),
            (4, "assistant", "Original answer", Some(1_600_000_003.0)),
            (5, "user", "Merged model context", Some(1_600_000_004.0)),
            (6, "user", "Next question", Some(1_700_000_000.125)),
            (7, "assistant", "Next answer", Some(1_700_000_001.875)),
            (8, "user", "Unknown date", None),
            (9, "assistant", "Unknown reply", Some(-1.0)),
        ] {
            source.execute("INSERT INTO messages(id,session_id,role,content,timestamp,display_identity) VALUES (?1,'original',?2,?3,?4,CAST(?3 AS BLOB))",
                rusqlite::params![id, role, content, timestamp]).unwrap();
        }
        let calls = json!([{"id":"call","type":"function","function":{"name":"clock","arguments":"{}"}}]).to_string();
        source.execute("UPDATE messages SET tool_calls=?1 WHERE id=2", [calls]).unwrap();
        source.execute("UPDATE messages SET tool_call_id='call' WHERE id=3", []).unwrap();
        let hidden = serde_json::to_string(&json!({"model_only":true})).unwrap();
        source.execute("UPDATE messages SET display_metadata=?1 WHERE id=5", [serde_json::to_string(&hidden).unwrap()]).unwrap();
        drop(source);
        let library = Library::open(root.path().join("native")).unwrap();
        let imported = library.import_upstream(&mercury_library::UpstreamHistory::open(&source_path).unwrap(), "original", None).unwrap();
        assert_eq!(imported.imported_messages, 8);
        let fallback = epoch_time(&imported.session.created_at);
        let gateway = Gateway::start(GatewayConfig::new(library.root(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        for (filter, count) in [("source=hermes", 1), ("sources=cli,hermes", 1), ("exclude_sources=hermes", 0)] {
            let page = reqwest::Client::new()
                .get(format!("{}/api/sessions?{filter}", gateway.http_url()))
                .bearer_auth(gateway.token()).send().await.unwrap().error_for_status().unwrap()
                .json::<Value>().await.unwrap();
            assert_eq!(page["total"], count, "{filter}");
            if count == 1 {
                assert_eq!(page["sessions"][0]["id"], imported.session.id);
                assert_eq!(page["sessions"][0]["source"], "hermes");
            }
        }
        let response = reqwest::Client::new()
            .get(format!("{}/api/sessions/{}/messages", gateway.http_url(), imported.session.id))
            .bearer_auth(gateway.token()).send().await.unwrap();
        assert!(response.status().is_success());
        let rows = response.json::<Value>().await.unwrap();
        let messages = rows["messages"].as_array().unwrap();
        let times: Vec<_> = messages.iter().map(|row| row["timestamp"].as_f64().unwrap()).collect();
        assert_eq!(times, [
            1_600_000_000.25, 1_600_000_001.5, 1_600_000_002.75, 1_600_000_003.0,
            1_700_000_000.125, 1_700_000_001.875, fallback, fallback,
        ]);
        assert_eq!(messages.iter().map(|row| row["content"].as_str().unwrap()).collect::<Vec<_>>(), [
            "Original question", "Checking", "Recorded result", "Original answer",
            "Next question", "Next answer", "Unknown date", "Unknown reply",
        ]);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_restored_chat_shows_when_each_message_was_sent_and_a_damaged_one_blocks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let library = mercury_library::Library::open(dir.path()).unwrap();
        let restored = library.create_session(None, Some("Restored")).unwrap();
        let mut history = serde_json::to_value(History::default()).unwrap();
        history["turns"] = json!([turn("earlier"), turn("later")]);
        history["authority"] = json!({"version":1,"generation":0,"receipts":[],"restored_times":{"0":1_600_000_000_000_000_000_i64,"1":1_700_000_000_000_000_000_i64}});
        mercury_engine::restore_conversation(&restored.directory, history).unwrap();
        // A chat whose gateway state cannot be read must not stop the gateway from starting.
        let damaged = library.create_session(None, Some("Damaged")).unwrap();
        let mut broken = serde_json::to_value(History::default()).unwrap();
        broken["authority"] = json!({"version":1,"generation":0,"receipts":"unreadable"});
        mercury_engine::restore_conversation(&damaged.directory, broken).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), mercury_engine::Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let url = format!("{}/api/sessions/{}/messages", gateway.http_url(), restored.id);
        let rows = reqwest::Client::new().get(url).bearer_auth(gateway.token()).send().await.unwrap().json::<Value>().await.unwrap();
        let times: Vec<_> = rows["messages"].as_array().unwrap().iter().map(|row| row["timestamp"].as_f64().unwrap()).collect();
        assert_eq!(times, [1_600_000_000.0, 1_600_000_000.0, 1_700_000_000.0, 1_700_000_000.0], "{rows}");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cursors_survive_restart_but_do_not_follow_a_copied_default_profile() {
        fn copy_closed(source: &Path, copy: &Path) {
            fs::create_dir(copy).unwrap();
            for entry in fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let target = copy.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_closed(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("first");
        let copied = dir.path().join("second");
        let library = Library::open(&original).unwrap();
        let source = dir.path().join("upstream.db");
        rusqlite::Connection::open(&source).unwrap().execute_batch(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL);
             INSERT INTO sessions VALUES ('long','cli',1600000000);
             CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL);
             WITH RECURSIVE positions(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM positions WHERE n<600)
             INSERT INTO messages SELECT n,'long',CASE n%2 WHEN 1 THEN 'user' ELSE 'assistant' END,
                 'row '||n, 1600000000+n FROM positions;"
        ).unwrap();
        let upstream = mercury_library::UpstreamHistory::open(&source).unwrap();
        let imported = library.import_upstream(&upstream, "long", None).unwrap();
        assert_eq!(imported.imported_messages, 600);
        let chat = imported.session;
        drop(library);
        copy_closed(&original, &copied);

        let start = async |home: &Path| {
            Gateway::start(GatewayConfig::new(
                home,
                Config {
                    base_url: "http://127.0.0.1:1/v1".into(),
                    model: "fixture".into(),
                    api_key: String::new(),
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
        };
        let read = async |gateway: &RunningGateway, query: &str| {
            let url = format!(
                "{}/api/sessions/{}/messages?limit=127&order=latest{query}",
                gateway.http_url(),
                chat.id
            );
            let response = reqwest::Client::new()
                .get(url)
                .bearer_auth(gateway.token())
                .send()
                .await
                .unwrap();
            (response.status(), response.json::<Value>().await.unwrap())
        };
        let gateway = start(&original).await;
        let (_, latest) = read(&gateway, "").await;
        let cursor = latest["pagination"]["next_cursor"].as_str().unwrap();
        let query = format!("&before_cursor={cursor}");
        gateway.shutdown().await.unwrap();

        let (mut history, _) = mercury_engine::read_conversation(&chat.directory).unwrap();
        history.turns.push(turn("appended after the first page"));
        mercury_engine::restore_conversation(
            &chat.directory,
            serde_json::to_value(&history).unwrap(),
        )
        .unwrap();
        let owner = start(&original).await;
        let (_, current) = read(&owner, "").await;
        assert_eq!(
            current["messages"][126]["content"],
            "re: appended after the first page"
        );
        let (status, older) = read(&owner, &query).await;
        assert_eq!(status, StatusCode::OK);
        let mut assembled = latest["messages"].as_array().unwrap().clone();
        let mut page = older.clone();
        loop {
            let earlier = page["messages"].as_array().unwrap();
            assert!(!earlier.is_empty() && earlier.len() <= 127);
            assembled.splice(0..0, earlier.iter().cloned());
            assert!(assembled.len() <= 600);
            if page["pagination"]["has_more"] == false {
                assert!(page["pagination"]["next_cursor"].is_null());
                break;
            }
            let before = page["pagination"]["next_cursor"].as_str().unwrap();
            page = read(&owner, &format!("&before_cursor={before}")).await.1;
        }
        assert_eq!(assembled.len(), 600);
        for (index, message) in assembled.iter().enumerate() {
            assert_eq!(message["content"], format!("row {}", index + 1));
        }
        owner.shutdown().await.unwrap();

        let other = start(&copied).await;
        let (status, local) = read(&other, "&offset=127").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(local["messages"], older["messages"]);
        let (status, refused) = read(&other, &query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert!(refused.get("messages").is_none());
        other.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stock_clients_page_a_stored_chat_backward_by_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let store = |directory: &Path, turns: usize, prefix: &str| {
            let mut history = History::default();
            history.turns.extend((0..turns).map(|n| turn(&format!("{prefix} {n}"))));
            mercury_engine::restore_conversation(directory, serde_json::to_value(&history).unwrap()).unwrap();
        };
        let chat = library.create_session(None, Some("Long")).unwrap();
        store(&chat.directory, 4, "prompt");
        let other = library.create_session(None, Some("Other")).unwrap();
        store(&other.directory, 4, "prompt");
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let read = async |session: &str, query: &str| {
            let url = format!("{}/api/sessions/{session}/messages?limit=3&order=latest&include_compacted=true{query}", gateway.http_url());
            let response = reqwest::Client::new().get(url).bearer_auth(gateway.token()).send().await.unwrap();
            (response.status(), response.json::<Value>().await.unwrap())
        };
        let texts = |page: &Value| page["messages"].as_array().unwrap().iter()
            .map(|row| row["content"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let (_, newest) = read(&chat.id, "").await;
        assert_eq!(texts(&newest), ["re: prompt 2", "prompt 3", "re: prompt 3"], "{newest}");
        assert_eq!(newest["pagination"]["has_more"], true);
        let cursor = newest["pagination"]["next_cursor"].as_str().unwrap().to_owned();
        store(&chat.directory, 5, "prompt");
        let (_, middle) = read(&chat.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(texts(&middle), ["prompt 1", "re: prompt 1", "prompt 2"], "{middle}");
        let cursor = middle["pagination"]["next_cursor"].as_str().unwrap().to_owned();
        let (_, oldest) = read(&chat.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(texts(&oldest), ["prompt 0", "re: prompt 0"]);
        assert_eq!(oldest["pagination"]["has_more"], false);
        assert_eq!(oldest["pagination"]["next_cursor"], Value::Null);
        let (status, refused) = read(&other.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        store(&chat.directory, 5, "replacement");
        let (status, _) = read(&chat.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "same positions can hold rewritten turns");
        let (status, _) = read(&chat.id, "&offset=3").await;
        assert_eq!(status, StatusCode::OK, "offset paging still works for clients without cursors");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn previews_expand_to_the_original_row_and_keep_media_across_page_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let chat = library.create_session(None, Some("Previews")).unwrap();
        let result = json!({"output":"x".repeat(6000), "exit_code":7, "status":"exited", "stderr":"final error"}).to_string();
        let mut run = turn("draw");
        run.entries = vec![
            Entry::Tool { id: "run".into(), name: "terminal".into(), approved: true, result: result.clone(), content: None },
            Entry::Tool { id: "draw".into(), name: "sample__draw".into(), approved: true, result: "y".repeat(6000), content: None },
            Entry::Assistant { continuation: None, text: "MEDIA:/tmp/chart.png".into(), calls: vec![] },
        ];
        mercury_engine::restore_conversation(&chat.directory, json!({
            "version":1, "turns":[turn("earlier"), run], "summary":{"through":1, "text":"earlier"}
        })).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let url = format!("{}/api/sessions/{}/messages", gateway.http_url(), chat.id);
        let client = reqwest::Client::new();
        let get = async |suffix: &str| client.get(format!("{url}{suffix}"))
            .bearer_auth(gateway.token()).send().await.unwrap();
        let page = async |query: &str| get(&format!("?order=latest&tool_preview_chars=2048&{query}")).await
            .error_for_status().unwrap().json::<Value>().await.unwrap();
        let window = page("limit=120&include_compacted=true").await;
        let terminal = &window["messages"][3];
        assert_eq!(terminal["content_truncated"], true);
        let shown: Value = serde_json::from_str(terminal["content"].as_str().unwrap()).unwrap();
        assert_eq!(shown, json!({"output":"x".repeat(2048), "exit_code":7, "status":"exited", "stderr":"final error"}));
        let id = terminal["row_id"].as_u64().unwrap();
        let expanded = get(&format!("/{id}?profile=current")).await.error_for_status().unwrap().json::<Value>().await.unwrap();
        let original = get("?limit=10").await.json::<Value>().await.unwrap();
        assert_eq!(expanded["message"], original["messages"][3]);
        assert_eq!(expanded["message"]["content"], result);
        assert_eq!(expanded["message"]["text"], result);
        assert_eq!(expanded["session_id"], chat.id);
        assert_eq!(get(&format!("/{id}?profile=other")).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(get("/1?include_compacted=false").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get("/9999").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get("/0").await.status(), StatusCode::NOT_FOUND);

        let producer = &window["messages"][4];
        assert_eq!(producer["content"], "y".repeat(6000));
        let newest = page("limit=1").await;
        let cursor = newest["pagination"]["next_cursor"].as_str().unwrap();
        let previous = page(&format!("limit=1&before_cursor={cursor}")).await;
        assert_eq!(&previous["messages"][0], producer);
        assert_eq!(&page("limit=1&offset=1").await["messages"][0], producer);
        let active = page("limit=2&offset=1&include_compacted=false").await;
        assert_eq!(&active["messages"][0], terminal);
        let cursor = active["pagination"]["next_cursor"].as_str().unwrap();
        let oldest = page(&format!("limit=2&include_compacted=false&before_cursor={cursor}")).await;
        assert_eq!(oldest["messages"][0]["content"], "draw");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stock_clients_bound_tool_output_and_keep_the_cursor_and_offset_paths() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let chat = library.create_session(None, Some("Long tool output")).unwrap();
        // A tool log the shipped client asks to see 2048 characters of, twice over.
        let log = "é".repeat(3_000);
        let mut history = History::default();
        history.turns.push(mercury_engine::Turn {
            message_times: vec![], prompt: "run it".into(), context: String::new(), attachments: vec![],
            model: "fixture".into(), status: mercury_engine::Status::Complete,
            entries: vec![
                Entry::Tool { id: "call-terminal".into(), name: "terminal".into(), approved: true, result: log.clone(), content: None },
                Entry::Tool { id: "call-write".into(), name: "write_file".into(), approved: true, result: log.clone(), content: None },
            ],
        });
        history.turns.extend((0..3).map(|n| turn(&format!("later {n}"))));
        mercury_engine::restore_conversation(&chat.directory, serde_json::to_value(&history).unwrap()).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let read = async |query: &str| {
            let url = format!("{}/api/sessions/{}/messages?{query}", gateway.http_url(), chat.id);
            let response = reqwest::Client::new().get(url).bearer_auth(gateway.token()).send().await.unwrap();
            (response.status(), response.json::<Value>().await.unwrap())
        };
        // The client's own read: newest page first, then the cursor it was handed.
        let mut page = read("limit=2&order=latest&include_compacted=true&tool_preview_chars=2048").await.1;
        let mut rows = Vec::new();
        loop {
            rows.extend(page["messages"].as_array().unwrap().iter().cloned());
            let Some(cursor) = page["pagination"]["next_cursor"].as_str().map(str::to_owned) else { break };
            let (status, earlier) = read(&format!("limit=2&order=latest&include_compacted=true&tool_preview_chars=2048&before_cursor={cursor}")).await;
            assert_eq!(status, StatusCode::OK, "{earlier}");
            page = earlier;
        }
        let mut ids: Vec<_> = rows.iter().map(|row| row["id"].as_u64().unwrap()).collect();
        let read_count = ids.len();
        ids.sort_unstable();
        assert_eq!(ids, (1..=9).collect::<Vec<_>>(), "every row once, none repeated: {read_count}");
        let find = |name: &str| rows.iter().find(|row| row["tool_name"] == name).cloned().unwrap();
        let terminal = find("terminal");
        assert_eq!(terminal["content_truncated"], true, "{terminal}");
        assert_eq!(terminal["content"].as_str().unwrap().chars().count(), 2048);
        assert_eq!(terminal["text"].as_str().unwrap().chars().count(), 2048);
        assert_eq!(terminal["content_chars"], 3_000);
        assert_eq!(terminal["content_bytes"], 6_000);
        let card = find("write_file");
        assert_eq!(card["content"].as_str().unwrap().chars().count(), 3_000, "a structured card stays whole: {card}");
        assert!(card.get("content_truncated").is_none(), "{card}");
        // A client that ignores the cursor pages by offset against the same rows.
        let (status, offset_page) = read("limit=2&order=latest&offset=6&include_compacted=true&tool_preview_chars=2048").await;
        assert_eq!(status, StatusCode::OK, "{offset_page}");
        assert_eq!(offset_page["messages"], json!([terminal, card]));
        assert_eq!(offset_page["pagination"]["offset"], 6);
        assert_eq!(offset_page["pagination"]["order"], "latest");
        assert_eq!(offset_page["pagination"]["has_more"], true);
        // Without the parameter, and for a client that predates it, the rows arrive whole.
        let whole = read("limit=9&order=oldest&include_compacted=true").await.1;
        let whole_terminal = whole["messages"].as_array().unwrap().iter()
            .find(|row| row["tool_name"] == "terminal").cloned().unwrap();
        assert_eq!(whole_terminal["content"].as_str().unwrap().chars().count(), 3_000);
        assert!(whole_terminal.get("content_truncated").is_none(), "{whole_terminal}");
        let (status, refused) = read("tool_preview_chars=0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn listings_filter_and_page_without_reading_every_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let library = mercury_library::Library::open(dir.path()).unwrap();
        let mut ids = Vec::new();
        for (title, turns) in [("one", 1), ("empty", 0), ("two", 2), ("three", 1)] {
            let chat = library.create_session(None, Some(title)).unwrap();
            let mut history = History::default();
            history.turns.extend((0..turns).map(|n| turn(&format!("{title} {n}"))));
            mercury_engine::restore_conversation(&chat.directory, serde_json::to_value(&history).unwrap()).unwrap();
            ids.push(chat.id);
        }
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), mercury_engine::Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
        })).await.unwrap();
        let get = |path: &str| {
            let url = format!("{}{path}", gateway.http_url());
            let token = gateway.token().to_owned();
            async move { reqwest::Client::new().get(url).bearer_auth(token).send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let page = get("/api/sessions?min_messages=1&limit=2").await;
        assert_eq!(page["total"], 3, "the empty chat is left out: {page}");
        let listed: Vec<_> = page["sessions"].as_array().unwrap().iter().map(|row| row["title"].as_str().unwrap().to_owned()).collect();
        assert_eq!(listed, ["three", "two"], "{page}");
        assert_eq!(page["sessions"][1]["message_count"], 4);
        assert_eq!(page["sessions"][1]["preview"], "two 0");
        assert_eq!(get("/api/sessions?limit=100").await["total"], 4);
        assert_eq!(get("/api/sessions?min_messages=3").await["total"], 1);
        let sidebar = get("/api/profiles/sessions/sidebar?recents_limit=1").await;
        assert_eq!(sidebar["recents"]["sessions"].as_array().unwrap().len(), 1, "{sidebar}");
        assert_eq!(sidebar["messaging"]["total"], 3, "{sidebar}");
        assert_eq!(sidebar["recents"]["sessions"][0], sidebar["messaging"]["sessions"][0]);
        gateway.shutdown().await.unwrap();
    }
}

pub(super) mod mobile {
    //! Read-only stock client inventories. No management actions are forwarded.
    use crate::*;
    use auth::{Access, error, protected};

    #[derive(Clone, Copy)]
    enum Inventory {
        Skills,
        Jobs,
        Servers,
        Providers,
        Plugins,
    }

    pub(crate) fn routes() -> Router<Arc<Shared>> {
        [
            ("/api/skills", Inventory::Skills),
            ("/api/cron/jobs", Inventory::Jobs),
            ("/api/mcp/servers", Inventory::Servers),
            ("/api/providers", Inventory::Providers),
            ("/api/plugins", Inventory::Plugins),
        ]
        .into_iter()
        .fold(Router::new(), |router, (path, kind)| {
            router.route(path, get(read).layer(axum::Extension(kind)))
        })
    }

    #[derive(Deserialize)]
    struct Scope {
        profile: Option<String>,
    }

    async fn read(
        access: Access,
        State(shared): State<Arc<Shared>>,
        Query(scope): Query<Scope>,
        axum::Extension(kind): axum::Extension<Inventory>,
    ) -> Response {
        if !access.provider_admin()
            || !rest::profile_matches(
                &shared,
                scope.profile.as_deref(),
                matches!(kind, Inventory::Jobs),
            )
        {
            return error(
                StatusCode::FORBIDDEN,
                "This inventory requires the current profile owner",
            );
        }
        let unavailable = || {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Profile inventory unavailable",
            )
        };
        if matches!(kind, Inventory::Plugins) {
            return match shared.rpc_plugins_manage(&json!({"action":"list"})).await {
                Ok(value) => protected(value),
                Err(_) => unavailable(),
            };
        }
        match tokio::task::spawn_blocking(move || inventory(&shared, kind)).await {
            Ok(Ok(value)) => protected(value),
            _ => unavailable(),
        }
    }

    fn inventory(shared: &Shared, kind: Inventory) -> Result<Value> {
        let root = shared.library.root();
        match kind {
            Inventory::Skills => {
                let status = mercury_engine::skill_catalog::status(root)?;
                let entries: HashMap<_, _> = mercury_engine::skill_catalog::entries()
                    .iter()
                    .map(|e| (e.id.as_str(), e))
                    .collect();
                Ok(Value::Array(
                    status
                        .installed
                        .iter()
                        .map(|id| {
                            let entry = entries.get(id.as_str());
                            let name = id.rsplit('/').next().unwrap_or(id);
                            let provenance = if id.starts_with("plugin/") {
                                "external"
                            } else if mercury_engine::skill_catalog::is_builtin(id) {
                                "bundled"
                            } else if entry.is_some() {
                                "hub"
                            } else {
                                "agent"
                            };
                            json!({"id":id,"name":name,"enabled":!status.disabled.contains(id),
                        "provenance":provenance,"usage":0,
                        "description":entry.map_or("",|e|e.description.as_str()),
                        "category":entry.map_or("general",|e|e.category.as_str())})
                        })
                        .collect(),
                ))
            }
            Inventory::Jobs => Ok(Value::Array(
                shared
                    .scheduler
                    .jobs()?
                    .iter()
                    .map(|job| {
                        let mut row = methods::cron_job_row(job);
                        row["id"] = json!(job.id);
                        row["profile"] = json!(shared.profile_name);
                        row
                    })
                    .collect(),
            )),
            Inventory::Servers => {
                let summary = mercury_engine::connector::summary(root)?;
                let servers: Vec<_> = (!summary.url.is_empty())
                    .then(|| {
                        json!({
                            "name":"mcp","transport":"http","url":summary.url,"command":null,
                            "args":[],"env":{},"auth":summary.has_token.then_some("bearer"),
                            "enabled":true,"tools":null,"source":"config","plugin":null
                        })
                    })
                    .into_iter()
                    .collect();
                Ok(json!({"servers":servers}))
            }
            Inventory::Providers => {
                let config = shared.provider();
                let mut providers = vec![json!({"id":"current","name":provider_label(&config),
                    "model":config.model,"is_current":true})];
                for entry in provider_catalog::entries(root)? {
                    if !entry.config.contains_credential(&entry.name) {
                        providers.push(json!({"id":entry.id,"name":entry.name,"model":entry.config.model,"is_current":false}));
                    }
                }
                Ok(json!({"providers":providers}))
            }
            Inventory::Plugins => unreachable!("plugin listing uses the async gateway handler"),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;


        #[tokio::test]
        async fn a_profile_installed_from_a_distribution_reports_it() {
            let registry = tempfile::tempdir().unwrap();
            let source = tempfile::tempdir().unwrap();
            std::fs::write(source.path().join("distribution.yaml"), "name: research\nversion: 1.0.0\n").unwrap();
            std::fs::write(source.path().join("SOUL.md"), "Research.\n").unwrap();
            let library = mercury_library::Library::open(registry.path()).unwrap();
            library.install_distribution(&source.path().to_string_lossy(), Some("desk")).unwrap();
            let installed = library.distribution("desk").unwrap().unwrap();
            let gateway = Gateway::start(GatewayConfig::new(
                registry.path().join("profiles").join("desk"),
                Config {
                    base_url: "http://127.0.0.1:1/v1".into(),
                    model: "fixture".into(),
                    api_key: String::new(),
                    ..Default::default()
                },
            ))
            .await
            .unwrap();
            let profile: Value = reqwest::Client::new()
                .get(format!("{}/api/profiles", gateway.http_url()))
                .bearer_auth(gateway.token())
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(profile["profiles"][0]["name"], json!("desk"));
            assert_eq!(profile["profiles"][0]["distribution_name"], json!("desk"));
            assert_eq!(profile["profiles"][0]["distribution_version"], json!("1.0.0"));
            assert_eq!(profile["profiles"][0]["distribution_source"], json!(installed.source));
        }

        #[tokio::test]
        async fn mobile_inventories_require_auth_and_stay_in_profile() {
            let home = tempfile::tempdir().unwrap();
            let gateway = Gateway::start(GatewayConfig::new(
                home.path(),
                Config {
                    base_url: "http://127.0.0.1:1/v1".into(),
                    model: "fixture".into(),
                    api_key: "private-fixture-value".into(),
                    ..Default::default()
                },
            ))
            .await
            .unwrap();
            let client = reqwest::Client::new();
            for (path, key) in [
                ("skills", ""),
                ("cron/jobs", ""),
                ("mcp/servers", "servers"),
                ("plugins", "plugins"),
                ("providers", "providers"),
            ] {
                let url = format!("{}/api/{path}", gateway.http_url());
                assert_eq!(
                    client.get(&url).send().await.unwrap().status(),
                    StatusCode::UNAUTHORIZED
                );
                assert_eq!(
                    client
                        .get(format!("{url}?profile=another"))
                        .bearer_auth(gateway.token())
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::FORBIDDEN
                );
                let response = client
                    .get(&url)
                    .bearer_auth(gateway.token())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{path}");
                let data: Value = response.json().await.unwrap();
                assert!(!data.to_string().contains("private-fixture-value"));
                let rows = if key.is_empty() { &data } else { &data[key] };
                assert!(rows.is_array(), "{path}");
                if path == "skills" {
                    assert!(rows[0]["enabled"].is_boolean());
                    assert!(rows.as_array().unwrap().iter().all(|row| row["provenance"].is_string()));
                    assert_eq!(rows[0]["usage"], 0);
                }
                if path == "providers" {
                    assert_eq!(rows[0]["model"], "fixture");
                }
            }
            gateway.shutdown().await.unwrap();
        }
    }
}

/// Profile-scoped service for optional inbound protocol adapters.
/// The gateway owns credentials, resource limits, sessions and admission.
pub mod inbound {
    use crate::*;
    pub use run_projection::inbound::{Caller, Failure, Mode, Ticket};
    use run_projection::inbound::{RequestLocks, parse, rpc_error, unavailable};
    use mercury_engine::Turn;
    pub use mercury_engine::{MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_TOTAL_BYTES, MAX_ATTACHMENTS};
    impl ImageDataPart {
        pub fn validate(data: &[u8]) -> Result<String> {
            Attachment::validate_bytes("image", data).map(|s| s.to_string())
        }
    }

    #[derive(Clone, Copy)]
    pub struct Adapter {
        pub routes: fn() -> Router<Service>,
        pub rejected: fn(StatusCode) -> Response,
    }

    #[derive(Clone)]
    pub struct Service(Arc<Shared>);

    pub(crate) fn mount(shared: &Arc<Shared>, adapter: Option<Adapter>) -> Router<Arc<Shared>> {
        let Some(adapter) = adapter else {
            return Router::new();
        };
        (adapter.routes)()
            .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
            .route_layer(axum::middleware::from_fn_with_state(
                (shared.clone(), adapter, RequestLocks::default()),
                authorize,
            ))
            .with_state(Service(shared.clone()))
    }

    async fn authorize(
        State((shared, adapter, locks)): State<(Arc<Shared>, Adapter, RequestLocks)>,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> Response {
        use axum::extract::FromRequestParts;
        let (mut parts, body) = request.into_parts();
        let access = match auth::Access::from_request_parts(&mut parts, &shared).await {
            Ok(access) => access,
            Err(response) => return (adapter.rejected)(response.status()),
        };
        if access.member().is_some() || !access.provider_admin() {
            return (adapter.rejected)(StatusCode::FORBIDDEN);
        }
        if access.inactive() {
            return (adapter.rejected)(StatusCode::UNAUTHORIZED);
        }
        parts.extensions.insert(Caller::new(access, locks));
        next.run(axum::extract::Request::from_parts(parts, body))
            .await
    }

    pub struct Submission {
        pub session: Option<String>,
        pub key: Option<String>,
        pub requested_model: Option<String>,
        pub prompt: String,
        pub images: Vec<ImageDataPart>,
        pub history: Vec<(String, Vec<ImageDataPart>, String)>,
    }

    #[derive(Clone, PartialEq, Eq)]
    pub struct ImageDataPart {
        pub name: String,
        pub media_type: String,
        pub data: Vec<u8>,
    }

    impl std::fmt::Debug for ImageDataPart {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "ImageDataPart({} {}, {} bytes)",
                self.media_type,
                self.name,
                self.data.len()
            )
        }
    }

    const MAX_BODY: usize = MAX_ATTACHMENT_TOTAL_BYTES * 2 + MAX_PROMPT_BYTES;
    /// Stage decoded image parts into the session snapshot store. Capture
    /// errors surface as a static server message: they carry paths and IO
    /// detail that stay server-side, and never image bytes. The set caps
    /// are checked from the decoded sizes before any blob is written, so a
    /// refused set leaves no new blob behind.
    fn capture_images(dir: &Path, images: &[ImageDataPart]) -> Result<Vec<Attachment>, Failure> {
        image_attachments(dir, images, true)
    }

    /// The attachment identities `capture_images` would produce, without
    /// writing any blob. Seed binding compares a retry against the turns the
    /// first attempt published before it stages anything new.
    fn preview_images(images: &[ImageDataPart]) -> Result<Vec<Attachment>, Failure> {
        image_attachments(Path::new(""), images, false)
    }

    fn image_attachments(
        dir: &Path,
        images: &[ImageDataPart],
        store: bool,
    ) -> Result<Vec<Attachment>, Failure> {
        let total = images.iter().fold(0usize, |total, image| {
            total.saturating_add(image.data.len())
        });
        if images.len() > MAX_ATTACHMENTS
            || images
                .iter()
                .any(|image| image.data.len() > MAX_ATTACHMENT_BYTES as usize)
            || total > MAX_ATTACHMENT_TOTAL_BYTES
        {
            return Err(Failure::invalid(
                "Attached images exceed the attachment limits",
                Some("messages"),
            ));
        }
        let mut attachments = Vec::with_capacity(images.len());
        for image in images {
            let attachment = if store {
                Attachment::capture_bytes(dir, image.name.clone(), &image.data).map_err(
                    |error| {
                        eprintln!("inbound adapter: could not stage an image part: {error:#}");
                        Failure::server(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not store the attached image",
                            "internal_error",
                        )
                    },
                )?
            } else {
                Attachment::preview_bytes(image.name.clone(), &image.data).map_err(|error| {
                    eprintln!("inbound adapter: could not stage an image part: {error:#}");
                    Failure::server(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not store the attached image",
                        "internal_error",
                    )
                })?
            };
            attachments.push(attachment);
        }
        Attachment::validate_set(&attachments).map_err(|_| {
            Failure::invalid(
                "Attached images exceed the attachment limits",
                Some("messages"),
            )
        })?;
        Ok(attachments)
    }

    fn seed_turn(attachments: Vec<Attachment>, model: &str, user: &str, assistant: &str) -> Turn {
        Turn {
            attachments,
            prompt: user.to_owned(),
            context: String::new(),
            model: model.to_owned(),
            entries: vec![Entry::Assistant {
                text: assistant.to_owned(),
                calls: Vec::new(),
                continuation: None,
            }],
            status: Status::Complete,
            message_times: Vec::new(),
        }
    }

    fn seed_history(
        shared: &Arc<Shared>,
        session: &Arc<LiveSession>,
        seed_prefix: &str,
        submission_id: Option<&str>,
        model: &str,
        pairs: &[(String, Vec<ImageDataPart>, String)],
    ) -> Result<(), Failure> {
        let expected: Vec<Turn> = pairs
            .iter()
            .map(|(user, user_images, assistant)| {
                Ok(seed_turn(
                    preview_images(user_images)?,
                    model,
                    user,
                    assistant,
                ))
            })
            .collect::<Result<Vec<_>, Failure>>()?;
        // An idempotency key binds the complete request, seeded history
        // included. Compare the turns this key already published before
        // staging or publishing anything: a changed history fails here, with
        // the transcript untouched, instead of appending a second copy of
        // the past exchange after the answer (or 409ing while it runs).
        if let Some(submission_id) = submission_id {
            let prefix = format!("producer-result:{seed_prefix}:");
            let (submitted, published) = {
                let view = lock(&session.view);
                let submitted = view
                    .authority
                    .receipts
                    .iter()
                    .any(|receipt| receipt.input_id.as_deref() == Some(submission_id));
                let mut published: Vec<(usize, Value)> = view
                    .authority
                    .receipts
                    .iter()
                    .filter_map(|receipt| {
                        let index = receipt
                            .input_id
                            .as_deref()?
                            .strip_prefix(prefix.as_str())?
                            .parse::<usize>()
                            .ok()?;
                        Some((index, receipt.result.clone().unwrap_or(Value::Null)))
                    })
                    .collect();
                published.sort_by_key(|(index, _)| *index);
                (submitted, published)
            };
            let changed = published.iter().any(|(index, result)| {
                expected
                    .get(*index)
                    .is_none_or(|turn| serde_json::to_value(turn).ok().as_ref() != Some(result))
            }) || (submitted && published.len() != expected.len());
            if changed {
                return Err(Failure::server(
                    StatusCode::CONFLICT,
                    "Idempotency-Key was reused with a different request",
                    "admission_conflict",
                ));
            }
        }
        for (index, (user, user_images, assistant)) in pairs.iter().enumerate() {
            let turn = seed_turn(
                capture_images(&session.dir, user_images)?,
                model,
                user,
                assistant,
            );
            let source = format!("{seed_prefix}:{index}");
            match shared.try_publish_background_turn(session, &source, &turn, || Ok(())) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(Failure::server(
                        StatusCode::CONFLICT,
                        "The chat session is busy",
                        "session_busy",
                    ));
                }
                Err(error) => {
                    eprintln!("inbound adapter: could not seed conversation history: {error:#}");
                    return Err(Failure::server(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not prepare the chat session",
                        "internal_error",
                    ));
                }
            }
        }
        Ok(())
    }
    async fn continued_session(
        shared: &Arc<Shared>,
        id: &str,
    ) -> Result<Arc<LiveSession>, Failure> {
        // Source is a display label. Native callers can also choose "api".
        // The owner binds the creation marker to this session's catalog ID.
        // Native request keys carry a fingerprint and branches clear the marker.
        let summary = shared.library.session(id).map_err(|_| {
            Failure::server(
                StatusCode::NOT_FOUND,
                "Session not found",
                "session_not_found",
            )
        })?;
        let own = summary.bot.is_none()
            && !summary.archived
            && Settings::read(&summary.directory)
                .map(|settings| settings.creation_fingerprint.is_none()
                    && settings.creation_key.as_deref().and_then(|key| key.strip_prefix("inbound-owner:")) == Some(id))
                .unwrap_or(false);
        if !own {
            return Err(Failure::server(
                StatusCode::FORBIDDEN,
                "Session cannot be continued through the API routes",
                "session_not_continuable",
            ));
        }
        let session = shared
            .session(id)
            .await
            .map_err(|error| rpc_error(&error))?;
        Ok(session)
    }

    impl Service {
        pub async fn retrieve(&self, caller: Caller, id: &str) -> Result<Ticket, Failure> {
            let run = parse(&self.0.profile_id, id)?;
            let session = continued_session(&self.0, &run.session)
                .await
                .map_err(|_| unavailable())?;
            let mode = {
                let view = lock(&session.view);
                let actor = caller.access.effect_actor();
                let input = view
                    .authority
                    .receipts
                    .iter()
                    .find(|r| r.id == run.admission && r.actor.as_ref() == Some(&actor))
                    .and_then(|r| r.input_id.as_deref())
                    .ok_or_else(unavailable)?;
                match input.split_once(':') {
                    Some(("inbound-response", _)) => Mode::Response,
                    Some(("inbound-background", _)) => Mode::Background,
                    _ => return Err(unavailable()),
                }
            };
            Ok(Ticket::new(
                self.0.clone(),
                caller,
                session,
                run.session,
                run.admission,
                mode,
            ))
        }

        pub fn model(&self) -> String {
            self.0.profile_model().config.model
        }

        fn open_chat(&self, key: &str, requested: Option<&str>) -> Result<String, Failure> {
            let mut rejected = None;
            let summary = self.0.library.create_background_session_once("API chat", key, |summary| {
                let route = self.0.profile_model();
                if let Err(error) = check_model(&route.config.model, requested) {
                    rejected = Some(error);
                    anyhow::bail!("Requested model unavailable");
                }
                let mut settings = Settings {
                    source: "api".into(),
                    creation_key: Some(format!("inbound-owner:{}", summary.id)),
                    model: Some(route.config.model),
                    model_endpoint: route.endpoint,
                    ..Default::default()
                };
                // Only pin a billing group alongside its endpoint binding.
                if settings.model_endpoint.is_some() {
                    settings.generation_options.provider_group = route.group;
                }
                settings.save(&summary.directory)
            });
            summary.map(|row| row.id).map_err(|_| rejected.unwrap_or_else(|| Failure::server(
                StatusCode::INTERNAL_SERVER_ERROR, "Could not open a chat session", "internal_error",
            )))
        }

        pub async fn begin(
            &self, caller: Caller, mode: Mode, input: Submission,
        ) -> Result<Ticket, Failure> {
            let shared = self.0.clone();
            let Submission {
                session: continuation,
                key: idempotency_key,
                requested_model,
                prompt: prompt_text,
                images,
                history,
            } = input;
            if prompt_text.len() > MAX_PROMPT_BYTES
                || (prompt_text.trim().is_empty() && images.is_empty())
            {
                return Err(Failure::invalid("Invalid prompt", None));
            }
            if idempotency_key.as_ref().is_some_and(|key| {
                key.is_empty() || key.len() > 128 || !key.bytes().all(|b| b.is_ascii_graphic())
            }) {
                return Err(Failure::invalid("Invalid request key", None));
            }
            // Serialize preparation only. A duplicate observes the same receipt
            // without holding a lock for the lifetime of a stream or tool.
            let guard = caller.lock(idempotency_key.as_deref()).await;
            let suffix = idempotency_key.as_ref()
                .map(|key| format!("idem:{key}")).unwrap_or_else(new_id);
            let submission_id = mode.submission_id(&suffix);
            let session_id = match &continuation {
                Some(id) => id.clone(),
                None => self.open_chat(&format!("inbound-chat:{suffix}"), requested_model.as_deref())?,
            };
            let session = continued_session(&shared, &session_id).await?;
            let model = lock(&session.config).model.clone();
            check_model(&model, requested_model.as_deref())?;
            // Reject conflicting retries before writing history or attachment blobs.
            mode.check_retry(&session, &suffix)?;
            if continuation.is_none() {
                seed_history(
                    &shared,
                    &session,
                    &format!("inbound-seed:{suffix}"),
                    idempotency_key.is_some().then_some(submission_id.as_str()),
                    &model,
                    &history,
                )?;
            }
            drop(history);
            let attachments = capture_images(&session.dir, &images)?;
            drop(images);
            let receipt = shared
                .submit_inbound(session.clone(), prompt_text, attachments, submission_id,
                    &run_projection::http_peer(&shared, &caller.access), mode != Mode::Background)
                .await.map_err(|error| rpc_error(&error))?;
            let admission = required_string(&receipt, "admission_id")
                .map_err(|error| rpc_error(&error))?;
            drop(guard);
            Ok(Ticket::new(shared, caller, session, session_id, admission.into(), mode))
        }
    }
    fn check_model(model: &str, requested: Option<&str>) -> Result<(), Failure> {
        if model.is_empty() {
            return Err(Failure::server(
                StatusCode::SERVICE_UNAVAILABLE,
                "No model configured",
                "model_not_configured",
            ));
        }
        if requested.is_some_and(|name| !name.is_empty() && name != model) {
            return Err(Failure::server(
                StatusCode::NOT_FOUND,
                "Requested model is unavailable for this session",
                "model_not_found",
            ));
        }
        Ok(())
    }
    #[cfg(test)]
    mod tests;
}
