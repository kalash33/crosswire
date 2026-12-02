//! Helpers for the loopback REST + WebSocket API listener that `serve`
//! composes alongside the proxy: binding it, loading the persisted scope,
//! intercept rules and match-and-replace rules, and delivering the one-time
//! bootstrap token out of band.

use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;

use crosswire_api::{RulesDto, RulesState, SETTING_MATCH_REPLACE};
use crosswire_proxy::InterceptRules;
use crosswire_scope::Scope;
use crosswire_store::Control;
use tokio::net::TcpListener;

use crate::error::CliError;

/// The settings key holding the serialized project scope (`Scope` as JSON).
pub(crate) const SETTING_SCOPE: &str = "scope";

/// The settings key holding the intercept rules (the API's `RulesDto` as
/// JSON, written by `PUT /intercept/rules`).
pub(crate) const SETTING_INTERCEPT_RULES: &str = "intercept_rules";

/// The settings key holding the proxy's bound address, written by `serve` at
/// startup so `crosswire browser` can find it.
pub(crate) const SETTING_PROXY_BIND: &str = "proxy_bind";

/// The settings key holding strict scope enforcement (persisted by the API's
/// `PUT /settings/enforce_scope_strictly`).
pub(crate) const SETTING_ENFORCE_STRICT: &str = "enforce_scope_strictly";

/// Reads the persisted strict-enforcement setting (default `false` when unset
/// or unparseable).
pub(crate) fn load_enforce_strict(control: &Control) -> Result<bool, CliError> {
    let raw = control
        .setting_get(SETTING_ENFORCE_STRICT)
        .map_err(|e| CliError::runtime("reading the strict-enforcement setting", e))?;
    Ok(raw.as_deref() == Some("true"))
}

/// Loads the persisted scope, falling back to the empty scope when nothing is
/// stored or the stored value does not parse (a warning is logged then).
pub(crate) fn load_scope(control: &Control) -> Result<Scope, CliError> {
    let raw = control
        .setting_get(SETTING_SCOPE)
        .map_err(|e| CliError::runtime("reading the stored scope", e))?;
    match raw {
        Some(json) => match serde_json::from_str::<Scope>(&json) {
            Ok(scope) => Ok(scope),
            Err(e) => {
                tracing::warn!(error = %e, "the stored scope did not parse; starting with an empty scope");
                Ok(Scope::default())
            }
        },
        None => Ok(Scope::default()),
    }
}

/// Loads the persisted intercept rules, falling back to the defaults when
/// nothing is stored or the stored value does not parse or names an unknown
/// spelling (a warning is logged then). Rule fields the stored value lacks
/// (a value written before they existed) take their defaults.
pub(crate) fn load_intercept_rules(control: &Control) -> Result<InterceptRules, CliError> {
    let raw = control
        .setting_get(SETTING_INTERCEPT_RULES)
        .map_err(|e| CliError::runtime("reading the stored intercept rules", e))?;
    let Some(json) = raw else {
        return Ok(InterceptRules::default());
    };
    let parsed = serde_json::from_str::<RulesDto>(&json)
        .map_err(|e| e.to_string())
        .and_then(|dto| dto.into_rules().map_err(|e| e.message));
    match parsed {
        Ok(rules) => Ok(rules),
        Err(error) => {
            tracing::warn!(%error, "the stored intercept rules did not load; starting with the default rules");
            Ok(InterceptRules::default())
        }
    }
}

/// Loads the persisted match-and-replace rules (the `match_replace`
/// setting). Nothing stored gives an empty set with the master switch off; a
/// value that does not parse or compile gives the same empty set plus a load
/// error that `GET /api/v1/rules` reports, and the stored value is kept as is
/// (a warning naming neither the value nor the rules is logged).
pub(crate) fn load_rules(control: &Control) -> Result<RulesState, CliError> {
    let raw = control
        .setting_get(SETTING_MATCH_REPLACE)
        .map_err(|e| CliError::runtime("reading the stored match-and-replace rules", e))?;
    Ok(RulesState::load(raw.as_deref()))
}

/// Binds the API listener. A non-loopback bind prints a warning to stderr and
/// binds anyway (spec §11.2); the API itself still serves only `localhost` and
/// `127.0.0.1` hosts.
pub(crate) async fn bind_api(bind: SocketAddr) -> Result<(TcpListener, SocketAddr), CliError> {
    if !bind.ip().is_loopback() {
        eprintln!("warning: the API should stay on loopback");
    }
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|e| CliError::runtime(&format!("could not bind the API listener {bind}"), e))?;
    let addr = listener
        .local_addr()
        .map_err(|e| CliError::runtime("reading the API listener address", e))?;
    Ok((listener, addr))
}

/// The one-time bootstrap URL the web UI opens to exchange the token for a
/// session. The token lives only in the fragment, which browsers never send.
pub(crate) fn bootstrap_url(port: u16, token: &str) -> String {
    format!("http://localhost:{port}/#bootstrap={token}")
}

/// Delivers the bootstrap URL and returns the stdout line to print for it.
///
/// With `--bootstrap-file` the URL (with the token) is written to a 0600 file
/// and the returned line names only the path — never the token. Otherwise the
/// returned line is the URL itself, printed on stdout exactly once.
pub(crate) fn deliver_bootstrap(
    bootstrap_file: Option<&Path>,
    url: &str,
) -> Result<String, CliError> {
    match bootstrap_file {
        Some(path) => {
            write_private(path, url)
                .map_err(|e| CliError::runtime(&format!("writing {}", path.display()), e))?;
            Ok(format!(
                "bootstrap url written to {} (valid for 60 s)",
                path.display()
            ))
        }
        None => Ok(format!("open {url} within 60 s")),
    }
}

/// Writes `contents` to `path` with 0600 permissions (owner read/write only).
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    // Set the mode explicitly too: `mode` only applies when the file is
    // created, and the file may have pre-existed with looser permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosswire_store::{Project, Store, StoreConfig};

    fn temp_store() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let project = Project::open_or_create(&tmp.path().join("proj")).unwrap();
        let store = Store::open(project, StoreConfig::default()).unwrap();
        (tmp, store)
    }

    #[test]
    fn load_enforce_strict_reads_the_setting() {
        let (_tmp, store) = temp_store();
        let control = store.control().unwrap();
        // Absent → false.
        assert!(!load_enforce_strict(&control).unwrap());
        // "true" → true.
        control.setting_put(SETTING_ENFORCE_STRICT, "true").unwrap();
        assert!(load_enforce_strict(&control).unwrap());
        // "false" → false.
        control
            .setting_put(SETTING_ENFORCE_STRICT, "false")
            .unwrap();
        assert!(!load_enforce_strict(&control).unwrap());
        drop(control);
        store.close().unwrap();
    }

    #[test]
    fn load_intercept_rules_round_trips_and_falls_back() {
        let (_tmp, store) = temp_store();
        let control = store.control().unwrap();
        // Absent → defaults.
        assert_eq!(
            load_intercept_rules(&control).unwrap(),
            InterceptRules::default()
        );
        // A stored RulesDto round-trips.
        let rules = InterceptRules {
            skip_extensions: vec!["svg".into()],
            hold_responses: true,
            ..InterceptRules::default()
        };
        control
            .setting_put(
                SETTING_INTERCEPT_RULES,
                &serde_json::to_string(&RulesDto::from(rules.clone())).unwrap(),
            )
            .unwrap();
        assert_eq!(load_intercept_rules(&control).unwrap(), rules);
        // A 0.1.x-shaped value (no response fields) gets their defaults.
        control
            .setting_put(
                SETTING_INTERCEPT_RULES,
                r#"{"skip_extensions":[],"skip_out_of_scope":false,"overflow":"forward-oldest","on_timeout":"forward"}"#,
            )
            .unwrap();
        let old = load_intercept_rules(&control).unwrap();
        assert!(!old.skip_out_of_scope);
        assert!(!old.hold_responses);
        assert_eq!(
            old.skip_mime_types,
            InterceptRules::default().skip_mime_types
        );
        // Not JSON, or an unknown spelling → defaults.
        for bad in [
            "{not json",
            r#"{"skip_extensions":[],"skip_out_of_scope":true,"overflow":"x","on_timeout":"forward"}"#,
            r#"{"skip_extensions":[],"skip_out_of_scope":true,"overflow":"forward-newest","on_timeout":"forward","response_on_timeout":"respond-504"}"#,
        ] {
            control.setting_put(SETTING_INTERCEPT_RULES, bad).unwrap();
            assert_eq!(
                load_intercept_rules(&control).unwrap(),
                InterceptRules::default(),
                "{bad}"
            );
        }
        drop(control);
        store.close().unwrap();
    }

    #[test]
    fn load_scope_round_trips_through_the_setting() {
        let (_tmp, store) = temp_store();
        let control = store.control().unwrap();
        // Absent → empty.
        assert_eq!(load_scope(&control).unwrap(), Scope::default());
        // A serialized scope round-trips.
        let scope: Scope = serde_json::from_str(
            r#"{"include":[{"host":{"type":"exact","value":"a.test"}}],"exclude":[]}"#,
        )
        .unwrap();
        control
            .setting_put(SETTING_SCOPE, &serde_json::to_string(&scope).unwrap())
            .unwrap();
        assert_eq!(load_scope(&control).unwrap(), scope);
        drop(control);
        store.close().unwrap();
    }
}
