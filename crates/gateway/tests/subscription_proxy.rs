#![cfg(feature = "subscription-proxy")]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::{Command, Stdio},
    time::Duration,
};

#[test]
fn status_and_serve_follow_the_profiles_explicit_selection() {
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path().canonicalize().unwrap();
    let cli = |action: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
        command
            .args(["subscription-proxy", action])
            .arg(&root)
            .env_remove("MERCURY_DATA_DIR")
            .current_dir(&root);
        command
    };
    let status = || {
        let result = cli("status").output().unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    assert_eq!(status(), json!({"enabled": false}));
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = reserved.local_addr().unwrap().to_string();
    drop(reserved);
    let config = root.join("subscription-proxy.json");
    fs::write(&config, json!({"enabled": false, "account": "nous"}).to_string()).unwrap();
    assert_eq!(status(), json!({"enabled": false}));
    fs::write(&config, json!({"enabled": true, "account": "nous", "listen": listen}).to_string()).unwrap();
    let enabled = json!({"enabled": true, "account": "nous", "listen": listen});
    assert_eq!(status(), enabled);
    assert_eq!(status(), enabled, "status starts no listener");
    std::net::TcpListener::bind(&listen).expect("status left the configured address free");
    fs::write(&config, r#"{"enabled":false}"#).unwrap();
    let result = cli("serve").output().unwrap();
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not enabled for this profile"), "{result:?}");
    fs::write(&config, json!({"enabled": true, "account": "nous", "listen": "127.0.0.1:0"}).to_string()).unwrap();
    let mut child = cli("serve").stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let started: Value = serde_json::from_str(line.trim()).unwrap();
    let listening = started["listening"].as_str().unwrap().to_owned();
    assert_eq!(started["account"], "nous");
    assert_eq!(started["profile"], root.file_name().unwrap().to_str().unwrap());
    let mut tcp = TcpStream::connect(&listening).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    tcp.write_all(format!("GET /v1/models HTTP/1.1\r\nHost: {listening}\r\nConnection: close\r\n\r\n").as_bytes())
        .unwrap();
    let mut reply = String::new();
    tcp.read_to_string(&mut reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let error: Value = serde_json::from_str(body).unwrap();
    assert_eq!(error["error"]["code"], "proxy_account_unavailable");
    assert!(error["error"]["message"].as_str().unwrap().contains("Nous Portal"), "{error}");
    child.kill().unwrap();
    let _ = child.wait();
}
