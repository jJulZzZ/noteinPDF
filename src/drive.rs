use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use flate2::read::DeflateDecoder;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use url::Url;
use zip::ZipArchive;

use crate::pdf::builder::write_bytes_atomic;

pub const SCOPES_STR: &str = "https://www.googleapis.com/auth/drive.readonly";
pub const DEFAULT_SYNC_FOLDER_NAME: &str = "NoteInDataSync";
pub const NOTEIN_MIME_NOTE: &str = "application/vnd.notein-apps.dbfile";
pub const NOTEIN_MIME_FOLDER: &str = "application/vnd.notein-apps.folders";

const SMALL_ARCHIVE_THRESHOLD: u64 = 40_960;
const TAIL_FETCH_SIZE: u64 = 8_192;

#[derive(Debug, Clone)]
pub struct DriveRemoteFile {
    pub drive_id: String,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    pub modified_time: String,
    pub version: String,
    pub properties: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ArchiveMeta {
    pub kind: String, // "note" | "folder" | "unknown"
    pub entry_name: Option<String>,
    pub meta: Map<String, Value>,
    pub bytes_transferred: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthStatus {
    pub has_credentials_file: bool,
    pub authenticated: bool,
    pub user_email: Option<String>,
    pub credentials_path: String,
    pub sync_folder_name: String,
    pub is_mock: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClientSecretsWrapper {
    #[serde(alias = "web")]
    installed: ClientSecrets,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClientSecrets {
    client_id: String,
    client_secret: String,
    #[serde(default = "default_auth_uri")]
    auth_uri: String,
    #[serde(default = "default_token_uri")]
    token_uri: String,
}

fn default_auth_uri() -> String {
    "https://accounts.google.com/o/oauth2/auth".to_string()
}

fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_string()
}

/// Compatible à 100 % avec le fichier `token.json` généré par Python `google-auth`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_token_uri")]
    token_uri: String,
    client_id: String,
    client_secret: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    universe_domain: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    expiry: Option<String>,
}

impl StoredToken {
    fn is_expired_soon(&self) -> bool {
        let Some(ref exp_str) = self.expiry else {
            return false;
        };
        if let Ok(dt) = DateTime::parse_from_rfc3339(exp_str) {
            let now = Utc::now();
            return dt.with_timezone(&Utc) <= now + chrono::Duration::seconds(60);
        }
        false
    }
}

/// Extrait les métadonnées live faisant autorité depuis les `properties` Google Drive.
pub fn parse_drive_properties(rf: &DriveRemoteFile) -> (Option<&'static str>, Map<String, Value>) {
    let props = &rf.properties;
    let mime = if !rf.mime_type.is_empty() {
        rf.mime_type.as_str()
    } else {
        props.get("mimeType").map(String::as_str).unwrap_or("")
    };

    let kind = if mime == NOTEIN_MIME_FOLDER || props.contains_key("folderId") {
        Some("folder")
    } else if mime == NOTEIN_MIME_NOTE || props.contains_key("noteId") {
        Some("note")
    } else {
        None
    };

    let mut meta = Map::new();
    if props.is_empty() {
        return (kind, meta);
    }

    let uid = if kind == Some("folder") {
        props.get("folderId")
    } else {
        props.get("noteId")
    };
    if let Some(u) = uid {
        if !u.is_empty() && u != "null" {
            meta.insert("id".to_string(), Value::String(u.clone()));
        }
    }

    if let Some(title) = props.get("title") {
        if title != "null" {
            meta.insert("title".to_string(), Value::String(title.clone()));
        }
    }

    if let Some(raw_parent) = props.get("parentId") {
        if raw_parent.is_empty() || raw_parent == "null" {
            meta.insert("parentId".to_string(), Value::Null);
        } else {
            meta.insert("parentId".to_string(), Value::String(raw_parent.clone()));
        }
    }

    if let Some(trash) = props.get("inTrashBin") {
        meta.insert(
            "inTrashBin".to_string(),
            Value::Bool(trash.trim().eq_ignore_ascii_case("true")),
        );
    }

    if let Some(fav) = props.get("favorite") {
        meta.insert(
            "favorite".to_string(),
            Value::Bool(fav.trim().eq_ignore_ascii_case("true")),
        );
    }

    if let Some(lmt) = props.get("lastModificationTime") {
        if let Ok(v) = lmt.parse::<i64>() {
            meta.insert("lastModificationTime".to_string(), json!(v));
        }
    }

    if let Some(s) = props.get("sort") {
        if let Ok(v) = s.parse::<i64>() {
            meta.insert("sortKey".to_string(), json!(v));
        }
    }

    (kind, meta)
}

// =============================================================================
// Parseur ZIP par plages d'octets (HTTP Range)
// =============================================================================

pub fn is_folder_meta_entry(entry_name: &str, is_known_folder_zip: bool) -> bool {
    if entry_name == "folder_labels.json" || entry_name.starts_with("folder_tn_") {
        return false;
    }
    if entry_name.starts_with("folder_") {
        return true;
    }
    if is_known_folder_zip && !entry_name.ends_with(".json") && !entry_name.ends_with(".png") {
        return true;
    }
    false
}

pub fn classify_and_parse_small_zip(raw_bytes: &[u8], mime_type: &str) -> ArchiveMeta {
    let transferred = raw_bytes.len() as u64;
    if raw_bytes.len() < 22 || &raw_bytes[..4] != b"PK\x03\x04" {
        return ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred: transferred,
        };
    }

    let Ok(mut zf) = ZipArchive::new(Cursor::new(raw_bytes)) else {
        return ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred: transferred,
        };
    };

    let mut names: Vec<String> = Vec::with_capacity(zf.len());
    for i in 0..zf.len() {
        if let Ok(f) = zf.by_index_raw(i) {
            names.push(f.name().to_string());
        }
    }

    if names.iter().any(|n| n == "note_meta.json") {
        if let Ok(mut entry) = zf.by_name("note_meta.json") {
            let mut s = String::new();
            if entry.read_to_string(&mut s).is_ok() {
                if let Ok(Value::Object(map)) = serde_json::from_str(&s) {
                    return ArchiveMeta {
                        kind: "note".to_string(),
                        entry_name: Some("note_meta.json".to_string()),
                        meta: map,
                        bytes_transferred: transferred,
                    };
                }
            }
        }
    }

    let is_folder_zip = mime_type == NOTEIN_MIME_FOLDER
        || names
            .iter()
            .any(|n| n == "folder_labels.json" || n.starts_with("folder_tn_"));

    names.sort_by_key(|n| (if n.starts_with("folder_") { 0 } else { 1 }, n.clone()));
    for name in names {
        if !is_folder_meta_entry(&name, is_folder_zip) {
            continue;
        }
        if let Ok(mut entry) = zf.by_name(&name) {
            if entry.size() > 16_384 {
                continue;
            }
            let mut buf = Vec::with_capacity(entry.size() as usize);
            if entry.read_to_end(&mut buf).is_ok() && !buf.starts_with(b"\x89PNG") {
                if let Ok(Value::Object(map)) = serde_json::from_slice(&buf) {
                    if map.contains_key("id") || map.contains_key("title") {
                        return ArchiveMeta {
                            kind: "folder".to_string(),
                            entry_name: Some(name),
                            meta: map,
                            bytes_transferred: transferred,
                        };
                    }
                }
            }
        }
    }

    ArchiveMeta {
        kind: "unknown".to_string(),
        entry_name: None,
        meta: Map::new(),
        bytes_transferred: transferred,
    }
}

#[inline]
fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub async fn extract_archive_meta_via_ranges<F, Fut>(
    total_size: u64,
    mime_type: &str,
    fetch_fn: F,
) -> Result<ArchiveMeta>
where
    F: Fn(u64, u64) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>>>,
{
    if total_size < 22 {
        return Ok(ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred: 0,
        });
    }

    if total_size <= SMALL_ARCHIVE_THRESHOLD {
        let raw = fetch_fn(0, total_size - 1).await?;
        return Ok(classify_and_parse_small_zip(&raw, mime_type));
    }

    let mut bytes_transferred = 0u64;
    let tail_len = TAIL_FETCH_SIZE.min(total_size);
    let tail_start = total_size - tail_len;
    let tail = fetch_fn(tail_start, total_size - 1).await?;
    bytes_transferred += tail.len() as u64;

    let Some(eocd_pos) = tail
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
    else {
        return Ok(ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred,
        });
    };
    if eocd_pos + 22 > tail.len() {
        return Ok(ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred,
        });
    }

    let cd_size = read_u32_le(&tail, eocd_pos + 12) as u64;
    let cd_offset = read_u32_le(&tail, eocd_pos + 16) as u64;
    if cd_size == 0 || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Ok(ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred,
        });
    }

    let cd_buf: Vec<u8> = if cd_offset >= tail_start
        && ((cd_offset - tail_start + cd_size) as usize) <= tail.len()
    {
        let s = (cd_offset - tail_start) as usize;
        tail[s..s + (cd_size as usize)].to_vec()
    } else {
        let cd_end = (total_size - 1).min(cd_offset + cd_size - 1);
        let fetched = fetch_fn(cd_offset, cd_end).await?;
        bytes_transferred += fetched.len() as u64;
        fetched
    };

    // Parcours du Central Directory (en-tête fixe de 46 octets)
    let mut cd_entries: Vec<(String, u16, u32, u16, u64)> = Vec::new();
    let mut pos = 0usize;
    while pos + 46 <= cd_buf.len() {
        if &cd_buf[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let comp_method = read_u16_le(&cd_buf, pos + 10);
        let comp_size = read_u32_le(&cd_buf, pos + 20);
        let fname_len = read_u16_le(&cd_buf, pos + 28);
        let extra_len = read_u16_le(&cd_buf, pos + 30);
        let comment_len = read_u16_le(&cd_buf, pos + 32);
        let local_hdr_off = read_u32_le(&cd_buf, pos + 42) as u64;

        let name_end = pos + 46 + (fname_len as usize);
        if name_end > cd_buf.len() {
            break;
        }
        let fname = String::from_utf8_lossy(&cd_buf[pos + 46..name_end]).to_string();
        pos = name_end + (extra_len as usize) + (comment_len as usize);
        cd_entries.push((fname, comp_method, comp_size, fname_len, local_hdr_off));
    }

    let is_folder_zip = mime_type == NOTEIN_MIME_FOLDER
        || cd_entries
            .iter()
            .any(|e| e.0 == "folder_labels.json" || e.0.starts_with("folder_tn_"));

    let mut target: Option<(&'static str, String, u16, u32, u16, u64)> = None;
    for (fname, comp_method, comp_size, fname_len, local_hdr_off) in cd_entries {
        if fname == "note_meta.json" {
            target = Some(("note", fname, comp_method, comp_size, fname_len, local_hdr_off));
            break;
        }
        if is_folder_meta_entry(&fname, is_folder_zip) && comp_size < 16_384 {
            if target.is_none() || fname.starts_with("folder_") {
                target = Some(("folder", fname, comp_method, comp_size, fname_len, local_hdr_off));
            }
        }
    }

    let Some((kind, fname, comp_method, comp_size, fname_len, local_hdr_off)) = target else {
        return Ok(ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred,
        });
    };

    let needed_len = 30u64 + (fname_len as u64) + 256 + (comp_size as u64);
    let slice_end = (total_size - 1).min(local_hdr_off + needed_len - 1);

    let chunk: Vec<u8> = if local_hdr_off >= tail_start && slice_end < total_size {
        let s = (local_hdr_off - tail_start) as usize;
        let e = (slice_end - tail_start + 1) as usize;
        tail[s..e.min(tail.len())].to_vec()
    } else {
        let fetched = fetch_fn(local_hdr_off, slice_end).await?;
        bytes_transferred += fetched.len() as u64;
        fetched
    };

    if chunk.len() < 30 || &chunk[..4] != b"PK\x03\x04" {
        return Ok(ArchiveMeta {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
            bytes_transferred,
        });
    }

    let loc_fn_len = read_u16_le(&chunk, 26) as usize;
    let loc_ex_len = read_u16_le(&chunk, 28) as usize;
    let data_start = 30 + loc_fn_len + loc_ex_len;
    let comp_len = comp_size as usize;

    let comp_data: Vec<u8> = if data_start + comp_len <= chunk.len() {
        chunk[data_start..data_start + comp_len].to_vec()
    } else {
        let exact_start = local_hdr_off + (data_start as u64);
        let exact_end = (total_size - 1).min(exact_start + (comp_size as u64) - 1);
        let fetched = fetch_fn(exact_start, exact_end).await?;
        bytes_transferred += fetched.len() as u64;
        fetched
    };

    let raw_json = match comp_method {
        8 => {
            let mut dec = DeflateDecoder::new(&comp_data[..]);
            let mut out = Vec::new();
            if dec.read_to_end(&mut out).is_err() {
                return Ok(ArchiveMeta {
                    kind: "unknown".to_string(),
                    entry_name: None,
                    meta: Map::new(),
                    bytes_transferred,
                });
            }
            out
        }
        0 => comp_data,
        _ => {
            return Ok(ArchiveMeta {
                kind: "unknown".to_string(),
                entry_name: None,
                meta: Map::new(),
                bytes_transferred,
            });
        }
    };

    if let Ok(Value::Object(map)) = serde_json::from_slice(&raw_json) {
        return Ok(ArchiveMeta {
            kind: kind.to_string(),
            entry_name: Some(fname),
            meta: map,
            bytes_transferred,
        });
    }

    Ok(ArchiveMeta {
        kind: "unknown".to_string(),
        entry_name: None,
        meta: Map::new(),
        bytes_transferred,
    })
}

// =============================================================================
// Backend unifié : Google Drive réel (HTTP/2 async) + Mock local
// =============================================================================

#[derive(Clone)]
pub enum DriveBackend {
    Real(Arc<GoogleDriveClient>),
    Mock(Arc<LocalMockDriveClient>),
}

impl DriveBackend {
    pub fn is_mock(&self) -> bool {
        matches!(self, DriveBackend::Mock(_))
    }

    pub async fn get_auth_status(&self) -> AuthStatus {
        match self {
            DriveBackend::Real(c) => c.get_auth_status().await,
            DriveBackend::Mock(m) => m.get_auth_status(),
        }
    }

    pub async fn authenticate_interactive(&self) -> Result<AuthStatus> {
        match self {
            DriveBackend::Real(c) => c.authenticate_interactive().await,
            DriveBackend::Mock(m) => Ok(m.get_auth_status()),
        }
    }

    pub async fn disconnect(&self) -> Result<()> {
        match self {
            DriveBackend::Real(c) => c.disconnect().await,
            DriveBackend::Mock(_) => Ok(()),
        }
    }

    pub async fn find_sync_folder_id(&self) -> Result<String> {
        match self {
            DriveBackend::Real(c) => c.find_sync_folder_id().await,
            DriveBackend::Mock(m) => m.find_sync_folder_id(),
        }
    }

    pub async fn list_sync_files(&self, folder_id: &str) -> Result<Vec<DriveRemoteFile>> {
        match self {
            DriveBackend::Real(c) => c.list_sync_files(folder_id).await,
            DriveBackend::Mock(m) => m.list_sync_files(),
        }
    }

    pub async fn inspect_remote_archive(&self, rf: &DriveRemoteFile) -> Result<ArchiveMeta> {
        match self {
            DriveBackend::Real(c) => c.inspect_remote_archive(rf).await,
            DriveBackend::Mock(m) => m.inspect_remote_archive(rf).await,
        }
    }

    pub async fn download_file_to_path(&self, file_id: &str, dest: &Path) -> Result<()> {
        match self {
            DriveBackend::Real(c) => c.download_file_to_path(file_id, dest).await,
            DriveBackend::Mock(m) => m.download_file_to_path(file_id, dest),
        }
    }
}

#[derive(Debug)]
pub struct NotAuthenticatedError;
impl std::fmt::Display for NotAuthenticatedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Non connecté à Google Drive.")
    }
}
impl std::error::Error for NotAuthenticatedError {}

pub struct GoogleDriveClient {
    pub credentials_path: PathBuf,
    pub token_path: PathBuf,
    pub sync_folder_name: String,
    http: reqwest::Client,
    auth_lock: Mutex<Option<StoredToken>>,
    user_email: Mutex<Option<String>>,
}

impl GoogleDriveClient {
    pub fn new(base_dir: &Path, sync_folder_name: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(24)
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(15))
            .build()?;

        Ok(Self {
            credentials_path: base_dir.join("credentials.json"),
            token_path: base_dir.join("token.json"),
            sync_folder_name,
            http,
            auth_lock: Mutex::new(None),
            user_email: Mutex::new(None),
        })
    }

    async fn get_valid_access_token(&self, force_refresh: bool) -> Result<String> {
        let mut guard = self.auth_lock.lock().await;
        if guard.is_none() && self.token_path.is_file() {
            if let Ok(txt) = fs::read_to_string(&self.token_path) {
                if let Ok(tok) = serde_json::from_str::<StoredToken>(&txt) {
                    *guard = Some(tok);
                }
            }
        }

        let Some(mut tok) = guard.clone() else {
            return Err(anyhow!(NotAuthenticatedError));
        };

        if force_refresh || tok.is_expired_soon() {
            let Some(ref refresh_tok) = tok.refresh_token else {
                *guard = None;
                return Err(anyhow!(NotAuthenticatedError));
            };
            let resp = self
                .http
                .post(&tok.token_uri)
                .form(&[
                    ("client_id", tok.client_id.as_str()),
                    ("client_secret", tok.client_secret.as_str()),
                    ("refresh_token", refresh_tok.as_str()),
                    ("grant_type", "refresh_token"),
                ])
                .send()
                .await
                .context("Échec de rafraîchissement OAuth Google")?;

            if !resp.status().is_success() {
                *guard = None;
                return Err(anyhow!(NotAuthenticatedError));
            }
            let body: Value = resp.json().await?;
            let Some(new_access) = body.get("access_token").and_then(Value::as_str) else {
                *guard = None;
                return Err(anyhow!(NotAuthenticatedError));
            };
            tok.token = new_access.to_string();
            if let Some(secs) = body.get("expires_in").and_then(Value::as_i64) {
                let exp = Utc::now() + chrono::Duration::seconds(secs);
                tok.expiry = Some(exp.to_rfc3339());
            }
            let serialized = serde_json::to_vec_pretty(&tok)?;
            let _ = write_bytes_atomic(&self.token_path, &serialized);
            *guard = Some(tok.clone());
        }

        Ok(tok.token)
    }

    async fn fetch_user_email(&self, access_token: &str) -> Option<String> {
        {
            let guard = self.user_email.lock().await;
            if guard.is_some() {
                return guard.clone();
            }
        }
        let resp = self
            .http
            .get("https://www.googleapis.com/drive/v3/about?fields=user(emailAddress,displayName)")
            .bearer_auth(access_token)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        let email = val
            .get("user")
            .and_then(|u| u.get("emailAddress").or_else(|| u.get("displayName")))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(ref e) = email {
            *self.user_email.lock().await = Some(e.clone());
        }
        email
    }

    pub async fn get_auth_status(&self) -> AuthStatus {
        let has_creds = self.credentials_path.is_file();
        let token_res = if has_creds || self.token_path.is_file() {
            self.get_valid_access_token(false).await.ok()
        } else {
            None
        };
        let email = if let Some(ref tok) = token_res {
            self.fetch_user_email(tok).await
        } else {
            None
        };
        AuthStatus {
            has_credentials_file: has_creds,
            authenticated: token_res.is_some(),
            user_email: email,
            credentials_path: self.credentials_path.display().to_string(),
            sync_folder_name: self.sync_folder_name.clone(),
            is_mock: false,
            output_dir: None,
        }
    }

    pub async fn authenticate_interactive(&self) -> Result<AuthStatus> {
        if !self.credentials_path.is_file() {
            bail!(
                "Fichier credentials.json introuvable dans : {}",
                self.credentials_path.display()
            );
        }
        let raw = fs::read_to_string(&self.credentials_path)?;
        let secrets: ClientSecretsWrapper =
            serde_json::from_str(&raw).context("credentials.json invalide")?;
        let cs = secrets.installed;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{}/", port);

        let mut auth_url = Url::parse(&cs.auth_uri)?;
        auth_url
            .query_pairs_mut()
            .append_pair("client_id", &cs.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", SCOPES_STR)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "select_account");

        open_url_in_browser(auth_url.as_str());

        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(180), listener.accept())
            .await
            .context("Délai d'autorisation Google Drive dépassé")??;

        let mut req_buf = [0u8; 4096];
        let n = socket.read(&mut req_buf).await?;
        let req_line = String::from_utf8_lossy(&req_buf[..n]);
        let path_part = req_line
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        let full_cb = format!("http://127.0.0.1:{}{}", port, path_part);
        let parsed_cb = Url::parse(&full_cb)?;
        let code = parsed_cb
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.to_string())
            .context("Code OAuth absent du retour navigateur")?;

        let html = "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n\
            <!DOCTYPE html><html><body style='font-family:system-ui;display:grid;place-items:center;height:90vh;background:#f4f6fb'>\
            <div style='background:#fff;padding:32px;border-radius:14px;box-shadow:0 6px 20px rgba(0,0,0,.08);text-align:center'>\
            <h2 style='color:#059669;margin:0 0 8px'>Connexion Google Drive réussie !</h2>\
            <p style='color:#475569;margin:0'>Vous pouvez fermer cet onglet et retourner dans Notein → PDF.</p>\
            </div></body></html>";
        let _ = socket.write_all(html.as_bytes()).await;

        let resp = self
            .http
            .post(&cs.token_uri)
            .form(&[
                ("code", code.as_str()),
                ("client_id", cs.client_id.as_str()),
                ("client_secret", cs.client_secret.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("grant_type", "authorization_code"),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            bail!("Échec d'échange du code OAuth : {}", txt);
        }
        let body: Value = resp.json().await?;
        let token = body
            .get("access_token")
            .and_then(Value::as_str)
            .context("access_token manquant")?
            .to_string();
        let refresh_token = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string);
        let expiry = body.get("expires_in").and_then(Value::as_i64).map(|s| {
            (Utc::now() + chrono::Duration::seconds(s)).to_rfc3339()
        });

        let stored = StoredToken {
            token,
            refresh_token,
            token_uri: cs.token_uri,
            client_id: cs.client_id,
            client_secret: cs.client_secret,
            scopes: vec![SCOPES_STR.to_string()],
            universe_domain: Some("googleapis.com".to_string()),
            account: Some(String::new()),
            expiry,
        };
        let serialized = serde_json::to_vec_pretty(&stored)?;
        write_bytes_atomic(&self.token_path, &serialized)?;
        *self.auth_lock.lock().await = Some(stored);
        *self.user_email.lock().await = None;

        Ok(self.get_auth_status().await)
    }

    pub async fn disconnect(&self) -> Result<()> {
        *self.auth_lock.lock().await = None;
        *self.user_email.lock().await = None;
        if self.token_path.is_file() {
            let _ = fs::remove_file(&self.token_path);
        }
        Ok(())
    }

    async fn authorized_get_json(&self, url: &str) -> Result<Value> {
        let mut token = self.get_valid_access_token(false).await?;
        for attempt in 0..3 {
            let resp = self.http.get(url).bearer_auth(&token).send().await?;
            let code = resp.status().as_u16();
            if code == 401 && attempt == 0 {
                token = self.get_valid_access_token(true).await?;
                continue;
            }
            if matches!(code, 429 | 500 | 502 | 503 | 504) && attempt < 2 {
                tokio::time::sleep(Duration::from_millis(350 * (1 << attempt))).await;
                continue;
            }
            if !resp.status().is_success() {
                let txt = resp.text().await.unwrap_or_default();
                bail!("Erreur Google Drive ({}) : {}", code, txt);
            }
            return Ok(resp.json().await?);
        }
        bail!("Échec de requête Google Drive après plusieurs tentatives.")
    }

    pub async fn find_sync_folder_id(&self) -> Result<String> {
        let escaped = self.sync_folder_name.replace('\'', "\\'");
        for root_only in [true, false] {
            let q = if root_only {
                format!(
                    "name = '{}' and mimeType = 'application/vnd.google-apps.folder' and 'root' in parents and trashed = false",
                    escaped
                )
            } else {
                format!(
                    "name = '{}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false",
                    escaped
                )
            };
            let mut url = Url::parse("https://www.googleapis.com/drive/v3/files")?;
            url.query_pairs_mut()
                .append_pair("q", &q)
                .append_pair("pageSize", "10")
                .append_pair("fields", "files(id,name)");
            let res = self.authorized_get_json(url.as_str()).await?;
            if let Some(id) = res
                .get("files")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|f| f.get("id"))
                .and_then(Value::as_str)
            {
                return Ok(id.to_string());
            }
        }
        bail!(
            "Dossier '{}' introuvable sur votre Google Drive.",
            self.sync_folder_name
        )
    }

    pub async fn list_sync_files(&self, folder_id: &str) -> Result<Vec<DriveRemoteFile>> {
        let q = format!(
            "'{}' in parents and trashed = false and mimeType != 'application/vnd.google-apps.folder'",
            folder_id
        );
        let mut items = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let mut url = Url::parse("https://www.googleapis.com/drive/v3/files")?;
            {
                let mut qp = url.query_pairs_mut();
                qp.append_pair("q", &q)
                    .append_pair("pageSize", "1000")
                    .append_pair(
                        "fields",
                        "nextPageToken,files(id,name,mimeType,size,modifiedTime,version,properties)",
                    );
                if let Some(ref pt) = page_token {
                    qp.append_pair("pageToken", pt);
                }
            }
            let res = self.authorized_get_json(url.as_str()).await?;
            if let Some(arr) = res.get("files").and_then(Value::as_array) {
                for f in arr {
                    let drive_id = f.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    if drive_id.is_empty() {
                        continue;
                    }
                    let name = f.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let mime_type = f
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let size = f
                        .get("size")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u64>().ok())
                        .or_else(|| f.get("size").and_then(Value::as_u64))
                        .unwrap_or(0);
                    let modified_time = f
                        .get("modifiedTime")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let version = f
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut properties = HashMap::new();
                    if let Some(obj) = f.get("properties").and_then(Value::as_object) {
                        for (k, v) in obj {
                            if let Some(vs) = v.as_str() {
                                properties.insert(k.clone(), vs.to_string());
                            }
                        }
                    }
                    items.push(DriveRemoteFile {
                        drive_id,
                        name,
                        mime_type,
                        size,
                        modified_time,
                        version,
                        properties,
                    });
                }
            }
            page_token = res
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(str::to_string);
            if page_token.is_none() {
                break;
            }
        }

        Ok(items)
    }

    pub async fn fetch_range(&self, file_id: &str, start: u64, end_incl: u64) -> Result<Vec<u8>> {
        let url = format!(
            "https://www.googleapis.com/drive/v3/files/{}?alt=media",
            file_id
        );
        let range_hdr = format!("bytes={}-{}", start, end_incl);
        let mut token = self.get_valid_access_token(false).await?;

        for attempt in 0..3 {
            let resp = self
                .http
                .get(&url)
                .bearer_auth(&token)
                .header("Range", &range_hdr)
                .send()
                .await?;
            let code = resp.status().as_u16();
            if code == 401 && attempt == 0 {
                token = self.get_valid_access_token(true).await?;
                continue;
            }
            if matches!(code, 429 | 500 | 502 | 503 | 504) && attempt < 2 {
                tokio::time::sleep(Duration::from_millis(350 * (1 << attempt))).await;
                continue;
            }
            if code != 200 && code != 206 {
                bail!("Erreur Range Google Drive ({})", code);
            }
            return Ok(resp.bytes().await?.to_vec());
        }
        bail!("Échec fetch_range Google Drive")
    }

    pub async fn inspect_remote_archive(&self, rf: &DriveRemoteFile) -> Result<ArchiveMeta> {
        let fid = rf.drive_id.clone();
        extract_archive_meta_via_ranges(rf.size, &rf.mime_type, |s, e| {
            let fid_ref = fid.clone();
            async move { self.fetch_range(&fid_ref, s, e).await }
        })
        .await
    }

    pub async fn download_file_to_path(&self, file_id: &str, dest: &Path) -> Result<()> {
        let url = format!(
            "https://www.googleapis.com/drive/v3/files/{}?alt=media",
            file_id
        );
        let mut token = self.get_valid_access_token(false).await?;

        for attempt in 0..3 {
            let resp = self.http.get(&url).bearer_auth(&token).send().await?;
            let code = resp.status().as_u16();
            if code == 401 && attempt == 0 {
                token = self.get_valid_access_token(true).await?;
                continue;
            }
            if matches!(code, 429 | 500 | 502 | 503 | 504) && attempt < 2 {
                tokio::time::sleep(Duration::from_millis(350 * (1 << attempt))).await;
                continue;
            }
            if !resp.status().is_success() {
                bail!("Échec téléchargement Google Drive (HTTP {})", code);
            }

            let mut file = tokio::fs::File::create(dest).await?;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let bytes = chunk?;
                file.write_all(&bytes).await?;
            }
            file.flush().await?;
            return Ok(());
        }
        bail!("Échec téléchargement Google Drive après plusieurs tentatives")
    }
}

// =============================================================================
// Client Mock Local (pour tests hors-ligne sur files_examples/)
// =============================================================================

pub struct LocalMockDriveClient {
    pub mock_dir: PathBuf,
    id_map: std::sync::RwLock<HashMap<String, PathBuf>>,
}

impl LocalMockDriveClient {
    pub fn new(mock_dir: &Path) -> Self {
        Self {
            mock_dir: mock_dir.to_path_buf(),
            id_map: std::sync::RwLock::new(HashMap::new()),
        }
    }

    pub fn get_auth_status(&self) -> AuthStatus {
        let dir_name = self
            .mock_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("mock");
        AuthStatus {
            has_credentials_file: true,
            authenticated: true,
            user_email: Some("mode-test-local@mock".to_string()),
            credentials_path: self.mock_dir.display().to_string(),
            sync_folder_name: format!("Local Mock ({})", dir_name),
            is_mock: true,
            output_dir: None,
        }
    }

    pub fn find_sync_folder_id(&self) -> Result<String> {
        if !self.mock_dir.is_dir() {
            bail!("Dossier mock introuvable : {}", self.mock_dir.display());
        }
        Ok("mock-sync-folder-id".to_string())
    }

    pub fn list_sync_files(&self) -> Result<Vec<DriveRemoteFile>> {
        let mut entries: Vec<PathBuf> = fs::read_dir(&self.mock_dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_file())
            .collect();
        entries.sort();

        let mut map = self.id_map.write().unwrap();
        map.clear();
        let mut out = Vec::with_capacity(entries.len());

        for (idx, path) in entries.into_iter().enumerate() {
            let meta = path.metadata()?;
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
                .to_string();
            let drive_id = format!("mock-{:03}-{}", idx, fname);
            let mtime: DateTime<Utc> = meta
                .modified()
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
                .into();
            map.insert(drive_id.clone(), path);
            out.push(DriveRemoteFile {
                drive_id,
                name: fname,
                mime_type: "application/octet-stream".to_string(),
                size: meta.len(),
                modified_time: mtime.to_rfc3339(),
                version: "1".to_string(),
                properties: HashMap::new(),
            });
        }
        Ok(out)
    }

    pub async fn inspect_remote_archive(&self, rf: &DriveRemoteFile) -> Result<ArchiveMeta> {
        let path = self
            .id_map
            .read()
            .unwrap()
            .get(&rf.drive_id)
            .cloned()
            .context("Fichier mock inconnu")?;
        extract_archive_meta_via_ranges(rf.size, &rf.mime_type, move |s, e| {
            let p = path.clone();
            async move {
                let mut f = fs::File::open(&p)?;
                f.seek(SeekFrom::Start(s))?;
                let mut buf = vec![0u8; (e - s + 1) as usize];
                f.read_exact(&mut buf)?;
                Ok(buf)
            }
        })
        .await
    }

    pub fn download_file_to_path(&self, file_id: &str, dest: &Path) -> Result<()> {
        if !self.id_map.read().unwrap().contains_key(file_id) {
            let _ = self.list_sync_files();
        }
        let path = self
            .id_map
            .read()
            .unwrap()
            .get(file_id)
            .cloned()
            .with_context(|| format!("Note mock introuvable : {}", file_id))?;
        fs::copy(path, dest)?;
        Ok(())
    }
}

pub fn open_url_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[tokio::test]
    async fn test_slash_folder_zip_detection() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("homework", opts).unwrap();
            zw.write_all(
                br#"{"id":"f-exam","title":"Exam/homework","parentId":"f-root","coverColor":-1193346}"#,
            )
            .unwrap();
            zw.start_file("folder_labels.json", opts).unwrap();
            zw.write_all(b"[]").unwrap();
            zw.finish().unwrap();
        }
        let raw = buf.into_inner();
        let len = raw.len() as u64;
        let arch = extract_archive_meta_via_ranges(len, NOTEIN_MIME_FOLDER, |s, e| {
            let slice = raw[(s as usize)..=(e as usize)].to_vec();
            async move { Ok(slice) }
        })
        .await
        .unwrap();
        assert_eq!(arch.kind, "folder");
        assert_eq!(
            arch.meta.get("title").and_then(Value::as_str),
            Some("Exam/homework")
        );
    }
}
