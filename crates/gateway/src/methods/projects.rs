//! `projects.tree`, `projects.discover_repos`, `projects.record_repos`, and
//! the folder mutators (`add_folder`, `remove_folder`, `set_primary`).
//!
//! The tree is built from the stored projects and sessions only: a session
//! belongs to the project its catalog record names, previews are its most
//! recent rows, and unassigned chats fall into the synthetic Home bucket.
//! Discovery unions client-recorded repos with project folders and
//! project-linked sessions; no disk scan runs here (`scan` is accepted and
//! ignored, as the scan is the client's job).
use super::*;
use mercury_library::{CatalogSnapshot, DiscoveredRepo, Project, SessionQuery, SessionSummary};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn tree_row(session: &SessionSummary, cwd: Option<&PathBuf>, parent_id: Option<String>) -> Value {
    json!({
        "id": session.id,
        "title": session.title,
        "preview": null,
        "source": null,
        "model": null,
        "started_at": epoch(&session.created_at),
        "ended_at": null,
        "last_active": epoch(session.recency()),
        "message_count": 0,
        "tool_call_count": 0,
        "input_tokens": 0,
        "output_tokens": 0,
        "is_active": false,
        "cwd": cwd,
        "git_branch": null,
        "git_repo_root": null,
        "parent_session_id": parent_id,
        "pinned": session.pinned,
        "unread": null,
        "archived": session.archived,
        "project_id": session.project_id,
    })
}

/// Sessions the tree counts: not archived and not bot or group chats, the
/// same set `projects.project_sessions` lists (empty drafts included).
fn tree_sessions(sessions: &[SessionSummary]) -> Vec<&SessionSummary> {
    let mut visible: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|session| !session.archived && session.bot.is_none())
        .collect();
    visible.sort_by(|a, b| b.recency().cmp(a.recency()).then_with(|| a.id.cmp(&b.id)));
    visible
}

fn folder_label(folder: &mercury_library::ProjectFolder) -> String {
    folder
        .label
        .clone()
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| {
            folder
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| folder.path.to_string_lossy().into_owned())
        })
}

fn saved_workspace(dir: &std::path::Path) -> Option<PathBuf> {
    let cwd = Settings::read(dir).ok()?.cwd?;
    if !cwd.is_absolute() {
        return None;
    }
    Some(std::fs::canonicalize(&cwd).unwrap_or(cwd))
}

fn matching_folder(folders: &[mercury_library::ProjectFolder], cwd: &std::path::Path) -> Option<usize> {
    // The most specific folder owns a nested workspace, independent of the primary folder.
    folders.iter().enumerate()
        .filter(|(_, folder)| mercury_library::path_within(&folder.path, cwd))
        .max_by_key(|(_, folder)| mercury_library::path_depth(&folder.path))
        .map(|(index, _)| index)
}

fn project_node(
    project: &Project,
    sessions: &[&SessionSummary],
    preview_limit: usize,
    cwds: &BTreeMap<String, PathBuf>,
    parent_id_for: &dyn Fn(&SessionSummary) -> Option<String>,
) -> Value {
    let primary = project.primary_path();
    let rows: Vec<Value> = sessions
        .iter()
        .map(|session| tree_row(session, cwds.get(&session.id), parent_id_for(session)))
        .collect();
    let last_active = sessions
        .iter()
        .map(|session| epoch(session.recency()))
        .fold(0.0f64, f64::max);
    let folders = project.folder_list();
    let mut grouped = vec![Vec::new(); folders.len()];
    for (session, row) in sessions.iter().zip(&rows) {
        let Some(cwd) = cwds.get(&session.id) else { continue; };
        if let Some(index) = matching_folder(&folders, cwd) {
            grouped[index].push(row);
        }
    }
    let groups: Vec<Value> = folders.iter().zip(grouped)
        .map(|(folder, rows)| {
            json!({
                "id": format!("{}:{}", project.id, folder.path.display()),
                "label": folder_label(folder),
                "path": folder.path,
                "isMain": folder.is_primary,
                "isGit": false,
                "sessions": rows,
            })
        })
        .collect();
    json!({
        "id": project.id,
        "label": project.name,
        "path": primary,
        "color": null,
        "icon": null,
        "isAuto": false,
        "isNoProject": false,
        "folders": folders.iter().map(|folder| folder.path.clone()).collect::<Vec<_>>(),
        "sessionCount": sessions.len(),
        "lastActive": last_active,
        "totalTokens": 0,
        "totalCostUsd": 0.0,
        "repos": [{
            "id": project.id,
            "label": project.name,
            "path": primary,
            "groups": groups,
            "sessionCount": sessions.len(),
        }],
        "previewSessions": rows.iter().take(preview_limit).cloned().collect::<Vec<_>>(),
        "sessionIds": sessions.iter().map(|session| session.id.clone()).collect::<Vec<_>>(),
    })
}

fn home_node(
    sessions: &[&SessionSummary],
    preview_limit: usize,
    cwds: &BTreeMap<String, PathBuf>,
    parent_id_for: &dyn Fn(&SessionSummary) -> Option<String>,
) -> Value {
    let rows: Vec<Value> = sessions
        .iter()
        .map(|session| tree_row(session, cwds.get(&session.id), parent_id_for(session)))
        .collect();
    let last_active = sessions
        .iter()
        .map(|session| epoch(session.recency()))
        .fold(0.0f64, f64::max);
    json!({
        "id": "__no_project__",
        "label": "Home",
        "path": null,
        "color": null,
        "icon": null,
        "isAuto": false,
        "isNoProject": true,
        "sessionCount": sessions.len(),
        "lastActive": last_active,
        "totalTokens": 0,
        "totalCostUsd": 0.0,
        "repos": [{
            "id": "__no_project__",
            "label": "Home",
            "path": null,
            "groups": [{
                "id": "__no_project__",
                "label": "Home",
                "path": null,
                "isMain": false,
                "isGit": false,
                "sessions": [],
            }],
            "sessionCount": sessions.len(),
        }],
        "previewSessions": rows.iter().take(preview_limit).cloned().collect::<Vec<_>>(),
        "sessionIds": sessions.iter().map(|session| session.id.clone()).collect::<Vec<_>>(),
    })
}

fn repo_row(root: &std::path::Path, label: &str, sessions: usize, last_active: f64) -> Value {
    json!({"root": root, "label": label, "sessions": sessions, "last_active": last_active})
}

/// Union of client-recorded repos, project folders, and project-linked
/// sessions. When `visible_projects` is given (a member peer), only those
/// projects' repos appear and session totals count visible sessions only,
/// so no scoped-out path or count leaks.
fn discovered_rows(
    recorded: &[DiscoveredRepo],
    projects: &[Project],
    sessions: &[SessionSummary],
    visible_projects: Option<&std::collections::HashSet<String>>,
) -> Vec<Value> {
    let mut by_root: BTreeMap<String, (PathBuf, String, usize, f64)> = BTreeMap::new();
    let mut add = |root: PathBuf, label: String, count: usize, last_active: f64| {
        let entry = by_root
            .entry(root.to_string_lossy().into_owned())
            .or_insert_with(|| (root.clone(), label.clone(), 0, 0.0));
        if !label.is_empty() {
            entry.1 = label;
        }
        entry.2 += count;
        entry.3 = entry.3.max(last_active);
    };
    for repo in recorded {
        // A recorded repo survives member filtering only when a visible
        // project already points at it.
        if let Some(visible) = visible_projects
            && !projects
                .iter()
                .filter(|project| visible.contains(&project.id))
                .any(|project| {
                    project
                        .folder_list()
                        .iter()
                        .any(|folder| folder.path == repo.root)
                })
        {
            continue;
        }
        add(repo.root.clone(), repo.label.clone(), 0, 0.0);
    }
    for project in projects {
        if visible_projects.is_some_and(|visible| !visible.contains(&project.id)) {
            continue;
        }
        for folder in project.folder_list() {
            add(folder.path.clone(), String::new(), 0, 0.0);
        }
    }
    for session in sessions {
        let Some(project_id) = &session.project_id else {
            continue;
        };
        if visible_projects.is_some_and(|visible| !visible.contains(project_id)) {
            continue;
        }
        let Some(project) = projects.iter().find(|project| &project.id == project_id) else {
            continue;
        };
        let Some(cwd) = saved_workspace(&session.directory) else { continue; };
        let folders = project.folder_list();
        if let Some(index) = matching_folder(&folders, &cwd) {
            add(folders[index].path.clone(), String::new(), 1, epoch(session.recency()));
        }
    }
    let mut rows: Vec<Value> = by_root
        .values()
        .map(|(root, label, count, last_active)| {
            let label = if label.is_empty() {
                root.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.to_string_lossy().into_owned())
            } else {
                label.clone()
            };
            repo_row(root, &label, *count, *last_active)
        })
        .collect();
    rows.sort_by(|a, b| {
        b["last_active"]
            .as_f64()
            .partial_cmp(&a["last_active"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a["root"].as_str().cmp(&b["root"].as_str()))
    });
    rows
}

impl Shared {
    pub(super) async fn projects_list(&self, params: &Value, peer: &Peer) -> RpcResult {
        let library = self.library.clone();
        let (revision, snapshot) = blocking(move || {
            let revision = library.catalog_revision();
            Ok((revision, library.catalog_snapshot()?))
        }).await?;
        let mut projects = snapshot.projects().to_vec();
        let mut active = snapshot.selected_project().cloned();
        if let Some(actor) = peer.member {
            projects.retain(|project| self.member_views_project(&actor, &project.id));
            active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
        }
        let mut result = json!({
            "catalog_revision": revision,
            "projects": projects.iter().map(project).collect::<Vec<_>>(),
            "active_id": active.map(|p| p.id),
        });
        if let Some(id) = optional_string(params, "workspace_session_id")? {
            result["workspace"] = self.chat_workspace_status(id, peer, &projects, &snapshot).await?;
        }
        Ok(result)
    }

    /// Resolve on the chat's host even if the workspace prevents resume.
    /// Check the source scope before reading its saved directory.
    async fn chat_workspace_status(
        &self,
        id: &str,
        peer: &Peer,
        projects: &[Project],
        snapshot: &CatalogSnapshot,
    ) -> RpcResult {
        if !peer.local_native && peer.member.is_none() {
            return Err(crate::teams::denied());
        }
        let summary = snapshot.session(id).ok_or_else(crate::teams::denied)?;
        if let Some(actor) = &peer.member {
            self.authorize_member_session(actor, &summary, &["view_session", "set_session_cwd"])?;
        }
        let root = projects.iter().find(|p| Some(&p.id) == summary.project_id.as_ref())
            .map(Project::primary_path);
        blocking(move || {
            let settings = Settings::read_for_open(&summary.directory, &summary.id)?;
            if summary.bot.is_some() || settings.source == "scheduled" {
                return Ok(Value::Null);
            }
            let cwd = if settings.cwd_explicit { settings.cwd } else { root.clone().or(settings.cwd) };
            let missing = cwd.as_ref().is_some_and(|path| !path.is_dir());
            Ok(json!({
                "session_id": summary.id, "project_id": summary.project_id,
                "root": root, "cwd": cwd, "missing": missing,
            }))
        }).await
    }

    pub(super) async fn projects_tree(&self, params: &Value, peer: &Peer) -> RpcResult {
        let preview_limit = params["preview_limit"]
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(3);
        let session_limit = params["session_limit"]
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok());
        let library = self.library.clone();
        let (mut projects, all_sessions, active) = blocking(move || {
            let snapshot = library.catalog_snapshot()?;
            Ok((
                snapshot.projects().to_vec(),
                snapshot.list_sessions(&SessionQuery::default())?,
                snapshot.selected_project().cloned(),
            ))
        })
        .await?;
        let visible_projects: Option<std::collections::HashSet<String>> =
            peer.member.as_ref().map(|actor| {
                projects.retain(|project| self.member_views_project(actor, &project.id));
                projects.iter().map(|project| project.id.clone()).collect()
            });
        let mut sessions = tree_sessions(&all_sessions);
        if let Some(actor) = &peer.member {
            sessions.retain(|session| self.member_views_session(actor, session));
        }
        if let Some(limit) = session_limit {
            sessions.truncate(limit);
        }
        let mut by_project: BTreeMap<String, Vec<&SessionSummary>> = BTreeMap::new();
        let mut homeless: Vec<&SessionSummary> = Vec::new();
        let active_ids: std::collections::HashSet<&str> = projects
            .iter()
            .filter(|project| !project.archived)
            .map(|project| project.id.as_str())
            .collect();
        // Home is only for chats with no project at all. A chat naming a
        // project that is archived, deleted, or not visible to this peer is
        // dropped from the tree entirely: re-bucketing it to Home would leak
        // its id and title under a bucket the peer was never scoped into
        // (archived-project chats stay reachable via `project_sessions`).
        for session in &sessions {
            match &session.project_id {
                Some(id) if active_ids.contains(id.as_str()) => {
                    by_project.entry(id.clone()).or_default().push(session)
                }
                None => homeless.push(session),
                Some(_) => {}
            }
        }
        let cwd_sources: Vec<_> = by_project.values().flatten().chain(homeless.iter())
            .map(|session| (session.id.clone(), session.directory.clone()))
            .collect();
        let cwds = blocking(move || {
            let cwds: BTreeMap<_, _> = cwd_sources.into_iter()
                .filter_map(|(id, dir)| saved_workspace(&dir).map(|cwd| (id, cwd)))
                .collect();
            Ok(cwds)
        }).await?;
        // A row names its parent only when the peer may view that parent:
        // member peers get `null` for a parent outside their session scope
        // (or unknown), so a branch cannot leak a hidden parent's id.
        let sessions_by_id: BTreeMap<&str, &SessionSummary> = all_sessions
            .iter()
            .map(|session| (session.id.as_str(), session))
            .collect();
        let parent_id_for = |session: &SessionSummary| -> Option<String> {
            let parent_id = session.parent_id.as_ref()?;
            match &peer.member {
                None => Some(parent_id.clone()),
                Some(actor) => sessions_by_id
                    .get(parent_id.as_str())
                    .filter(|parent| self.member_views_session(actor, parent))
                    .map(|_| parent_id.clone()),
            }
        };
        let mut nodes: Vec<Value> = projects
            .iter()
            .filter(|project| !project.archived)
            .map(|project| {
                let owned: Vec<&SessionSummary> =
                    by_project.get(&project.id).cloned().unwrap_or_default();
                project_node(project, &owned, preview_limit, &cwds, &parent_id_for)
            })
            .collect();
        nodes.sort_by(|a, b| {
            b["lastActive"]
                .as_f64()
                .partial_cmp(&a["lastActive"].as_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut scoped: Vec<String> = by_project
            .values()
            .flat_map(|rows| rows.iter().map(|session| session.id.clone()))
            .collect();
        scoped.sort();
        // Member peers never learn ids of sessions outside their scope,
        // including via counts on hidden projects.
        if let Some(visible) = &visible_projects {
            scoped.retain(|id| {
                sessions.iter().any(|session| {
                    &session.id == id
                        && session
                            .project_id
                            .as_deref()
                            .is_some_and(|project| visible.contains(project))
                })
            });
            nodes.retain(|node| visible.contains(node["id"].as_str().unwrap_or_default()));
        }
        if !homeless.is_empty() {
            nodes.push(home_node(&homeless, preview_limit, &cwds, &parent_id_for));
        }
        let live_ids: std::collections::HashSet<&str> =
            sessions.iter().map(|session| session.id.as_str()).collect();
        scoped.retain(|id| live_ids.contains(id.as_str()));
        Ok(json!({
            "projects": nodes,
            "active_id": active.filter(|project| !project.archived
                && visible_projects.as_ref().is_none_or(|visible| visible.contains(&project.id))).map(|project| project.id),
            "scoped_session_ids": scoped,
        }))
    }

    pub(super) async fn projects_discover_repos(&self, _params: &Value, peer: &Peer) -> RpcResult {
        let library = self.library.clone();
        let (recorded, projects, mut sessions) = blocking(move || {
            let snapshot = library.catalog_snapshot()?;
            Ok((
                snapshot.discovered_repos().to_vec(),
                snapshot.projects().to_vec(),
                snapshot.list_sessions(&SessionQuery::default())?,
            ))
        })
        .await?;
        let visible_projects: Option<std::collections::HashSet<String>> =
            peer.member.as_ref().map(|actor| {
                projects
                    .iter()
                    .filter(|project| self.member_views_project(actor, &project.id))
                    .map(|project| project.id.clone())
                    .collect()
            });
        // Project visibility alone must not count chats the member cannot
        // view: retain by session scope before any count or last-active is
        // derived, so a view-project-only member learns no session totals.
        if let Some(actor) = &peer.member {
            sessions.retain(|session| self.member_views_session(actor, session));
        }
        let rows = blocking(move || {
            Ok(discovered_rows(&recorded, &projects, &sessions, visible_projects.as_ref()))
        }).await?;
        Ok(json!({"repos": rows, "discovery_policy": null}))
    }

    pub(super) async fn projects_record_repos(&self, params: &Value) -> RpcResult {
        let mut repos: Vec<DiscoveredRepo> = Vec::new();
        if let Some(items) = params["repos"].as_array() {
            for item in items {
                let (root, label) = match item {
                    Value::String(root) => (root.clone(), String::new()),
                    Value::Object(fields) => (
                        fields
                            .get("root")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        fields
                            .get("label")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    ),
                    _ => (String::new(), String::new()),
                };
                if !root.trim().is_empty() {
                    repos.push(DiscoveredRepo {
                        root: PathBuf::from(root.trim()),
                        label,
                    });
                }
            }
        }
        let policy = params
            .get("discovery_policy")
            .filter(|value| !value.is_null())
            .cloned();
        let library = self.library.clone();
        let rows = blocking(move || {
            let recorded = library.record_discovered_repos(repos)?;
            let snapshot = library.catalog_snapshot()?;
            let sessions = snapshot.list_sessions(&SessionQuery::default())?;
            Ok(discovered_rows(&recorded, snapshot.projects(), &sessions, None))
        }).await?;
        Ok(json!({"repos": rows, "discovery_policy": policy, "accepted": true}))
    }

    pub(super) async fn visible_project_for_folder(
        &self, folder: PathBuf, peer: &Peer,
    ) -> std::result::Result<Option<Project>, RpcError> {
        let library = self.library.clone();
        let found = blocking(move || library.project_for_cwd(&folder)).await?;
        // A folder can change owners between the first policy check and lookup.
        if let Some(actor) = peer.member
            && !found.as_ref().is_some_and(|p| self.member_views_project(&actor, &p.id))
        {
            return Err(crate::teams::denied());
        }
        Ok(found)
    }

    /// A private client can select a specific checkout within its project.
    /// Discovery never grants a member access to a new working directory.
    pub(crate) async fn pins_project_folder(
        &self, peer: &Peer, project: Option<&str>, cwd: Option<&Path>,
    ) -> std::result::Result<bool, RpcError> {
        let (true, None, Some(id), Some(cwd)) = (peer.local_native, peer.member, project, cwd) else {
            return Ok(false);
        };
        let owner = self.visible_project_for_folder(cwd.to_owned(), peer).await?;
        Ok(owner.is_some_and(|owner| owner.id == id))
    }

    pub(super) async fn projects_folder_mutator(&self, method: &str, params: &Value) -> RpcResult {
        let id = required_string(params, "id")?.to_owned();
        let known = {
            let library = self.library.clone();
            blocking(move || library.projects())
                .await?
                .iter()
                .any(|project| project.id == id)
        };
        if !known {
            return Err(RpcError::new(4004, "not_found", "Project not found"));
        }
        let path_raw = required_string(params, "path")?.to_owned();
        let label = optional_string(params, "label")?.map(str::to_owned);
        let is_primary = params["is_primary"].as_bool().unwrap_or(false);
        let library = self.library.clone();
        let method = method.to_owned();
        let updated = blocking(move || {
            let path = std::path::Path::new(&path_raw);
            match method.as_str() {
                "projects.add_folder" => {
                    library.add_folder(&id, path, label.as_deref(), is_primary)
                }
                "projects.remove_folder" => library.remove_folder(&id, path),
                _ => library.set_primary(&id, path),
            }
        })
        .await
        .map_err(|error| {
            if error.message.contains("does not exist") {
                RpcError::new(4004, "not_found", "Project not found")
            } else if error.message.contains("not attached") {
                RpcError::new(4004, "not_found", "Folder not found in project")
            } else {
                RpcError::invalid(error.message)
            }
        })?;
        Ok(json!({"project": project(&updated)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decomposed_cwd_matches_its_nfc_declared_folder() {
        let folder = mercury_library::ProjectFolder {
            path: "/Users/ana/Caf\u{e9}".into(),
            label: None,
            is_primary: true,
            added_at: None,
        };
        let cwd = std::path::Path::new("/Users/ana/Cafe\u{301}/notes");
        assert_eq!(matching_folder(&[folder], cwd), Some(0));
    }

    #[test]
    fn a_project_node_lists_its_declared_folders() {
        let project = Project {
            id: "p".into(),
            name: "P".into(),
            path: "/w/a".into(),
            archived: false,
            folders: vec![
                mercury_library::ProjectFolder {
                    path: "/w/a".into(),
                    label: None,
                    is_primary: true,
                    added_at: None,
                },
                mercury_library::ProjectFolder {
                    path: "/w/b".into(),
                    label: None,
                    is_primary: false,
                    added_at: None,
                },
            ],
        };
        let node = project_node(&project, &[], 0, &BTreeMap::new(), &|_| None);
        assert_eq!(node["folders"], json!(["/w/a", "/w/b"]));
    }
}
