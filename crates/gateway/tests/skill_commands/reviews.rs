use super::{Gateway, Provider, REFINEMENT, SKILL};
use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};
use mercury_library::{Library, preview_upstream_profile};
use serde_json::json;
use std::fs;
use tempfile::TempDir;

#[tokio::test]
async fn competing_import_reviewers_cannot_replace_the_first_decision() {
    let source = TempDir::new().unwrap();
    let guide = source.path().join("skills/test-procedure");
    fs::create_dir_all(&guide).unwrap();
    fs::write(source.path().join("config.yaml"), "{}\n").unwrap();
    fs::write(guide.join("SKILL.md"), SKILL).unwrap();
    let home = TempDir::new().unwrap();
    let preview = preview_upstream_profile(source.path()).unwrap();
    let report = Library::open(home.path())
        .unwrap()
        .import_upstream_profile(source.path(), &preview)
        .unwrap();
    let [(_, proposal)] = report.reviews.as_slice() else {
        panic!("expected one imported skill");
    };
    let provider = Provider::start().await;
    let gateway = Gateway::start(home.path(), &provider).await;
    let (first, _) = gateway.connect().await;
    let (second, _) = gateway.connect().await;
    let query = json!({"proposal_id":proposal.id});
    let mut detail = first
        .request("skill.review.get", query.clone())
        .await
        .unwrap();
    assert_eq!(detail["status"], "pending");
    assert_eq!(detail["revision"], proposal.revision);
    assert_eq!(detail["origin"], "profile_import");
    assert_eq!(detail["changes"][0]["changed_files"][0]["after"], SKILL);
    assert_eq!(
        second
            .request("skill.review.get", query.clone())
            .await
            .unwrap(),
        detail
    );
    let stale = first
        .request(
            "skill.review.approve",
            json!({
                "proposal_id":proposal.id, "expected_revision":"stale"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.reason(), Some("stale_skill_revision"));
    assert!(Store::new(home.path()).list(false).unwrap().is_empty());
    let decision = json!({"proposal_id":proposal.id, "expected_revision":detail["revision"]});
    let approved = second
        .request("skill.review.approve", decision.clone())
        .await
        .unwrap();
    assert_eq!(approved["status"], "approved");
    let late = first
        .request("skill.review.reject", decision)
        .await
        .unwrap_err();
    assert!(late.to_string().contains("already settled"), "{late}");
    first.close();
    second.close();
    gateway.shutdown().await;

    let gateway = Gateway::start(home.path(), &provider).await;
    let (reader, _) = gateway.connect().await;
    detail["status"] = json!("approved");
    assert_eq!(
        reader.request("skill.review.get", query).await.unwrap(),
        detail
    );
    let snapshot = Store::new(home.path())
        .read_snapshot("test-procedure")
        .unwrap();
    assert_eq!(snapshot.skill.origin, "profile_import");
    assert_eq!(snapshot.skill.revision, 1);
    assert_eq!(snapshot.files["SKILL.md"], SKILL);
    reader.close();
    gateway.shutdown().await;
}

#[tokio::test]
async fn approving_a_stale_rollback_preserves_the_newer_files() {
    let home = TempDir::new().unwrap();
    let store = Store::new(home.path());
    let publish = |action, expected_revision, files| {
        let review = store
            .propose(vec![Operation {
                name: "test-procedure".into(),
                action,
                expected_revision,
                files,
            }])
            .unwrap();
        store.resolve(&review.id, &review.revision, true).unwrap();
    };
    let put = |path: &str, content: &str| FileEdit::Put {
        path: path.into(),
        content: content.into(),
    };
    publish(SkillAction::Create, None, vec![put("SKILL.md", SKILL)]);
    publish(
        SkillAction::Edit,
        Some(1),
        vec![
            put("SKILL.md", REFINEMENT),
            put("references/checklist.md", "First checklist"),
        ],
    );
    let provider = Provider::start().await;
    let gateway = Gateway::start(home.path(), &provider).await;
    let (reviewer, _) = gateway.connect().await;
    let rollback = reviewer
        .request(
            "skill.rollback",
            json!({
                "name":"test-procedure","revision":1
            }),
        )
        .await
        .unwrap();
    assert_eq!(rollback["status"], "pending");
    publish(
        SkillAction::Edit,
        Some(2),
        vec![put("references/checklist.md", "New checklist")],
    );
    let latest = store.read_snapshot("test-procedure").unwrap();
    assert_eq!(latest.skill.revision, 3);
    let stale = reviewer
        .request(
            "skill.review.approve",
            json!({
                "proposal_id":rollback["id"], "expected_revision":rollback["revision"]
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.reason(), Some("stale_skill_revision"));
    reviewer.close();
    gateway.shutdown().await;

    let current = Store::new(home.path());
    let retained = current.read_snapshot("test-procedure").unwrap();
    assert_eq!(retained.skill.revision, latest.skill.revision);
    assert_eq!(retained.files, latest.files);
    assert_eq!(
        current
            .review(rollback["id"].as_str().unwrap())
            .unwrap()
            .status,
        mercury_engine::managed_skills::ReviewStatus::Pending
    );
}
