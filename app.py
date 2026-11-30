#!/usr/bin/env python3
"""
Application Web locale Notein Drive -> PDF (serveur FastAPI).

Lance un serveur HTTP local sur 127.0.0.1 et ouvre automatiquement l'interface
graphique dans le navigateur par défaut.

Exemples d'utilisation :
  gemini\\.venv\\Scripts\\python.exe gemini\\app.py
  gemini\\.venv\\Scripts\\python.exe gemini\\app.py --port 8765
  gemini\\.venv\\Scripts\\python.exe gemini\\app.py --mock-dir files_examples
"""

from __future__ import annotations

import argparse
import logging
import os
from pathlib import Path
import socket
import subprocess
import sys
import threading
import time
from typing import Optional
import webbrowser

# Permet de lancer le script depuis n'importe quel répertoire courant
BASE_DIR = Path(__file__).resolve().parent
if str(BASE_DIR) not in sys.path:
    sys.path.insert(0, str(BASE_DIR))

from fastapi import FastAPI, HTTPException, Query
from fastapi.concurrency import run_in_threadpool
from fastapi.responses import FileResponse
from fastapi.staticfiles import StaticFiles
import uvicorn

from drive_client import (
    BaseNoteinDriveClient,
    CredentialsMissingError,
    DEFAULT_SYNC_FOLDER_NAME,
    DriveClientError,
    GoogleDriveNoteinClient,
    LocalDirectoryMockClient,
    NotAuthenticatedError,
    SyncFolderNotFoundError,
)
from extract_pdf import NoteinExtractionError
from sync_service import NoteinSyncService


LOGGER = logging.getLogger("notein_app")
STATIC_DIR = BASE_DIR / "static"


def create_app(
    drive_client: Optional[BaseNoteinDriveClient] = None,
    output_dir: Optional[Path] = None,
    cache_dir: Optional[Path] = None,
    sync_folder_name: str = DEFAULT_SYNC_FOLDER_NAME,
) -> FastAPI:
    """Fabrique l'application FastAPI avec injection optionnelle (pour les tests)."""
    if drive_client is None:
        mock_dir_env = os.environ.get("NOTEIN_MOCK_DIR", "").strip()
        if mock_dir_env:
            drive_client = LocalDirectoryMockClient(Path(mock_dir_env))
        else:
            drive_client = GoogleDriveNoteinClient(
                base_dir=BASE_DIR,
                sync_folder_name=sync_folder_name,
            )

    sync_service = NoteinSyncService(
        drive_client=drive_client,
        base_dir=BASE_DIR,
        output_dir=output_dir,
        cache_dir=cache_dir,
    )

    app = FastAPI(title="Notein Drive -> PDF", version="1.0.0")
    app.state.drive = drive_client
    app.state.sync = sync_service

    if STATIC_DIR.is_dir():
        app.mount("/static", StaticFiles(directory=str(STATIC_DIR)), name="static")

    @app.get("/", include_in_schema=False)
    async def serve_index() -> FileResponse:
        index_file = STATIC_DIR / "index.html"
        if not index_file.is_file():
            raise HTTPException(status_code=500, detail="Interface statique introuvable.")
        return FileResponse(str(index_file), headers={"Cache-Control": "no-cache"})

    @app.get("/favicon.ico", include_in_schema=False)
    async def serve_favicon() -> FileResponse:
        ico_file = STATIC_DIR / "app.ico"
        if ico_file.is_file():
            return FileResponse(str(ico_file), media_type="image/x-icon")
        raise HTTPException(status_code=404, detail="Favicon introuvable.")

    @app.get("/api/status")
    async def api_status() -> dict:
        status = await run_in_threadpool(drive_client.get_auth_status)
        status["output_dir"] = str(sync_service.output_dir)
        return status

    @app.post("/api/auth/login")
    async def api_auth_login() -> dict:
        try:
            status = await run_in_threadpool(drive_client.authenticate_interactive)
            sync_service.reset_session_state()
            status["output_dir"] = str(sync_service.output_dir)
            return status
        except CredentialsMissingError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc
        except DriveClientError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc

    @app.post("/api/auth/logout")
    async def api_auth_logout() -> dict:
        await run_in_threadpool(drive_client.disconnect)
        sync_service.reset_session_state()
        status = await run_in_threadpool(drive_client.get_auth_status)
        status["output_dir"] = str(sync_service.output_dir)
        return status

    @app.get("/api/tree")
    async def api_tree(refresh: bool = Query(default=False)) -> dict:
        try:
            return await run_in_threadpool(sync_service.sync_and_get_tree, refresh)
        except NotAuthenticatedError as exc:
            raise HTTPException(status_code=401, detail=str(exc)) from exc
        except SyncFolderNotFoundError as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc
        except DriveClientError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc

    @app.post("/api/notes/{drive_id}/convert")
    async def api_convert_note(drive_id: str) -> dict:
        try:
            res = await run_in_threadpool(sync_service.ensure_pdf, drive_id)
            return {
                "drive_id": res.drive_id,
                "filename": res.filename,
                "pdf_url": f"/api/notes/{drive_id}/pdf",
                "output_path": str(res.pdf_path),
                "from_cache": res.from_cache,
                "mode_description": res.mode_description,
                "duration_ms": res.duration_ms,
            }
        except NotAuthenticatedError as exc:
            raise HTTPException(status_code=401, detail=str(exc)) from exc
        except KeyError as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc
        except (DriveClientError, NoteinExtractionError) as exc:
            raise HTTPException(status_code=500, detail=str(exc)) from exc

    @app.get("/api/notes/{drive_id}/pdf")
    async def api_serve_pdf(drive_id: str) -> FileResponse:
        try:
            pdf_path = await run_in_threadpool(sync_service.get_ready_pdf_path, drive_id)
        except NotAuthenticatedError as exc:
            raise HTTPException(status_code=401, detail=str(exc)) from exc
        except KeyError as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc
        except (DriveClientError, NoteinExtractionError) as exc:
            raise HTTPException(status_code=500, detail=str(exc)) from exc

        return FileResponse(
            path=str(pdf_path),
            media_type="application/pdf",
            filename=pdf_path.name,
            content_disposition_type="inline",
            headers={"Cache-Control": "no-store"},
        )

    @app.post("/api/open-output-dir")
    async def api_open_output_dir() -> dict:
        out_dir = sync_service.output_dir
        out_dir.mkdir(parents=True, exist_ok=True)
        try:
            if sys.platform.startswith("win"):
                os.startfile(str(out_dir))  # type: ignore[attr-defined]
            elif sys.platform == "darwin":
                subprocess.Popen(["open", str(out_dir)])
            else:
                subprocess.Popen(["xdg-open", str(out_dir)])
            return {"opened": True, "path": str(out_dir)}
        except Exception as exc:
            raise HTTPException(status_code=500, detail=str(exc)) from exc

    return app


def _pick_available_port(preferred: int = 8765) -> int:
    for port in (preferred, *range(preferred + 1, preferred + 20), 0):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            try:
                sock.bind(("127.0.0.1", port))
                return int(sock.getsockname()[1])
            except OSError:
                continue
    return preferred


def _open_browser_delayed(url: str, delay_s: float = 0.7) -> None:
    def _worker() -> None:
        time.sleep(delay_s)
        try:
            webbrowser.open(url)
        except Exception:
            pass

    threading.Thread(target=_worker, daemon=True).start()


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Lance l'interface web locale Notein Drive -> PDF."
    )
    parser.add_argument(
        "--port",
        type=int,
        default=8765,
        help="Port local HTTP (par défaut : 8765).",
    )
    parser.add_argument(
        "--folder",
        type=str,
        default=DEFAULT_SYNC_FOLDER_NAME,
        help=f"Nom du dossier de sync sur Google Drive (par défaut : {DEFAULT_SYNC_FOLDER_NAME}).",
    )
    parser.add_argument(
        "--mock-dir",
        type=Path,
        default=None,
        help="Dossier local de fichiers Notein pour tester sans connexion Google Drive.",
    )
    parser.add_argument(
        "--no-browser",
        action="store_true",
        help="Ne pas ouvrir automatiquement le navigateur au démarrage.",
    )
    args = parser.parse_args()

    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
        datefmt="%H:%M:%S",
    )

    client: Optional[BaseNoteinDriveClient] = None
    if args.mock_dir is not None:
        client = LocalDirectoryMockClient(args.mock_dir)

    app = create_app(drive_client=client, sync_folder_name=args.folder)
    port = _pick_available_port(args.port)
    url = f"http://127.0.0.1:{port}"
    LOGGER.info("Démarrage de Notein -> PDF sur %s", url)

    if not args.no_browser:
        _open_browser_delayed(url)

    uvicorn.run(app, host="127.0.0.1", port=port, log_level="warning")


if __name__ == "__main__":
    main()
