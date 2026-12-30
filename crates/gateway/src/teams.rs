//! Human permission checks for verified Teams sessions and policy administration.
use super::*;
pub(super) use reliquary_governance::PolicyActor;
use reliquary_governance::{
    AccessRequest, Assignment, DelegationLimit, HostAction, MemberId, Permission, PhyOwnerId,
    PolicyCatalog, PolicyChange, PolicyError, PolicyMutation, PolicyRevision, ProfileId, RequestId,
    RoleDefinition, RoleId, ScopeDefinition, ScopeId, ScopeKind,
};
pub(crate) mod actions;
mod policy;
use actions::{ClassificationError, Target};
pub(super) use policy::{TeamsPolicy, general_scope, resource_scope};

pub(super) const METHODS: &[&str] = &[
    "teams.status",
    "teams.initialize",
    "teams.policy",
    "teams.pending",
    "teams.apply",
    "teams.audit",
];

pub(super) fn denied() -> RpcError {
    RpcError::new(
        4403,
        "permission_denied",
        "This account cannot access that operation",
    )
}

fn policy_error(error: PolicyError) -> RpcError {
    match error {
        PolicyError::Denied => denied(),
        PolicyError::StaleRevision { actual, .. } => RpcError::new(
            4001,
            "policy_revision_conflict",
            format!("The current policy revision is {}", actual.0),
        ),
        PolicyError::RequestConflict => RpcError::new(
            4001,
            "request_conflict",
            "Policy request ID was already used",
        ),
        PolicyError::Invalid(message) => RpcError::invalid(message),
        _ => RpcError::internal("Teams policy is unavailable"),
    }
}

pub(super) fn permission(action: &str) -> Result<Permission, RpcError> {
    match action {
        "create_session" => Ok(Permission::CreateSession),
        "view_session" => Ok(Permission::ViewSession),
        "use_session" => Ok(Permission::UseSession),
        name => Ok(Permission::Host(
            HostAction::new(format!("mercury.{name}")).map_err(policy_error)?,
        )),
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct MemberTurn {
    identity: auth::mercury::VerifiedIdentity,
    profile: ProfileId,
    scope: ScopeId,
    revision: PolicyRevision,
    #[serde(default)]
    attachments: bool,
}

impl MemberTurn {
    /// The verified account behind this member turn.
    pub(super) fn account(&self) -> &auth::mercury::VerifiedIdentity {
        &self.identity
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    request_id: RequestId,
    expected_revision: PolicyRevision,
    changes: Vec<Change>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    EnrollMember {
        member: MemberId,
        request: String,
        scope: ScopeId,
    },
    RevokeMember {
        member: MemberId,
    },
    RegisterPhy {
        member: MemberId,
        owner: PhyOwnerId,
    },
    WithdrawPhy {
        member: MemberId,
    },
    RegisterRel {
        owner: reliquary_governance::RelOwnerId,
    },
    BindRel {
        scope: ScopeId,
        owner: reliquary_governance::RelOwnerId,
    },
    UnbindRel {
        scope: ScopeId,
        owner: reliquary_governance::RelOwnerId,
    },
    RegisterScope {
        scope_kind: ScopeKind,
        registration: String,
    },
    CreateRole {
        role: RoleId,
        definition: RoleDefinition,
    },
    EditRole {
        role: RoleId,
        definition: RoleDefinition,
    },
    RetireRole {
        role: RoleId,
    },
    AssignRole {
        assignment: Assignment,
    },
    RevokeAssignment {
        assignment: Assignment,
    },
    SetDelegation {
        member: MemberId,
        scope: ScopeId,
        limit: Option<DelegationLimit>,
    },
    SetTeamsEnabled {
        enabled: bool,
    },
    SetFineGrainedReads {
        enabled: bool,
    },
}

impl Shared {
    pub(super) fn member_scope_access(
        &self,
        actor: &PolicyActor,
        scope: ScopeId,
        actions: &[&str],
    ) -> Result<PolicyRevision, RpcError> {
        let requests = actions
            .iter()
            .map(|action| {
                Ok(AccessRequest::Scope {
                    scope,
                    permission: permission(action)?,
                })
            })
            .collect::<Result<Vec<_>, RpcError>>()?;
        self.auth
            .teams
            .check(actor, &requests)
            .map_err(policy_error)
    }

    pub(super) fn member_session_scope(
        &self,
        profile: ProfileId,
        summary: &SessionSummary,
    ) -> Result<ScopeId, RpcError> {
        self.session_scope_for_policy(profile, summary, false)
    }

    /// The project scope a workspace move lands in: the project registered
    /// for the destination folder, matching how the library assigns (or
    /// would create) it. Fail closed when the folder is missing or no
    /// project covers it yet.
    pub(super) fn member_move_destination_scope(
        &self,
        profile: ProfileId,
        params: &Value,
    ) -> Result<ScopeId, RpcError> {
        // Same normalization the move handler applies, so the authorized
        // destination is the folder the chat actually lands in.
        let cwd = normalize_cwd(required_string(params, "cwd")?).map_err(|_| denied())?;
        self.library
            .projects()
            .map_err(RpcError::internal)?
            .into_iter()
            .find(|project| project.folder_list().iter().any(|folder| folder.path == cwd))
            .map(|project| resource_scope(profile, ScopeKind::Project, &project.id))
            .ok_or_else(denied)
    }

    pub(super) fn session_scope_for_policy(
        &self, profile: ProfileId, summary: &SessionSummary, moving:bool,
    ) -> Result<ScopeId, RpcError> {
        if summary.member_readable == Some(false)
            || (summary.member_readable.is_none()
                && summary.archived
                && summary.bot.is_none()
                && summary.project_id.is_none())
        {
            return Err(denied());
        }
        if let Some(audience) = self
            .library
            .active_roster_audience(summary)
            .map_err(|_| denied())?
        {
            let (kind, registration) = match audience {
                mercury_library::RosterAudience::Bot {
                    registration_id, ..
                } => (ScopeKind::Bot, registration_id),
                mercury_library::RosterAudience::Group { group_id } => (ScopeKind::Group, group_id),
            };
            return Ok(resource_scope(profile, kind, &registration));
        }
        let settings = if moving { Settings::read_for_move(&summary.directory) }
            else { Settings::read(&summary.directory) }.map_err(|_| denied())?;
        if settings.channel_route.is_some()
            || settings.is_telegram_session()
            || settings.source == "scheduled"
        {
            return Err(denied());
        }
        match &summary.project_id {
            Some(id) => self
                .registered_scope(profile, ScopeKind::Project, id)
                .map(|(id, _)| id),
            None => Ok(general_scope(profile)),
        }
    }

    pub(super) fn authorize_member_session(
        &self,
        actor: &PolicyActor,
        summary: &SessionSummary,
        actions: &[&str],
    ) -> Result<PolicyRevision, RpcError> {
        let scope = self.member_session_scope(actor.profile(), summary)?;
        self.member_scope_access(actor, scope, actions)
    }

    pub(super) fn member_views_session(
        &self,
        actor: &PolicyActor,
        summary: &SessionSummary,
    ) -> bool {
        self.authorize_member_session(actor, summary, &["view_session"])
            .is_ok()
    }

    pub(super) fn member_views_project(&self, actor: &PolicyActor, id: &str) -> bool {
        self.member_scope_access(
            actor,
            resource_scope(actor.profile(), ScopeKind::Project, id),
            &["view_project"],
        )
        .is_ok()
    }

    pub(super) fn member_session_publication<T>(
        &self,
        actor: Option<PolicyActor>,
        summary: &SessionSummary,
        actions: &[&str],
        effect: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let Some(actor) = actor else { return effect() };
        let scope = self.member_session_scope(actor.profile(), summary)?;
        let requests = actions
            .iter()
            .map(|action| {
                Ok(AccessRequest::Scope {
                    scope,
                    permission: permission(action)?,
                })
            })
            .collect::<Result<Vec<_>, RpcError>>()?;
        self.auth
            .teams
            .publish(&actor, &requests, |_| effect())
            .map_err(policy_error)?
    }

    pub(super) fn roster_publication<T>(
        &self,
        actor: Option<PolicyActor>,
        scopes: &[(Option<ScopeId>, &[&str])],
        effect: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let Some(actor) = actor else { return effect() };
        let mut requests = Vec::new();
        for (scope, actions) in scopes {
            let scope = scope.ok_or_else(denied)?;
            for action in *actions {
                requests.push(AccessRequest::Scope {
                    scope,
                    permission: permission(action)?,
                });
            }
        }
        self.auth
            .teams
            .publish(&actor, &requests, |_| effect())
            .map_err(policy_error)?
    }

    pub(super) fn member_create_publication<T>(
        &self,
        actor: Option<PolicyActor>,
        project: Option<&str>,
        effect: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let Some(actor) = actor else { return effect() };
        let scope = match project {
            Some(id) => {
                self.registered_scope(actor.profile(), ScopeKind::Project, id)?
                    .0
            }
            None => general_scope(actor.profile()),
        };
        self.auth
            .teams
            .publish(
                &actor,
                &[
                    AccessRequest::Scope {
                        scope,
                        permission: Permission::CreateSession,
                    },
                    AccessRequest::Scope {
                        scope,
                        permission: Permission::ViewSession,
                    },
                ],
                |_| effect(),
            )
            .map_err(policy_error)?
    }

    pub(super) fn member_turn_at_admission(
        &self,
        actor: &PolicyActor,
        identity: auth::mercury::VerifiedIdentity,
        summary: &SessionSummary,
        attachments: bool,
    ) -> Result<MemberTurn, RpcError> {
        let scope = self.member_session_scope(actor.profile(), summary)?;
        let actions: &[&str] = if attachments {
            &["use_session", "attach_files"]
        } else {
            &["use_session"]
        };
        let revision = self.member_scope_access(actor, scope, actions)?;
        Ok(MemberTurn {
            identity,
            profile: actor.profile(),
            scope,
            revision,
            attachments,
        })
    }

    pub(super) fn refresh_member_turn(
        &self,
        prior: Option<&MemberTurn>,
        peer: &Peer,
        summary: &SessionSummary,
    ) -> Result<Option<MemberTurn>, RpcError> {
        let Some(prior) = prior else {
            return if peer.member.is_some() {
                Err(denied())
            } else {
                Ok(None)
            };
        };
        let actor = match peer.member {
            Some(actor)
                if peer
                    .verified_identity
                    .as_ref()
                    .is_some_and(|login| login.identity() == &prior.identity) =>
            {
                actor
            }
            Some(_) => return Err(denied()),
            None if peer.local_native
                || peer
                    .verified_identity
                    .as_ref()
                    .is_some_and(|identity| self.auth.is_oauth_owner(identity.identity())) =>
            {
                self.auth
                    .teams
                    .admit(&prior.identity.policy_binding())
                    .ok_or_else(denied)?
            }
            None => return Err(denied()),
        };
        let renewed = self.member_turn_at_admission(
            &actor,
            prior.identity.clone(),
            summary,
            prior.attachments,
        )?;
        if renewed.scope != prior.scope || renewed.profile != prior.profile {
            return Err(denied());
        }
        Ok(Some(renewed))
    }

    pub(super) fn publish_member_turn<T>(
        &self,
        member: Option<&MemberTurn>,
        publish: impl FnOnce() -> T,
    ) -> Result<T, PolicyError> {
        let Some(member) = member else {
            return Ok(publish());
        };
        let actor = self
            .auth
            .teams
            .admit(&member.identity.policy_binding())
            .ok_or(PolicyError::Denied)?;
        if actor.profile() != member.profile {
            return Err(PolicyError::Denied);
        }
        let mut requests = vec![AccessRequest::Scope {
            scope: member.scope,
            permission: Permission::UseSession,
        }];
        if member.attachments {
            requests.push(AccessRequest::Scope {
                scope: member.scope,
                permission: permission("attach_files").map_err(|_| PolicyError::Denied)?,
            });
        }
        self.auth.teams.publish(&actor, &requests, |revision| {
            if revision != member.revision {
                return Err(PolicyError::Denied);
            }
            Ok(publish())
        })?
    }

    pub(super) async fn detach_withdrawn_access(&self, peer: &Peer, actor: &PolicyActor) {
        for (id, session) in self.sessions.lock().await.iter() {
            let summary = lock(&session.summary).clone();
            if !self.member_views_session(actor, &summary) {
                peer.unsubscribe(session, id);
            }
        }
    }

    pub(super) fn publish_member_frame(
        &self,
        actor: &PolicyActor,
        scope: Option<ScopeId>,
        frame: OutgoingFrame,
        send: impl FnOnce(&Value) -> Result<(), ()>,
    ) -> Result<bool, ()> {
        let publish = |revision| {
            if frame.revision.is_some_and(|before| before != revision) {
                let id = &frame.value["id"];
                send(&json!({
                    "jsonrpc":"2.0","id":id,
                    "error":RpcError::new(4001, "policy_changed", "Refresh permission and retry").value(),
                }))?;
                return Ok(false);
            }
            send(&frame.value)?;
            Ok(true)
        };
        if let Some(scope) = scope {
            let mut requests = vec![AccessRequest::Scope {
                scope,
                permission: Permission::ViewSession,
            }];
            if is_approval_event(&frame.value["params"]) {
                let Ok(permission) = permission("view_approvals") else {
                    return Ok(false);
                };
                requests.push(AccessRequest::Scope { scope, permission });
            }
            match self.auth.teams.publish(actor, &requests, publish) {
                Ok(sent) => sent,
                Err(PolicyError::Denied) if self.auth.teams.current(actor).is_ok() => Ok(false),
                Err(_) => Err(()),
            }
        } else {
            self.auth
                .teams
                .publish(actor, &[], publish)
                .map_err(|_| ())?
        }
    }

    fn registered_scope(
        &self,
        profile: ProfileId,
        kind: ScopeKind,
        registration: &str,
    ) -> Result<(ScopeId, ScopeDefinition), RpcError> {
        let (id, name) = match kind {
            ScopeKind::General if registration.is_empty() => (String::new(), "General".to_owned()),
            ScopeKind::General => return Err(denied()),
            ScopeKind::Project => self
                .library
                .project(registration)
                .map_err(RpcError::internal)?
                .map(|project| (project.id, project.name))
                .ok_or_else(denied)?,
            ScopeKind::Bot => {
                let bots = self.library.registered_bots().map_err(RpcError::internal)?;
                let bot = bots
                    .iter()
                    .find(|bot| bot.id == registration)
                    .or_else(|| bots.iter().find(|bot| bot.bot.name == registration))
                    .ok_or_else(denied)?;
                (bot.id.clone(), bot.bot.display_name.clone())
            }
            ScopeKind::Group => self
                .library
                .groups()
                .map_err(RpcError::internal)?
                .into_iter()
                .find(|group| group.id == registration)
                .map(|group| (group.id, group.name))
                .ok_or_else(denied)?,
        };
        Ok((
            resource_scope(profile, kind, &id),
            ScopeDefinition {
                name,
                kind,
                rels: Default::default(),
            },
        ))
    }

    pub(super) fn authorize_member_rpc(
        &self,
        actor: &PolicyActor,
        method: &str,
        params: &Value,
    ) -> Result<(), RpcError> {
        if !params.is_object() {
            return Err(RpcError::invalid("params must be an object"));
        }
        let operation = self
            .member_operation(method, params)
            .map_err(|failure| match failure {
                ClassificationError::UnknownMethod => {
                    RpcError::new(-32601, "unsupported_method", "Method is not implemented")
                }
                ClassificationError::UnknownAction => {
                    RpcError::invalid("Unknown or invalid operation")
                }
            })?;
        let profile = actor.profile();
        let scope = match operation.target {
            Target::Public
            | Target::Admission
            | Target::SessionCollection
            | Target::ProjectCollection => {
                self.auth.teams.current(actor).map_err(policy_error)?;
                return Ok(());
            }
            Target::Profile => {
                if matches!(method, "profiles.describe" | "profiles.get_asset")
                    && optional_string(params, "name")?
                        .is_some_and(|name| name != self.profile_name)
                {
                    return Err(denied());
                }
                if !member_profile_read(method) {
                    return Err(denied());
                }
                general_scope(profile)
            }
            Target::Session => {
                if !member_session_effect(method, params) {
                    return Err(denied());
                }
                // One session per request: `session_id` and `session_key`
                // naming different chats is refused, never resolved by
                // precedence, so the checked chat is the acted-on chat.
                let id = member_session_address(params).ok_or_else(denied)?;
                let resolved = self
                    .library
                    .resolve_session_id(&id)
                    .map_err(|_| denied())?
                    .ok_or_else(denied)?;
                let summary = self.library.session(&resolved).map_err(|_| denied())?;
                let scope = self.member_session_scope(profile, &summary)?;
                if method == "session.workspace.move" {
                    // The library homes the chat at the destination folder's
                    // project (creating one when none exists): members need
                    // the operation on that scope too, and a folder with no
                    // project yet has no scope they can hold.
                    let destination = self.member_move_destination_scope(profile, params)?;
                    self.member_scope_access(actor, destination, operation.actions)?;
                }
                if method == "session.set_hidden" {
                    // Hiding flips the whole lineage, which may span scopes:
                    // every flipped chat must be inside the member's reach.
                    for member in self.library.lineage_sessions(&resolved).map_err(|_| denied())? {
                        let member_scope = self.member_session_scope(profile, &member)?;
                        self.member_scope_access(actor, member_scope, operation.actions)?;
                    }
                }
                scope
            }
            Target::SessionCreate => {
                let stored = method == "session.branch_stored";
                if (!stored && !params["cwd"].is_null())
                    || !params["model"].is_null()
                    || !params["generation_options"].is_null()
                    || !params["reasoning_effort"].is_null()
                {
                    return Err(denied());
                }
                if stored || matches!(method, "session.branch" | "session.branch_whole") {
                    // Authorize against the actual parent. A caller-supplied
                    // project_id cannot change the project the child inherits.
                    let key = if stored { "parent_session_id" } else { "session_id" };
                    let parent = optional_string(params, key)?
                        .filter(|value| !value.is_empty())
                        .ok_or_else(denied)?;
                    let resolved = self
                        .library
                        .resolve_session_id(parent)
                        .map_err(|_| denied())?
                        .ok_or_else(denied)?;
                    let summary = self.library.session(&resolved).map_err(|_| denied())?;
                    if !params["cwd"].is_null() {
                        // The handler re-homes the child with an internal
                        // workspace move that bypasses dispatch authz, so
                        // the move's own permission is required here too:
                        // `set_session_cwd` on the destination scope and on
                        // the parent (child source) scope, exactly as a
                        // direct move requires both. A folder with no
                        // project yet has no scope a member can hold.
                        let destination = self.member_move_destination_scope(profile, params)?;
                        self.member_scope_access(actor, destination, operation.actions)?;
                        self.member_scope_access(actor, destination, &["set_session_cwd"])?;
                        let scope = self.member_session_scope(profile, &summary)?;
                        self.member_scope_access(actor, scope, &["set_session_cwd"])?;
                    }
                    self.member_session_scope(profile, &summary)?
                } else {
                    match optional_string(params, "project_id")? {
                        Some(id) => self.registered_scope(profile, ScopeKind::Project, id)?.0,
                        None => general_scope(profile),
                    }
                }
            }
            Target::ProjectPath => {
                let cwd = normalize_cwd(required_string(params, "cwd")?).map_err(|_| denied())?;
                policy::project_path_scope(&self.library, profile, &cwd)
                    .map_err(RpcError::internal)?
                    .ok_or_else(denied)?
            }
            Target::Project if method == "projects.get" => {
                self.registered_scope(profile, ScopeKind::Project, required_string(params, "id")?)?
                    .0
            }
            Target::Project if method == "projects.project_sessions" => {
                let id = optional_string(params, "project_id")?
                    .or(optional_string(params, "id")?)
                    .ok_or_else(denied)?;
                self.registered_scope(profile, ScopeKind::Project, id)?.0
            }
            // The existing handlers for these effects operate on host-owned data,
            // routes or command interpreters without a member resource boundary.
            _ => return Err(denied()),
        };
        self.member_scope_access(actor, scope, operation.actions)?;
        Ok(())
    }

    fn member_operation(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<actions::Operation, ClassificationError> {
        match actions::classify(method, params) {
            Err(ClassificationError::UnknownMethod) => match self.messaging.stock_method(method) {
                Some((_, operation)) => actions::stock_adapter_operation(operation),
                None => Err(ClassificationError::UnknownMethod),
            },
            classified => classified,
        }
    }

    pub(super) fn member_discovers(&self, actor: &PolicyActor, method: &str) -> bool {
        if roster_sessions::METHODS.contains(&method) {
            return self.roster_discovery_allowed(actor, method);
        }
        if METHODS.contains(&method) {
            return matches!(
                method,
                "teams.status" | "teams.policy" | "teams.apply" | "teams.audit"
            );
        }
        let params = match method {
            "session.mutate" => json!({"operation":"rename"}),
            "catalog.session.set" => json!({"pinned":true}),
            _ => json!({}),
        };
        match actions::classify(method, &params) {
            Ok(operation) => match operation.target {
                Target::Public
                | Target::Admission
                | Target::SessionCollection
                | Target::ProjectCollection => true,
                Target::Session => member_session_effect(method, &params),
                Target::SessionCreate => true,
                Target::Project => matches!(method, "projects.get" | "projects.project_sessions"),
                Target::ProjectPath => true,
                Target::Profile => self.authorize_member_rpc(actor, method, &params).is_ok(),
                _ => false,
            },
            Err(_) => false,
        }
    }

    fn teams_reliquary_enabled(&self) -> bool {
        use mercury_engine::settings::{MemoryProvider, ProfileSettings};
        let Some(plugin) = stock_plugins::memory_plugin() else {
            return false;
        };
        let Ok(settings) = ProfileSettings::load(self.library.root()) else {
            return false;
        };
        match settings.memory_provider {
            MemoryProvider::Reliquary => true,
            MemoryProvider::Auto => {
                self.requires_governed_memory().unwrap_or(false)
                    || plugin
                        .registered_capture_owner(self.library.root(), None)
                        .is_ok_and(|owner| owner.is_some())
            }
            _ => false,
        }
    }

    fn team_action_catalog(&self) -> Vec<Permission> {
        let mut actions = std::collections::BTreeSet::new();
        let mut add = |result: Result<actions::Operation, ClassificationError>| {
            if let Ok(operation) = result {
                actions.extend(
                    operation
                        .actions
                        .iter()
                        .filter_map(|name| permission(name).ok()),
                );
            }
        };
        for method in crate::METHODS
            .iter()
            .chain(crate::methods::METHODS)
            .chain(roster_sessions::METHODS)
        {
            add(actions::classify(method, &json!({})));
        }
        for (method, inputs) in [
            (
                "session.mutate",
                vec![
                    json!({"operation":"rename"}),
                    json!({"operation":"model"}),
                    json!({"operation":"rewind"}),
                ],
            ),
            (
                "catalog.session.set",
                vec![json!({"archived":true,"pinned":true})],
            ),
            ("projects.create", vec![json!({"use":true})]),
            (
                "cron.manage",
                ["create", "pause", "resume", "delete", "run"]
                    .into_iter()
                    .map(|action| json!({"action":action}))
                    .collect(),
            ),
            ("cron.submit", vec![json!({"request_id":"catalog"})]),
        ] {
            for input in inputs {
                add(actions::classify(method, &input));
            }
        }
        for action in ["list", "create", "edit"] {
            add(actions::stock_adapter_operation(action));
        }
        actions.extend([
            Permission::Access,
            Permission::EnrollMembers,
            Permission::RemoveMembers,
            Permission::BindPhy,
            Permission::BindScope,
            Permission::ReadAudit,
            Permission::CreateRoles,
            Permission::EditRoles,
            Permission::AssignRoles,
        ]);
        actions.into_iter().collect()
    }

    fn teams_admin_actor(
        &self,
        peer: &Peer,
        catalog: &PolicyCatalog,
    ) -> Result<PolicyActor, RpcError> {
        if let Some(actor) = peer.member {
            return Ok(actor);
        }
        if peer.local_native {
            return catalog.trusted_recovery_actor().map_err(policy_error);
        }
        if let Some(identity) = peer.verified_identity.as_ref()
            && self.auth.is_oauth_owner(identity.identity())
        {
            return catalog
                .resolve_identity(&identity.identity().policy_binding(), None)
                .map_err(policy_error);
        }
        Err(denied())
    }

    fn administration_permissions(
        &self,
        catalog: &PolicyCatalog,
        actor: &PolicyActor,
        scopes: &BTreeMap<ScopeId, ScopeDefinition>,
        owner: bool,
    ) -> BTreeMap<ScopeId, Vec<Permission>> {
        let actions = [
            Permission::CreateRoles,
            Permission::EditRoles,
            Permission::AssignRoles,
            Permission::EnrollMembers,
            Permission::RemoveMembers,
            Permission::BindPhy,
            Permission::BindScope,
            Permission::ReadAudit,
        ];
        scopes
            .keys()
            .copied()
            .map(|scope| {
                let delegated = catalog
                    .scope_policy(actor, scope)
                    .ok()
                    .is_some_and(|policy| policy.delegation.is_some());
                let allowed = actions
                    .iter()
                    .filter(|action| {
                        owner
                            || (!matches!(
                                action,
                                Permission::CreateRoles
                                    | Permission::EditRoles
                                    | Permission::AssignRoles
                            ) || delegated)
                                && catalog
                                    .authorize(
                                        actor,
                                        &[AccessRequest::Scope {
                                            scope,
                                            permission: (*action).clone(),
                                        }],
                                    )
                                    .is_ok()
                    })
                    .cloned()
                    .collect();
                (scope, allowed)
            })
            .collect()
    }

    pub(super) async fn teams_method(
        &self,
        method: &str,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        if !params.is_object() {
            return Err(RpcError::invalid("params must be an object"));
        }
        if method == "teams.initialize" {
            if !self.auth.teams.installed() || !peer.local_native || peer.member.is_some() {
                return Err(denied());
            }
            let owner = self
                .auth
                .oauth_owner()
                .ok_or_else(|| RpcError::invalid("Set up the Mercury OAuth owner first"))?;
            let catalog = self
                .auth
                .teams
                .initialize(&owner.issuer, owner.policy_binding())
                .map_err(RpcError::internal)?;
            return Ok(
                json!({"profile":catalog.profile(),"revision":catalog.revision().map_err(policy_error)?}),
            );
        }
        let Some(catalog) = self.auth.teams.catalog() else {
            return if method == "teams.status" {
                Ok(json!({"initialized":false,"reliquary_enabled":false,"rel_permissions":[]}))
            } else {
                Err(denied())
            };
        };
        let actor = self.teams_admin_actor(peer, &catalog)?;
        let revision = catalog.session_revision(&actor).map_err(policy_error)?;
        let scope = params
            .get("scope")
            .map(|scope| serde_json::from_value::<ScopeId>(scope.clone()))
            .transpose()
            .map_err(|_| RpcError::invalid("Invalid scope ID"))?;
        let reliquary_enabled = self.teams_reliquary_enabled();
        match method {
            "teams.status" => {
                let snapshot = catalog.snapshot(&actor).ok();
                let owner = snapshot.is_some();
                let scopes = catalog
                    .administration_scopes(&actor)
                    .map_err(policy_error)?;
                let permissions = self.administration_permissions(&catalog, &actor, &scopes, owner);
                Ok(json!({
                    "initialized":true, "profile":catalog.profile(),"revision":revision,
                    "general_scope":general_scope(catalog.profile()), "member":actor.member(),
                    "teams_enabled":snapshot.as_ref().map_or(true, |policy| policy.teams_enabled),
                    "owner":owner,
                    "administration_scopes":scopes,
                    "administration_permissions":permissions,
                    "actions":self.team_action_catalog(),
                    "reliquary_enabled":reliquary_enabled,
                    "rel_permissions":Permission::rel_operations().filter(|_| reliquary_enabled).collect::<Vec<_>>(),
                }))
            }
            "teams.policy" if scope.is_some() => {
                let policy = catalog
                    .scope_policy(&actor, scope.unwrap())
                    .map_err(policy_error)?;
                Ok(
                    json!({"revision":policy.revision,"scope":policy.definition,"roles":policy.roles,
                    "assignments":policy.assignments,"members":policy.members,"delegation":policy.delegation,
                    "registered_rels":policy.definition.rels.iter().filter(|_| reliquary_enabled).collect::<Vec<_>>()}),
                )
            }
            "teams.policy" => {
                let policy = catalog.snapshot(&actor).map_err(policy_error)?;
                Ok(
                    json!({"revision":policy.revision,"owner":policy.owner,"teams_enabled":policy.teams_enabled,
                    "fine_grained_reads":policy.fine_grained_reads,"members":policy.members,"scopes":policy.scopes,
                    "roles":policy.roles,"assignments":policy.assignments,"delegations":policy.delegations,
                    "registered_rels":policy.rels.iter().filter(|_| reliquary_enabled).collect::<Vec<_>>()}),
                )
            }
            "teams.pending" => {
                if catalog.snapshot(&actor).is_ok() {
                    return Ok(json!({"accounts":self.auth.pending_members()}));
                }
                let request = required_string(params, "request")?;
                catalog
                    .authorize(
                        &actor,
                        &[AccessRequest::Scope {
                            scope: scope.ok_or_else(denied)?,
                            permission: Permission::EnrollMembers,
                        }],
                    )
                    .map_err(policy_error)?;
                let verified = self.auth.pending_member(request).ok_or_else(denied)?;
                Ok(json!({"accounts":[{"request":request,"identity":verified}]}))
            }
            "teams.audit" => {
                let after = PolicyRevision(params["after"].as_u64().unwrap_or(0));
                let limit = params["limit"].as_u64().unwrap_or(100).min(200) as u32;
                let receipts = match scope {
                    Some(scope) => catalog.audit_for_scope_since(&actor, scope, after, limit),
                    None => catalog.audit_since(&actor, after, limit),
                }
                .map_err(policy_error)?;
                Ok(json!({"receipts":receipts}))
            }
            "teams.apply" => {
                let save: Save = serde_json::from_value(params.clone())
                    .map_err(|_| RpcError::invalid("Invalid Teams policy save"))?;
                if !(1..=100).contains(&save.changes.len()) {
                    return Err(RpcError::invalid(
                        "A Teams policy save accepts 1 to 100 changes",
                    ));
                }
                let changes = save
                    .changes
                    .into_iter()
                    .map(|change| self.policy_change(&catalog, &actor, change))
                    .collect::<Result<Vec<_>, _>>()?;
                let receipt = catalog
                    .apply(
                        &actor,
                        &PolicyMutation {
                            request_id: save.request_id,
                            expected_revision: save.expected_revision,
                            changes,
                        },
                    )
                    .map_err(policy_error)?;
                self.auth.revoke_withdrawn_members();
                Ok(json!(receipt))
            }
            _ => Err(denied()),
        }
    }

    fn policy_change(
        &self,
        catalog: &PolicyCatalog,
        actor: &PolicyActor,
        change: Change,
    ) -> Result<PolicyChange, RpcError> {
        Ok(match change {
            Change::EnrollMember {
                member,
                request,
                scope,
            } => PolicyChange::EnrollMember {
                member,
                scope,
                identity: self
                    .auth
                    .pending_member(&request)
                    .ok_or_else(|| RpcError::invalid("The verified enrolment request has expired"))?
                    .policy_binding(),
            },
            Change::RegisterRel { owner } => PolicyChange::RegisterRel { owner },
            Change::BindRel { scope, owner } => PolicyChange::BindRelScope { scope, owner },
            Change::UnbindRel { scope, owner } => PolicyChange::UnbindRelScope { scope, owner },
            Change::RevokeMember { member } => PolicyChange::RevokeMember { member },
            Change::RegisterPhy { member, owner } => PolicyChange::RegisterPhy { member, owner },
            Change::WithdrawPhy { member } => PolicyChange::WithdrawPhy { member },
            Change::RegisterScope {
                scope_kind,
                registration,
            } => {
                let policy = catalog.snapshot(actor).map_err(policy_error)?;
                let (scope, mut definition) =
                    self.registered_scope(catalog.profile(), scope_kind, &registration)?;
                if let Some(previous) = policy.scopes.get(&scope) {
                    definition.rels.clone_from(&previous.rels);
                }
                PolicyChange::SetScope { scope, definition }
            }
            Change::CreateRole { role, definition } => {
                PolicyChange::CreateRole { role, definition }
            }
            Change::EditRole { role, definition } => PolicyChange::EditRole { role, definition },
            Change::RetireRole { role } => PolicyChange::RetireRole { role },
            Change::AssignRole { assignment } => PolicyChange::AssignRole(assignment),
            Change::RevokeAssignment { assignment } => PolicyChange::RevokeAssignment(assignment),
            Change::SetDelegation {
                member,
                scope,
                limit,
            } => PolicyChange::SetDelegation {
                member,
                scope,
                limit,
            },
            Change::SetTeamsEnabled { enabled } => PolicyChange::SetTeamsEnabled(enabled),
            Change::SetFineGrainedReads { enabled } => PolicyChange::SetFineGrainedReads(enabled),
        })
    }
}

pub(super) fn is_approval_event(event: &Value) -> bool {
    event["type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with("approval.") || kind.starts_with("clarify."))
}

fn member_profile_read(method: &str) -> bool {
    matches!(
        method,
        "profiles.describe"
            | "profiles.list"
            | "profiles.get_asset"
            | "subagent.roster"
            | "spawn_tree.list"
            | "spawn_tree.load"
            | "model.options"
            | "setup.status"
            | "setup.runtime_check"
            | "verification.status"
            | "system.battery"
            | "llm.oneshot"
            | "commands.catalog"
            | "command.resolve"
            | "command.complete"
            | "complete.slash"
            | "tools.list"
            | "tools.show"
            | "toolsets.list"
            | "memory.providers"
            | "config.get"
            | "config.show"
    )
}

/// The one session a member request addresses: `session_id` or
/// `session_key`, never both at different chats.
fn member_session_address(params: &Value) -> Option<String> {
    let by_id = optional_string(params, "session_id").ok().flatten().filter(|value| !value.is_empty());
    let by_key = optional_string(params, "session_key").ok().flatten().filter(|value| !value.is_empty());
    match (by_id, by_key) {
        (Some(id), Some(key)) if id != key => None,
        (Some(id), _) => Some(id.to_owned()),
        (_, Some(key)) => Some(key.to_owned()),
        _ => None,
    }
}

fn member_session_effect(method: &str, params: &Value) -> bool {
    match method {
        "session.resume"
        | "session.activate"
        | "session.history"
        | "session.info"
        | "session.status"
        | "session.export"
        | "session.transcript"
        | "session.stats"
        | "session.events.since"
        | "session.events.stats"
        | "session.context_breakdown"
        | "session.usage"
        | "session.account_usage"
        | "session.close"
        | "session.detach"
        | "prompt.receipt"
        | "session.control.read"
        | "plugins.memory.source_read"
        | "plugins.memory.archive_search"
        | "prompt.submit"
        | "prompt.background"
        | "prompt.btw"
        | "prompt.cancel"
        | "prompt.resolve_unknown"
        | "prompt.resume_parked"
        | "prompt.resume_queue"
        | "session.interrupt"
        | "approval.pending"
        | "approval.received"
        | "subagent.list"
        | "subagent.tail"
        | "subagent.steer"
        | "subagent.interrupt"
        | "process.list"
        | "file.attach"
        | "pdf.attach"
        | "session.archive"
        | "session.set_hidden"
        | "session.save"
        | "session.workspace.move"
        | "catalog.session.set"
        | "catalog.session.move"
        | "session.undo"
        | "catalog.session.delete"
        | "session.delete" => true,
        "session.title" => true,
        "session.cwd.set" => true,
        "session.mutate" => matches!(
            params["operation"].as_str(),
            Some("rename" | "model" | "rewind")
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_advertised_rpc_methods_are_explicitly_classified() {
        let methods: std::collections::BTreeSet<_> = crate::METHODS
            .iter()
            .chain(crate::methods::METHODS)
            .copied()
            .collect();
        assert_eq!(methods.len(), 249);
        assert!(methods.contains("peer.cancel"));
        assert!(methods.contains("pdf.attach"));
        assert!(!member_profile_read("profiles.configure"));
        assert!(member_profile_read("subagent.roster"));
        for method in ["subagent.list", "subagent.tail", "subagent.steer", "subagent.interrupt", "pdf.attach"] {
            assert!(member_session_effect(method, &json!({})), "{method}");
        }
        assert!(member_profile_read("spawn_tree.list"));
        assert!(member_profile_read("spawn_tree.load"));
        assert!(!member_profile_read("spawn_tree.save"));
        assert!(member_profile_read("profiles.get_asset"));
        assert!(!member_profile_read("profiles.set_asset"));
        assert!(!member_profile_read("profiles.create"));
        assert_eq!(actions::classify("reload.env", &json!({})).unwrap(), actions::Operation { target: Target::Profile, actions: &["reload_env"] });
        assert_eq!(actions::classify("session.context.refresh", &json!({})).unwrap().target, Target::UnscopedProfile);
        // `request.answer` settles prompts by bare id across sessions, so it
        // has no session scope to authorize: members stay refused.
        assert_eq!(actions::classify("request.answer", &json!({})).unwrap().target, Target::UnscopedProfile);
        for method in methods {
            let params = match method {
                "session.mutate" => json!({"operation":"rename"}),
                "catalog.session.set" => json!({"pinned":true}),
                _ => json!({}),
            };
            assert!(actions::classify(method, &params).is_ok(), "{method}");
        }
        for method in [
            "delegation.list", "delegation.cancel",
            "onboarding.state", "inbox.list", "inbox.read",
            "skill.protect", "skill.rollback", "skill.review.approve", "skill.review.get", "skill.review.list",
            "skill.review.reject",
        ] {
            assert_eq!(
                actions::classify(method, &json!({})).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
            );
        }
        // Bot-relay doors stay native-only: no member profile read, so members
        // neither discover nor call them (bot_delivery.list opens other
        // profiles' stores).
        for method in ["bot_delivery.list", "bot_relay.cancel", "bot_relay.deliver", "bot_relay.outbox.drain", "bot_relay.reply", "bot_relay.roster.sync", "bot_relay.settle"] {
            assert_eq!(
                actions::classify(method, &json!({})).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
                "{method}"
            );
            assert!(!member_profile_read(method), "{method}");
            assert!(!member_session_effect(method, &json!({})), "{method}");
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn teams_revocation_fences_a_stalled_result_before_transcript_publication() {
        use reliquary_governance::{Assignment, MembershipSource};

        #[derive(Default)]
        struct Model {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        let model = Arc::new(Model::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let fixture = Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"fixture"}]})) }))
            .route("/v1/chat/completions", post(
                |State(model): State<Arc<Model>>, Json(request): Json<Value>| async move {
                    assert!(request["tools"].as_array().is_none_or(Vec::is_empty), "{request}");
                    assert!(request["messages"].as_array().unwrap().iter().any(|message| {
                        message["content"].as_str().is_some_and(|text| text.contains("governed prompt"))
                    }));
                    model.started.notify_one();
                    model.release.notified().await;
                    let data = json!({"choices":[{"index":0,"delta":{"content":"late protected answer"},"finish_reason":"stop"}]});
                    ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {data}\n\ndata: [DONE]\n\n"))
                }
            ))
            .with_state(model.clone());
        let provider = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("agent-settings.json"),
            r#"{"memory_provider":"off"}"#,
        )
        .unwrap();
        let mut config = GatewayConfig::new(
            home.path(),
            Config {
                base_url: format!("http://{endpoint}/v1"),
                model: "fixture".into(),
                api_key: "local-fixture".into(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "scoped-fixture".into(),
        };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner-fixture",
                ),
            )
            .unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let scope = general_scope(catalog.profile());
        let member = MemberId::new();
        let role = RoleId::new();
        let assignment = Assignment {
            member,
            role,
            scope,
        };
        let granted = catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::AddMember {
                            member,
                            source: MembershipSource::Teams,
                            identity: identity.policy_binding(),
                        },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Participate".into(),
                                tier: 0,
                                permissions: [Permission::Access].into(),
                                scopes: [scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(assignment),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let created = shared
            .dispatch("session.create", &json!({"title":"Governed chat"}), &peer)
            .await
            .unwrap();
        let id = created["session_id"].as_str().unwrap();
        let live = shared.session(id).await.unwrap();
        let submitted = shared
            .dispatch(
                "prompt.submit",
                &json!({"session_id":id,"text":"governed prompt"}),
                &peer,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), model.started.notified())
            .await
            .unwrap();

        {
            // Keep final publication from obtaining the outbox until withdrawal has committed.
            let _outbox = lock(&live.view);
            model.release.notify_one();
            catalog
                .apply(
                    &owner,
                    &PolicyMutation {
                        request_id: RequestId::new(),
                        expected_revision: granted.revision,
                        changes: vec![PolicyChange::RevokeAssignment(assignment)],
                    },
                )
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame: Value = serde_json::from_str(&peer.events.next().await).unwrap();
                let event = frame["params"]["type"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                assert_ne!(
                    event, "message.delta",
                    "Restricted output is disclosed after the terminal fence"
                );
                if event == "message.complete" {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            shared
                .dispatch("session.history", &json!({"session_id":id}), &peer)
                .await
                .is_err()
        );
        let saved = read_record(&live.dir).unwrap();
        assert!(saved.history.turns.is_empty());
        let receipt = saved
            .authority
            .unwrap()
            .receipts
            .into_iter()
            .find(|receipt| submitted["admission_id"] == receipt.id)
            .unwrap();
        assert_eq!(receipt.outcome.as_deref(), Some("interrupted"));
        assert!(
            !receipt
                .result
                .unwrap()
                .to_string()
                .contains("late protected answer")
        );
        drop(live);
        drop(shared);
        gateway.shutdown().await.unwrap();
        provider.abort();
    }

    #[tokio::test]
    async fn a_member_moves_a_chat_only_into_a_project_scope_they_may_publish_to() {
        use reliquary_governance::MembershipSource;

        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
        let (site, docs) = (home.path().join("site"), home.path().join("docs"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&docs).unwrap();
        let mut config = GatewayConfig::new(home.path(), Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() });
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let library = shared.library.clone();
        let site_project = library.create_project(&site, Some("Site"), false).unwrap();
        let docs_project = library.create_project(&docs, Some("Docs"), false).unwrap();
        let identity = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "move-fixture".into() };
        let catalog = shared.auth.teams.initialize(&identity.issuer, reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let profile = catalog.profile();
        let site_scope = resource_scope(profile, ScopeKind::Project, &site_project.id);
        let docs_scope = resource_scope(profile, ScopeKind::Project, &docs_project.id);
        let member = MemberId::new();
        let role = RoleId::new();
        let granted = catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::SetScope { scope: site_scope, definition: ScopeDefinition { name: "Site".into(), kind: ScopeKind::Project, rels: Default::default() } },
                        PolicyChange::SetScope { scope: docs_scope, definition: ScopeDefinition { name: "Docs".into(), kind: ScopeKind::Project, rels: Default::default() } },
                        PolicyChange::AddMember { member, source: MembershipSource::Teams, identity: identity.policy_binding() },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Participate".into(),
                                tier: 0,
                                permissions: [
                                    Permission::Access,
                                    Permission::Host(HostAction::new("mercury.rename_session").unwrap()),
                                    Permission::Host(HostAction::new("mercury.archive_session").unwrap()),
                                    Permission::Host(HostAction::new("mercury.view_project").unwrap()),
                                ].into(),
                                scopes: [site_scope, docs_scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment { member, role, scope: site_scope }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let lookup = shared.dispatch("projects.for_cwd", &json!({"cwd":site}), &peer).await.unwrap();
        assert_eq!(lookup["project"]["id"], site_project.id);
        let other = json!({"cwd":docs});
        assert_eq!(shared.dispatch("projects.for_cwd", &other, &peer).await.unwrap_err().code, 4403);
        // Repeat at the result boundary, as if the folder changed owners after authorization.
        assert_eq!(shared.profile_method("projects.for_cwd", &other, &peer).await.unwrap_err().code, 4403);

        let created = shared.dispatch("session.create", &json!({"title":"Site chat","project_id":site_project.id}), &peer).await.unwrap();
        let id = created["session_id"].as_str().unwrap().to_owned();
        shared.dispatch("session.close", &json!({"session_id":id}), &peer).await.unwrap();
        let saved = fs::read(library.session_dir(&id).unwrap().join("gateway.json")).unwrap();

        // The member works in Site; the destination scope is Docs, which they hold nothing in.
        let denied = shared.dispatch("catalog.session.move", &json!({"session_id":id,"project_id":docs_project.id}), &peer).await.unwrap_err();
        assert_eq!(denied.code, 4403);
        assert_eq!(library.session(&id).unwrap().project_id.as_deref(), Some(site_project.id.as_str()), "a refused move changes nothing");
        assert_eq!(
            library.workspace_for_session(&id).unwrap(),
            Some(fs::canonicalize(&site).unwrap()),
            "the refused move leaves the workspace where it was"
        );
        assert_eq!(
            fs::read(library.session_dir(&id).unwrap().join("gateway.json")).unwrap(),
            saved,
            "the refused move leaves the chat's own settings untouched"
        );

        // A branch can leave its parent's project. Hiding the parent still
        // needs permission to affect that descendant in the other scope.
        let lineage = library.create_session(Some(&site_project.id), Some("Lineage")).unwrap();
        let mut history = mercury_engine::History::default();
        history.turns.push(mercury_engine::Turn {
            message_times: vec![], context: String::new(), attachments: vec![],
            prompt: "Fixture prompt".into(), model: "fixture".into(), entries: vec![],
            status: mercury_engine::Status::Complete,
        });
        mercury_engine::restore_conversation(&lineage.directory, serde_json::to_value(&history).unwrap()).unwrap();
        let branch = library.branch_session_keyed(&lineage.id, None, None, None).unwrap();
        library.move_session(&branch.id, Some(&docs_project.id)).unwrap();
        let hide = json!({"session_id":lineage.id,"hidden":true});
        let refused = shared.dispatch("session.set_hidden", &hide, &peer).await.unwrap_err();
        assert_eq!(refused.code, 4403);
        assert!(!library.session(&lineage.id).unwrap().hidden);
        assert!(!library.session(&branch.id).unwrap().hidden);

        // Granting the destination scope allows the move, and the workspace follows it.
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: granted.revision,
                    changes: vec![PolicyChange::AssignRole(Assignment { member, role, scope: docs_scope })],
                },
            )
            .unwrap();
        shared.dispatch("session.set_hidden", &hide, &peer).await.unwrap();
        assert!(library.session(&lineage.id).unwrap().hidden);
        assert!(library.session(&branch.id).unwrap().hidden);
        let moved = shared.dispatch("catalog.session.move", &json!({"session_id":id,"project_id":docs_project.id}), &peer).await.unwrap();
        assert_eq!(moved["session"]["project_id"], json!(docs_project.id));
        assert_eq!(
            Settings::read(&library.session_dir(&id).unwrap()).unwrap().cwd.as_deref(),
            Some(fs::canonicalize(&docs).unwrap().as_path())
        );
        drop(shared);
        gateway.shutdown().await.unwrap();
    }
}
