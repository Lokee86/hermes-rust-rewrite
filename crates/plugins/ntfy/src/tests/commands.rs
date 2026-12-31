use super::{
    Fixture, bidirectional_settings, configure_and_enroll, install_ntfy_package, model,
    wait_command_refused, wait_input_state, wait_status,
};
use serde_json::json;

#[tokio::test]
async fn slash_commands_dispatch_as_commands_not_messages() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = bidirectional_settings(&fixture, "in", "out", &["in"]);
    settings["access"]["operators"] = json!(["in"]);
    configure_and_enroll(&gateway, "ntfy-commands", settings).await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-commands"]["read_ready"] == true
    })
    .await;

    // Every recognized command is parsed and refused by shared-actor authority;
    // a deleted match arm would fall through to a plain message (done) instead.
    for (id, text) in [
        ("q1", "/queue"),
        ("h1", "/history"),
        ("c1", "/cpa scan"),
        ("m0", "/model"),
        ("m1", "/model gpt4o"),
        ("s1", "/sethome"),
        ("s2", "/set-home"),
        ("f1", "/fetch-result act-9"),
        ("b1", "/bg cleanup"),
        ("k1", "/skill mytool do things"),
        ("v0", "/voice"),
        ("v1", "/voice on"),
        ("v2", "/voice off"),
        ("v3", "/voice notes"),
        ("v4", "/voice toggle"),
    ] {
        fixture.push_message(id, "in", text, None);
        wait_command_refused(&gateway, &format!(":{id}")).await;
    }

    // Arg-required commands fall through to plain messages when the arg is empty.
    fixture.push_message("f2", "in", "/fetch-result", None);
    wait_input_state(&gateway, ":f2", "done").await;
    fixture.push_message("b2", "in", "/bg", None);
    wait_input_state(&gateway, ":b2", "done").await;
    fixture.push_message("k2", "in", "/skill oneword", None);
    wait_input_state(&gateway, ":k2", "done").await;

    // "/mute" stays last: the first toggle mutes, the second unmutes.
    fixture.push_message("u1", "in", "/mute bogus", None);
    wait_command_refused(&gateway, ":u1").await;
    fixture.push_message("u2", "in", "/mute", None);
    wait_command_refused(&gateway, ":u2").await;
    fixture.push_message("u3", "in", "/mute", None);
    wait_command_refused(&gateway, ":u3").await;

    // Only the empty-arg strings reached the model as messages.
    assert_eq!(model.requests().len(), 3);
    gateway.shutdown().await.unwrap();
}
