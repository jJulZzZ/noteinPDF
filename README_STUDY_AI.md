# Notein Study AI — PWA Sans Serveur (PC & Android)

Extension de la PWA **Notein → PDF** sur la branche **`exp/study-ai`** :
- **Fichiers** : arborescence Notein Drive, téléchargement PDF instantané vers votre lecteur Android et épinglage manuel (`★`) de vos dossiers de **Cours**.
- **Sommaires** : indexation incrémentale **page par page** via empreintes SQLite Rust WebAssembly (`notein_wasm`), avec détection de changements et sauvegarde Markdown/JSON.
- **Chat IA (Harness Gemini)** : sélecteur dynamique de modèles (`/v1beta/models`), lecture multimodale de pages manuscrites à la demande (`read_note_pages`), équations **KaTeX**, citations cliquables ouvrant un aperçu **PDF.js** à la page exacte, jauge de contexte et **compaction** de conversation.
- **Révisions** : QCM interactifs avec suivi des points faibles, Fiches pliables & Flashcards, **Résumé du dernier cours** et **Plan de révision**.
- **Synchronisation PC ↔ Android** : stockée dans le dossier caché isolé **`appDataFolder`** (`drive.appdata`) de votre Google Drive, sans jamais modifier `NoteInDataSync`.

---

## 1. Déployer sur GitHub Pages

1. Poussez la branche **`exp/study-ai`** sur GitHub :
   ```powershell
   git push -u origin exp/study-ai
   ```
2. Dans **GitHub → Settings → Pages** :
   - **Source** : `Deploy from a branch`
   - **Branch** : `exp/study-ai` | **Folder** : `/docs`
   - Cliquez sur **Save**.

---

## 2. Configurer Google Drive (`drive.readonly` + `drive.appdata`) & votre Clé Gemini

1. **Google Cloud (OAuth Web)** : gardez le même Web Client ID que pour `exp/pwa` (origine `https://<username>.github.io`). À la première connexion sur `exp/study-ai`, Google demandera une seule fois l'autorisation complémentaire `drive.appdata` (dossier caché réservé à l'application).
2. **Clé API Gemini (Google AI Studio)** :
   - Créez une clé sur [aistudio.google.com/apikey](https://aistudio.google.com/apikey).
   - *(Recommandé pour une PWA publique)* Dans Google Cloud Console → Identifiants → votre clé API, ajoutez une restriction **Référents HTTP** limitée à `https://<username>.github.io/*`.
   - Dans l'app, ouvrez **⚙ Réglages**, collez la clé API, cliquez sur **Charger modèles**, choisissez le modèle par défaut pour les Sommaires (ex. Flash / Flash-Lite), puis **Enregistrer**.

---

## 3. Flux quotidien de révision

1. Dans **Fichiers**, touchez **☆** sur vos dossiers de cours actifs (ex. `phy stat`).
2. Dans **Sommaires**, cliquez sur **Mettre à jour** : seules les pages ajoutées ou modifiées sont découpées en mini-PDF Wasm et envoyées à Gemini.
3. Ouvrez **Chat IA** ou **Révisions** pour poser vos questions, lancer des QCM, réviser vos flashcards, générer un rappel du dernier cours ou planifier vos révisions jusqu'à l'examen.
4. Sur **Chat IA**, surveillez la jauge de tokens et cliquez sur **Compacter** quand une longue session se remplit.
