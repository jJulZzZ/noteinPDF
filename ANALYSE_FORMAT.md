# Analyse technique du format Notein `.dbfile`

> **Type MIME** : `application/vnd.notein-apps.dbfile`  
> **Application source** : Notein (`com.orion.notein.global`, Android)  
> **Échantillons analysés** : 3 fichiers réels issus de `files_examples/` couvrant les trois cas d'usage majeurs du format.

---

## 1. Synthèse exécutive

Un fichier `.dbfile` Notein (parfois exporté sans extension sous la forme `<Titre>_<UUID>`) est une **archive ZIP standard** (compression DEFLATE, méthode `8`) qui encapsule :

1. Une **base de données SQLite 3** (gérée par Android **Room**) nommée `note_database_note_<UUID>_db` contenant l'ensemble de la structure logique du carnet : ordre des pages, thèmes de papier, calques, surlignages de texte, formes géométriques et tracés manuscrits encodés en **Protocol Buffers (Protobuf)** ou JSON.
2. Des **fichiers JSON de métadonnées** (`note_meta.json`, `note_extra.json`, `note_in_flag.json`, `note_label.json`, `notepdf_lost_info.json`).
3. **Optionnellement**, le **document PDF d'origine en brut** (`note_pdf_<nom>...pdf`) lorsque la note a été créée à partir d'un PDF importé.

### Vue d'ensemble des 3 échantillons validés

| Échantillon (`files_examples/`) | Taille ZIP | PDF incorporé (`%PDF-`) | Taille SQLite | Pages (`page_list`) | Annotations SQLite | Profil |
| --- | ---: | --- | ---: | ---: | --- | --- |
| `DM Scratch_f82f08a4-...` | 2 454 Ko | **Non** | 8 724 Ko | 21 (A4 paysage, quadrillé) | 5 533 tracés Protobuf, 6 formes | Carnet manuscrit pur (Cas B) |
| `Forma passiva (esercizi)_d459590d-...` | 1 821 Ko | **Oui** (`1 953 Ko`, 7 p.) | 254 Ko | 7 (PDF A4 portrait) | 0 | PDF incorporé intact (Cas A) |
| `Poly_PHSE_JJGrephet-1_e5279688-...` | 1 013 Ko | **Oui** (`976 Ko`, 92 p.) | 1 270 Ko | 93 (**92 PDF + 1 page lignée insérée**) | 524 tracés Protobuf, 2 surligneurs JSON, 9 surlignages `QuoteEntity` | PDF incorporé + annotations & page insérée (Cas A + B) |

---

## 2. Inspection des signatures binaires (Magic Bytes)

L'inspection des premiers et derniers octets des trois échantillons confirme une structure identique :

- **Début de fichier (offset `0x00`)** : `50 4B 03 04` (`PK\x03\x04`) — en-tête local ZIP (version 2.0, drapeaux `0x0808` UTF-8 + descripteur de données, compression `0x0008` DEFLATE).
- **Fin de fichier** : `50 4B 05 06` (`PK\x05\x06`) — *End of Central Directory* ZIP.
- **Entrée `note_database_note_<UUID>_db` (décompressée)** : commence par `53 51 4C 69 74 65 20 66 6F 72 6D 61 74 20 33 00` (`SQLite format 3\x00`), taille de page 4 096 octets.
- **Entrée `note_pdf_*.pdf` (décompressée, lorsqu'elle est présente)** : commence par `%PDF-1.7` et se termine par `%%EOF`.

### Arborescence interne type de l'archive ZIP

```text
<note>.dbfile (archive ZIP)
├── note_database_note_<note_uuid>_db       # Base SQLite 3 (Android Room)
├── note_meta.json                          # Métadonnées principales (titre, UUID, dates, nb pages)
├── note_extra.json                         # Paramètres internes obfusqués ({"OooO00o":45,"OooO0O0":36})
├── note_in_flag.json                       # Drapeaux de compatibilité / migration
├── note_label.json                         # Étiquettes de note et de pages
├── notepdf_lost_info.json                  # Infos de récupération PDF (souvent 0 octet)
└── note_pdf_<titre>..._<pdf_uuid>.pdf      # [Optionnel] Flux PDF d'origine complet
```

---

## 3. Structure de la base SQLite (Android Room)

Les trois bases partagent le même schéma Room (`room_master_table.identity_hash = 71d0aa9121fd445d079f12a8eecebf83`) composé de 22 tables métier + `android_metadata` + `room_master_table`.

### 3.1 Tables clés exploitées pour l'extraction PDF

| Table | Rôle dans la reconstitution |
| --- | --- |
| `NoteContentEntity` | Contient `page_list` (tableau JSON ordonné des UUID de pages actives), `page_layer_list` (`["paper_theme", "default"]`), `default_page_id`, `pdf_info_id`. |
| `PageEntity` | Décrit chaque page : dimensions (`paper_spec`), orientation (`VERTICAL`/`HORIZONTAL`), thème/fond (`paper_theme`), marges ajoutées (`paper_padding`), rotation (`rotation_direction_index`), origine (`source`: `0`=modèle défaut, `1`=page de note, `2`=page PDF), état corbeille (`is_in_trash_bin`). |
| `PageLayerEntity` | Visibilité (`visible`) des calques (`paper_theme`, `default`, calques personnalisés). |
| `PdfInfoEntity` | Référence du PDF source (`id`, `pdf_path`, éventuel `password`). |
| `StrokeEntity` | Tous les tracés manuscrits (`ink_stroke_blob` en Protobuf, ou `record_json` / `ink_stroke_json` en JSON) + boîte englobante (`left`, `top`, `right`, `bottom`). |
| `ShapeEntity` | Formes géométriques vectorielles (`points` JSON, `color` ARGB 32 bits, `width`, `type`, `style`, `opacity_of_fill_color`). Exemple dans `DM Scratch` : `type = 7` (segment de droite). |
| `QuoteEntity` | Surlignages / soulignements liés au texte du PDF (`rect_list` JSON, `bg_color`, `underline_color`, `text`, `type = 4` pour le surlignage). |
| `TextBoxEntity` | Zones de texte tapées au clavier (absentes des 3 échantillons mais prises en charge par le script). |
| `CommentEntity` / `DualLinkSourceEntity` | Citations indexées dans le panneau de notes et liens bidirectionnels entre carnets (métadonnées non bloquantes pour le rendu de la page). |

> **Point important sur `PageEntity`** : la table contient systématiquement une ligne supplémentaire (`source = 0`, identifiée par `NoteContentEntity.default_page_id`) qui sert uniquement de modèle pour l'ajout de nouvelles pages. L'ordre exact et la liste réelle des pages du document doivent **toujours** être lus depuis `NoteContentEntity.page_list`.

### 3.2 Pages mixtes : `PdfPaperTheme` et `LambdaPaperTheme`

Dans `PageEntity.paper_theme` (JSON polymorphe Kotlin/Gson) :

- **Page issue du PDF incorporé** (`type = "...PdfPaperTheme"`) :
  - Contient `pageNum` (index 0-based dans le fichier `note_pdf_*.pdf`).
- **Page manuscrite / insérée** (`type = "...LambdaPaperTheme"`) :
  - `baseTheme` : couleur de fond (`ColorPaperTheme.color`, entier ARGB 32 bits signé ; ex. `-198156` $\rightarrow$ `#FCF9F4` papier crème dans `DM Scratch`, `-1` $\rightarrow$ `#FFFFFF` dans `Poly_PHSE`).
  - `paperStyle` : motif du papier et marges :
    - `NewSquarePaperStyle` (quadrillage, `DM Scratch` : `requiredItemSpace = 41.25`, marges `27.5` / `49.5`).
    - `NewLinePaperStyle` (lignes horizontales, page 55 insérée dans `Poly_PHSE` : `requiredItemSpace = 68.75`, marge haute `173.25`, marges latérales `60.5`).

L'échantillon `Poly_PHSE_JJGrephet-1` démontre un cas hybride réel : le PDF d'origine comporte 92 pages (`pageNum` 0 à 91), mais `page_list` en contient **93** car une page lignée manuscrite (393 tracés) a été insérée à l'index 54 (page 55).

---

## 4. Repères de coordonnées et correspondance PDF

- **Origine Notein** : coin **supérieur gauche** `(0, 0)`, axe $Y$ orienté vers le bas (repère Android Canvas).
- **Orientation** : dans `paper_spec`, `width` et `height` sont stockés en portrait (`1240 × 1754` pour un A4 à 150 DPI, soit `preciseWidth = 1240.1575`, `preciseHeight = 1753.937`). Si `page_orientation == "HORIZONTAL"`, la largeur et la hauteur sont **inversées** (`1754 × 1240`).
- **Conversion vers points PDF (72 DPI)** :
  - Pour une page manuscrite standard (150 DPI) : facteur $s = \frac{72}{150} = 0{,}48\text{ pt/px}$ (donne exactement `841.89 × 595.28 pt` pour un A4 paysage).
  - Pour une page PDF (`PdfPaperTheme`) : Notein fixe la largeur à `1240` et ajuste la hauteur proportionnellement au MediaBox (`1240 × 1604` pour US Letter `612 × 792 pt`, `1240 × 1754` pour A4 `595 × 842 pt`). Les facteurs d'échelle sont $s_x = W_{\text{pdf}} / W_{\text{notein}}$ et $s_y = H_{\text{pdf}} / H_{\text{notein}}$.
  - Cette correspondance a été **validée au pixel près** sur les 9 entrées `QuoteEntity` et les 2 surligneurs `record_json` de `Poly_PHSE` : l'extraction du texte PDF sous les rectangles transformés reproduit mot pour mot `QuoteEntity.text`.

---

## 5. Rétro-ingénierie des tracés (`StrokeEntity`)

### 5.1 Schéma Protobuf de `ink_stroke_blob`

Sur les 6 057 tracés Protobuf analysés (`5 533` dans `DM Scratch` + `524` dans `Poly_PHSE`), la structure wire-level est strictement constante et comprend 14 champs :

| Champ | Wire type | Type décodé | Signification |
| --- | --- | --- | --- |
| `1` | `2` (len) | `string` | Identifiant UUID du tracé (`StrokeEntity.id`) |
| `2` | `2` (len) | `string` | Identifiant du calque (`"default"`) |
| `3` | `0` (varint) | `int64` | Horodatage de création (ms Epoch) |
| `4` | `5` (32-bit) | `float32` | Diamètre nominal du pinceau (`brush_size`, ex. `5.23529`) |
| `5` | `0` (varint) | `uint64` | Couleur Android **`ColorLong` 64 bits** : `((ARGB32 & 0xFFFFFFFF) << 32) \| colorSpaceId` (ex. noir opaque `0xFF00000000000000`) |
| `6` | `5` (32-bit) | `float32` | Tolérance / `epsilon` (`0.01`) |
| `7` | `2` (len) | `string` | Famille de pinceau (`"notein-fountain-v2"`) |
| `8` | `0` (varint) | `int32` | Type d'outil (`1` = stylet) |
| `9` | `5` (32-bit) | `float32` | Unité physique `stroke_unit_length` (~`0.01` cm) |
| `10` | `2` (len) | `float32[2N]` | Coordonnées brutes empaquetées `[x0, y0, x1, y1, ...]` |
| `11` | `2` (len) | `float32[5N]` | 5 attributs par point : `[elapsed_ms, pressure, tilt_rad, orientation_rad, unit_len]` |
| `12` | `2` (len) | `float32[9]` | Matrice affine $3 \times 3$ (row-major) $M_{12}$ (échelle de capture / zoom écran) |
| `13` | `2` (len) | `float32[9]` | Matrice affine $3 \times 3$ (row-major) $M_{13}$ (transformation vers page + déplacements/redimensionnements lasso) |
| `14` | `2` (len, répété) | `message{1:str, 2:f32}` | Paramètres du pinceau (`pressure_correct`, `speed_correct`, `stability`) |

### 5.2 Transformation matricielle et calibration de largeur (validations clés)

1. **Transformation vers l'espace page** : les coordonnées du champ `10` ne sont **pas** directement en coordonnées page. L'analyse comparative sur l'ensemble des 6 057 tracés prouve que la transformation exacte est :
   $$\mathbf{P}_{\text{page}} = (M_{13} \cdot M_{12}) \cdot \begin{bmatrix} x_{\text{raw}} \\ y_{\text{raw}} \\ 1 \end{bmatrix}$$
   - Sans transformation : erreur médiane vs `left/top/right/bottom` SQLite = `344 px` (`DM Scratch`) / `390 px` (`Poly_PHSE`).
   - Avec $M_{13} \cdot M_{12}$ : erreur médiane = **`1.45 px`** (`DM Scratch`) / **`0.92 px`** (`Poly_PHSE`), correspondant exactement au demi-diamètre du trait.
   - Lorsque l'utilisateur redimensionne un groupe de tracés au lasso (observé sur la page 55 de `Poly_PHSE` avec un facteur `0.5341`), $M_{13} \cdot M_{12}$ encode automatiquement ce facteur d'échelle $s = \sqrt{|\det(M_{2\times 2})|}$, qui s'applique aussi à l'épaisseur du trait.

2. **Courbe pression $\rightarrow$ rayon et queues de levée de stylet** :
   - La comparaison entre boîtes englobantes SQLite et pressions $p \in [0, 1]$ sur les deux échantillons montre une relation linéaire identique : $\text{rayon} \approx 0{,}42 \cdot \text{brush\_size} \cdot s \cdot p$.
   - Certains tracés comportent en fin de geste des points de levée de stylet avec $p \le 0{,}001$ (ex. $p = 0{,}0001$) que Notein ne dessine pas ; leur filtrage supprime tout artefact de traînée parasite.

### 5.3 Format JSON alternatif (`StrokeEntity.record_json`)

Deux tracés de `Poly_PHSE` (page 68, surligneur jaune rectiligne) utilisent la colonne `record_json` au lieu de `ink_stroke_blob` :

```json
{
  "id": "2a2f1823-56de-4e0e-b36c-97546ef51d1b",
  "type": 9,
  "color": -466044,
  "width": 26.17647,
  "points": [{"x": 409.97, "y": 772.13, "p": 1.0, "action": 0}, {"x": 608.48, "y": 783.16, "p": 1.0, "action": 1}],
  "bounds": {"left": 396.88, "top": 759.05, "right": 621.57, "bottom": 796.25},
  "layerId": "default",
  "creationTime": 1793785351658
}
```

Les coordonnées y sont déjà exprimées dans le repère de la page Notein ; `color` est un entier ARGB 32 bits signé (`-466044` $\rightarrow$ `#FFF8E384`), appliqué en mode semi-transparent pour préserver la lisibilité du texte sous-jacent.

---

## 6. Stratégie d'extraction et d'utilisation de `extract_pdf.py`

Le script [extract_pdf.py](file:///c:/Users/Jules/app-dev/noteinPDF/gemini/extract_pdf.py) implémente automatiquement trois parcours selon le contenu détecté :

1. **Cas A — PDF incorporé sans modification (ou option `--raw-only`)** : extraction directe octet pour octet du flux `note_pdf_*.pdf` sans perte ni réencodage.
2. **Cas A + B — PDF incorporé enrichi** (avec `PyMuPDF`) : recomposition respectant l'ordre `page_list`, insertion des pages manuscrites (`LambdaPaperTheme`), regroupement des plages consécutives de pages PDF source + `garbage=4` (évitant la duplication des polices embarquées), préservation du sommaire (TOC), ajout des annotations `Highlight` (`QuoteEntity`), des surligneurs, des formes et des tracés vectoriels.
3. **Cas B — Carnet manuscrit pur** : génération d'un PDF vectoriel multipage (fond de papier, quadrillage/lignes, formes et rubans polygonaux vectoriels à largeur variable sensible à la pression). Un moteur PDF 1.4 **pur Python** (zéro dépendance externe) sert de repli automatique si `PyMuPDF` n'est pas installé.

### Commandes d'exécution

```bash
# Installation de la dépendance recommandée (dans un environnement virtuel)
pip install -r gemini/requirements.txt

# Traitement d'un dossier complet -> génère les PDF dans gemini/output/
python gemini/extract_pdf.py files_examples

# Traitement d'un seul fichier .dbfile vers un dossier personnalisé
python gemini/extract_pdf.py "chemin/vers/note.dbfile" -o gemini/output

# Extraction du PDF original brut uniquement (sans annotations Notein)
python gemini/extract_pdf.py files_examples --raw-only

# Export de carnets manuscrits sans fond ni quadrillage (idéal pour impression)
python gemini/extract_pdf.py files_examples --no-background
```

### Résultats validés sur les échantillons

| Fichier généré (`gemini/output/`) | Pages | Taille | Mode appliqué |
| --- | ---: | ---: | --- |
| `DM Scratch.pdf` | 21 | 2 403 Ko | Reconstruction vectorielle (A4 paysage, fond crème quadrillé, 5 533 tracés + 6 formes) |
| `Forma passiva (esercizi).pdf` | 7 | 1 907 Ko | Extraction directe sans perte du PDF original |
| `Poly_PHSE_JJGrephet-1.pdf` | 93 | 1 087 Ko | PDF enrichi (92 pages PDF + 1 page lignée insérée, 9 surlignages, 526 tracés) |
