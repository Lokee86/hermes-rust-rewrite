use super::*;

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn scope(machine: &str, session: &str, action: Action) -> Scope {
    Scope::new(machine, session, action)
}

fn wrote(profile: &Path, lease: &Lease) -> Result<bool, anyhow::Error> {
    let mut ran = false;
    let current = observe(profile, lease, || {
        ran = true;
        Ok(())
    })?;
    assert_eq!(ran, current, "observe must report exactly whether it ran the write");
    Ok(current)
}

#[test]
fn action_names_round_trip_and_refuse_unknown_text() {
    let rows = [
        (Action::Read, "read"),
        (Action::Watch, "watch"),
        (Action::Drive, "drive"),
        (Action::Takeover, "takeover"),
        (Action::VaultUse, "vault-use"),
    ];
    for (action, name) in rows {
        assert_eq!(action.as_str(), name);
        assert_eq!(Action::parse(name), Some(action));
    }
    assert_eq!(Action::parse("vaultuse"), None);
    assert_eq!(Action::parse(""), None);
    assert_eq!(Action::parse("Takeover"), None);
}

#[test]
fn allow_once_admits_exactly_one_action() {
    let home = dir();
    let profile = home.path();
    let read = scope("sandbox", "chat-1", Action::Read);
    assert!(!allowed(profile, &read).unwrap());
    allow_once(profile, &read).unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), 0, "a permit raises no epoch");
    assert!(allowed(profile, &read).unwrap());
    let lease = admit(profile, &read).unwrap();
    assert_eq!(lease.scope(), &read);
    assert_eq!(lease.epoch(), 0);
    assert!(!allowed(profile, &read).unwrap(), "the permit was consumed by the admission");
    let error = admit(profile, &read).unwrap_err().to_string();
    assert!(error.contains("No permission for read on sandbox"), "{error}");
    release(profile, &lease).unwrap();
}

#[test]
fn allow_once_replaces_an_earlier_permit_for_the_same_scope() {
    let home = dir();
    let profile = home.path();
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_once(profile, &drive).unwrap();
    allow_once(profile, &drive).unwrap();
    let shown = view(profile).unwrap();
    assert_eq!(shown["permits"].as_array().unwrap().len(), 1, "{shown}");
    let lease = admit(profile, &drive).unwrap();
    assert!(!allowed(profile, &drive).unwrap(), "one admission consumes the single permit");
    release(profile, &lease).unwrap();
}

#[test]
fn allow_session_holds_for_the_exact_machine_session_and_action_only() {
    let home = dir();
    let profile = home.path();
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(profile, &drive).unwrap();
    allow_session(profile, &drive).unwrap();
    let shown = view(profile).unwrap();
    assert_eq!(shown["grants"].as_array().unwrap().len(), 1, "one scope holds one standing grant: {shown}");
    for lease in [admit(profile, &drive).unwrap(), admit(profile, &drive).unwrap()] {
        assert!(wrote(profile, &lease).unwrap());
        release(profile, &lease).unwrap();
    }
    for other in [
        scope("sandbox", "chat-1", Action::Read),
        scope("sandbox", "chat-1", Action::Watch),
        scope("sandbox", "chat-1", Action::VaultUse),
        scope("sandbox", "chat-2", Action::Drive),
        scope("other", "chat-1", Action::Drive),
    ] {
        assert!(admit(profile, &other).is_err(), "{other:?} must not inherit the grant");
        assert!(!allowed(profile, &other).unwrap());
    }
}

#[test]
fn each_profile_keeps_its_own_permissions() {
    let home = dir();
    let alpha = home.path().join("alpha");
    let beta = home.path().join("beta");
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(&alpha, &drive).unwrap();
    assert!(admit(&alpha, &drive).is_ok());
    assert!(admit(&beta, &drive).is_err(), "a grant in one profile never reaches another");
    assert!(!allowed(&beta, &drive).unwrap());
    let shown = view(&beta).unwrap();
    assert_eq!(shown["grants"].as_array().unwrap().len(), 0);
    assert_eq!(shown["epochs"], serde_json::json!({}));
}

#[test]
fn deny_drops_the_grant_permit_and_active_lease_for_that_scope() {
    let home = dir();
    let profile = home.path();
    let read = scope("sandbox", "chat-1", Action::Read);
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(profile, &read).unwrap();
    allow_once(profile, &scope("sandbox", "chat-2", Action::VaultUse)).unwrap();
    allow_session(profile, &drive).unwrap();
    let lease = admit(profile, &read).unwrap();
    let other = admit(profile, &drive).unwrap();
    let before = epoch(profile, "sandbox").unwrap();
    deny(profile, &read).unwrap();
    let after = view(profile).unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "a denial stales its own lease without moving the epoch");
    assert_eq!(after["grants"].as_array().unwrap().len(), 1, "only the denied scope's grant goes: {after}");
    assert_eq!(after["grants"][0]["action"], "drive");
    assert_eq!(after["leases"].as_u64().unwrap(), 1, "the denied scope's lease is gone: {after}");
    assert_eq!(after["permits"].as_array().unwrap().len(), 1, "the other scope's permit stays: {after}");
    assert!(!wrote(profile, &lease).unwrap());
    assert!(!allowed(profile, &read).unwrap());
    assert!(admit(profile, &read).is_err());
    deny(profile, &read).unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "denying nothing again changes nothing");
    assert!(wrote(profile, &other).unwrap(), "another scope's admission survives a denial of its neighbour");
}

#[test]
fn revoke_clears_the_machine_and_leaves_other_machines_alone() {
    let home = dir();
    let profile = home.path();
    let sandbox = scope("sandbox", "chat-1", Action::Drive);
    let screen = scope("screen", "chat-1", Action::Watch);
    allow_session(profile, &sandbox).unwrap();
    allow_once(profile, &scope("sandbox", "chat-2", Action::VaultUse)).unwrap();
    allow_session(profile, &screen).unwrap();
    let lease = admit(profile, &sandbox).unwrap();
    let watched = admit(profile, &screen).unwrap();
    takeover(profile, "sandbox", "viewer-1").unwrap();
    let before = epoch(profile, "sandbox").unwrap();
    revoke(profile, "sandbox").unwrap();
    assert_eq!(hold(profile, "sandbox").unwrap(), None, "a revocation lifts the takeover too");
    let after = view(profile).unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "a revocation removes admissions without moving the epoch");
    assert_eq!(after["grants"].as_array().unwrap().len(), 1, "{after}");
    assert_eq!(after["grants"][0]["machine"], "screen");
    assert_eq!(after["permits"].as_array().unwrap().len(), 0, "{after}");
    assert_eq!(after["leases"].as_u64().unwrap(), 1, "{after}");
    assert!(admit(profile, &sandbox).is_err());
    assert!(!wrote(profile, &lease).unwrap(), "a revoked admission cannot act");
    assert!(wrote(profile, &watched).unwrap(), "another machine keeps its lease and its epoch");
    let after = epoch(profile, "screen").unwrap();
    revoke(profile, "sandbox").unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "revoking an empty machine changes nothing");
    assert_eq!(epoch(profile, "screen").unwrap(), after);
}

#[test]
fn reconnect_drops_only_that_sessions_decisions() {
    let home = dir();
    let profile = home.path();
    let first = scope("sandbox", "chat-1", Action::Drive);
    let second = scope("sandbox", "chat-2", Action::Drive);
    allow_session(profile, &first).unwrap();
    allow_once(profile, &scope("sandbox", "chat-1", Action::Read)).unwrap();
    allow_session(profile, &second).unwrap();
    let lease = admit(profile, &first).unwrap();
    let other = admit(profile, &second).unwrap();
    reconnect(profile, "chat-1").unwrap();
    assert!(!allowed(profile, &first).unwrap());
    assert!(!allowed(profile, &scope("sandbox", "chat-1", Action::Read)).unwrap());
    assert!(admit(profile, &first).is_err());
    assert!(!wrote(profile, &lease).unwrap(), "an earlier connection's lease is stale");
    assert!(allowed(profile, &second).unwrap());
    assert!(wrote(profile, &other).unwrap(), "another session's admission survives the reconnect");
    let shown = view(profile).unwrap();
    assert_eq!(shown["grants"].as_array().unwrap().len(), 1, "{shown}");
    assert_eq!(shown["permits"].as_array().unwrap().len(), 0, "{shown}");
    assert_eq!(shown["leases"].as_u64().unwrap(), 1, "{shown}");
    let before = epoch(profile, "sandbox").unwrap();
    reconnect(profile, "chat-1").unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "reconnecting a session with nothing to clear changes nothing");
    let fresh = admit(profile, &second).unwrap();
    assert!(wrote(profile, &fresh).unwrap(), "the other session's grant admits again after the reconnect");
}

#[test]
fn takeover_refuses_every_action_until_the_holder_hands_back() {
    let home = dir();
    let profile = home.path();
    let read = scope("sandbox", "chat-1", Action::Read);
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(profile, &read).unwrap();
    allow_session(profile, &drive).unwrap();
    let before = epoch(profile, "sandbox").unwrap();
    let held = takeover(profile, "sandbox", "viewer-1").unwrap();
    assert_eq!(held, before + 1);
    assert_eq!(epoch(profile, "sandbox").unwrap(), held);
    assert_eq!(hold(profile, "sandbox").unwrap(), Some(Hold { viewer: "viewer-1".into(), epoch: held }));
    assert_eq!(hold(profile, "screen").unwrap(), None);
    for taken in [&read, &drive] {
        let error = admit(profile, taken).unwrap_err().to_string();
        assert!(error.contains("A person holds control of sandbox"), "{error}");
        assert!(!allowed(profile, taken).unwrap());
    }
    assert_eq!(takeover(profile, "sandbox", "viewer-1").unwrap(), held, "the same viewer taking over again changes nothing");
    for (viewer, claimed) in [("viewer-1", held + 1), ("viewer-2", held)] {
        assert!(hand_back(profile, "sandbox", viewer, claimed).is_err(), "{viewer} at {claimed} must not hand back");
    }
    assert_eq!(hold(profile, "sandbox").unwrap(), Some(Hold { viewer: "viewer-1".into(), epoch: held }));
    let released = hand_back(profile, "sandbox", "viewer-1", held).unwrap();
    assert_eq!(released, held + 1, "handing back moves the epoch");
    assert_eq!(hold(profile, "sandbox").unwrap(), None);
    admit(profile, &drive).unwrap();
}

#[test]
fn a_second_viewer_is_refused_while_another_holds_and_a_stale_hand_back_does_nothing() {
    let home = dir();
    let profile = home.path();
    let first = takeover(profile, "sandbox", "viewer-1").unwrap();
    let error = takeover(profile, "sandbox", "viewer-2").unwrap_err().to_string();
    assert!(error.contains("Another viewer holds control of sandbox"), "{error}");
    assert_eq!(hold(profile, "sandbox").unwrap(), Some(Hold { viewer: "viewer-1".into(), epoch: first }));
    assert!(hand_back(profile, "sandbox", "viewer-2", first).is_err());
    assert!(hand_back(profile, "sandbox", "viewer-1", first + 1).is_err());
    hand_back(profile, "sandbox", "viewer-1", first).unwrap();
    assert_eq!(hold(profile, "sandbox").unwrap(), None);
    let second = takeover(profile, "sandbox", "viewer-2").unwrap();
    assert_eq!(hold(profile, "sandbox").unwrap(), Some(Hold { viewer: "viewer-2".into(), epoch: second }));
    assert_eq!(hand_back(profile, "sandbox", "viewer-2", second).unwrap(), second + 1);
    let before = epoch(profile, "sandbox").unwrap();
    hand_back(profile, "sandbox", "viewer-2", second).unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "handing back with no hold changes nothing");
}

#[test]
fn a_takeover_stales_an_admitted_lease_and_a_hand_back_does_not_revive_it() {
    let home = dir();
    let profile = home.path();
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(profile, &drive).unwrap();
    let lease = admit(profile, &drive).unwrap();
    let held = takeover(profile, "sandbox", "viewer-1").unwrap();
    assert!(!wrote(profile, &lease).unwrap(), "a takeover stops input admitted before it");
    hand_back(profile, "sandbox", "viewer-1", held).unwrap();
    assert!(!wrote(profile, &lease).unwrap(), "handing back does not revive the earlier admission");
    let next = admit(profile, &drive).unwrap();
    assert_ne!(next.epoch(), lease.epoch(), "a new admission binds to the raised epoch");
    assert!(wrote(profile, &next).unwrap(), "a fresh admission works after the hand back");
}

#[test]
fn a_takeover_of_one_machine_leaves_another_machines_lease_alone() {
    let home = dir();
    let profile = home.path();
    let sandbox = scope("sandbox", "chat-1", Action::Drive);
    let screen = scope("screen", "chat-1", Action::Watch);
    allow_session(profile, &sandbox).unwrap();
    allow_session(profile, &screen).unwrap();
    let watched = admit(profile, &screen).unwrap();
    let held = takeover(profile, "sandbox", "viewer-1").unwrap();
    assert_eq!(held, 1);
    assert_eq!(epoch(profile, "screen").unwrap(), 0, "the other machine keeps its epoch");
    assert!(admit(profile, &sandbox).is_err());
    assert!(wrote(profile, &watched).unwrap(), "a takeover of one machine never reaches another");
}

#[test]
fn observe_runs_once_per_lease_and_never_after_release() {
    let home = dir();
    let profile = home.path();
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(profile, &drive).unwrap();
    let lease = admit(profile, &drive).unwrap();
    assert!(wrote(profile, &lease).unwrap());
    assert!(wrote(profile, &lease).unwrap(), "an admitted lease may act repeatedly while it holds");
    release(profile, &lease).unwrap();
    let shown = view(profile).unwrap();
    assert_eq!(shown["leases"].as_u64().unwrap(), 0, "{shown}");
    assert!(!wrote(profile, &lease).unwrap(), "a released lease cannot observe");
    let before = epoch(profile, "sandbox").unwrap();
    release(profile, &lease).unwrap();
    assert_eq!(epoch(profile, "sandbox").unwrap(), before, "releasing an unknown lease changes nothing");
    assert_eq!(view(profile).unwrap()["leases"], 0);
}

#[test]
fn two_admitted_leases_are_independent_after_one_is_released() {
    let home = dir();
    let profile = home.path();
    let read = scope("sandbox", "chat-1", Action::Read);
    let drive = scope("sandbox", "chat-1", Action::Drive);
    allow_session(profile, &read).unwrap();
    allow_once(profile, &drive).unwrap();
    let reader = admit(profile, &read).unwrap();
    let driver = admit(profile, &drive).unwrap();
    release(profile, &reader).unwrap();
    assert!(!wrote(profile, &reader).unwrap());
    assert!(wrote(profile, &driver).unwrap(), "releasing one admission leaves another holding");
    assert_eq!(view(profile).unwrap()["leases"], 1);
}

#[test]
fn the_agent_cannot_admit_a_takeover() {
    let home = dir();
    let profile = home.path();
    let takeover_scope = scope("sandbox", "chat-1", Action::Takeover);
    allow_once(profile, &takeover_scope).unwrap();
    allow_session(profile, &takeover_scope).unwrap();
    let error = admit(profile, &takeover_scope).unwrap_err().to_string();
    assert!(error.contains("Only a person can take over"), "{error}");
    assert_eq!(view(profile).unwrap()["leases"].as_u64().unwrap(), 0);
    assert!(allowed(profile, &takeover_scope).unwrap(), "the recorded decision itself is listed");
}

#[test]
fn empty_names_and_an_unreadable_journal_are_refused() {
    let home = dir();
    let profile = home.path();
    let read = scope("sandbox", "chat-1", Action::Read);
    assert!(allow_once(profile, &scope("", "chat-1", Action::Read)).is_err());
    assert!(allow_session(profile, &scope("", "chat-1", Action::Read)).is_err());
    assert!(takeover(profile, "", "viewer-1").is_err());
    assert!(takeover(profile, "sandbox", "  ").is_err());
    std::fs::write(profile.join(JOURNAL), b"{not json").unwrap();
    let error = admit(profile, &read).unwrap_err().to_string();
    assert!(error.contains("machine permission file is corrupt"), "{error}");
    assert!(allowed(profile, &read).is_err(), "a corrupt journal fails closed");
    assert!(hold(profile, "sandbox").is_err());
    assert!(allow_once(profile, &read).is_err());
    assert!(takeover(profile, "sandbox", "viewer-1").is_err());
    assert!(hand_back(profile, "sandbox", "viewer-1", 0).is_err());
    assert!(epoch(profile, "sandbox").is_err());
}

#[test]
fn an_absent_journal_grants_nothing() {
    let home = dir();
    let profile = home.path();
    let read = scope("sandbox", "chat-1", Action::Read);
    assert!(!allowed(profile, &read).unwrap());
    assert!(admit(profile, &read).is_err());
    assert_eq!(hold(profile, "sandbox").unwrap(), None);
    assert_eq!(epoch(profile, "sandbox").unwrap(), 0);
    let shown = view(profile).unwrap();
    assert_eq!(shown["epochs"], serde_json::json!({}));
    assert_eq!(shown["grants"], serde_json::json!([]));
    assert_eq!(shown["leases"], 0);
}

#[test]
fn the_view_lists_decisions_without_viewer_ids() {
    let home = dir();
    let profile = home.path();
    allow_session(profile, &scope("sandbox", "chat-1", Action::VaultUse)).unwrap();
    allow_once(profile, &scope("sandbox", "chat-1", Action::Read)).unwrap();
    let lease = admit(profile, &scope("sandbox", "chat-1", Action::VaultUse)).unwrap();
    takeover(profile, "sandbox", "secret-viewer-id").unwrap();
    let shown = view(profile).unwrap();
    let text = shown.to_string();
    assert!(!text.contains("secret-viewer-id"), "the viewer id is a capability and never leaves: {text}");
    assert_eq!(shown["epochs"]["sandbox"], 1);
    assert_eq!(shown["grants"][0], serde_json::json!({"machine":"sandbox","session":"chat-1","action":"vault-use"}));
    assert_eq!(shown["permits"][0], serde_json::json!({"machine":"sandbox","session":"chat-1","action":"read"}));
    assert_eq!(shown["holds"][0], serde_json::json!({"machine":"sandbox","epoch":1}));
    assert_eq!(shown["leases"], 1);
    drop(lease);
}

#[test]
fn only_windows_sharing_failures_retry_a_replace() {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    assert!(retry_replace(PermissionDenied, true));
    assert!(!retry_replace(PermissionDenied, false));
    assert!(!retry_replace(NotFound, true));
    assert!(!retry_replace(NotFound, false));
}

#[test]
fn an_unreadable_journal_is_not_an_empty_grant_list() {
    let home = dir();
    std::fs::create_dir(home.path().join(JOURNAL)).unwrap();
    let request = scope("sandbox", "chat", Action::Read);
    let error = allowed(home.path(), &request).unwrap_err();
    assert!(error.to_string().contains("could not be read"), "{error}");
}

#[cfg(unix)]
#[test]
fn replacing_a_directory_reports_the_underlying_error() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("store");
    std::fs::create_dir(&target).unwrap();
    let error = write(&target, &State::default()).unwrap_err();
    assert!(error.downcast_ref::<std::io::Error>().is_some(), "{error}");
    assert!(target.is_dir());
}
