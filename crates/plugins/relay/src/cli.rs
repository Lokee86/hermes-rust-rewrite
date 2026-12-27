//! Private profile administration. The executable supplies local owner
//! discovery. The plugin keeps both enrollment tokens out of settings and RPCs.
use super::{Settings, enrollment::token};
use anyhow::{Context, Result, ensure};
use mercury_gateway_core::client::{ClientOptions, GatewayClient};
use mercury_gateway_core::messaging::{AccessPolicy, runtime::valid_id};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

const HELP: &str = "mercury-gateway relay enroll --data-dir PATH --name NAME
mercury-gateway relay disable --data-dir PATH --name NAME

Enrollment reads a private JSON document from a pipe with settings, access_token
and enrollment_token. It enables the verified connection in the selected profile.";

struct Options {
    enroll: bool,
    root: PathBuf,
    name: String,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Option<Options>> {
    let enroll = match args.next().as_deref() {
        None | Some("--help" | "-h") => return Ok(None),
        Some("enroll") => true,
        Some("disable") => false,
        _ => anyhow::bail!("Unknown Relay operation"),
    };
    let (mut root, mut name) = (None, None);
    while let Some(flag) = args.next() {
        let value = args.next().context("Expected a Relay option value")?;
        ensure!(
            !value.starts_with("--") && !value.trim().is_empty(),
            "Invalid Relay option value"
        );
        match flag.as_str() {
            "--data-dir" if root.is_none() => root = Some(PathBuf::from(value)),
            "--name" if name.is_none() && valid_id(&value) => name = Some(value),
            _ => anyhow::bail!("Invalid or repeated Relay option"),
        }
    }
    Ok(Some(Options {
        enroll,
        root: root.context("Specify the profile with --data-dir")?,
        name: name.context("Specify the connection with --name")?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    settings: Settings,
    access_token: String,
    enrollment_token: String,
}

impl Enrollment {
    pub(super) fn read(reader: impl Read) -> Result<Self> {
        const MAX: u64 = 64 * 1024;
        let mut bytes = Vec::new();
        reader.take(MAX + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX,
            "Oversized Relay enrollment input"
        );
        let input: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid Relay enrollment input"))?;
        input.settings.validate()?;
        ensure!(
            token(&input.access_token) && token(&input.enrollment_token),
            "Invalid Relay enrollment tokens"
        );
        Ok(input)
    }
}

pub(super) enum Operation {
    Enroll(Enrollment),
    Disable,
}

fn connection<'a>(list: &'a Value, name: &str) -> Result<Option<&'a Value>> {
    Ok(list["connections"]
        .as_array()
        .context("Missing Relay inventory")?
        .iter()
        .find(|row| row["name"] == name))
}

pub(super) async fn apply(
    name: &str,
    operation: Operation,
    call: impl AsyncFn(&str, Value) -> Result<Value>,
) -> Result<()> {
    let list = call("messaging.profile.relay.list", json!({})).await?;
    let previous = connection(&list, name)?;
    let Operation::Enroll(input) = operation else {
        ensure!(previous.is_some(), "No Relay connection with this name");
        call(
            "messaging.profile.enable",
            json!({"name":name, "enabled":false}),
        )
        .await?;
        return Ok(());
    };
    let settings = serde_json::to_value(&input.settings)?;
    if let Some(row) = previous {
        ensure!(
            row["settings"] == settings,
            "Review the existing Relay settings before replacing its credential"
        );
    } else {
        call(
            "messaging.profile.relay.create",
            json!({"name":name, "settings":settings, "enabled":false}),
        )
        .await?;
    }

    // Reserve the exact configuration before consuming a single-use token.
    // A concurrent settings edit invalidates the lease at completion.
    let lease = call("messaging.profile.enrollment_begin", json!({"name":name})).await?;
    let lease = lease["id"]
        .as_str()
        .context("Missing Relay enrollment lease")?;
    let latest = call("messaging.profile.relay.list", json!({})).await?;
    let current = connection(&latest, name)?.context("Relay connection changed")?;
    let policy = AccessPolicy {
        users: input.settings.users,
        ..Default::default()
    };
    ensure!(
        current["settings"] == settings && current["policy"] == serde_json::to_value(policy)?,
        "Review the current Relay settings and access policy before enrolling"
    );
    let grant = input
        .settings
        .identity
        .enroll(&input.access_token, &input.enrollment_token)
        .await?;
    let result = call("messaging.profile.enrollment_complete",
        json!({"name":name, "lease":lease, "credential":grant.secret()})).await
        .map_err(|_| anyhow::anyhow!("Relay verification failed after redemption. Review the connector grant before retrying."))?;
    ensure!(
        result["verified"] == true,
        "Relay enrollment was not verified"
    );
    Ok(())
}

fn owner_options() -> ClientOptions {
    ClientOptions {
        request_timeout: Duration::from_secs(35),
        ..Default::default()
    }
}

/// Run the optional Relay command using the executable's native profile client.
pub async fn run(
    args: impl Iterator<Item = String>,
    connect: impl AsyncFnOnce(&Path, &GatewayClient) -> Result<()>,
) -> Result<ExitCode> {
    let Some(opts) = options(args)? else {
        eprintln!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    };
    let root = opts
        .root
        .canonicalize()
        .context("Could not open the profile data directory")?;
    let enrollment = if opts.enroll {
        let stdin = io::stdin();
        ensure!(
            !stdin.is_terminal(),
            "Pipe the private Relay enrollment document to standard input"
        );
        Operation::Enroll(Enrollment::read(stdin.lock())?)
    } else {
        Operation::Disable
    };
    let client = GatewayClient::new(owner_options());
    connect(&root, &client).await?;
    let result = apply(
        &opts.name,
        enrollment,
        async |method: &str, params: Value| {
            client
                .request(method, params)
                .await
                .map_err(|_| anyhow::anyhow!("Local Relay operation failed"))
        },
    )
    .await;
    client.close();
    result?;
    println!(
        "{}",
        if opts.enroll {
            "Relay connection verified and enabled"
        } else {
            "Relay connection disabled"
        }
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_arguments_never_accept_or_echo_secrets() {
        let args = |s: &str| options(s.split_whitespace().map(str::to_owned));
        assert!(
            args("enroll --data-dir profile --name office")
                .unwrap()
                .unwrap()
                .enroll
        );
        assert!(
            !args("disable --name office --data-dir profile")
                .unwrap()
                .unwrap()
                .enroll
        );
        assert!(args("--help").unwrap().is_none());
        for command in [
            "enroll --token private",
            "enroll --data-dir profile",
            "enroll --data-dir profile --name a --data-dir other",
            "disable --name a\x01b --data-dir profile",
            "disable --name office",
            "enroll --name a --name b --data-dir profile",
            "private",
        ] {
            let error = args(command).err().unwrap();
            assert!(!error.to_string().contains("private"));
        }
        let err = Enrollment::read(&b"{\"secret\":\"private\"}"[..])
            .err()
            .unwrap();
        assert!(!format!("{err:#}").contains("private"));
        assert!(Enrollment::read(io::repeat(0)).is_err());
    }

    #[test]
    fn input_limits_reject_a_valid_prefix_and_nonprinting_credentials() {
        let mut document = json!({
            "settings": {
                "identity": {"connector":"https://connector.example", "tenant":"team-1",
                             "gateway_id":"desktop", "bot_id":"12345"},
                "users":["42"]
            },
            "access_token":"private",
            "enrollment_token":"single-use"
        });
        document["access_token"] = json!("a".repeat(16_384));
        let mut bytes = serde_json::to_vec(&document).unwrap();
        bytes.resize(65_536, b' ');
        assert!(Enrollment::read(bytes.as_slice()).is_ok());
        bytes.push(b' ');
        assert!(Enrollment::read(bytes.as_slice()).is_err());
        for value in ["".into(), "private\nvalue".into(), "a".repeat(16_385)] {
            document["access_token"] = json!(value);
            let error = Enrollment::read(document.to_string().as_bytes())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "Invalid Relay enrollment tokens");
        }
    }

    #[tokio::test]
    async fn disable_requires_a_running_owner_for_the_selected_profile() {
        assert_eq!(owner_options().request_timeout, Duration::from_secs(35));
        let profile = tempfile::tempdir().unwrap();
        let args = [
            "disable",
            "--name",
            "desk",
            "--data-dir",
            profile.path().to_str().unwrap(),
        ];
        let error = run(args.into_iter().map(str::to_owned), async |root, _| {
            assert_eq!(root, profile.path().canonicalize().unwrap());
            anyhow::bail!("owner unavailable")
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "owner unavailable");
    }
}
