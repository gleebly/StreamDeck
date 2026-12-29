//! The messages between the page and the app. The page sends one JSON request per `window.ipc.postMessage` (a typed
//! `UiEnvelope`, refused whole when it is anything else); the app answers with one JSON message, which reaches the
//! page as a JSON *string* parsed there (`js_delivery`), so no text from the host or a file is ever run as script.

use crate::diagnostics;
use crate::ipc_client::{Backend, DisconnectTarget};
use crate::model::{ConfigPatch, DeviceKindParam};
use crate::service::{self, ServiceAction};
use serde::Deserialize;

/// The longest message the page may send; real ones are well under 1 KiB.
pub const MAX_UI_MESSAGE: usize = 64 * 1024;

/// A request from the page.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiRequest {
    Refresh {},
    UpdateConfig {
        patch: ConfigPatch,
    },
    CheckUpdate {},
    ApplyUpdate {},
    RenameDevice {
        kind: DeviceKindParam,
        id: String,
        name: String,
    },
    RemoveDevice {
        kind: DeviceKindParam,
        id: String,
    },
    DisconnectSession {
        target: DisconnectTarget,
    },
    CancelPairing {
        kind: DeviceKindParam,
        peer_ip: String,
    },
    Service {
        action: ServiceAction,
    },
    SetAutostart {
        enabled: bool,
    },
    Diagnostics {},
    DiagReport {},
    Qr {
        url: String,
    },
    Logs {
        lines: usize,
    },
}

impl UiRequest {
    /// Whether it changes something, so that the page should see a fresh state right after.
    pub fn changes_state(&self) -> bool {
        !matches!(
            self,
            Self::Refresh {} | Self::Diagnostics {} | Self::DiagReport {} | Self::Qr { .. } | Self::Logs { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiEnvelope {
    pub id: u32,
    pub req: UiRequest,
}

/// The page's message, or why it is refused (with its id, when that much could be read).
pub fn parse_message(body: &str) -> Result<UiEnvelope, (u32, String)> {
    if body.len() > MAX_UI_MESSAGE {
        return Err((0, "the request is too long".into()));
    }
    serde_json::from_str(body).map_err(|e| {
        let id = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("id")?.as_u64())
            .and_then(|id| u32::try_from(id).ok())
            .unwrap_or(0);
        (id, format!("bad request: {e}"))
    })
}

/// An id the host could know a device by: 16 or 64 hex characters.
fn valid_device_id(id: &str) -> bool {
    matches!(id.len(), 16 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Carries out `req` and gives its answer's `data`.
pub fn dispatch(backend: &Backend, req: UiRequest) -> anyhow::Result<serde_json::Value> {
    use serde_json::json;
    Ok(match req {
        UiRequest::Refresh {} => serde_json::to_value(backend.snapshot())?,
        UiRequest::UpdateConfig { patch } => serde_json::to_value(backend.update_config(&patch)?)?,
        UiRequest::CheckUpdate {} => serde_json::to_value(backend.check_update()?)?,
        UiRequest::ApplyUpdate {} => backend.apply_update()?,
        UiRequest::RenameDevice { kind, id, name } => {
            anyhow::ensure!(valid_device_id(&id), "not a device id");
            json!({ "renamed": backend.rename_device(kind, &id, &name)? })
        }
        UiRequest::RemoveDevice { kind, id } => {
            anyhow::ensure!(valid_device_id(&id), "not a device id");
            json!({ "removed": backend.remove_device(kind, &id)? })
        }
        UiRequest::DisconnectSession { target } => backend.disconnect_session(target)?,
        UiRequest::CancelPairing { kind, peer_ip } => {
            json!({ "cancelled": backend.cancel_pairing(kind, &peer_ip)? })
        }
        UiRequest::Service { action } => {
            service::control(action)?;
            json!({ "done": true })
        }
        UiRequest::SetAutostart { enabled } => {
            service::set_autostart(enabled)?;
            json!({ "autostart": enabled })
        }
        UiRequest::Diagnostics {} => {
            let snapshot = backend.snapshot();
            let checks = diagnostics::full_checks(&backend.diag_input(&snapshot));
            json!({ "summary": diagnostics::summarize(&checks), "checks": checks })
        }
        UiRequest::DiagReport {} => {
            let snapshot = backend.snapshot();
            let checks = diagnostics::full_checks(&backend.diag_input(&snapshot));
            let logs = diagnostics::read_recent_logs(60);
            let report = diagnostics::build_report(
                &snapshot.state.effective_host_name,
                snapshot.host_online,
                snapshot.state.version.as_deref(),
                &checks,
                &logs,
            );
            json!({ "report": report })
        }
        UiRequest::Qr { url } => {
            let snapshot = backend.snapshot();
            anyhow::ensure!(
                snapshot.web_urls.iter().any(|allowed| allowed == &url),
                "unknown link"
            );
            let svg = crate::qr::svg_for(&url)?;
            json!({ "url": url, "svg": svg })
        }
        UiRequest::Logs { lines } => {
            let path = diagnostics::host_log_path().map(|p| p.display().to_string());
            json!({ "path": path, "lines": diagnostics::read_recent_logs(lines) })
        }
    })
}

/// The answer to request `id`, as one JSON message.
pub fn reply_message(id: u32, result: anyhow::Result<serde_json::Value>) -> String {
    match result {
        Ok(data) => serde_json::json!({ "type": "reply", "id": id, "ok": true, "data": data }),
        Err(e) => {
            serde_json::json!({ "type": "reply", "id": id, "ok": false, "error": format!("{e:#}") })
        }
    }
    .to_string()
}

/// A fresh state pushed to the page.
pub fn snapshot_message(snapshot: &crate::ipc_client::AppSnapshot) -> serde_json::Result<String> {
    Ok(serde_json::json!({ "type": "snapshot", "data": snapshot }).to_string())
}

/// The script that hands `message` (JSON) to the page: the JSON is encoded once more as a JS string literal and parsed
/// there, so whatever it holds stays data.
pub fn js_delivery(message: &str) -> String {
    // A JSON string is a valid JS string literal once U+2028 and U+2029 (allowed raw in JSON) are escaped too.
    let literal = serde_json::Value::String(message.to_string())
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!("window.__streamdeck && window.__streamdeck.receive(JSON.parse({literal}));")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_request() {
        let ok = |s: &str| parse_message(s).unwrap();
        assert_eq!(
            ok(r#"{"id":1,"req":{"cmd":"refresh"}}"#),
            UiEnvelope {
                id: 1,
                req: UiRequest::Refresh {}
            }
        );
        assert_eq!(
            ok(r#"{"id":2,"req":{"cmd":"update_config","patch":{"codec":"av1"}}}"#).req,
            UiRequest::UpdateConfig {
                patch: ConfigPatch {
                    codec: Some("av1".into()),
                    ..ConfigPatch::default()
                }
            }
        );
        assert_eq!(
            ok(r#"{"id":3,"req":{"cmd":"service","action":"restart"}}"#).req,
            UiRequest::Service {
                action: ServiceAction::Restart
            }
        );
        assert_eq!(
            ok(r#"{"id":4,"req":{"cmd":"logs","lines":200}}"#).req,
            UiRequest::Logs { lines: 200 }
        );
        assert_eq!(
            ok(r#"{"id":5,"req":{"cmd":"cancel_pairing","kind":"native","peer_ip":"192.168.5.21"}}"#).req,
            UiRequest::CancelPairing { kind: DeviceKindParam::Native, peer_ip: "192.168.5.21".into() }
        );
        assert!(
            !ok(r#"{"id":6,"req":{"cmd":"diagnostics"}}"#)
                .req
                .changes_state()
        );
        assert!(
            ok(r#"{"id":7,"req":{"cmd":"set_autostart","enabled":true}}"#)
                .req
                .changes_state()
        );
        for (body, expected) in [
            (
                r#"{"id":8,"req":{"cmd":"check_update"}}"#,
                UiRequest::CheckUpdate {},
            ),
            (
                r#"{"id":9,"req":{"cmd":"apply_update"}}"#,
                UiRequest::ApplyUpdate {},
            ),
        ] {
            let request = ok(body).req;
            assert_eq!(request, expected);
            assert!(request.changes_state());
        }
    }

    #[test]
    fn refuses_anything_else_and_keeps_the_id_when_it_can() {
        for (bad, id) in [
            ("", 0),
            ("[]", 0),
            (r#"{"id":9,"req":{"cmd":"shell","line":"rm -rf /"}}"#, 9),
            (r#"{"id":9,"req":{"cmd":"refresh","x":1}}"#, 9),
            (
                r#"{"id":9,"req":{"cmd":"check_update","url":"https://example.org/"}}"#,
                9,
            ),
            (r#"{"id":9,"req":{"cmd":"apply_update","force":true}}"#, 9),
            (r#"{"id":9,"req":{"cmd":"service","action":"reload"}}"#, 9),
            (
                r#"{"id":9,"req":{"cmd":"update_config","patch":{"psk":"x"}}}"#,
                9,
            ),
            (r#"{"id":9,"req":{"cmd":"logs","lines":-1}}"#, 9),
            (r#"{"id":9,"extra":true,"req":{"cmd":"refresh"}}"#, 9),
            (r#"{"id":-1,"req":{"cmd":"refresh"}}"#, 0),
        ] {
            let (got, _) = parse_message(bad).unwrap_err();
            assert_eq!(got, id, "{bad}");
        }
        let long = format!(
            r#"{{"id":1,"req":{{"cmd":"refresh"}},"pad":"{}"}}"#,
            "x".repeat(MAX_UI_MESSAGE)
        );
        assert_eq!(
            parse_message(&long).unwrap_err().1,
            "the request is too long"
        );
    }

    #[test]
    fn device_ids_are_checked_before_anything_is_asked() {
        assert!(valid_device_id("0123456789abcdef") && valid_device_id(&"a".repeat(64)));
        for bad in [
            "",
            "0123",
            "../../../etc/passwd",
            "0123456789abcdeg",
            &"a".repeat(32),
        ] {
            assert!(!valid_device_id(bad), "{bad}");
        }
    }

    #[test]
    fn deliveries_are_data_not_script() {
        let hostile = r#"{"name":"\"));alert(1);//</script>","x":"\u2028"}"#;
        let message = serde_json::json!({ "type": "snapshot", "data": { "name": hostile, "sep": "a\u{2028}b\u{2029}c" } }).to_string();
        let js = js_delivery(&message);
        let prefix = "window.__streamdeck && window.__streamdeck.receive(JSON.parse(";
        assert!(js.starts_with(prefix) && js.ends_with("));"));
        let literal = &js[prefix.len()..js.len() - 3];
        assert!(!literal.contains('\u{2028}') && !literal.contains('\u{2029}'));
        // The literal is one JSON string whose value is exactly the message.
        let back: String = serde_json::from_str(literal).unwrap();
        assert_eq!(back, message);
        assert!(literal.starts_with('"') && literal.ends_with('"'));
        // Every quote inside is escaped: the literal cannot end early.
        let inner = &literal[1..literal.len() - 1];
        let mut escaped = false;
        for c in inner.chars() {
            assert!(escaped || c != '"', "an unescaped quote in {inner}");
            escaped = !escaped && c == '\\';
        }
    }

    #[test]
    fn replies_carry_their_id() {
        let ok: serde_json::Value =
            serde_json::from_str(&reply_message(7, Ok(serde_json::json!({"a": 1})))).unwrap();
        assert_eq!(
            (ok["type"].as_str(), ok["id"].as_u64(), ok["ok"].as_bool()),
            (Some("reply"), Some(7), Some(true))
        );
        let err: serde_json::Value =
            serde_json::from_str(&reply_message(8, Err(anyhow::anyhow!("no")))).unwrap();
        assert_eq!(
            (err["ok"].as_bool(), err["error"].as_str()),
            (Some(false), Some("no"))
        );
    }
}
