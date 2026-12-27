use super::*;

#[cfg(unix)]
#[test]
fn a_linked_profile_parent_is_allowed_but_a_linked_journal_is_not() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let data = root.join("data");
    let profile = data.join("profile");
    std::fs::create_dir_all(&profile)?;
    let alias = root.join("alias");
    symlink(&data, &alias)?;
    let linked = alias.join("profile");

    let supervisor = Supervisor::new(Some("launchd"), Duration::ZERO)?;
    let request = supervisor.begin(&linked, "p", "s")?;
    claim(&profile, "p", "launchd")?.unwrap().finish(true)?;
    deliver(&linked, "p", "s", |value| {
        assert_eq!(value.unwrap()["operation_id"], request["operation_id"]);
        Ok(())
    })?;

    symlink(profile.join(FILE), root.join(FILE))?;
    assert!(connection(&root).is_err());
    Ok(())
}

#[test]
fn a_replacement_must_be_ready_in_the_same_profile_and_under_the_same_manager() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path();
    let supervisor = Supervisor::new(Some("systemd"), Duration::from_secs(10))?;
    assert!(Supervisor::new(Some("other"), Duration::ZERO).is_err());
    assert!(Supervisor::default().begin(home, "one", "thread").is_err());
    let accepted = supervisor.begin(home, "one", "thread")?;
    assert_eq!(accepted["state"], "restarting");
    assert!(supervisor.begin(home, "one", "other").is_err());
    assert!(supervisor.requested());
    assert!(claim(home, "two", "systemd")?.is_none());
    let pending = claim(home, "one", "systemd")?.unwrap();
    pending.finish(true)?;
    for (profile, session) in [("two", "thread"), ("one", "other")] {
        deliver(home, profile, session, |value| {
            assert!(value.is_none());
            Ok(())
        })?;
    }
    assert!(deliver(home, "one", "thread", |_| anyhow::bail!("broken pipe")).is_err());
    deliver(home, "one", "thread", |value| {
        let receipt = value.unwrap();
        assert_eq!(receipt["state"], "completed");
        assert_eq!(receipt["session_id"], "thread");
        assert_eq!(receipt["operation_id"], accepted["operation_id"]);
        Ok(())
    })?;
    deliver(home, "one", "thread", |value| {
        assert!(value.is_none());
        Ok(())
    })?;
    Ok(())
}

#[test]
fn a_dead_or_degraded_replacement_cannot_be_redeemed_by_a_later_owner() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path();
    for mode in ["dead", "degraded", "different", "deadline"] {
        let supervisor = Supervisor::new(Some("launchd"), Duration::ZERO)?;
        supervisor.begin(home, "one", "thread")?;
        if mode == "deadline" {
            connection(home)?.execute("UPDATE restarts SET deadline = unixepoch()", [])?;
        } else if mode == "different" {
            assert!(claim(home, "one", "systemd")?.is_none());
        } else {
            let pending = claim(home, "one", "launchd")?.unwrap();
            if mode == "degraded" {
                pending.finish(false)?;
            }
        }
        assert!(claim(home, "one", "launchd")?.is_none());
        deliver(home, "one", "thread", |value| {
            assert_eq!(value.unwrap()["state"], "failed", "{mode}");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn failed_start_and_expired_request_are_collectible_without_a_running_owner() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    deliver(root, "p", "s", |value| {
        assert!(value.is_none());
        Ok(())
    })?;
    assert!(!root.join(FILE).exists());
    for expired in [false, true] {
        let supervisor = Supervisor::new(Some("launchd"), Duration::ZERO)?;
        let request = supervisor.begin(root, "p", "s")?;
        deliver(root, "p", "s", |value| {
            assert!(value.is_none());
            Ok(())
        })?;
        if expired {
            connection(root)?.execute("UPDATE restarts SET deadline=0", [])?;
        } else {
            drop(claim(root, "p", "launchd")?.unwrap());
        }
        deliver(root, "p", "s", |value| {
            let failure = value.unwrap();
            assert_eq!(failure["operation_id"], request["operation_id"]);
            assert_eq!(failure["state"], "failed");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn full_journal_never_arms_a_restart_or_drops_an_uncollected_result() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let db = connection(home)?;
    db.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<63)
        INSERT INTO restarts SELECT i, 'p', 's', 'systemd', 'completed', unixepoch() FROM n",
        [],
    )?;
    let first = Supervisor::new(Some("systemd"), Duration::ZERO)?;
    first.begin(home, "p", "s")?;
    claim(home, "p", "systemd")?.unwrap().finish(true)?;
    let next = Supervisor::new(Some("systemd"), Duration::ZERO)?;
    assert!(next.begin(home, "p", "s").is_err());
    assert!(!next.requested());
    db.execute("UPDATE restarts SET deadline=0 WHERE id='1'", [])?;
    next.begin(home, "p", "s")?;
    deliver(home, "p", "s", |receipt| {
        assert_eq!(receipt.unwrap()["operation_id"], "2");
        Ok(())
    })?;
    Ok(())
}
