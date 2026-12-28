//! What the desktop app shows, as it goes to the WebView. Every type here is built field by field from what the host
//! (or its files) gave, so a secret the host keeps (`devices.json` keys, the shared PSK, browser token hashes) has no
//! field to land in: a device's `key` is dropped when it is read, never copied.

use serde::{Deserialize, Deserializer, Serialize};

/// The host's settings, as `crates/streamdeck-host/src/config.rs` `HostConfig` serializes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfigView {
    pub web_enabled: bool,
    pub virtual_display: bool,
    pub virtual_size: (u32, u32),
    pub host_name: Option<String>,
    pub web_port: u16,
    pub monitor: Option<String>,
    pub codec: String,
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub audio_enabled: bool,
    pub input_enabled: bool,
    pub discoverable: bool,
}

/// A partial change to the settings; fields left out stay as they are. The host's `ConfigPatch`, field for field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_display: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_size: Option<(u32, u32)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bitrate_kbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_bitrate_kbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discoverable: Option<bool>,
}

impl ConfigPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The Deck's session (`DeckSessionInfo` in the host).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeckSession {
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub peer: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub fps: u32,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub started_at_unix: u64,
    #[serde(default)]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub rtt_ms: f32,
    #[serde(default)]
    pub loss_pct: f32,
    #[serde(default)]
    pub capture_mode: Option<String>,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub window_attached: Option<bool>,
    #[serde(default)]
    pub audio_isolated: Option<bool>,
}

/// The browser's session (`ActiveWebSessionInfo` in the host), without the token hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSession {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_name: String,
    #[serde(default)]
    pub peer: String,
    #[serde(default)]
    pub started_at_unix: u64,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub fps: u32,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub kbps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKindParam {
    Native,
    Browser,
}

/// A six-digit code waiting on the PC for a Deck (`native`) or a browser to type in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairing {
    pub kind: DeviceKindParam,
    pub peer_ip: String,
    pub code: String,
    pub expires_in_secs: u64,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub device_kind: Option<String>,
}

impl PendingPairing {
    /// A code is six digits and an address an address; anything else from the host is left out rather than shown.
    fn is_sane(&self) -> bool {
        self.code.len() == 6
            && self.code.bytes().all(|b| b.is_ascii_digit())
            && self.peer_ip.parse::<std::net::IpAddr>().is_ok()
            && self.expires_in_secs <= 3600
    }
}

/// What the host is doing now. Offline, everything here is empty but `endpoints`, which the app works out itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeView {
    #[serde(default)]
    pub web_running: bool,
    #[serde(default)]
    pub web_port: Option<u16>,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default)]
    pub monitors: Vec<String>,
    #[serde(default)]
    pub active_monitor: Option<String>,
    #[serde(default)]
    pub virtual_fallback_active: bool,
    #[serde(default, deserialize_with = "lenient_option")]
    pub deck_session: Option<DeckSession>,
    #[serde(default, deserialize_with = "lenient_option")]
    pub web_session: Option<WebSession>,
    #[serde(default, deserialize_with = "pending_list")]
    pub pending_pairings: Vec<PendingPairing>,
}

/// The host as `get_state` reports it (offline: as its files say).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostState {
    #[serde(default)]
    pub host_name: Option<String>,
    #[serde(default)]
    pub effective_host_name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub uptime_secs: Option<u64>,
    #[serde(default = "default_udp_port")]
    pub udp_port: u16,
    pub config: HostConfigView,
    #[serde(default)]
    pub runtime: RuntimeView,
}

/// The host's default UDP port (`--port`).
pub const DEFAULT_UDP_PORT: u16 = 47998;

fn default_udp_port() -> u16 {
    DEFAULT_UDP_PORT
}

/// A paired Deck or desktop client: never its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDeviceView {
    pub id: String,
    pub name: String,
    #[serde(default = "other_kind")]
    pub kind: String,
    #[serde(default)]
    pub paired_at: u64,
    #[serde(default)]
    pub last_seen_at: u64,
    #[serde(default)]
    pub last_addr: Option<String>,
    #[serde(default)]
    pub connected: bool,
}

fn other_kind() -> String {
    "other".into()
}

/// A paired browser or TV: its 16-character id, never the hash of its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserDeviceView {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub paired_at: u64,
    #[serde(default)]
    pub connected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceList {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub native: Vec<NativeDeviceView>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub browser: Vec<BrowserDeviceView>,
}

/// Entries that do not read as `T` are left out, so one odd entry from a newer host does not hide the rest.
fn lenient_vec<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

fn lenient_option<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()))
}

fn pending_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PendingPairing>, D::Error> {
    Ok(lenient_vec::<D, PendingPairing>(d)?
        .into_iter()
        .filter(PendingPairing::is_sane)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_serializes_only_what_it_changes() {
        let patch = ConfigPatch {
            web_port: Some(48000),
            monitor: Some(String::new()),
            ..ConfigPatch::default()
        };
        assert_eq!(
            serde_json::to_string(&patch).unwrap(),
            r#"{"web_port":48000,"monitor":""}"#
        );
        assert!(ConfigPatch::default().is_empty());
        assert!(
            serde_json::from_str::<ConfigPatch>(r#"{"web_prot":1}"#).is_err(),
            "typos are refused"
        );
        assert!(
            serde_json::from_str::<ConfigPatch>(r#"{"web_port":70000}"#).is_err(),
            "out of u16 range"
        );
    }

    #[test]
    fn legacy_deck_session_has_no_isolation_status() {
        let runtime: RuntimeView = serde_json::from_str(
            r#"{"deck_session":{"device_name":"Deck","width":1280,"height":800}}"#,
        )
        .unwrap();
        let deck = runtime.deck_session.unwrap();
        assert_eq!(deck.device_name, "Deck");
        assert_eq!(deck.capture_mode, None);
        assert_eq!(deck.app_name, None);
        assert_eq!(deck.window_attached, None);
        assert_eq!(deck.audio_isolated, None);
    }

    #[test]
    fn isolated_deck_session_preserves_explicit_audio_and_window_state() {
        let runtime: RuntimeView = serde_json::from_value(serde_json::json!({
            "deck_session": {
                "capture_mode": "isolated_app",
                "app_name": "Game <Demo>",
                "window_attached": true,
                "audio_isolated": false
            }
        }))
        .unwrap();
        let deck = runtime.deck_session.unwrap();
        assert_eq!(deck.capture_mode.as_deref(), Some("isolated_app"));
        assert_eq!(deck.app_name.as_deref(), Some("Game <Demo>"));
        assert_eq!(deck.window_attached, Some(true));
        assert_eq!(deck.audio_isolated, Some(false));
    }

    #[test]
    fn odd_pending_pairings_and_devices_are_left_out() {
        let runtime: RuntimeView = serde_json::from_value(serde_json::json!({
            "pending_pairings": [
                {"kind":"browser","peer_ip":"192.168.5.30","code":"123456","expires_in_secs":299},
                {"kind":"native","peer_ip":"192.168.5.31","code":"<b>12</b>","expires_in_secs":299},
                {"kind":"usb","peer_ip":"192.168.5.32","code":"123456","expires_in_secs":299},
                {"kind":"native","peer_ip":"not an ip","code":"654321","expires_in_secs":299},
                {"kind":"native","peer_ip":"fe80::1","code":"654321","expires_in_secs":120,
                 "device_name":"Deck","device_kind":"steam_deck"}
            ],
            "deck_session": {"weird": true, "width": "wide"},
        }))
        .unwrap();
        let ips: Vec<_> = runtime
            .pending_pairings
            .iter()
            .map(|p| p.peer_ip.as_str())
            .collect();
        assert_eq!(ips, ["192.168.5.30", "fe80::1"]);
        assert_eq!(
            runtime.deck_session, None,
            "a session that does not read is not shown"
        );

        let list: DeviceList = serde_json::from_value(serde_json::json!({
            "native": [{"id":"0123456789abcdef","name":"Deck","kind":"steam_deck","key":"f".repeat(64)}, {"name":"x"}],
            "browser": [{"id":"abcdef0123456789","hash":"a".repeat(64),"name":"TV","paired_at":5}],
        }))
        .unwrap();
        assert_eq!(list.native.len(), 1);
        let text = serde_json::to_string(&list).unwrap();
        assert!(
            !text.contains("key") && !text.contains("hash") && !text.contains(&"f".repeat(64)),
            "{text}"
        );
    }
}
