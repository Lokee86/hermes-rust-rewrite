mod fixture;
mod integration;
mod unit;

use flate2::{Compression, write::GzEncoder};
use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource};
use serde_json::json;
use std::{io::Write, path::Path};

pub(super) const EMAIL_PACKAGE_VERSION: &str = "2.0.1";
const EMAIL_PACKAGE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

pub(super) fn install_email_package(root: &Path) {
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    let table = vec![json!([
        "email",
        "Email fixture",
        "platform",
        "https://example.test/email",
        "Email",
        "https://example.test/fixtures/plugins",
        EMAIL_PACKAGE_SHA,
        "email",
        [],
        false
    ])];
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&serde_json::to_vec(&table).unwrap())
        .unwrap();
    let gz = encoder.finish().unwrap();
    std::fs::write(root.join("plugins/catalog.json.gz"), gz).unwrap();
    let checkout = root.join("plugins/email");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("plugin.json"),
        r#"{"name":"email","version":"2.0.1","description":"Fixture"}"#,
    )
    .unwrap();
    let source = PluginSource {
        repository: "https://example.test/fixtures/plugins".into(),
        commit: EMAIL_PACKAGE_SHA.into(),
        subdir: "email".into(),
    };
    let provenance = PluginProvenance::capture(source, &checkout, &[], None).unwrap();
    let installed = Installed {
        name: "email".into(),
        title: "Email".into(),
        version: EMAIL_PACKAGE_VERSION.into(),
        description: "Fixture".into(),
        sha: EMAIL_PACKAGE_SHA.into(),
        enabled: true,
        servers: vec![],
        skills: vec![],
        revision: 0,
        python_package_generation: None,
        provenance: Some(provenance),
    };
    std::fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec_pretty(&vec![installed]).unwrap(),
    )
    .unwrap();
}
mod kills;
