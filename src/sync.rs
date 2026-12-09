use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::drive::{parse_drive_properties, DriveBackend, DriveRemoteFile};
use crate::notein::models::{argb32_to_hex, sanitize_filename};
use crate::notein::parser::parse_dbfile;
use crate::pdf::builder::{write_bytes_atomic, PdfBuilder};

pub const INDEX_SCHEMA_VERSION: u32 = 2;
pub const PDF_RENDER_VERSION: u32 = 2;

#[derive(Debug, Clone)]
pub struct ConversionResult {
    pub drive_id: String,
    pub pdf_path: PathBuf,
    pub filename: String,
    pub from_cache: bool,
    pub mode_description: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DriveIndexFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    folder_id: Option<String>,
    #[serde(default)]
    synced_at: Option<String>,
    #[serde(default)]
    items: HashMap<String, IndexedItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexedItem {
    drive_id: String,
    #[serde(default)]
    drive_name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    modified_time: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    entry_name: Option<String>,
    #[serde(default)]
    meta: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PdfCacheEntry {
    modified_time: String,
    pdf_filename: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    converted_at: String,
    #[serde(default)]
    render_version: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FolderTreeNode {
    pub id: String,
    pub drive_id: String,
    pub title: String,
    pub color_hex: String,
    pub parent_id: Option<String>,
    pub favorite: bool,
    pub last_modification_ms: i64,
    pub subfolders: Vec<FolderTreeNode>,
    pub notes: Vec<NoteTreeNode>,
    pub note_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct NoteTreeNode {
    pub drive_id: String,
    pub note_id: String,
    pub title: String,
    pub parent_id: Option<String>,
    pub total_pages: i64,
    pub has_embedded_pdf: bool,
    pub favorite: bool,
    pub size_bytes: u64,
    pub modified_time: String,
    pub last_modification_ms: i64,
    pub is_cached_pdf: bool,
    pub cached_filename: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeStats {
    pub total_folders: usize,
    pub total_notes: usize,
    pub cached_pdfs: usize,
    pub synced_at: Option<String>,
    pub last_sync_bytes: u64,
    pub output_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreePayload {
    pub root_folders: Vec<FolderTreeNode>,
    pub root_notes: Vec<NoteTreeNode>,
    pub stats: TreeStats,
}

#[derive(Debug)]
pub struct NoteNotFoundError(pub String);
impl std::fmt::Display for NoteNotFoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Note introuvable dans l'index Drive : {}", self.0)
    }
}
impl std::error::Error for NoteNotFoundError {}

pub struct NoteinSyncService {
    pub drive: DriveBackend,
    pub output_dir: PathBuf,
    pub index_path: PathBuf,
    pub pdf_cache_path: PathBuf,

    sync_lock: Mutex<SyncState>,
    pdf_cache: std::sync::RwLock<HashMap<String, PdfCacheEntry>>,
    note_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

struct SyncState {
    has_synced_once: bool,
    last_sync_bytes: u64,
    index: DriveIndexFile,
}

impl NoteinSyncService {
    pub fn new(drive: DriveBackend, base_dir: &Path, output_dir: Option<PathBuf>, cache_dir: Option<PathBuf>) -> Self {
        let output_dir = output_dir.unwrap_or_else(|| base_dir.join("output"));
        let cache_dir = cache_dir.unwrap_or_else(|| base_dir.join("cache"));
        let prefix = if drive.is_mock() { "mock_" } else { "" };
        let index_path = cache_dir.join(format!("{}drive_index.json", prefix));
        let pdf_cache_path = cache_dir.join(format!("{}pdf_cache.json", prefix));

        let index: DriveIndexFile = read_json_or_default(&index_path);
        let pdf_cache_map: HashMap<String, PdfCacheEntry> = read_json_or_default(&pdf_cache_path);

        Self {
            drive,
            output_dir,
            index_path,
            pdf_cache_path,
            sync_lock: Mutex::new(SyncState {
                has_synced_once: false,
                last_sync_bytes: 0,
                index,
            }),
            pdf_cache: std::sync::RwLock::new(pdf_cache_map),
            note_locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub async fn reset_session_state(&self) {
        let mut guard = self.sync_lock.lock().await;
        guard.has_synced_once = false;
        guard.last_sync_bytes = 0;
        guard.index = DriveIndexFile::default();
    }

    pub async fn sync_and_get_tree(&self, force_refresh: bool) -> Result<TreePayload> {
        let mut guard = self.sync_lock.lock().await;
        if force_refresh || !guard.has_synced_once {
            self.perform_incremental_sync(&mut guard).await?;
            guard.has_synced_once = true;
        }
        Ok(self.build_tree_payload(&guard))
    }

    async fn perform_incremental_sync(&self, state: &mut SyncState) -> Result<()> {
        let t0 = Instant::now();
        let (folder_id, remote_files) = match state.index.folder_id.clone() {
            Some(fid) => match self.drive.list_sync_files(&fid).await {
                Ok(files) => (fid, files),
                Err(_) => {
                    let fresh_fid = self.drive.find_sync_folder_id().await?;
                    let files = self.drive.list_sync_files(&fresh_fid).await?;
                    (fresh_fid, files)
                }
            },
            None => {
                let fid = self.drive.find_sync_folder_id().await?;
                let files = self.drive.list_sync_files(&fid).await?;
                (fid, files)
            }
        };

        let mut new_items: HashMap<String, IndexedItem> = HashMap::with_capacity(remote_files.len());
        let mut to_inspect: Vec<DriveRemoteFile> = Vec::new();

        for rf in remote_files {
            if let Some(cached) = state.index.items.get(&rf.drive_id) {
                if cached.modified_time == rf.modified_time
                    && cached.size == rf.size
                    && (cached.kind == "note" || cached.kind == "folder")
                {
                    new_items.insert(
                        rf.drive_id.clone(),
                        merge_drive_properties(&rf, &cached.kind, &cached.meta, cached.entry_name.clone()),
                    );
                    continue;
                }
            }
            to_inspect.push(rf);
        }

        let mut total_bytes = 0u64;
        if !to_inspect.is_empty() {
            info!(
                "Sync Drive : {} en cache, {} fichier(s) à inspecter en HTTP/2...",
                new_items.len(),
                to_inspect.len()
            );
            let drive = self.drive.clone();
            let results: Vec<(DriveRemoteFile, Result<crate::drive::ArchiveMeta>)> =
                stream::iter(to_inspect)
                    .map(|rf| {
                        let d = drive.clone();
                        async move {
                            let res = d.inspect_remote_archive(&rf).await;
                            (rf, res)
                        }
                    })
                    .buffer_unordered(24)
                    .collect()
                    .await;

            for (rf, res) in results {
                match res {
                    Ok(arch) => {
                        total_bytes += arch.bytes_transferred;
                        new_items.insert(
                            rf.drive_id.clone(),
                            merge_drive_properties(&rf, &arch.kind, &arch.meta, arch.entry_name),
                        );
                    }
                    Err(e) => {
                        warn!("Inspection ZIP échouée pour '{}' : {}", rf.name, e);
                        let (prop_kind, _) = parse_drive_properties(&rf);
                        if let Some(pk) = prop_kind {
                            new_items.insert(
                                rf.drive_id.clone(),
                                merge_drive_properties(&rf, pk, &Map::new(), None),
                            );
                        } else if let Some(old) = state.index.items.get(&rf.drive_id) {
                            new_items.insert(rf.drive_id.clone(), old.clone());
                        }
                    }
                }
            }
        }

        state.last_sync_bytes = total_bytes;
        state.index = DriveIndexFile {
            schema_version: INDEX_SCHEMA_VERSION,
            folder_id: Some(folder_id),
            synced_at: Some(Utc::now().to_rfc3339()),
            items: new_items,
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&state.index) {
            let _ = write_bytes_atomic(&self.index_path, &bytes);
        }

        info!(
            "Sync Drive terminée en {} ms ({} éléments, {:.1} Ko transférés).",
            t0.elapsed().as_millis(),
            state.index.items.len(),
            total_bytes as f64 / 1024.0
        );
        Ok(())
    }

    fn is_pdf_cached_and_fresh(&self, drive_id: &str, modified_time: &str) -> (bool, Option<String>) {
        let entry_opt = self.pdf_cache.read().unwrap().get(drive_id).cloned();
        let Some(entry) = entry_opt else {
            return (false, None);
        };
        if entry.pdf_filename.is_empty()
            || entry.modified_time != modified_time
            || entry.render_version != PDF_RENDER_VERSION
        {
            return (false, None);
        }
        if !self.output_dir.join(&entry.pdf_filename).is_file() {
            return (false, None);
        }
        (true, Some(entry.pdf_filename))
    }

    fn build_tree_payload(&self, state: &SyncState) -> TreePayload {
        // Étape 0 : Déduplication par UUID Notein avant filtrage corbeille
        let mut latest_folders: HashMap<String, &IndexedItem> = HashMap::new();
        let mut latest_notes: HashMap<String, &IndexedItem> = HashMap::new();

        for item in state.index.items.values() {
            let uid = item
                .meta
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&item.drive_id)
                .to_string();

            if item.kind == "folder" {
                let replace = match latest_folders.get(&uid) {
                    None => true,
                    Some(prev) => freshness_key(item) > freshness_key(prev),
                };
                if replace {
                    latest_folders.insert(uid, item);
                }
            } else if item.kind == "note" {
                let replace = match latest_notes.get(&uid) {
                    None => true,
                    Some(prev) => freshness_key(item) > freshness_key(prev),
                };
                if replace {
                    latest_notes.insert(uid, item);
                }
            }
        }

        // Étape 1 : Collecte des dossiers et détection de la corbeille
        let mut raw_folders: HashMap<String, FolderTreeNode> = HashMap::new();
        let mut trashed_folders: HashSet<String> = HashSet::new();

        for (fid, item) in latest_folders {
            if item.meta.get("inTrashBin").and_then(Value::as_bool).unwrap_or(false) {
                trashed_folders.insert(fid);
                continue;
            }
            let title = item
                .meta
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&item.drive_name)
                .to_string();
            let color_hex = item
                .meta
                .get("coverColor")
                .and_then(Value::as_i64)
                .map(argb32_to_hex)
                .unwrap_or_else(|| "#64748b".to_string());
            let parent_id = normalize_parent_id(item.meta.get("parentId"));
            let favorite = item.meta.get("favorite").and_then(Value::as_bool).unwrap_or(false);
            let lmt = item
                .meta
                .get("lastModificationTime")
                .and_then(Value::as_i64)
                .unwrap_or(0);

            raw_folders.insert(
                fid.clone(),
                FolderTreeNode {
                    id: fid,
                    drive_id: item.drive_id.clone(),
                    title,
                    color_hex,
                    parent_id,
                    favorite,
                    last_modification_ms: lmt,
                    subfolders: Vec::new(),
                    notes: Vec::new(),
                    note_count: 0,
                },
            );
        }

        // Propage la corbeille aux sous-dossiers descendants
        let mut active_folders: HashMap<String, FolderTreeNode> = HashMap::new();
        for (fid, node) in &raw_folders {
            let mut cur = node.parent_id.clone();
            let mut seen = HashSet::new();
            let mut trashed = false;
            while let Some(pid) = cur {
                if !seen.insert(pid.clone()) {
                    break;
                }
                if trashed_folders.contains(&pid) {
                    trashed = true;
                    break;
                }
                cur = raw_folders.get(&pid).and_then(|p| p.parent_id.clone());
            }
            if trashed {
                trashed_folders.insert(fid.clone());
            } else {
                active_folders.insert(fid.clone(), node.clone());
            }
        }

        // Étape 2 : Rattachement des notes aux dossiers actifs (ou à la racine)
        let mut root_notes: Vec<NoteTreeNode> = Vec::new();
        let mut total_notes = 0usize;
        let mut cached_pdfs = 0usize;

        for item in latest_notes.into_values() {
            if item.meta.get("inTrashBin").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let pid = normalize_parent_id(item.meta.get("parentId"));
            if let Some(ref p) = pid {
                if trashed_folders.contains(p) {
                    continue;
                }
            }

            let (is_cached, cached_filename) =
                self.is_pdf_cached_and_fresh(&item.drive_id, &item.modified_time);
            if is_cached {
                cached_pdfs += 1;
            }

            let title = item
                .meta
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&item.drive_name)
                .to_string();
            let note_id = item
                .meta
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let total_pages = item
                .meta
                .get("totalPagesCount")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let has_embedded_pdf = item
                .meta
                .get("pdfInfo")
                .map(|v| !v.is_null())
                .unwrap_or(false);
            let favorite = item.meta.get("favorite").and_then(Value::as_bool).unwrap_or(false);
            let lmt = item
                .meta
                .get("lastModificationTime")
                .and_then(Value::as_i64)
                .unwrap_or(0);

            let note_node = NoteTreeNode {
                drive_id: item.drive_id.clone(),
                note_id,
                title,
                parent_id: pid.clone(),
                total_pages,
                has_embedded_pdf,
                favorite,
                size_bytes: item.size,
                modified_time: item.modified_time.clone(),
                last_modification_ms: lmt,
                is_cached_pdf: is_cached,
                cached_filename,
            };
            total_notes += 1;

            if let Some(ref p) = pid {
                if let Some(fnode) = active_folders.get_mut(p) {
                    fnode.notes.push(note_node);
                    continue;
                }
            }
            root_notes.push(note_node);
        }

        // Étape 3 : Assemblage hiérarchique sans cycle des dossiers
        let total_folders = active_folders.len();
        let parent_links: HashMap<String, Option<String>> = active_folders
            .iter()
            .map(|(k, v)| (k.clone(), v.parent_id.clone()))
            .collect();

        let would_cycle = |child_id: &str, cand_parent: &str| -> bool {
            let mut cur = Some(cand_parent.to_string());
            let mut seen = HashSet::new();
            seen.insert(child_id.to_string());
            while let Some(c) = cur {
                if !seen.insert(c.clone()) {
                    return true;
                }
                cur = parent_links.get(&c).and_then(|x| x.clone());
            }
            false
        };

        let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        let mut root_ids: Vec<String> = Vec::new();
        for (fid, parent_opt) in &parent_links {
            if let Some(ref pid) = parent_opt {
                if parent_links.contains_key(pid) && !would_cycle(fid, pid) {
                    children_by_parent
                        .entry(pid.clone())
                        .or_default()
                        .push(fid.clone());
                    continue;
                }
            }
            root_ids.push(fid.clone());
        }

        fn assemble_folder(
            fid: &str,
            nodes: &mut HashMap<String, FolderTreeNode>,
            children_map: &HashMap<String, Vec<String>>,
        ) -> Option<FolderTreeNode> {
            let mut fnode = nodes.remove(fid)?;
            if let Some(child_ids) = children_map.get(fid) {
                for cid in child_ids {
                    if let Some(sub) = assemble_folder(cid, nodes, children_map) {
                        fnode.subfolders.push(sub);
                    }
                }
            }
            fnode
                .subfolders
                .sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
            fnode
                .notes
                .sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
            let sub_sum: usize = fnode.subfolders.iter().map(|s| s.note_count).sum();
            fnode.note_count = fnode.notes.len() + sub_sum;
            Some(fnode)
        }

        let mut root_folders: Vec<FolderTreeNode> = root_ids
            .iter()
            .filter_map(|rid| assemble_folder(rid, &mut active_folders, &children_by_parent))
            .collect();
        root_folders.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
        root_notes.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));

        TreePayload {
            root_folders,
            root_notes,
            stats: TreeStats {
                total_folders,
                total_notes,
                cached_pdfs,
                synced_at: state.index.synced_at.clone(),
                last_sync_bytes: state.last_sync_bytes,
                output_dir: self.output_dir.display().to_string(),
            },
        }
    }

    // -------------------------------------------------------------------------
    // Conversion PDF à la demande (Cache HIT < 1 ms, Cache MISS multi-cœurs)
    // -------------------------------------------------------------------------

    fn get_note_mutex(&self, drive_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.note_locks.lock().unwrap();
        map.entry(drive_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn lookup_note_item(&self, drive_id: &str) -> Result<IndexedItem> {
        {
            let guard = self.sync_lock.lock().await;
            if let Some(it) = guard.index.items.get(drive_id) {
                if it.kind == "note" {
                    return Ok(it.clone());
                }
            }
        }
        let _ = self.sync_and_get_tree(true).await?;
        let guard = self.sync_lock.lock().await;
        if let Some(it) = guard.index.items.get(drive_id) {
            if it.kind == "note" {
                return Ok(it.clone());
            }
        }
        Err(anyhow!(NoteNotFoundError(drive_id.to_string())))
    }

    fn resolve_flat_output_filename(&self, drive_id: &str, title: &str, note_id: &str) -> String {
        let cache = self.pdf_cache.read().unwrap();
        if let Some(existing) = cache.get(drive_id) {
            if !existing.pdf_filename.is_empty() {
                return existing.pdf_filename.clone();
            }
        }
        let taken: HashSet<String> = cache
            .iter()
            .filter(|(k, v)| k.as_str() != drive_id && !v.pdf_filename.is_empty())
            .map(|(_, v)| v.pdf_filename.to_lowercase())
            .collect();
        drop(cache);

        let base = sanitize_filename(title, "notein_document");
        let cand = format!("{}.pdf", base);
        if !taken.contains(&cand.to_lowercase()) {
            return cand;
        }
        let short_id: String = if !note_id.is_empty() {
            note_id.chars().take(8).collect()
        } else {
            drive_id.chars().take(8).collect()
        };
        let mut cand = format!("{}_{}.pdf", base, short_id);
        let mut counter = 2usize;
        while taken.contains(&cand.to_lowercase()) {
            cand = format!("{}_{}_{}.pdf", base, short_id, counter);
            counter += 1;
        }
        cand
    }

    pub async fn ensure_pdf(&self, drive_id: &str) -> Result<ConversionResult> {
        let t0 = Instant::now();
        let item = self.lookup_note_item(drive_id).await?;
        let title = item
            .meta
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&item.drive_name)
            .to_string();
        let note_id = item
            .meta
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let lock = self.get_note_mutex(drive_id);
        let _guard = lock.lock().await;

        let (is_cached, cached_filename) =
            self.is_pdf_cached_and_fresh(drive_id, &item.modified_time);
        if is_cached {
            if let Some(fname) = cached_filename {
                let pdf_path = self.output_dir.join(&fname);
                let ms = t0.elapsed().as_millis() as u64;
                info!("Cache HIT pour '{}' -> {} ({} ms)", title, fname, ms);
                return Ok(ConversionResult {
                    drive_id: drive_id.to_string(),
                    pdf_path,
                    filename: fname,
                    from_cache: true,
                    mode_description: "chargé depuis le cache local".to_string(),
                    duration_ms: ms,
                });
            }
        }

        fs::create_dir_all(&self.output_dir)?;
        let filename = self.resolve_flat_output_filename(drive_id, &title, &note_id);
        let target_path = self.output_dir.join(&filename);

        let tmp_dir = tempfile::tempdir().context("Création dossier temporaire impossible")?;
        let tmp_db = tmp_dir
            .path()
            .join(format!("{}.dbfile", sanitize_filename(&title, "note")));

        info!(
            "Téléchargement Drive de '{}' ({} Ko)...",
            title,
            item.size / 1024
        );
        self.drive.download_file_to_path(drive_id, &tmp_db).await?;

        let target_clone = target_path.clone();
        let live_title = title.clone();
        let t_conv = Instant::now();
        let mode_desc = tokio::task::spawn_blocking(move || -> Result<String> {
            let mut doc = parse_dbfile(&tmp_db)?;
            doc.title = live_title;
            PdfBuilder::new(false, true).build(&doc, &target_clone)
        })
        .await
        .context("Panique du thread de conversion PDF")??;
        let conv_ms = t_conv.elapsed().as_millis();

        {
            let mut cache = self.pdf_cache.write().unwrap();
            cache.insert(
                drive_id.to_string(),
                PdfCacheEntry {
                    modified_time: item.modified_time.clone(),
                    pdf_filename: filename.clone(),
                    title: title.clone(),
                    converted_at: Utc::now().to_rfc3339(),
                    render_version: PDF_RENDER_VERSION,
                },
            );
            if let Ok(bytes) = serde_json::to_vec_pretty(&*cache) {
                let _ = write_bytes_atomic(&self.pdf_cache_path, &bytes);
            }
        }

        let total_ms = t0.elapsed().as_millis() as u64;
        info!(
            "Conversion Rust terminée pour '{}' -> {} (conv={} ms, total={} ms | {})",
            title, filename, conv_ms, total_ms, mode_desc
        );

        Ok(ConversionResult {
            drive_id: drive_id.to_string(),
            pdf_path: target_path,
            filename,
            from_cache: false,
            mode_description: mode_desc,
            duration_ms: total_ms,
        })
    }
}

fn normalize_parent_id(val: Option<&Value>) -> Option<String> {
    let s = val?.as_str()?.trim();
    if s.is_empty() || s == "null" {
        None
    } else {
        Some(s.to_string())
    }
}

fn freshness_key(item: &IndexedItem) -> (i64, String, i64) {
    let lmt = item
        .meta
        .get("lastModificationTime")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ver = item.version.parse::<i64>().unwrap_or(0);
    (lmt, item.modified_time.clone(), ver)
}

fn merge_drive_properties(
    rf: &DriveRemoteFile,
    base_kind: &str,
    base_meta: &Map<String, Value>,
    entry_name: Option<String>,
) -> IndexedItem {
    let (prop_kind, prop_meta) = parse_drive_properties(rf);
    let final_kind = prop_kind.unwrap_or(base_kind).to_string();
    let mut merged = base_meta.clone();
    for (k, v) in prop_meta {
        merged.insert(k, v);
    }
    if let Some(p) = merged.get("parentId").cloned() {
        if normalize_parent_id(Some(&p)).is_none() {
            merged.insert("parentId".to_string(), Value::Null);
        }
    }
    IndexedItem {
        drive_id: rf.drive_id.clone(),
        drive_name: rf.name.clone(),
        mime_type: rf.mime_type.clone(),
        size: rf.size,
        modified_time: rf.modified_time.clone(),
        version: rf.version.clone(),
        kind: final_kind,
        entry_name,
        meta: merged,
    }
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    let Ok(bytes) = fs::read(path) else {
        return T::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}
