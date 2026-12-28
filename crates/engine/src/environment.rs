//! Native configuration aliases, and the environment a plugin process starts with. Stock agent
//! variables belong to the upstream adapters.
use anyhow::{Result, ensure};
use std::ffi::OsString;

pub fn legacy(key: &str) -> Option<&'static str> {
    Some(match key {
        "MERCURY_DATA_DIR" => "HERMES_RUST_DATA_DIR",
        "MERCURY_BASE_URL" => "HERMES_RUST_BASE_URL",
        "MERCURY_MODEL" => "HERMES_RUST_MODEL",
        "MERCURY_API_KEY" => "HERMES_RUST_API_KEY",
        "MERCURY_PROVIDER_KIND" => "HERMES_RUST_PROVIDER_KIND",
        "MERCURY_COMMANDCODE_ZDR" => "HERMES_RUST_COMMANDCODE_ZDR",
        "MERCURY_CLIPROXYAPI_SETTINGS" => "HERMES_RUST_CLIPROXYAPI_SETTINGS",
        "MERCURY_MCP_URL" => "HERMES_RUST_MCP_URL",
        "MERCURY_MCP_TOKEN" => "HERMES_RUST_MCP_TOKEN",
        "MERCURY_GATEWAY_SERVER_TOKEN" => "HERMES_RUST_GATEWAY_TOKEN",
        "MERCURY_GATEWAY_TOKEN" => "HERMES_GATEWAY_TOKEN",
        "MERCURY_GATEWAY_URL" => "HERMES_GATEWAY_URL",
        "MERCURY_DASHBOARD_SESSION_TOKEN" => "HERMES_DASHBOARD_SESSION_TOKEN",
        "MERCURY_DASHBOARD_PUBLIC_URL" => "HERMES_DASHBOARD_PUBLIC_URL",
        "MERCURY_DASHBOARD_BASIC_AUTH_USERNAME" => "HERMES_DASHBOARD_BASIC_AUTH_USERNAME",
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD" => "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD",
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH" => "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH",
        "MERCURY_DASHBOARD_BASIC_AUTH_TTL_SECONDS" => "HERMES_DASHBOARD_BASIC_AUTH_TTL_SECONDS",
        "MERCURY_ANON_API_SECRET" => "HERMES_ANON_API_SECRET",
        "MERCURY_PREVIEW_FULL_CONNECTORS" => "HERMES_PREVIEW_FULL_CONNECTORS",
        "MERCURY_HERDR_CORE" => "HERMES_HERDR_CORE",
        "MERCURY_PYTHON_HOST" => "HERMES_PYTHON_HOST",
        "MERCURY_WAYLAND_IME" => "HERMES_WAYLAND_IME",
        "MERCURY_BACKDROP" => "HERMES_RUST_BACKDROP",
        "MERCURY_WEBVIEW_TRACE" => "HERMES_RUST_WEBVIEW_TRACE",
        _ => return None,
    })
}

fn lookup(key: &str, mut read: impl FnMut(&str) -> Option<OsString>) -> Option<OsString> {
    read(key).or_else(|| legacy(key).and_then(read))
}

pub fn var_os(key: &str) -> Option<OsString> {
    lookup(key, |name| std::env::var_os(name))
}

pub fn var(key: &str) -> Result<Option<String>> {
    var_os(key).map(|raw| raw.into_string().map_err(|_| anyhow::anyhow!("{key} must contain valid Unicode"))).transpose()
}

/// Authentication and routing must fail closed when the selected setting is malformed.
pub fn nonempty(key: &str) -> Result<Option<String>> {
    let value = var(key)?;
    ensure!(value.as_ref().is_none_or(|value| !value.trim().is_empty()), "{key} must not be empty");
    Ok(value)
}

pub fn validate_provider() -> Result<()> {
    if let Some(kind) = var("MERCURY_PROVIDER_KIND")?
        && !matches!(kind.as_str(), "auto" | "cliproxyapi" | "opencode_go" | "commandcode")
    {
        crate::model_provider::PluginId::lookup(&kind).map_err(anyhow::Error::msg)?;
    }
    if let Some(value) = var("MERCURY_COMMANDCODE_ZDR")? {
        ensure!(matches!(value.trim(), "0" | "1" | "true" | "false" | "on" | "off"), "Invalid MERCURY_COMMANDCODE_ZDR");
    }
    if let Some(url) = nonempty("MERCURY_BASE_URL")? {
        ensure!(reqwest::Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some()), "Invalid MERCURY_BASE_URL");
    }
    // Local endpoints may intentionally use an empty key or select their own model.
    var("MERCURY_API_KEY")?;
    var("MERCURY_MODEL")?;
    Ok(())
}

/// What a plugin process keeps from the app's environment.
#[derive(Clone, Copy)]
pub(crate) enum Inherit {
    /// A stdio MCP server: the names the stock agent passes to its own.
    Listed,
    /// Python plugin code. The stock agent runs it inside its own process, so a tool's
    /// `requires_env` names resolve there: everything but the app's own provider credential.
    Plugin,
}

/// Parent variables a stdio MCP server keeps, as the stock agent gives its own.
const PLUGIN_INHERITED: &[&str] = &["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "SHELL", "TMPDIR"];

/// Windows process and location variables that launcher-style tools need, in any case.
const PLUGIN_INHERITED_WINDOWS: &[&str] = &[
    "ALLUSERSPROFILE", "APPDATA", "COMMONPROGRAMFILES", "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432", "COMPUTERNAME", "COMSPEC", "HOMEDRIVE", "HOMEPATH",
    "LOCALAPPDATA", "NUMBER_OF_PROCESSORS", "OS", "PATHEXT", "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432", "PUBLIC",
    "SYSTEMDRIVE", "SYSTEMROOT", "TEMP", "TMP", "USERDOMAIN", "USERNAME",
    "USERPROFILE", "WINDIR", "NODEFAULTCURRENTDIRECTORYINEXEPATH",
];

fn plugin_inherits(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    // Windows names are case-insensitive, so `Path` is the same variable as `PATH` there.
    let key = if cfg!(windows) { upper.as_str() } else { key };
    PLUGIN_INHERITED.contains(&key) || key.starts_with("XDG_") || PLUGIN_INHERITED_WINDOWS.contains(&upper.as_str())
}

/// The app's own provider credential and settings, which no plugin process receives.
fn app_owned(key: &str) -> bool {
    crate::model_provider::owns_key_env(key)
        || ["MERCURY_API_KEY", crate::cliproxyapi::SETTINGS_ENV].into_iter().flat_map(|name| [Some(name), legacy(name)]).flatten()
        .any(|name| if cfg!(windows) { key.eq_ignore_ascii_case(name) } else { key == name })
}

/// The environment a plugin process (a stdio MCP server or the Python plugin host) starts with:
/// the `parent` variables it inherits, then the plugin's `configured` ones. A stdio MCP server gets
/// none of the user's shell secrets, and no plugin process receives an app-owned name, whether the
/// app's environment or the plugin's own configuration supplies it.
pub(crate) fn plugin_process(
    parent: impl IntoIterator<Item = (OsString, OsString)>, configured: &[(String, String)], inherit: Inherit,
) -> Vec<(OsString, OsString)> {
    let inherited = parent.into_iter().filter(|(key, _)| match inherit {
        Inherit::Listed => key.to_str().is_some_and(plugin_inherits),
        Inherit::Plugin => true,
    });
    let configured = configured.iter().map(|(key, value)| (key.into(), value.into()));
    inherited.chain(configured).filter(|(key, _)| !key.to_str().is_some_and(app_owned)).collect()
}

/// Resolve stdio env references using exactly the inputs this child may
/// inherit. A replacement is data, even if it contains another placeholder.
pub(crate) fn expand_stdio_env(
    entries: &mut Vec<(String, String)>,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    plugin_config: &[(String, String)],
    expand_plugin: impl Fn(&str) -> String,
) {
    let listed = plugin_process(parent, plugin_config, Inherit::Listed);
    entries.retain_mut(|(_, value)| {
        let Some(resolved) = expand_value(value, &listed, &expand_plugin) else {
            return false;
        };
        *value = resolved;
        true
    });
}

fn expand_value(
    template: &str,
    listed: &[(OsString, OsString)],
    expand_plugin: &impl Fn(&str) -> String,
) -> Option<String> {
    static VARIABLE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\$\{([a-zA-Z_][a-zA-Z_0-9]*)\}").unwrap());
    let mut output = String::new();
    let mut start = 0;
    for matched in VARIABLE.captures_iter(template) {
        let name = &matched[1];
        if matches!(name, "PLUGIN_ROOT" | "PLUGIN_DATA") {
            continue;
        }
        let token = matched.get(0)?;
        let (_, value) = listed.iter().rev().find(|(key, _)| {
            let name = std::ffi::OsStr::new(name);
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key.as_os_str() == name
            }
        })?;
        output.push_str(&expand_plugin(&template[start..token.start()]));
        output.push_str(value.to_str()?);
        start = token.end();
    }
    output.push_str(&expand_plugin(&template[start..]));
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_settings_fall_back_only_to_their_own_legacy_alias() {
        for (key, alias) in [
            ("MERCURY_DATA_DIR", "HERMES_RUST_DATA_DIR"),
            ("MERCURY_BASE_URL", "HERMES_RUST_BASE_URL"),
            ("MERCURY_MODEL", "HERMES_RUST_MODEL"),
            ("MERCURY_API_KEY", "HERMES_RUST_API_KEY"),
            ("MERCURY_PROVIDER_KIND", "HERMES_RUST_PROVIDER_KIND"),
            ("MERCURY_COMMANDCODE_ZDR", "HERMES_RUST_COMMANDCODE_ZDR"),
            ("MERCURY_CLIPROXYAPI_SETTINGS", "HERMES_RUST_CLIPROXYAPI_SETTINGS"),
            ("MERCURY_MCP_URL", "HERMES_RUST_MCP_URL"),
            ("MERCURY_MCP_TOKEN", "HERMES_RUST_MCP_TOKEN"),
            ("MERCURY_GATEWAY_SERVER_TOKEN", "HERMES_RUST_GATEWAY_TOKEN"),
            ("MERCURY_GATEWAY_TOKEN", "HERMES_GATEWAY_TOKEN"),
            ("MERCURY_GATEWAY_URL", "HERMES_GATEWAY_URL"),
            ("MERCURY_DASHBOARD_SESSION_TOKEN", "HERMES_DASHBOARD_SESSION_TOKEN"),
            ("MERCURY_DASHBOARD_PUBLIC_URL", "HERMES_DASHBOARD_PUBLIC_URL"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME", "HERMES_DASHBOARD_BASIC_AUTH_USERNAME"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD", "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH", "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_TTL_SECONDS", "HERMES_DASHBOARD_BASIC_AUTH_TTL_SECONDS"),
            ("MERCURY_ANON_API_SECRET", "HERMES_ANON_API_SECRET"),
            ("MERCURY_PREVIEW_FULL_CONNECTORS", "HERMES_PREVIEW_FULL_CONNECTORS"),
            ("MERCURY_HERDR_CORE", "HERMES_HERDR_CORE"),
            ("MERCURY_PYTHON_HOST", "HERMES_PYTHON_HOST"),
            ("MERCURY_WAYLAND_IME", "HERMES_WAYLAND_IME"),
            ("MERCURY_BACKDROP", "HERMES_RUST_BACKDROP"),
            ("MERCURY_WEBVIEW_TRACE", "HERMES_RUST_WEBVIEW_TRACE"),
        ] {
            assert_eq!(legacy(key), Some(alias), "{key}");
            for new in [None, Some(""), Some("new")] {
                let value = lookup(key, |name| if name == key { new.map(Into::into) } else {
                    assert_eq!(name, alias);
                    Some("old".into())
                });
                assert_eq!(value, Some(new.unwrap_or("old").into()), "{key}");
            }
        }
        assert_eq!(legacy("MERCURY_HOME"), None);
    }

    #[test]
    fn stdio_references_see_only_this_plugins_grants_and_do_not_reparse_values() {
        let parent = [
            ("PATH", "bin"),
            ("HOME", "/home/${PATH}"),
            ("XDG_CACHE_HOME", "cache"),
            ("LANG", ""),
            ("SECRET_TOKEN", "host-only"),
            ("MERCURY_API_KEY", "app-only"),
            ("PLUGIN_CONFIG_COLOR", "different-plugin"),
        ]
        .map(|(key, value)| (key.into(), value.into()));
        let config = vec![("PLUGIN_CONFIG_COLOR".to_owned(), "blue:${PATH}".to_owned())];
        let mut entries = [
            (
                "MIXED",
                "${PLUGIN_ROOT}/${PATH}/${PLUGIN_DATA}/${config.color}/${HOME}",
            ),
            ("CACHE", "${XDG_CACHE_HOME}:${PATH}${PATH}"),
            ("EMPTY", "before${LANG}after"),
            ("EXPLICIT", "${PLUGIN_CONFIG_COLOR}"),
            ("MISSING", "${XDG_UNSET}"),
            ("SECRET", "prefix${SECRET_TOKEN}suffix"),
            ("API", "${MERCURY_API_KEY}"),
            ("UNKNOWN", "${PLUGIN_CONFIG_MISSING}"),
            ("SIBLING", "${MIXED}"),
            ("HALF", "${PATH}/${SECRET_TOKEN}"),
            ("LITERAL", "literal $PATH and ${1}"),
            ("NORMAL", "${PLUGIN_ROOT}/${config.color}"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .to_vec();
        expand_stdio_env(&mut entries, parent, &config, |s| {
            s.replace("${PLUGIN_ROOT}", "checkout")
                .replace("${PLUGIN_DATA}", "state")
                .replace("${config.color}", "blue:${PATH}")
        });
        let map = entries
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(map.len(), 6);
        assert_eq!(
            map["MIXED"],
            "checkout/bin/state/blue:${PATH}//home/${PATH}"
        );
        assert_eq!(map["CACHE"], "cache:binbin");
        assert_eq!(map["EMPTY"], "beforeafter");
        assert_eq!(map["EXPLICIT"], "blue:${PATH}");
        assert_eq!(map["LITERAL"], "literal $PATH and ${1}");
        assert_eq!(map["NORMAL"], "checkout/blue:${PATH}");
    }

    #[test]
    fn stdio_uses_platform_name_matching_and_configured_values_only() {
        let parent = [
            ("PATH".into(), "local".into()),
            ("TOKEN".into(), "outside".into()),
        ];
        let mut entries = vec![
            ("Result".into(), "${Path}".into()),
            ("Token".into(), "${TOKEN}".into()),
        ];
        expand_stdio_env(&mut entries, parent, &[], str::to_owned);
        if cfg!(windows) {
            assert_eq!(entries, [("Result".to_owned(), "local".to_owned())]);
        } else {
            assert!(entries.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_unicode_in_a_listed_value_cannot_partially_populate_stdio_env() {
        use std::os::unix::ffi::OsStringExt;
        let mut env = vec![("NAME".to_owned(), "prefix${HOME}".to_owned())];
        expand_stdio_env(
            &mut env,
            [("HOME".into(), OsString::from_vec(vec![0xff]))],
            &[],
            str::to_owned,
        );
        assert!(env.is_empty());
    }

    #[test]
    fn a_stdio_server_keeps_only_the_allowed_parent_variables_and_its_own() {
        let parent = [
            ("PATH", "/usr/bin"), ("XDG_CONFIG_HOME", "/config"), ("SystemRoot", "C:\\Windows"),
            ("path", "/lowercase"), ("MERCURY_API_KEY", "provider-key"), (legacy("MERCURY_API_KEY").unwrap(), "legacy-key"),
            ("GITHUB_TOKEN", "github-token"), ("MY_XDG_SECRET", "secret"), ("MERCURY_CLIPROXYAPI_SETTINGS", "{}"),
            ("LANG", "C.UTF-8"),
        ].map(|(key, value)| (OsString::from(key), OsString::from(value)));
        let configured = [("PLUGIN_ROOT".to_owned(), "/plugin".to_owned()), ("LANG".to_owned(), "en_US.UTF-8".to_owned())];
        let env = plugin_process(parent, &configured, Inherit::Listed);
        let value = |key: &str| env.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.to_str().unwrap());
        assert_eq!(value("PATH"), Some("/usr/bin"));
        assert_eq!(value("XDG_CONFIG_HOME"), Some("/config"));
        assert_eq!(value("SystemRoot"), Some("C:\\Windows"));
        assert_eq!(value("path").is_some(), cfg!(windows));
        assert_eq!(value("PLUGIN_ROOT"), Some("/plugin"));
        assert_eq!(value("LANG"), Some("en_US.UTF-8"), "the plugin's own value is applied last");
        for name in ["MERCURY_API_KEY", legacy("MERCURY_API_KEY").unwrap(), "GITHUB_TOKEN", "MY_XDG_SECRET", "MERCURY_CLIPROXYAPI_SETTINGS"] {
            assert!(value(name).is_none(), "{name}");
        }
    }

    #[test]
    fn no_plugin_process_receives_an_app_owned_name_from_the_app_or_its_own_configuration() {
        let reserved: Vec<&str> = ["MERCURY_API_KEY", crate::cliproxyapi::SETTINGS_ENV].into_iter()
            .flat_map(|name| [name, legacy(name).unwrap()]).collect();
        for inherit in [Inherit::Listed, Inherit::Plugin] {
            for name in &reserved {
                for spelling in [name.to_string(), name.to_ascii_lowercase()] {
                    let parent = [(OsString::from(&spelling), OsString::from("from the app"))];
                    let configured = [(spelling.clone(), "configured".to_owned()), ("PLUGIN_SETTING".to_owned(), "kept".to_owned())];
                    let env = plugin_process(parent, &configured, inherit);
                    let values: Vec<_> = env.iter().filter(|(key, _)| *key == spelling.as_str()).map(|(_, value)| value.to_str().unwrap()).collect();
                    // Another case names the same variable only on Windows; elsewhere it is the plugin's own.
                    if spelling == *name || cfg!(windows) {
                        assert!(values.is_empty(), "{spelling}: {values:?}");
                    } else {
                        assert_eq!(values.last(), Some(&"configured"), "{spelling}");
                    }
                    assert!(env.contains(&("PLUGIN_SETTING".into(), "kept".into())), "{spelling}");
                }
            }
        }
    }

    #[test]
    fn python_plugin_code_keeps_the_environment_except_the_app_credential() {
        let parent = [
            ("PATH", "/usr/bin"), ("TAVILY_API_KEY", "plugin-key"), ("MERCURY_API_KEY", "provider-key"),
            (legacy("MERCURY_API_KEY").unwrap(), "legacy-key"), ("MERCURY_CLIPROXYAPI_SETTINGS", "{}"), (legacy("MERCURY_CLIPROXYAPI_SETTINGS").unwrap(), "{}"),
            ("mercury_api_key", "other-case"), ("MERCURY_API_KEY_FILE", "/key"), ("LANG", "C.UTF-8"),
        ].map(|(key, value)| (OsString::from(key), OsString::from(value)));
        let configured = [("LANG".to_owned(), "en_US.UTF-8".to_owned())];
        let env = plugin_process(parent, &configured, Inherit::Plugin);
        let value = |key: &str| env.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.to_str().unwrap());
        assert_eq!(value("PATH"), Some("/usr/bin"));
        assert_eq!(value("TAVILY_API_KEY"), Some("plugin-key"), "a tool's requires_env name resolves");
        assert_eq!(value("MERCURY_API_KEY_FILE"), Some("/key"), "only the exact names are the app's");
        assert_eq!(value("mercury_api_key").is_none(), cfg!(windows));
        assert_eq!(value("LANG"), Some("en_US.UTF-8"), "the plugin's own value is applied last");
        for owned in ["MERCURY_API_KEY", legacy("MERCURY_API_KEY").unwrap(), "MERCURY_CLIPROXYAPI_SETTINGS", legacy("MERCURY_CLIPROXYAPI_SETTINGS").unwrap()] {
            assert_eq!(value(owned), None, "{owned}");
        }
    }

    #[test]
    fn provider_validation_checks_the_selected_value() {
        const CHILD: &str = "MERCURY_TEST_PROVIDER_VALIDATION";
        if let Ok(expected) = std::env::var(CHILD) {
            let result = validate_provider();
            if expected.contains("MERCURY_PROVIDER_KIND") {
                assert_eq!(crate::Config::from_profile_env(None).kind, crate::ProviderKind::Unavailable);
            }
            if expected == "valid" {
                result.unwrap();
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&expected), "{error}");
            }
            return;
        }
        for (key, value, expected) in [
            ("MERCURY_PROVIDER_KIND", "commandcode", "valid"),
            ("MERCURY_PROVIDER_KIND", "unknown", "Invalid MERCURY_PROVIDER_KIND"),
            ("MERCURY_PROVIDER_KIND", "  ", "Invalid MERCURY_PROVIDER_KIND"),
            #[cfg(any(unix, windows))]
            ("MERCURY_PROVIDER_KIND", "<non-unicode>", "MERCURY_PROVIDER_KIND must contain valid Unicode"),
            ("MERCURY_COMMANDCODE_ZDR", " true ", "valid"),
            ("MERCURY_COMMANDCODE_ZDR", "sometimes", "Invalid MERCURY_COMMANDCODE_ZDR"),
            ("MERCURY_BASE_URL", "https://example.test/v1", "valid"),
            ("MERCURY_BASE_URL", "  ", "MERCURY_BASE_URL must not be empty"),
            ("MERCURY_BASE_URL", "file:///invalid", "Invalid MERCURY_BASE_URL"),
            ("MERCURY_BASE_URL", "not a URL", "Invalid MERCURY_BASE_URL"),
        ] {
            let raw = match value {
                #[cfg(unix)]
                "<non-unicode>" => <OsString as std::os::unix::ffi::OsStringExt>::from_vec(vec![0xff]),
                #[cfg(windows)]
                "<non-unicode>" => <OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800]),
                _ => OsString::from(value),
            };
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "environment::tests::provider_validation_checks_the_selected_value"])
                .env(CHILD, expected)
                .env("MERCURY_API_KEY", "")
                .env("MERCURY_MODEL", "")
                .env("MERCURY_PROVIDER_KIND", "auto")
                .env("MERCURY_COMMANDCODE_ZDR", "off")
                .env("MERCURY_BASE_URL", "http://127.0.0.1:1")
                .env(legacy(key).unwrap(), "invalid-legacy")
                .env(key, raw)
                .output().unwrap();
            assert!(child.status.success(), "{key}={value}: {}{}", String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr));
        }
    }
}
