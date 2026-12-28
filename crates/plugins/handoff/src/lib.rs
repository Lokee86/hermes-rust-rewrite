//! Opt-in local channel handoffs. The gateway owns delivery and recovery.
use anyhow::{Context, Result, bail, ensure};
use mercury_gateway_core::{
    messaging::{
        runtime::valid_id,
        storage::{delivery_state, key, queue_notification, read_notification_text},
    },
    stock_plugins::MessagingPlugin,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::{fs, path::Path};

#[cfg(test)]
mod tests;

pub const PLUGIN: MessagingPlugin = MessagingPlugin {
    enabled,
    methods: &["handoff.request", "handoff.state", "handoff.fail"],
    command,
};

fn enabled(root: &Path) -> bool {
    let plugins = root.join("plugin-data");
    let home = plugins.join("handoff");
    fs::symlink_metadata(&plugins).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(&home).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(home.join("enabled")).is_ok_and(|m| m.is_file())
}

fn id<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    args[name]
        .as_str()
        .filter(|s| valid_id(s))
        .context("Invalid identity")
}

fn fields(args: &Value, allowed: &[&str]) -> Result<()> {
    let obj = args.as_object().context("Expected a request object")?;
    ensure!(
        obj.keys().all(
            |k| matches!(k.as_str(), "profile" | "profile_id") || allowed.contains(&k.as_str())
        ),
        "Unexpected field"
    );
    Ok(())
}

fn command(tx: &Transaction<'_>, method: &str, args: &Value) -> Result<Value> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS handoff_queue (
           position INTEGER PRIMARY KEY, request TEXT NOT NULL UNIQUE, route TEXT NOT NULL,
           delivery TEXT NOT NULL UNIQUE, outcome TEXT
         );
         CREATE INDEX IF NOT EXISTS handoff_by_route ON handoff_queue(route,position);",
    )?;
    match method {
        "handoff.request" => {
            fields(args, &["request_id", "route", "text"])?;
            let request = id(args, "request_id")?;
            let route = id(args, "route")?;
            let text = args["text"].as_str().context("Expected message text")?;
            // A retry can read its own receipt after the destination becomes
            // blocked. Never ask the gateway to enqueue a committed request again.
            let prior: Option<String> = tx
                .query_row(
                    "SELECT delivery FROM handoff_queue WHERE request=?1",
                    [request],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(delivery) = prior {
                ensure!(
                    read_notification_text(tx, route, &delivery)?.as_deref() == Some(text),
                    "Request identity reused for a different handoff"
                );
                return reconcile(tx, request, Some(&delivery), false);
            }
            // Scope to the profile and request, never to mutable routing or content.
            let producer = key("handoff", &request)?;
            let delivery = queue_notification(tx, route, &producer, text.to_owned())?;
            tx.execute(
                "INSERT INTO handoff_queue(request,route,delivery) VALUES (?1,?2,?3)",
                params![request, route, delivery],
            )?;
            reconcile(tx, request, Some(&delivery), false)
        }
        "handoff.state" if args.get("route").is_some() => page(tx, args),
        "handoff.state" => {
            fields(args, &["request_id"])?;
            reconcile(tx, id(args, "request_id")?, None, false)
        }
        "handoff.fail" => {
            fields(args, &["request_id", "delivery_id"])?;
            reconcile(
                tx,
                id(args, "request_id")?,
                Some(id(args, "delivery_id")?),
                true,
            )
        }
        _ => bail!("Unknown handoff command"),
    }
}

fn page(tx: &Transaction<'_>, args: &Value) -> Result<Value> {
    fields(args, &["route", "after"])?;
    let route = id(args, "route")?;
    let after = match args.get("after") {
        None => 0,
        Some(v) => v.as_i64().filter(|n| *n >= 0).context("Invalid position")?,
    };
    let mut query = tx.prepare(
        "SELECT request FROM handoff_queue WHERE route=?1 AND position>?2 ORDER BY position LIMIT 50",
    )?;
    let requests = query
        .query_map(params![route, after], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let items = requests
        .iter()
        .map(|id| reconcile(tx, id, None, false))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"items":items}))
}

// A failure report is a request to reconcile, never evidence of non-delivery.
// Acknowledge it once only if the gateway already has a matching failure.
fn reconcile(
    tx: &Transaction<'_>,
    request: &str,
    expected: Option<&str>,
    reporting_failure: bool,
) -> Result<Value> {
    let (position, route, delivery, outcome): (i64, String, String, Option<String>) = tx
        .query_row(
            "SELECT position,route,delivery,outcome FROM handoff_queue WHERE request=?1",
            [request],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    ensure!(expected.is_none_or(|id| id == delivery), "Wrong delivery");
    let mut applied = false;
    let state = if let Some(saved) = outcome {
        saved
    } else {
        let receipt = delivery_state(tx, &route, &delivery)?;
        let state = match receipt.as_str() {
            "sent" => "delivered",
            "rejected" | "discarded" => "failed",
            other => other,
        };
        if matches!(state, "delivered" | "failed" | "partial" | "submitted") {
            let changed = tx.execute(
                "UPDATE handoff_queue SET outcome=?1 WHERE delivery=?2 AND outcome IS NULL",
                [state, &delivery],
            )?;
            applied = state == "failed" && changed == 1;
        }
        state.to_owned()
    };
    let mut result = json!({"request_id":request,"delivery_id":delivery,"route":route,
        "position":position,"state":state});
    if reporting_failure {
        result["applied"] = json!(applied);
    }
    Ok(result)
}
