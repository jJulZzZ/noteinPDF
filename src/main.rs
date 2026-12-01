mod drive;
mod notein;
mod pdf;
mod server;
mod sync;

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing::{error, info, warn};

use crate::drive::{
    open_url_in_browser, DriveBackend, GoogleDriveClient, LocalMockDriveClient,
    DEFAULT_SYNC_FOLDER_NAME,
};
use crate::notein::models::{sanitize_filename, ZIP_MAGIC};
use crate::notein::parser::parse_dbfile;
use crate::pdf::builder::PdfBuilder;
use crate::server::{build_router, AppState};
use crate::sync::NoteinSyncService;

#[derive(Parser)]
#[command(
    name = "notein-pdf",
    version = "0.2.0",
    about = "Serveur web local et convertisseur haute performance Notein -> PDF (Rust)"
)]
struct Cli {
    /// Port local HTTP (mode serveur)
    #[arg(long, default_value_t = 8765)]
    port: u16,

    /// Nom du dossier de synchronisation sur Google Drive
    #[arg(long, default_value = DEFAULT_SYNC_FOLDER_NAME)]
    folder: String,

    /// Dossier local de simulation (mode test hors-ligne sans Google Drive)
    #[arg(long)]
    mock_dir: Option<PathBuf>,

    /// Dossier de sortie personnalisé (mode serveur)
    #[arg(long)]
    output_dir: Option<PathBuf>,

    /// Dossier de cache personnalisé (mode serveur)
    #[arg(long)]
    cache_dir: Option<PathBuf>,

    /// Ne pas ouvrir automatiquement le navigateur au démarrage
    #[arg(long)]
    no_browser: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Convertit un fichier .dbfile ou un dossier local complet en PDF (équivalent CLI)
    Extract {
        /// Fichier .dbfile ou dossier d'entrée
        input: PathBuf,

        /// Dossier de sortie des PDF générés
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Extrait uniquement le PDF original brut sans les annotations Notein
        #[arg(long)]
        raw_only: bool,

        /// Masque le fond de papier et le quadrillage/lignage des pages manuscrites
        #[arg(long)]
        no_background: bool,

        /// Parcourt récursivement les sous-dossiers
        #[arg(short, long)]
        recursive: bool,
    },
}

fn resolve_base_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        // Si lancé depuis gemini/target/release/notein-pdf.exe, remonte vers gemini/
        if let Some(release_dir) = exe.parent() {
            if let Some(target_dir) = release_dir.parent() {
                if target_dir.file_name().and_then(|s| s.to_str()) == Some("target") {
                    if let Some(proj_dir) = target_dir.parent() {
                        if proj_dir.join("static").is_dir() {
                            return proj_dir.to_path_buf();
                        }
                    }
                }
            }
            if release_dir.join("static").is_dir() {
                return release_dir.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn pick_available_port(preferred: u16) -> u16 {
    for p in std::iter::once(preferred)
        .chain((preferred + 1)..(preferred + 20))
        .chain(std::iter::once(0))
    {
        if let Ok(l) = StdTcpListener::bind(("127.0.0.1", p)) {
            if let Ok(addr) = l.local_addr() {
                return addr.port();
            }
        }
    }
    preferred
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .compact()
        .init();

    let cli = Cli::parse();
    let base_dir = resolve_base_dir();

    if let Some(Commands::Extract {
        input,
        output,
        raw_only,
        no_background,
        recursive,
    }) = cli.command
    {
        let out_dir = output.unwrap_or_else(|| base_dir.join("output"));
        let code = run_cli_extract(&input, &out_dir, raw_only, !no_background, recursive)?;
        std::process::exit(code);
    }

    // Mode Serveur Web Local (Axum)
    let mock_dir = cli.mock_dir.or_else(|| {
        std::env::var("NOTEIN_MOCK_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    });

    let backend = if let Some(mdir) = mock_dir {
        DriveBackend::Mock(Arc::new(LocalMockDriveClient::new(&mdir)))
    } else {
        DriveBackend::Real(Arc::new(GoogleDriveClient::new(&base_dir, cli.folder)?))
    };

    let sync_service = Arc::new(NoteinSyncService::new(
        backend,
        &base_dir,
        cli.output_dir,
        cli.cache_dir,
    ));

    let app_state = AppState {
        sync: sync_service,
        static_dir: base_dir.join("static"),
    };
    let app = build_router(app_state);

    let port = pick_available_port(cli.port);
    let addr = format!("127.0.0.1:{}", port);
    let url = format!("http://{}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("Serveur Rust Notein -> PDF prêt sur {}", url);

    if !cli.no_browser {
        let url_clone = url.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            open_url_in_browser(&url_clone);
        });
    }

    axum::serve(listener, app).await?;
    Ok(())
}

// =============================================================================
// Mode CLI local (`notein-pdf extract ...`)
// =============================================================================

fn run_cli_extract(
    input: &Path,
    output_dir: &Path,
    raw_only: bool,
    render_background: bool,
    recursive: bool,
) -> Result<i32> {
    if !input.exists() {
        error!("Chemin d'entrée introuvable : {}", input.display());
        return Ok(2);
    }

    let files = collect_candidate_files(input, recursive)?;
    if files.is_empty() {
        warn!("Aucun fichier .dbfile candidat trouvé dans : {}", input.display());
        return Ok(0);
    }

    fs::create_dir_all(output_dir)?;
    let builder = PdfBuilder::new(raw_only, render_background);
    let mut used_names: HashSet<String> = HashSet::new();
    let mut ok_count = 0usize;
    let mut err_count = 0usize;

    let t_batch = Instant::now();
    for path in files {
        let t0 = Instant::now();
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("fichier");
        match parse_dbfile(&path) {
            Ok(doc) => {
                // Ignore silencieusement les archives .folders lorsqu'on scanne un dossier mixte
                if doc.pages.is_empty() && doc.embedded_pdf_bytes.is_none() {
                    continue;
                }
                let out_path = resolve_unique_cli_output(&doc.title, &doc.note_id, output_dir, &mut used_names);
                match builder.build(&doc, &out_path) {
                    Ok(desc) => {
                        for w in &doc.warnings {
                            warn!("  [Avertissement] {}", w);
                        }
                        let kb = out_path.metadata().map(|m| m.len() / 1024).unwrap_or(0);
                        info!(
                            "  [OK] {} -> {} ({} Ko, {} ms) | {}",
                            fname,
                            out_path.file_name().unwrap_or_default().to_string_lossy(),
                            kb,
                            t0.elapsed().as_millis(),
                            desc
                        );
                        ok_count += 1;
                    }
                    Err(e) => {
                        error!("  [ERREUR] {} : {:#}", fname, e);
                        err_count += 1;
                    }
                }
            }
            Err(e) => {
                // Si on parcourt un dossier contenant aussi des .folders, on ignore les .folders
                if input.is_dir() && is_folders_archive(&path) {
                    continue;
                }
                error!("  [ERREUR] {} : {:#}", fname, e);
                err_count += 1;
            }
        }
    }

    info!(
        "Terminé en {} ms : {} PDF généré(s), {} erreur(s).",
        t_batch.elapsed().as_millis(),
        ok_count,
        err_count
    );
    Ok(if err_count > 0 { 1 } else { 0 })
}

fn is_folders_archive(path: &Path) -> bool {
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    let Ok(mut zf) = zip::ZipArchive::new(f) else {
        return false;
    };
    for i in 0..zf.len() {
        if let Ok(entry) = zf.by_index_raw(i) {
            let n = entry.name();
            if n == "folder_labels.json" || n.starts_with("folder_tn_") {
                return true;
            }
        }
    }
    false
}

fn collect_candidate_files(input: &Path, recursive: bool) -> Result<Vec<PathBuf>> {
    if input.is_file() {
        return Ok(vec![input.to_path_buf()]);
    }
    let mut out = Vec::new();
    collect_dir_inner(input, recursive, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_dir_inner(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    const IGNORED: &[&str] = &[
        "pdf", "py", "md", "txt", "json", "png", "jpg", "jpeg", "gif", "svg", "csv", "xml",
        "html", "log", "ini", "cfg", "yaml", "yml", "rs", "toml", "lock", "bat", "ico",
    ];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            if recursive {
                collect_dir_inner(&p, true, out)?;
            }
            continue;
        }
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "dbfile" || ext.is_empty() {
            out.push(p);
        } else if !IGNORED.contains(&ext.as_str()) {
            if let Ok(mut f) = fs::File::open(&p) {
                let mut m = [0u8; 4];
                if f.read_exact(&mut m).is_ok() && &m == ZIP_MAGIC {
                    out.push(p);
                }
            }
        }
    }
    Ok(())
}

fn resolve_unique_cli_output(
    title: &str,
    note_id: &str,
    out_dir: &Path,
    used: &mut HashSet<String>,
) -> PathBuf {
    let base = sanitize_filename(title, "notein_document");
    let cand = format!("{}.pdf", base);
    if used.insert(cand.to_lowercase()) {
        return out_dir.join(cand);
    }
    let short: String = if !note_id.is_empty() {
        note_id.chars().take(8).collect()
    } else {
        "dup".to_string()
    };
    let mut cand = format!("{}_{}.pdf", base, short);
    let mut counter = 2usize;
    while !used.insert(cand.to_lowercase()) {
        cand = format!("{}_{}_{}.pdf", base, short, counter);
        counter += 1;
    }
    out_dir.join(cand)
}
