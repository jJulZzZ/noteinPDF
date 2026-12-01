use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio_util_stream::ReaderStream;
use tower_http::services::ServeDir;

use crate::drive::NotAuthenticatedError;
use crate::sync::{NoteNotFoundError, NoteinSyncService};

#[derive(Clone)]
pub struct AppState {
    pub sync: Arc<NoteinSyncService>,
    pub static_dir: PathBuf,
}

#[derive(Deserialize)]
pub struct TreeQuery {
    #[serde(default)]
    pub refresh: bool,
}

pub fn build_router(state: AppState) -> Router {
    let static_service = ServeDir::new(&state.static_dir);

    Router::new()
        .route("/", get(serve_index))
        .route("/favicon.ico", get(serve_favicon))
        .route("/api/status", get(api_status))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/tree", get(api_tree))
        .route("/api/notes/{drive_id}/convert", post(api_convert_note))
        .route("/api/notes/{drive_id}/pdf", get(api_serve_pdf))
        .route("/api/open-output-dir", post(api_open_output_dir))
        .nest_service("/static", static_service)
        .with_state(state)
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": msg.into() }))).into_response()
}

fn map_anyhow_error(err: anyhow::Error) -> Response {
    if err.downcast_ref::<NotAuthenticatedError>().is_some() {
        return json_error(StatusCode::UNAUTHORIZED, err.to_string());
    }
    if err.downcast_ref::<NoteNotFoundError>().is_some() {
        return json_error(StatusCode::NOT_FOUND, err.to_string());
    }
    let msg = err.to_string();
    if msg.contains("introuvable sur votre Google Drive") {
        return json_error(StatusCode::NOT_FOUND, msg);
    }
    if msg.contains("credentials.json introuvable") {
        return json_error(StatusCode::BAD_REQUEST, msg);
    }
    json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
}

async fn serve_index(State(st): State<AppState>) -> Response {
    let path = st.static_dir.join("index.html");
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Interface statique introuvable."),
    }
}

async fn serve_favicon(State(st): State<AppState>) -> Response {
    let path = st.static_dir.join("app.ico");
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, HeaderValue::from_static("image/x-icon"))],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_status(State(st): State<AppState>) -> Response {
    let mut status = st.sync.drive.get_auth_status().await;
    status.output_dir = Some(st.sync.output_dir.display().to_string());
    Json(status).into_response()
}

async fn api_auth_login(State(st): State<AppState>) -> Response {
    match st.sync.drive.authenticate_interactive().await {
        Ok(mut status) => {
            st.sync.reset_session_state().await;
            status.output_dir = Some(st.sync.output_dir.display().to_string());
            Json(status).into_response()
        }
        Err(e) => map_anyhow_error(e),
    }
}

async fn api_auth_logout(State(st): State<AppState>) -> Response {
    let _ = st.sync.drive.disconnect().await;
    st.sync.reset_session_state().await;
    let mut status = st.sync.drive.get_auth_status().await;
    status.output_dir = Some(st.sync.output_dir.display().to_string());
    Json(status).into_response()
}

async fn api_tree(State(st): State<AppState>, Query(q): Query<TreeQuery>) -> Response {
    match st.sync.sync_and_get_tree(q.refresh).await {
        Ok(tree) => Json(tree).into_response(),
        Err(e) => map_anyhow_error(e),
    }
}

async fn api_convert_note(
    State(st): State<AppState>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let drive_id = urlencoding::decode(&raw_id)
        .map(|c| c.into_owned())
        .unwrap_or(raw_id);
    match st.sync.ensure_pdf(&drive_id).await {
        Ok(res) => {
            let encoded = urlencoding::encode(&res.drive_id);
            Json(json!({
                "drive_id": res.drive_id,
                "filename": res.filename,
                "pdf_url": format!("/api/notes/{}/pdf", encoded),
                "output_path": res.pdf_path.display().to_string(),
                "from_cache": res.from_cache,
                "mode_description": res.mode_description,
                "duration_ms": res.duration_ms,
            }))
            .into_response()
        }
        Err(e) => map_anyhow_error(e),
    }
}

async fn api_serve_pdf(
    State(st): State<AppState>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let drive_id = urlencoding::decode(&raw_id)
        .map(|c| c.into_owned())
        .unwrap_or(raw_id);

    let res = match st.sync.ensure_pdf(&drive_id).await {
        Ok(r) => r,
        Err(e) => return map_anyhow_error(e),
    };

    let file = match tokio::fs::File::open(&res.pdf_path).await {
        Ok(f) => f,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let safe_ascii = res
        .filename
        .chars()
        .map(|c| if c.is_ascii() && c != '"' { c } else { '_' })
        .collect::<String>();
    let disp = format!(
        "inline; filename=\"{}\"; filename*=UTF-8''{}",
        safe_ascii,
        urlencoding::encode(&res.filename)
    );

    let stream = ReaderStream::new(file);
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if len > 0 {
        if let Ok(hv) = HeaderValue::from_str(&len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, hv);
        }
    }
    if let Ok(hv) = HeaderValue::from_str(&disp) {
        headers.insert(header::CONTENT_DISPOSITION, hv);
    }
    resp
}

async fn api_open_output_dir(State(st): State<AppState>) -> Response {
    let out_dir = &st.sync.output_dir;
    let _ = std::fs::create_dir_all(out_dir);

    #[cfg(target_os = "windows")]
    let res = std::process::Command::new("explorer.exe").arg(out_dir).spawn();
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(out_dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(out_dir).spawn();

    match res {
        Ok(_) => Json(json!({ "opened": true, "path": out_dir.display().to_string() })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Petit adaptateur léger évitant d'ajouter `tokio-util` complet en dépendance.
mod tokio_util_stream {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    pub struct ReaderStream<R> {
        reader: Option<R>,
        buf_size: usize,
    }

    impl<R: AsyncRead + Unpin> ReaderStream<R> {
        pub fn new(reader: R) -> Self {
            Self {
                reader: Some(reader),
                buf_size: 65_536,
            }
        }
    }

    impl<R: AsyncRead + Unpin> futures::Stream for ReaderStream<R> {
        type Item = Result<Vec<u8>, io::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let buf_size = self.buf_size;
            let Some(ref mut reader) = self.reader else {
                return Poll::Ready(None);
            };
            let mut buf = vec![0u8; buf_size];
            let mut read_buf = ReadBuf::new(&mut buf);
            match Pin::new(reader).poll_read(cx, &mut read_buf) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(e)) => {
                    self.reader = None;
                    Poll::Ready(Some(Err(e)))
                }
                Poll::Ready(Ok(())) => {
                    let n = read_buf.filled().len();
                    if n == 0 {
                        self.reader = None;
                        Poll::Ready(None)
                    } else {
                        buf.truncate(n);
                        Poll::Ready(Some(Ok(buf)))
                    }
                }
            }
        }
    }
}
