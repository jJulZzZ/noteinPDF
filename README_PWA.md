# Notein → PDF — Android Portable WebApp (PWA + Rust WebAssembly)

Installable, **100% client-side** Android WebApp powered by our Rust PDF engine compiled to WebAssembly (`wasm32-unknown-unknown`). Zero backend server required: your Android phone talks directly to your Google Drive (`drive.readonly`), converts `.dbfile` notes inside an offline Web Worker, caches PDFs in `IndexedDB`, and downloads each `.pdf` so it opens directly in your phone's native PDF reader.

> **Nothing private in Git**: Only generic HTML/JS/CSS/Wasm files live in `docs/`. Your notes, OAuth tokens, and `credentials.json` stay strictly between Google Cloud, Google Drive, and your phone's browser storage.

---

## Step 1 — Push `exp/pwa` to GitHub & Enable GitHub Pages (~1 min)

1. Push the `gemini/` repository (or push branch `exp/pwa`) to GitHub:
   ```powershell
   cd c:\Users\Jules\app-dev\noteinPDF\gemini
   git remote add origin https://github.com/<your-username>/<your-repo>.git   # skip if already added
   git push -u origin exp/pwa
   ```
   > **Note on Public vs. Private repos**: GitHub's free plan requires a **Public** repository to use GitHub Pages, unless you have **GitHub Pro / GitHub Student Developer Pack** (which enables Pages on Private repos). Because this PWA contains zero secrets and zero personal data (Google OAuth only lets your own Google Cloud test account sign in), a public repo is safe too.

2. In GitHub, open your repository → **Settings** → **Pages** (left sidebar):
   - **Source**: `Deploy from a branch`
   - **Branch**: `exp/pwa` | **Folder**: `/docs`
   - Click **Save**.

3. Wait ~1–2 minutes until GitHub shows your live URL:
   ```
   https://<your-username>.github.io/<your-repo>/
   ```

---

## Step 2 — Add a Web OAuth Client ID in Google Cloud (~2 min)

Your existing `credentials.json` is a *Desktop app* OAuth client (used by the Windows executable). For the browser PWA on Android, create a second **Web application** OAuth Client ID inside your exact same **`NoteinPDF`** Google Cloud project:

1. Open [Google Cloud Console → Credentials](https://console.cloud.google.com/apis/credentials) and select your **`NoteinPDF`** project (the same project where Google Drive API & your test user email are already enabled!).
2. Click **+ Create Credentials** → **OAuth client ID**.
3. Set **Application type** to **Web application**.
4. Name it e.g. `Notein PDF PWA`.
5. Under **Authorized JavaScript origins**, click **+ Add URI** and enter **exact origin without trailing slash**:
   ```
   https://<your-username>.github.io
   ```
   *(If you also want to test locally on PC, you can optionally add `http://127.0.0.1:8765` or `http://localhost:8765`.)*
6. Leave *Authorized redirect URIs* empty.
7. Click **Create**, then copy the **Client ID** (`xxxxxxxxxxxx-xxxxxxxxxxxxxxxx.apps.googleusercontent.com`).  
   *(No `client_secret` is ever needed or stored anywhere in the browser PWA.)*

> Optional: If you don't want to paste the Client ID on your phone later, you can paste it into `DEFAULT_GOOGLE_CLIENT_ID` inside [`docs/config.js`](docs/config.js), commit, and `git push`.

---

## Step 3 — Install on Your Android Phone & Use Offline

1. Open Chrome on your Android phone and navigate to:
   ```
   https://<your-username>.github.io/<your-repo>/
   ```
2. On first launch (if not set in `docs/config.js`), paste your **Google Web OAuth Client ID** (`....apps.googleusercontent.com`) and tap **Enregistrer et continuer**.
3. Tap Chrome's menu **⋮** (top-right) → **Install app** (or **Add to Home screen** / **Installer l'application**).
   - Android creates a fullscreen standalone **Notein PDF** app icon on your home screen.
4. Launch **Notein PDF** from your home screen, tap **Se connecter à Google Drive**, and choose your Google account.
5. Your entire folder tree (`NoteInDataSync`) loads directly from Drive metadata in **< 1 second**:
   - **Tap any note**: downloads `.dbfile` with live `%`, converts it to PDF on-device using Rust WebAssembly, saves it to your phone's local `IndexedDB` cache (`En cache ⚡`), and triggers a `.pdf` download to open in Android's native PDF reader.
   - **Tap a cached note again** (even in Airplane mode!): grabs the PDF from `IndexedDB` in **< 10 ms** without touching mobile data.
   - Use the gear icon (**⚙**) anytime to check cache size, clear cached PDFs, or view/update your Client ID.

---

## Rebuilding the Wasm Engine (Developers)

If you modify any Rust code under `wasm/src/`, rebuild `docs/pkg/notein_wasm*` before committing:

```powershell
cd c:\Users\Jules\app-dev\noteinPDF\gemini
powershell -ExecutionPolicy Bypass -File build_pwa.ps1
```
