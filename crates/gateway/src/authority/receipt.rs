use super::*;
pub(crate) use super::prompt_hooks::RouteMetadata;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub(crate) id: String,
    pub(crate) input_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) loop_occurrence: Option<LoopOccurrence>,
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) original_text_digest: Option<[u8; 32]>,
    pub(crate) attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rewound_attachments_digest: Option<[u8; 32]>,
    pub(crate) model: String,
    pub(crate) options: GenerationOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) admitted_endpoint: Option<provider_catalog::ModelEndpoint>,
    pub(super) sequence: u64,
    pub(crate) generation: u64,
    #[serde(default = "initial_route_generation", skip_serializing_if = "is_initial_route_generation")]
    pub(crate) route_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) peer_admission: Option<PeerAdmission>,
    /// A connection may lend the executing turn tools, never a restart or a retry.
    #[serde(skip)]
    pub(crate) client_turn: Option<ClientTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) owner_epoch: Option<u64>,
    /// An interrupting send's own admission: it takes the next execution slot ahead of
    /// older queued work. Parking releases that claim, because the queue it claimed against
    /// was suspended; the admission is still a replacement and still runs alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) priority: bool,
    /// The admission replaced a running turn, so it never joins another prompt's batch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) replacement: bool,
    pub(crate) status: String,
    pub(crate) outcome: Option<String>,
    pub(crate) result: Option<Value>,
    pub(crate) turn_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) legacy_turn_hint: Option<usize>,
    pub(crate) admitted_ns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) committed_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) python_selection: Option<python_memory::PythonSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) python_delivery: Option<python_memory::PythonDelivery>,
    #[serde(default)]
    pub(crate) unattended: bool,
    /// Distinguish new internal jobs from older RPCs that also ran as `delegated`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) internal_background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model_route_pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) channel: Option<ChannelExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) capture: Option<PendingMemoryCapture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_retention: Option<mercury_engine::memory_capture::MemoryRetentionBinding>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) ordinary_chat: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) mixture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) group: Option<GroupMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) member_turn: Option<teams::MemberTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified_login: Option<auth::mercury::VerifiedLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) governed_memory: Option<governed_memory::ProtectedRoute>,
    /// Who asked for this turn and where it runs. Recorded at admission so every
    /// later effect the owner performs for it, including after restart, can prove
    /// which profile, session, workspace, actor and generation it speaks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) actor: Option<EffectActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<String>,
    /// The member this background submission speaks for, recorded from the credential
    /// that submitted it. The claim rechecks it; a submission ID never proves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) submitter: Option<Submitter>,
    /// Only the session's own workspace travels with a restored profile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) session_workspace: bool,
    /// Redirect provenance when a `pre_prompt_submit` plugin hook chose another session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) routing: Option<RouteMetadata>,
}
