//! Per-task options (docs/development-plan.md appendix B). Every field is optional: unset ones
//! follow the global settings ([`crate::EngineConfig`]) at the time the task runs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TaskOptions {
    /// The name the user chose; otherwise the engine names the file from the server's answer.
    pub file_name: Option<String>,
    /// Connections for this task (1–64).
    pub connections: Option<u32>,
    /// Tune the number of connections while it runs. Unset: tuned when the settings say so and
    /// the task sets no number.
    pub auto_connections: Option<bool>,
    /// Bytes per second; `None` is unlimited (the global limit still applies).
    pub speed_limit: Option<u64>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    /// `Cookie` header value (from the browser extension, Phase 2).
    pub cookies: Option<String>,
    /// Extra request headers.
    pub headers: BTreeMap<String, String>,
    pub proxy: Option<ProxyConfig>,
    /// BitTorrent: indices of the files to download, in the torrent's order (`None`: all).
    pub only_files: Option<Vec<usize>>,
    /// BitTorrent: keep seeding until stopped, ignoring the global seeding switch, ratio and time
    /// limits (set when the user starts seeding a finished torrent again; cleared when seeding
    /// stops).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_seeding: bool,
    /// What to do when the file name is taken, for this task (the answer to
    /// `ConflictPolicy::Ask`); unset: as the settings say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<crate::ConflictPolicy>,
    /// The account: FTP (anonymous without one), or HTTP when the server asks for one (Basic or
    /// Digest). A password in the link moves here when the task is added, so it is stored
    /// sealed rather than in the link.
    pub username: Option<String>,
    pub password: Option<String>,
    /// FTP: active mode (the server connects back) instead of passive.
    pub ftp_active: Option<bool>,
    /// FTPS: accept a certificate that does not verify (self-signed servers).
    pub insecure_tls: Option<bool>,
    /// The value the finished file should have (HTTP and FTP; a torrent checks its own pieces).
    /// Checked when the download finishes: a mismatch keeps the file and says so
    /// (`ErrorCode::ChecksumMismatch`).
    pub checksum: Option<crate::Checksum>,
    /// HTTP(S): other addresses of the same file. The connections are spread over them and the
    /// link; one that serves another file, refuses ranges or fails is left out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// HTTP(S): the sound of a video whose link has only the picture (a site's DASH streams, as
    /// the browser extension finds them). Both are downloaded and joined into one MP4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_source: Option<String>,
    /// HTTP(S): of a master HLS playlist, the variant to download (its playlist's address, as the
    /// browser extension offered it); unset, or not one of the master's: the highest bandwidth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hls_variant: Option<String>,
    /// HTTP(S): the file is the answer to a form (a download behind a security code, an
    /// export): the request is this POST instead of a GET. One connection, no resuming (see
    /// [`PostData`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<PostData>,
}

/// What a form sent, as the browser extension saw it. The server answers each such request
/// with the whole file: it is asked once per run, never in ranges, and a failed transfer is not
/// repeated on its own (that would send the form again).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PostData {
    /// The request's `Content-Type` (`application/x-www-form-urlencoded`…).
    pub content_type: String,
    /// The request's body, base64.
    pub body: String,
}

/// Where requests go.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ProxyConfig {
    /// The operating system's proxy settings.
    #[default]
    System,
    /// Direct connections.
    None,
    /// `http://`, `https://`, `socks5://` or `socks5h://` (remote DNS), with optional
    /// `user:password@`.
    Custom { url: String },
}
