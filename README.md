# Notein Drive → PDF

Application locale simple et rapide pour parcourir vos carnets et dossiers **Notein** synchronisés sur Google Drive (`Mon Drive/NoteInDataSync/`) **sans téléchargement préalable**, et convertir n'importe quelle note en **PDF vectoriel** en un seul clic.

---

## Fonctionnalités

- **Connexion Google Drive sécurisée (OAuth 2.0, lecture seule)** : permission `drive.readonly` uniquement — l'application ne peut ni modifier ni supprimer vos fichiers.
- **Arborescence complète sans télécharger les `.dbfile`** : reconstruit les dossiers, sous-dossiers et couleurs Notein (`.folders`) et associe chaque note en lisant uniquement `note_meta.json` via requêtes HTTP `Range` (~8 Ko par note au lieu de plusieurs Mo).
- **Conversion PDF 1-clic haute fidélité** :
  - **Carnets manuscrits purs** : PDF vectoriel complet (fond de papier, quadrillage/lignes, tracés stylo-plume sensibles à la pression, formes géométriques).
  - **PDF importés & annotés** : préserve le PDF original, réinsère les pages manuscrites ajoutées dans Notein, fusionne les surlignages (`QuoteEntity`) et les annotations manuscrites.
- **Cache local intelligent** : enregistre les PDF à plat dans `output/` et compare la date de modification (`modifiedTime`) Google Drive pour une ouverture instantanée si la note n'a pas été modifiée sur la tablette.

---

## Installation

```powershell
# Depuis le dossier gemini/
python -m venv .venv
.\.venv\Scripts\pip.exe install -r requirements.txt
```

---

## Configuration Google Drive (`credentials.json`)

> Gratuit, aucune carte bancaire requise (~3 minutes, à faire une seule fois).

1. Ouvrez [Google Cloud Console](https://console.cloud.google.com/) avec votre compte Google.
2. En haut à gauche, cliquez sur le sélecteur de projet → **Nouveau projet** → nommez-le `NoteinPDF` → **Créer**.
3. Allez dans **API et services → Bibliothèque** (*Library*), recherchez **`Google Drive API`** → **Activer** (*Enable*).
4. Allez dans **API et services → Écran d'autorisation OAuth** (*Google Auth Platform*) :
   - Cliquez sur **Commencer** (*Get started*), nom : `NoteinPDF`, audience : **Externe** (*External*) → **Créer**.
   - **Important** : dans **Audience → Utilisateurs de test** (*Test users*), cliquez sur **+ Add users** et ajoutez **votre propre adresse Gmail**, puis enregistrez. *(Sans cette étape, Google renvoie une erreur 403 `access_denied`).*
5. Allez dans **API et services → Identifiants / Clients** :
   - Cliquez sur **+ Créer des identifiants → ID client OAuth** (*OAuth client ID*).
   - Type d'application : **Application de bureau** (*Desktop app*) → **Créer**.
6. Téléchargez le fichier JSON, renommez-le en **`credentials.json`** et placez-le dans ce dossier (`gemini/credentials.json`).

> Les fichiers `credentials.json`, `token.json`, `cache/` et `output/` sont déjà listés dans `.gitignore` et ne seront jamais versionnés dans Git.

---

## Lancement

- **Méthode rapide (Windows)** : double-cliquez sur **`lancer_app.bat`**.
- **En ligne de commande** :

```powershell
# Depuis la racine du projet
gemini\.venv\Scripts\python.exe gemini\app.py

# Options utiles
gemini\.venv\Scripts\python.exe gemini\app.py --port 8765
gemini\.venv\Scripts\python.exe gemini\app.py --folder NoteInDataSync
gemini\.venv\Scripts\python.exe gemini\app.py --mock-dir files_examples
```

Le navigateur s'ouvre automatiquement sur `http://127.0.0.1:8765`. Au premier lancement, cliquez sur **Se connecter à Google Drive** : votre jeton de session sera sauvegardé dans `token.json` et rafraîchi automatiquement.

---

## Utilisation CLI directe (fichiers locaux)

Le moteur d'extraction autonome reste utilisable directement en ligne de commande :

```powershell
gemini\.venv\Scripts\python.exe gemini\extract_pdf.py files_examples
gemini\.venv\Scripts\python.exe gemini\extract_pdf.py "chemin\vers\note.dbfile" -o gemini\output
gemini\.venv\Scripts\python.exe gemini\extract_pdf.py files_examples --raw-only
```

---

## Architecture du dossier `gemini/`

- `app.py` — Serveur web local FastAPI et endpoints REST.
- `drive_client.py` — Client Google Drive OAuth 2.0, lecteur ZIP distant par plages HTTP `Range`, client mock local.
- `sync_service.py` — Cache incrémental (`cache/`), reconstruction de l'arborescence et cache de conversion PDF (`output/`).
- `extract_pdf.py` — Parseur binaire Notein (ZIP / SQLite Room / Protobuf) et générateur PDF PyMuPDF + repli pur Python.
- `static/` — Interface web légère (`index.html`, `styles.css`, `app.js`).
- `ANALYSE_FORMAT.md` — Documentation technique complète du format `.dbfile`.
