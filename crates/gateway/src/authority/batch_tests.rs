#[cfg(test)]
mod tests {
    use crate::authority::*;
    use crate::{EffectActor, MAX_PROMPT_BYTES};
    use crate::authority::batch::Budget;
    use crate::peer_routes::initial_route_generation;
    use crate::session_loop::LoopOccurrence;
    use crate::GenerationOptions;
    use serde_json::json;

    #[test]
    fn only_an_enabled_local_owner_chat_can_select_a_mixture() {
        let chat = |local_native| AdmissionOrigin::Chat {
            login: None, expected_route_generation: None, actor: EffectActor::operator(None),
            local_native, client_turn: None,
        };
        let prompt = "/moa --preset review question";
        let local = chat(true);
        assert!(local.mixture(prompt, true, false, false, false).unwrap());
        assert!(local.mixture(prompt, false, false, false, false).is_err());
        assert!(local.mixture(prompt, true, true, false, false).is_err());
        assert!(local.mixture(prompt, true, false, true, false).is_err());
        assert!(local.mixture(prompt, true, false, false, true).is_err());
        assert!(!local.mixture("/moat question", false, false, false, false).unwrap());
        assert!(!chat(false).mixture(prompt, true, false, false, false).unwrap());
        assert!(!AdmissionOrigin::Channel.mixture(prompt, true, false, false, false).unwrap());
    }

    fn receipt(id: &str, text: &str) -> Receipt {
        Receipt {
            id: id.into(),
            input_id: Some(format!("input-{id}")),
            loop_occurrence: None,
            text: text.into(),
            original_text_digest: None,
            attachments: Vec::new(),
            rewound_attachments_digest: None,
            model: "fixture-model".into(),
            options: GenerationOptions::default(),
            admitted_endpoint: None,
            sequence: 1,
            generation: 0,
            route_generation: initial_route_generation(),
            peer_admission: None,
            client_turn: None,
            owner_epoch: None,
            priority: false,
            replacement: false,
            status: "queued".into(),
            outcome: None,
            result: None,
            turn_index: None,
            legacy_turn_hint: None,
            admitted_ns: 1,
            committed_ns: None,
            python_selection: None,
            python_delivery: None,
            unattended: false,
            model_route_pinned: None,
            channel: None,
            mixture: false,
            ordinary_chat: false,
            member_turn: None,
            verified_login: None,
            governed_memory: None,
            capture: None,
            memory_retention: None,
            group: None,
            actor: Some(EffectActor::operator(None)),
            workspace: None,
            session_workspace: false,
            internal_background: false,
            submitter: None,
            routing: None,
        }
    }

    fn submitter(member: &str) -> Submitter {
        Submitter {
            member: member.into(),
            identity: auth::mercury::VerifiedIdentity {
                issuer: "https://accounts.google.com".into(),
                subject: format!("{member}-fixture"),
            },
        }
    }

    fn protected_route() -> governed_memory::ProtectedRoute {
        let profile = reliquary_governance::ProfileId::new();
        governed_memory::ProtectedRoute {
            profile,
            scope: teams::general_scope(profile),
            owner: reliquary_governance::RelOwnerId::from_bytes([7; 16]),
            source_identity: None,
        }
    }

    fn binding(base_url: &str, api_key: &str) -> provider_catalog::ModelEndpoint {
        let config = Config {
            base_url: base_url.into(),
            model: "fixture-model".into(),
            api_key: api_key.into(),
            ..Default::default()
        };
        provider_catalog::ModelEndpoint::new(None, &config).unwrap()
    }

    /// A delegated result as `prompt.background` admits one: produced work a
    /// coordinator submitted, so the unattended delivery policy stays false.
    fn producer(id: &str, text: &str) -> Receipt {
        let mut row = receipt(id, text);
        row.actor = Some(EffectActor::producer("delegated"));
        row
    }

    fn queue(rows: Vec<Receipt>) -> Authority {
        let mut authority = Authority::default();
        authority.receipts = rows.into();
        authority
    }

    fn claim(authority: &mut Authority) -> Claim {
        authority
            .claim(0, 7, false, &Settings::default(), true, || true, &|_| true).unwrap()
            .expect("head claimed")
    }

    fn ids(claim: &Claim) -> Vec<&str> {
        claim.members.iter().map(|member| member.id.as_str()).collect()
    }

    #[test]
    fn a_compatible_prefix_claims_together_at_one_generation() {
        let mut authority = queue(vec![
            receipt("a", "first"),
            receipt("b", "second"),
            receipt("c", "third"),
        ]);
        authority.receipts[1].admitted_ns = 0;
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b", "c"]);
        assert_eq!(claim.head.id, "a");
        assert_eq!(claim.head.text, "first\n\nsecond\n\nthird");
        assert_eq!(authority.generation, 1);
        assert_eq!(authority.receipts[2].generation, 1);
        assert_eq!(authority.receipts[2].owner_epoch, Some(7));
        assert_eq!(authority.receipts[2].turn_index, Some(0));
        assert_eq!(authority.receipts[1].text, "second", "each receipt keeps its own input");
        assert!(authority.receipts[1].admitted_ns > 0, "a claim stamps an unstamped receipt");
        assert_eq!(authority.receipts[2].admitted_ns, 1, "an already stamped receipt keeps its time");
    }

    #[test]
    fn a_connector_claim_takes_one_receipt() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        let claim = authority.claim(0, 7, false, &Settings::default(), false, || true, &|_| true).unwrap().expect("head claimed");
        assert_eq!(ids(&claim), ["a"]);
        assert_eq!(authority.receipts[1].status, "queued");
    }

    #[test]
    fn an_editor_tool_grant_never_crosses_a_batch_boundary() {
        let mut editor = receipt("editor", "use my tools");
        editor.client_turn = Some(Default::default());
        let plain = receipt("plain", "ordinary prompt");
        let mut first = queue(vec![editor.clone(), plain.clone()]);
        let mut last = queue(vec![plain, editor]);
        assert_eq!(ids(&claim(&mut first)), ["editor"]);
        assert_eq!(ids(&claim(&mut last)), ["plain"]);
    }

    #[test]
    fn every_independent_shape_is_a_fifo_boundary() {
        let boundaries: Vec<(&str, fn(&mut Receipt))> = vec![
            ("mixture", |row| row.mixture = true),
            ("parked", |row| row.status = "parked".into()),
            ("other route", |row| row.route_generation = 2),
            ("no actor", |row| row.actor = None),
            ("other model", |row| row.model = "another-model".into()),
            ("other options", |row| row.options.provider_group = Some("other".into())),
            ("loop wake", |row| row.loop_occurrence = Some(LoopOccurrence { loop_id: "loop".into(), ordinal: 1 })),
            ("channel input", |row| row.channel = Some(ChannelExecution::default())),
            ("group member", |row| row.group = Some(serde_json::from_value(json!({
                "round":"round", "name":"name", "display":"display", "title":"title", "first":true
            })).unwrap())),
        ];
        for (label, change) in boundaries {
            let mut follower = receipt("b", "second");
            change(&mut follower);
            let mut authority = queue(vec![receipt("a", "first"), follower]);
            let claim = claim(&mut authority);
            assert_eq!(ids(&claim), ["a"], "{label} must end the snapshot");
        }
    }

    #[test]
    fn every_key_field_separates_prompts() {
        let changes: Vec<(&str, fn(&mut Receipt))> = vec![
            ("actor", |row| row.actor = Some(EffectActor::operator(Some("acct".into())))),
            ("workspace", |row| row.workspace = Some("/srv/other".into())),
            ("model", |row| row.model = "another-model".into()),
            ("options", |row| row.options.temperature = Some(0.5)),
            ("ordinary chat", |row| row.ordinary_chat = true),
            ("pinned route", |row| row.model_route_pinned = Some(true)),
        ];
        for (label, change) in changes {
            let mut follower = receipt("b", "second");
            change(&mut follower);
            let mut authority = queue(vec![receipt("a", "first"), follower]);
            assert_eq!(ids(&claim(&mut authority)), ["a"], "a different {label} is another execution");
        }
    }

    #[test]
    fn a_scheduled_head_is_never_batched() {
        let mut head = receipt("a", "");
        head.loop_occurrence = Some(LoopOccurrence { loop_id: "loop".into(), ordinal: 1 });
        let mut authority = queue(vec![head, receipt("b", "second")]);
        assert!(authority.claim(0, 7, false, &Settings::default(), true, || false, &|_| true).unwrap().is_none(), "a due loop still waits");
        let claim = authority.claim(0, 7, false, &Settings::default(), true, || true, &|_| true).unwrap().expect("loop claimed");
        assert_eq!(ids(&claim), ["a"]);
    }

    #[test]
    fn inbound_completions_keep_distinct_prompts_and_replies() {
        let inbound = |id: &str, key: &str| {
            let mut row = producer(id, id);
            row.input_id = Some(key.into());
            row.unattended = true;
            row.internal_background = true;
            row.model_route_pinned = Some(false);
            row
        };
        for prefix in ["inbound", "inbound-response", "inbound-background"] {
            let first = inbound("first", &format!("{prefix}:idem:one"));
            let second = inbound("second", &format!("{prefix}:two"));
            let mut authority = queue(vec![first, second]);
            assert_eq!(ids(&claim(&mut authority)), ["first"]);
            assert_eq!(authority.receipts[1].status, "queued");
        }
    }

    #[test]
    fn scheduled_results_keep_their_own_execution() {
        let mut pinned = producer("b", "job");
        pinned.model_route_pinned = Some(true);
        let mut authority = queue(vec![producer("a", "first"), pinned]);
        assert_eq!(ids(&claim(&mut authority)), ["a"], "a pinned provider is never replayed");
        let mut cron = producer("b", "job");
        cron.input_id = Some("cron:daily".into());
        let mut authority = queue(vec![producer("a", "first"), cron]);
        assert_eq!(ids(&claim(&mut authority)), ["a"], "a scheduled run keeps its own turn");
        let mut webhook = producer("b", "job");
        webhook.input_id = Some("webhook:deploys:delivery-1".into());
        let mut authority = queue(vec![producer("a", "first"), webhook]);
        assert_eq!(ids(&claim(&mut authority)), ["a"], "a webhook delivery keeps its own receipt");
        let mut background = producer("b", "job");
        background.model_route_pinned = Some(false);
        let mut authority = queue(vec![producer("a", "first"), background]);
        assert_eq!(ids(&claim(&mut authority)), ["a", "b"], "an unpinned background result joins");
    }

    #[test]
    fn an_empty_prompt_takes_no_separator() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", ""), receipt("c", "third")]);
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b", "c"]);
        assert_eq!(claim.head.text, "first

third");
    }

    #[test]
    fn a_plain_result_batch_joins_without_labels() {
        let mut authority = queue(vec![producer("a", "note one"), producer("b", "note two")]);
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b"]);
        assert_eq!(claim.head.text, "note one\n\nnote two");
    }

    #[test]
    fn a_mixed_batch_labels_results_as_internal() {
        let mut authority = queue(vec![
            receipt("a", "first"),
            producer("b", "background done"),
            receipt("c", "second"),
        ]);
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b", "c"]);
        assert_eq!(
            claim.head.text,
            "[User message]\nfirst\n\n\
             [Internal notification, not user input]\nbackground done\n\n\
             [User message]\nsecond"
        );
    }

    #[test]
    fn a_non_native_route_does_not_mix_results_with_prompts() {
        let mut authority = queue(vec![receipt("a", "first"), producer("b", "background done")]);
        authority.route.hosted_room = Some(HostedRoomLease { expires_at_ms: i64::MAX });
        let claim = authority.claim(0, 7, true, &Settings::default(), true, || true, &|_| true).unwrap().expect("head claimed");
        assert_eq!(ids(&claim), ["a"], "a hosted route delivers its own reply envelope");
        let mut authority = queue(vec![producer("a", "note"), receipt("b", "second")]);
        authority.route.hosted_room = Some(HostedRoomLease { expires_at_ms: i64::MAX });
        let claim = authority.claim(0, 7, true, &Settings::default(), true, || true, &|_| true).unwrap().expect("head claimed");
        assert_eq!(ids(&claim), ["a"], "a prompt joins a result only on the native route");
    }

    #[test]
    fn a_batch_keeps_every_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let capture = |name: &str, url: &str| {
            mercury_engine::Attachment::capture_data_url(dir.path(), name.into(), url).unwrap()
        };
        let mut first = receipt("a", "first");
        first.attachments = vec![capture("one.txt", "data:text/plain;base64,aGVsbG8=")];
        let mut second = receipt("b", "second");
        second.attachments = vec![capture("two.txt", "data:text/plain;base64,d29ybGQ=")];
        let mut authority = queue(vec![first, second]);
        let claim = claim(&mut authority);
        let names: Vec<_> = claim.head.attachments.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["one.txt", "two.txt"]);
    }

    #[test]
    fn the_snapshot_stops_before_the_prompt_limit() {
        let half = "x".repeat(MAX_PROMPT_BYTES / 2 - 10);
        let mut authority = queue(vec![receipt("a", &half), receipt("b", &half), receipt("c", &half)]);
        assert_eq!(ids(&claim(&mut authority)), ["a", "b"]);
    }

    #[test]
    fn a_terminal_row_is_not_a_live_member() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.receipts[1].status = "terminal".into();
        assert_eq!(authority.execution_members("a"), [0]);
    }

    #[test]
    fn a_generationless_row_is_its_own_member() {
        let authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        assert_eq!(authority.execution_members("b"), [1]);
    }

    #[test]
    fn settling_one_member_settles_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        let members = authority.execution_members("b");
        authority.settle_members(&members, "complete", &json!({"text":"answer"}), Some(5));
        assert!(authority.receipts.iter().all(|row| row.status == "terminal"
            && row.outcome.as_deref() == Some("complete")
            && row.result == Some(json!({"text":"answer"}))
            && row.committed_ns == Some(5)));
    }

    #[test]
    fn fencing_one_member_fences_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.fence_execution_unknown("b", &json!({"status":"unknown"}));
        assert!(authority.receipts.iter().all(|row| row.status == "unknown"
            && row.turn_index.is_none()
            && row.result == Some(json!({"status":"unknown"}))));
    }

    #[test]
    fn resolving_one_unknown_member_resolves_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.fence_execution_unknown("a", &json!({"status":"unknown"}));
        let resolved = authority.resolve_unknown_execution("b").expect("follower resolves its execution");
        assert_eq!(resolved.id, "b");
        assert_eq!(resolved.outcome.as_deref(), Some("interrupted"));
        assert!(authority.receipts.iter().all(|row| row.status == "terminal"
            && row.outcome.as_deref() == Some("interrupted")
            && row.result.as_ref().is_some_and(|result| result["unknown_execution"] == true)));
    }

    #[test]
    fn a_steered_row_is_not_part_of_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        let mut steered = receipt("c", "third");
        steered.generation = 1;
        steered.owner_epoch = Some(7);
        steered.mark_steered(1, 7);
        authority.receipts.push_back(steered);
        assert_eq!(authority.execution_members("a"), [0, 1]);
    }

    #[test]
    fn an_unknown_member_outside_an_execution_keeps_the_original_refusal() {
        let mut authority = queue(vec![receipt("a", "first")]);
        authority.receipts[0].status = "unknown".into();
        assert!(authority.resolve_unknown_execution("a").is_some());
        let mut settled = queue(vec![receipt("a", "first")]);
        settled.receipts[0].status = "terminal".into();
        assert!(settled.resolve_unknown_execution("a").is_none());
        let mut partial = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut partial);
        partial.receipts[0].status = "unknown".into();
        assert!(partial.resolve_unknown_execution("b").is_none(), "a started member is not resolvable");
    }

    #[test]
    fn unknown_replacement_blocks_waiting_admissions() {
        let mut a = queue(vec![receipt("b", "older"), receipt("c", "replace")]);
        a.receipts[1].priority = true;
        assert_eq!(ids(&claim(&mut a)), ["c"]);
        a.fence_execution_unknown("c", &json!({"status":"unknown"}));
        assert!(a.claim(1, 8, false, &Settings::default(), true, || true, &|_| true).unwrap().is_none());
        a.resolve_unknown_execution("c").unwrap();
        assert_eq!(ids(&claim(&mut a)), ["b"]);
    }

    #[test]
    fn a_reopened_session_keeps_an_unknown_replacement_ahead_of_the_queue() {
        let mut authority = queue(vec![receipt("b", "older"), receipt("c", "replace")]);
        authority.receipts[1].priority = true;
        assert_eq!(ids(&claim(&mut authority)), ["c"]);
        authority.fence_execution_unknown("c", &json!({"status":"unknown"}));

        // The statuses are what a restart reads back, so the reopened authority has to refuse the
        // queue for the same reason the running one does.
        let stored = serde_json::to_value(&authority).expect("the authority is persisted");
        let mut reopened: Authority = serde_json::from_value(stored).expect("recovery reads it back");
        assert!(reopened.claim(1, 8, false, &Settings::default(), true, || true, &|_| true).unwrap().is_none(),
            "a reopened session still waits behind the unresolved replacement");

        // Resolving it is what releases the waiting admission, and it releases it once.
        reopened.resolve_unknown_execution("c").expect("the replacement resolves");
        assert_eq!(ids(&claim(&mut reopened)), ["b"]);
        assert!(reopened.claim(1, 8, false, &Settings::default(), true, || true, &|_| true).unwrap().is_none(),
            "the released admission is claimed once");
        assert!(reopened.receipts.iter().all(|row| row.id != "c" || row.status == "terminal"),
            "the resolved replacement stays settled");
    }

    #[test]
    fn a_follower_must_share_the_head_execution_scope() {
        let changes: Vec<(&str, fn(&mut Receipt))> = vec![
            ("model", |row| row.model = "another-model".into()),
            ("workspace", |row| row.workspace = Some("/srv/other".into())),
            ("route generation", |row| row.route_generation = 2),
            ("options", |row| row.options.temperature = Some(0.5)),
            ("provider binding", |row| row.admitted_endpoint = Some(binding("http://127.0.0.1:1/v1", "other"))),
            ("memory policy", |row| row.governed_memory = Some(protected_route())),
            ("unattended policy", |row| row.unattended = true),
        ];
        for (label, change) in changes {
            // A produced result never joins a turn whose scope differs, and neither
            // does a prompt behind a produced head.
            let mut follower = producer("b", "background done");
            change(&mut follower);
            let mut authority = queue(vec![receipt("a", "first"), follower]);
            assert_eq!(ids(&claim(&mut authority)), ["a"], "a result with another {label} is another execution");
            let mut follower = receipt("b", "second");
            change(&mut follower);
            let mut authority = queue(vec![producer("a", "background done"), follower]);
            assert_eq!(ids(&claim(&mut authority)), ["a"], "a prompt with another {label} is another execution");
        }
        // A pinned produced route is never replayed inside someone else's turn.
        let mut pinned = producer("b", "background done");
        pinned.model_route_pinned = Some(true);
        assert_eq!(
            ids(&claim(&mut queue(vec![receipt("a", "first"), pinned]))),
            ["a"],
            "a pinned provider binding is its own execution"
        );
        let mut first = receipt("a", "first");
        first.admitted_endpoint = Some(binding("http://127.0.0.1:1/v1", "fixture"));
        let mut second = producer("b", "background done");
        second.admitted_endpoint = first.admitted_endpoint.clone();
        assert_eq!(ids(&claim(&mut queue(vec![first, second]))), ["a", "b"], "one binding still joins");
    }

    #[test]
    fn a_background_rpc_keeps_its_label_and_the_callers_identity() {
        let mut note = receipt("note", "done");
        note.model_route_pinned = Some(false);
        let prompt = receipt("user", "next");
        let mixed = claim(&mut queue(vec![prompt.clone(), note.clone()]));
        assert_eq!(mixed.head.text, "[User message]\nnext\n\n[Internal notification, not user input]\ndone");
        note.actor = Some(EffectActor::Scoped { actor: "other".into() });
        assert_eq!(ids(&claim(&mut queue(vec![prompt.clone(), note.clone()]))), ["user"]);
        assert_eq!(ids(&claim(&mut queue(vec![note, prompt]))), ["note"]);
    }

    #[test]
    fn a_delegated_member_result_keeps_its_own_turn() {
        let mut delegated = producer("a", "member report");
        delegated.submitter = Some(submitter("member-a"));
        assert_eq!(
            ids(&claim(&mut queue(vec![receipt("h", "operator prompt"), delegated.clone()]))),
            ["h"],
            "a member's result does not join the operator's prompt"
        );
        assert_eq!(
            ids(&claim(&mut queue(vec![delegated, receipt("h", "operator prompt")]))),
            ["a"],
            "an operator prompt does not join a member's result"
        );
        // The operator's own coordinated result still runs in its prompt's turn.
        let claim = claim(&mut queue(vec![receipt("h", "operator prompt"), producer("b", "coordinated")]));
        assert_eq!(ids(&claim), ["h", "b"]);
        assert_eq!(
            claim.head.text,
            "[User message]\noperator prompt\n\n[Internal notification, not user input]\ncoordinated"
        );
    }

    #[test]
    fn independent_submitters_never_share_a_turn() {
        let mut first = producer("a", "first");
        first.submitter = Some(submitter("member-a"));
        let mut other = producer("b", "second");
        other.submitter = Some(submitter("member-b"));
        assert_eq!(ids(&claim(&mut queue(vec![first.clone(), other]))), ["a"], "another member is another sender");
        let mut same = producer("b", "second");
        same.submitter = first.submitter.clone();
        assert_eq!(
            ids(&claim(&mut queue(vec![first.clone(), same]))),
            ["a", "b"],
            "one member keeps one execution"
        );
        let mut coordinated = producer("b", "second");
        coordinated.submitter = None;
        assert_eq!(
            ids(&claim(&mut queue(vec![first, coordinated]))),
            ["a"],
            "a coordinated receipt is not the member's own sender"
        );
    }

    #[test]
    fn a_submitter_that_lost_access_is_settled_instead_of_run() {
        let mut row = producer("a", "text");
        row.submitter = Some(submitter("member-a"));
        let mut authority = queue(vec![row]);
        let admits = |receipt: &Receipt| receipt.submitter.as_ref().is_some_and(|who| who.member == "member-a");
        assert!(!authority.refuse_unadmitted_submitters(&admits), "an admitted submitter keeps its place");
        assert_eq!(authority.receipts[0].status, "queued");
        assert!(authority.refuse_unadmitted_submitters(&|_| false), "a revoked submitter is settled");
        assert_eq!(authority.receipts[0].status, "terminal");
        assert_eq!(authority.receipts[0].outcome.as_deref(), Some("denied"));
        assert_eq!(authority.receipts[0].result, Some(json!({"status":"denied","reason":"submitter_changed"})));
        let mut plain = queue(vec![producer("a", "text"), receipt("b", "second")]);
        assert!(!plain.refuse_unadmitted_submitters(&|_| false), "a receipt without a submitter keeps its claim");
        assert!(plain.receipts.iter().all(|row| row.status == "queued"));
    }

    #[test]
    fn the_claim_rechecks_the_head_submitter() {
        let mut row = producer("a", "text");
        row.submitter = Some(submitter("member-a"));
        let mut authority = queue(vec![row]);
        assert!(
            authority.claim(0, 7, false, &Settings::default(), true, || true, &|_| false).unwrap().is_none(),
            "the running claim rechecks the head's submitter"
        );
        assert_eq!(authority.receipts[0].status, "queued", "a refused claim starts nothing");
        assert!(
            authority.claim(0, 7, false, &Settings::default(), true, || true, &|receipt| receipt.submitter.is_none()).unwrap().is_none(),
            "another sender's admission is not this one's permission"
        );
        assert!(
            authority.claim(0, 7, false, &Settings::default(), true, || true, &|receipt| receipt.submitter.is_some()).unwrap().is_some(),
            "an admitted submitter still claims"
        );
    }

    #[test]
    fn a_result_is_labelled_by_provenance_not_the_unattended_flag() {
        let mut authority = queue(vec![receipt("a", "first"), producer("b", "background done")]);
        let mixed = claim(&mut authority);
        assert_eq!(ids(&mixed), ["a", "b"]);
        assert!(authority.receipts.iter().all(|row| !row.unattended), "the fixture matches prompt.background");
        assert_eq!(
            mixed.head.text,
            "[User message]\nfirst\n\n[Internal notification, not user input]\nbackground done",
            "the provider reads which part is user input"
        );
        // A turn that only holds produced work takes no labels.
        let mut note = producer("a", "note");
        note.unattended = true;
        let mut second = producer("b", "second");
        second.unattended = true;
        let produced = claim(&mut queue(vec![note, second]));
        assert_eq!(ids(&produced), ["a", "b"]);
        assert_eq!(produced.head.text, "note\n\nsecond", "produced work alone needs no label");
        // An unattended result is its own execution, so it never inherits user text.
        let mut unattended = producer("b", "second");
        unattended.unattended = true;
        let alone = claim(&mut queue(vec![receipt("a", "first"), unattended]));
        assert_eq!(ids(&alone), ["a"], "the unattended policy is a boundary");
    }

    #[test]
    fn the_label_bytes_count_against_the_prompt_limit() {
        let half = "x".repeat(MAX_PROMPT_BYTES / 2 - 10);
        let mut mixed = queue(vec![receipt("a", &half), producer("b", &half)]);
        assert_eq!(
            ids(&claim(&mut mixed)),
            ["a"],
            "a mixed turn that only fits without its labels leaves the overflowing item queued"
        );
        let mut plain = queue(vec![receipt("a", &half), receipt("b", &half)]);
        assert_eq!(ids(&claim(&mut plain)), ["a", "b"], "an unlabelled turn still fits");
        assert_eq!(Budget::of(&plain.receipts[0]).len(), half.len(), "one row carries no separator or label");
        let mut budget = Budget::of(&plain.receipts[0]);
        budget.add(&plain.receipts[1]);
        assert_eq!(budget.len(), 2 * half.len() + 2, "the projection is the text plus its separators");
        assert_eq!(Budget::of(&producer("a", "")).len(), 0, "an empty row adds nothing");
        let mut projected = Budget::of(&receipt("a", "first"));
        projected.add(&producer("b", "second"));
        assert_eq!(
            projected.len(),
            Authority::execution_text(&[receipt("a", "first"), producer("b", "second")]).len(),
            "the size bound is the exact rendered length"
        );
        assert!(projected.len() < MAX_PROMPT_BYTES, "the fixture stays inside the limit");
    }

    #[test]
    fn bookkeeping_moves_every_named_member() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.receipts[0].committed_ns = Some(9);
        let members: Vec<usize> = (0..2).collect();
        authority.park_members(&members);
        assert!(authority.receipts.iter().all(|row| row.status == "parked" && row.turn_index.is_none()));
        authority.mark_members_unknown(&members);
        assert!(authority.receipts.iter().all(|row| row.status == "unknown"));
        authority.interrupt_members(&members, &json!({"status":"interrupted"}));
        assert!(authority.receipts.iter().all(|row| row.outcome.as_deref() == Some("interrupted")
            && row.committed_ns.is_none()
            && row.result == Some(json!({"status":"interrupted"}))));
    }
}
