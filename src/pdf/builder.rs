use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use rayon::prelude::*;

use crate::notein::models::{NoteinDocument, STANDARD_PX_TO_PT};
use crate::pdf::stream_writer::render_compressed_page_stream;

pub struct PdfBuilder {
    pub raw_only: bool,
    pub render_background: bool,
}

impl PdfBuilder {
    pub fn new(raw_only: bool, render_background: bool) -> Self {
        Self {
            raw_only,
            render_background,
        }
    }

    pub fn build(&self, doc: &NoteinDocument, output_path: &Path) -> Result<String> {
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }

        if self.raw_only {
            if let Some(ref raw_pdf) = doc.embedded_pdf_bytes {
                write_bytes_atomic(output_path, raw_pdf)?;
                return Ok("extraction directe du PDF incorporé (--raw-only)".to_string());
            }
        }

        if let Some(ref raw_pdf) = doc.embedded_pdf_bytes {
            return self.build_from_embedded_pdf(doc, raw_pdf, output_path);
        }

        if doc.pages.is_empty() {
            bail!("Aucune page exploitable trouvée dans la base SQLite et aucun PDF incorporé.");
        }

        self.build_pure_notes_parallel(doc, output_path)?;
        Ok(format!(
            "reconstruction vectorielle multi-cœurs ({} pages)",
            doc.pages.len()
        ))
    }

    /// Cas C : Carnet manuscrit pur — génération parallèle `rayon` de toutes les pages
    /// et assemblage PDF 1.4 direct en mémoire (zéro overhead d'arbre d'objets).
    fn build_pure_notes_parallel(&self, doc: &NoteinDocument, output_path: &Path) -> Result<()> {
        let render_bg = self.render_background;

        // Parallélisation sur tous les cœurs CPU : géométrie + formatage + compression zlib
        let rendered_pages: Vec<(f32, f32, i32, Vec<u8>)> = doc
            .pages
            .par_iter()
            .map(|page| {
                let pw = (page.width + page.padding.0 + page.padding.2) * STANDARD_PX_TO_PT;
                let ph = (page.height + page.padding.1 + page.padding.3) * STANDARD_PX_TO_PT;
                let rot = (page.rotation_quarter_turns * 90).rem_euclid(360);
                let compressed =
                    render_compressed_page_stream(page, 0.0, 0.0, pw, ph, false, render_bg)
                        .unwrap_or_else(|| zlib_empty_stream());
                (pw, ph, rot, compressed)
            })
            .collect();

        // Assemblage binaire direct du fichier PDF
        // Objets :
        //   1 = Catalog
        //   2 = Pages
        //   3 = Resources partagées (ExtGState)
        //   4 = Info (Title / Creator)
        //   5.. = paires (ContentStream, Page)
        let n_pages = rendered_pages.len();
        let total_objs = 4 + 2 * n_pages;
        let mut offsets: Vec<usize> = Vec::with_capacity(total_objs + 1);
        offsets.push(0);

        let total_stream_bytes: usize = rendered_pages.iter().map(|p| p.3.len() + 256).sum();
        let mut out: Vec<u8> = Vec::with_capacity(1024 + total_stream_bytes);
        out.extend_from_slice(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n");

        // 1: Catalog
        offsets.push(out.len());
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

        // 2: Pages
        offsets.push(out.len());
        write!(out, "2 0 obj\n<< /Type /Pages /Kids [")?;
        for idx in 0..n_pages {
            let page_obj_id = 6 + 2 * idx;
            write!(out, "{} 0 R ", page_obj_id)?;
        }
        writeln!(out, "] /Count {} >>\nendobj", n_pages)?;

        // 3: Shared Resources (ExtGState avec modes Multiply et Normal)
        offsets.push(out.len());
        out.extend_from_slice(
            b"3 0 obj\n<< /ExtGState << \
              /GSN << /Type /ExtGState /BM /Normal /ca 1 /CA 1 >> \
              /GSH << /Type /ExtGState /BM /Multiply /ca 0.85 /CA 0.85 >> \
              /GSM << /Type /ExtGState /BM /Multiply /ca 0.45 /CA 0.45 >> \
              /GSG << /Type /ExtGState /BM /Normal /ca 0.65 /CA 0.65 >> \
              >> >>\nendobj\n",
        );

        // 4: Document Info
        offsets.push(out.len());
        let escaped_title = escape_pdf_string(&doc.title);
        writeln!(
            out,
            "4 0 obj\n<< /Title ({}) /Creator (Notein PDF Rust Engine) >>\nendobj",
            escaped_title
        )?;

        // 5.. : Content stream + Page object pour chaque page
        for (idx, (pw, ph, rot, comp)) in rendered_pages.into_iter().enumerate() {
            let content_id = 5 + 2 * idx;
            let page_id = 6 + 2 * idx;

            offsets.push(out.len());
            writeln!(
                out,
                "{} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream",
                content_id,
                comp.len()
            )?;
            out.extend_from_slice(&comp);
            out.extend_from_slice(b"\nendstream\nendobj\n");

            offsets.push(out.len());
            if rot != 0 {
                writeln!(
                    out,
                    "{} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.2} {:.2}] /Rotate {} /Resources 3 0 R /Contents {} 0 R >>\nendobj",
                    page_id, pw, ph, rot, content_id
                )?;
            } else {
                writeln!(
                    out,
                    "{} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.2} {:.2}] /Resources 3 0 R /Contents {} 0 R >>\nendobj",
                    page_id, pw, ph, content_id
                )?;
            }
        }

        let xref_offset = out.len();
        writeln!(out, "xref\n0 {}", total_objs + 1)?;
        out.extend_from_slice(b"0000000000 65535 f \n");
        for &off in &offsets[1..] {
            writeln!(out, "{:010} 00000 n ", off)?;
        }
        writeln!(
            out,
            "trailer\n<< /Size {} /Root 1 0 R /Info 4 0 R >>\nstartxref\n{}\n%%EOF",
            total_objs + 1,
            xref_offset
        )?;

        write_bytes_atomic(output_path, &out)?;
        Ok(())
    }

    /// Cas A & B : PDF incorporé (copie directe instantanée si intact, ou édition in-place `lopdf` + `rayon`).
    fn build_from_embedded_pdf(
        &self,
        doc: &NoteinDocument,
        raw_pdf: &[u8],
        output_path: &Path,
    ) -> Result<String> {
        // Raccourci ultra-rapide : si les pages SQLite sont strictement séquentielles (0..N)
        // sans aucune annotation, rotation ni marge, vérifie d'abord sans parser tout le PDF.
        if doc.pages.is_empty() {
            write_bytes_atomic(output_path, raw_pdf)?;
            return Ok("extraction directe sans perte du PDF original".to_string());
        }

        let normalized_cow = normalize_quirky_pdf_headers(raw_pdf);
        let mut pdf = Document::load_mem(&normalized_cow)
            .context("Impossible de charger le PDF incorporé")?;
        let src_pages_map: BTreeMap<u32, ObjectId> = pdf.get_pages();
        let src_page_ids: Vec<ObjectId> = src_pages_map.values().copied().collect();
        let src_count = src_page_ids.len();

        // Cas A : Aucune modification ni annotation -> copie directe octet pour octet !
        if !doc.has_visual_modifications_over_pdf(src_count) {
            write_bytes_atomic(output_path, raw_pdf)?;
            return Ok(format!(
                "extraction directe sans perte du PDF original ({} pages)",
                src_count
            ));
        }

        // Supprime les anciens conteneurs `/ObjStm` déjà décompressés par `lopdf` à l'ouverture
        // afin de ne pas conserver d'objets morts à la réécriture.
        pdf.objects.retain(|_, obj| {
            if let Object::Stream(ref s) = obj {
                if s.dict.get(b"Type").and_then(Object::as_name).ok() == Some(b"ObjStm") {
                    return false;
                }
            }
            true
        });

        // Propage les attributs hérités (/Resources, /MediaBox, /CropBox, /Rotate) vers
        // chaque page feuille avant d'aplatir l'arbre `/Pages`.
        for &pid in &src_page_ids {
            materialize_inherited_page_attrs(&mut pdf, pid);
        }

        // Extrait les boîtes (x0, y0, w, h) de chaque page PDF source
        let src_boxes: Vec<(f32, f32, f32, f32)> = src_page_ids
            .iter()
            .map(|&pid| extract_page_box(&pdf, pid))
            .collect();

        // Calcule l'échelle de référence (pt/px) pour les éventuelles pages insérées
        let ref_scale = doc
            .pages
            .iter()
            .find_map(|p| {
                let pnum = p.pdf_page_num?;
                let &(_, _, pw, _) = src_boxes.get(pnum)?;
                if p.width > 0.0 {
                    Some(pw / p.width)
                } else {
                    None
                }
            })
            .unwrap_or(STANDARD_PX_TO_PT);

        // Pré-calcul multi-cœurs (`rayon`) des flux d'annotations / pages insérées !
        let render_bg = self.render_background;
        let rendered_overlays: Vec<(Option<Vec<u8>>, (f32, f32, f32, f32))> = doc
            .pages
            .par_iter()
            .map(|page| {
                if let Some(pnum) = page.pdf_page_num {
                    if pnum < src_count {
                        let (x0, y0, pw, ph) = src_boxes[pnum];
                        let stream = render_compressed_page_stream(
                            page, x0, y0, pw, ph, true, render_bg,
                        );
                        return (stream, (x0, y0, pw, ph));
                    }
                }
                let scale = if page.paper_spec_name == "PDF" {
                    ref_scale
                } else {
                    STANDARD_PX_TO_PT
                };
                let pw = page.width * scale;
                let ph = page.height * scale;
                let stream =
                    render_compressed_page_stream(page, 0.0, 0.0, pw, ph, false, render_bg);
                (stream, (0.0, 0.0, pw, ph))
            })
            .collect();

        // Objets partagés : dictionnaire ExtGState et encadrement q / Q pour isoler le CTM source
        let ext_gs_dict = build_ext_gstate_dict();
        let ext_gs_id = pdf.add_object(ext_gs_dict.clone());
        let q_save_id = pdf.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()));
        let q_restore_id = pdf.add_object(Stream::new(dictionary! {}, b"\nQ\n".to_vec()));

        let root_pages_id = pdf
            .catalog()
            .context("Catalog PDF introuvable")?
            .get(b"Pages")
            .and_then(Object::as_reference)
            .context("Référence /Pages introuvable dans Catalog")?;

        let mut new_kids: Vec<Object> = Vec::with_capacity(doc.pages.len());
        let mut used_src_pages = std::collections::HashSet::new();

        for (page, (overlay_opt, (_x0, _y0, pw, ph))) in
            doc.pages.iter().zip(rendered_overlays.into_iter())
        {
            if let Some(pnum) = page.pdf_page_num {
                if pnum < src_count {
                    let mut target_page_id = src_page_ids[pnum];
                    // Si la même page PDF était référencée deux fois dans Notein, on clone le dict
                    if !used_src_pages.insert(target_page_id) {
                        if let Ok(cloned) = pdf.get_object(target_page_id).cloned() {
                            target_page_id = pdf.add_object(cloned);
                        }
                    }

                    // Met à jour Parent et Rotation éventuelle
                    if let Ok(page_dict) =
                        pdf.get_object_mut(target_page_id).and_then(Object::as_dict_mut)
                    {
                        page_dict.set("Parent", Object::Reference(root_pages_id));
                        if page.rotation_quarter_turns != 0 {
                            let cur_rot = page_dict
                                .get(b"Rotate")
                                .and_then(Object::as_i64)
                                .unwrap_or(0) as i32;
                            let new_rot =
                                (cur_rot + page.rotation_quarter_turns * 90).rem_euclid(360);
                            page_dict.set("Rotate", Object::Integer(new_rot as i64));
                        }
                    }

                    if let Some(comp_bytes) = overlay_opt {
                        attach_overlay_to_existing_page(
                            &mut pdf,
                            target_page_id,
                            comp_bytes,
                            q_save_id,
                            q_restore_id,
                            &ext_gs_dict,
                        )?;
                    }

                    new_kids.push(Object::Reference(target_page_id));
                    continue;
                }
            }

            // Page manuscrite insérée (LambdaPaperTheme)
            let comp_bytes = overlay_opt.unwrap_or_else(zlib_empty_stream);
            let stream_id = pdf.add_object(Stream::new(
                dictionary! { "Filter" => "FlateDecode" },
                comp_bytes,
            ));
            let mut new_page_dict = dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(root_pages_id),
                "MediaBox" => vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Real(pw),
                    Object::Real(ph),
                ],
                "Resources" => dictionary! {
                    "ExtGState" => Object::Reference(ext_gs_id),
                },
                "Contents" => Object::Reference(stream_id),
            };
            if page.rotation_quarter_turns != 0 {
                let rot = (page.rotation_quarter_turns * 90).rem_euclid(360);
                new_page_dict.set("Rotate", Object::Integer(rot as i64));
            }
            let new_page_id = pdf.add_object(new_page_dict);
            new_kids.push(Object::Reference(new_page_id));
        }

        // Remplace le nœud racine `/Pages` par la liste ordonnée aplatie
        let final_count = new_kids.len() as i64;
        if let Ok(pages_dict) = pdf.get_object_mut(root_pages_id).and_then(Object::as_dict_mut) {
            pages_dict.set("Type", "Pages");
            pages_dict.set("Kids", Object::Array(new_kids));
            pages_dict.set("Count", Object::Integer(final_count));
            pages_dict.remove(b"Parent");
        }

        let mut out_buf = Vec::with_capacity(raw_pdf.len() + 131_072);
        pdf.save_to(&mut out_buf)
            .context("Échec de la sérialisation du PDF modifié")?;
        write_bytes_atomic(output_path, &out_buf)?;

        let n_strokes: usize = doc.pages.iter().map(|p| p.strokes.len()).sum();
        let n_quotes: usize = doc.pages.iter().map(|p| p.quotes.len()).sum();
        let n_inserted = doc
            .pages
            .iter()
            .filter(|p| p.pdf_page_num.is_none())
            .count();

        Ok(format!(
            "PDF enrichi multi-cœurs ({} pages dont {} insérée(s), {} surlignage(s), {} tracé(s))",
            doc.pages.len(),
            n_inserted,
            n_quotes,
            n_strokes
        ))
    }
}

fn build_ext_gstate_dict() -> Dictionary {
    dictionary! {
        "GSN" => dictionary! { "Type" => "ExtGState", "BM" => "Normal", "ca" => 1, "CA" => 1 },
        "GSH" => dictionary! { "Type" => "ExtGState", "BM" => "Multiply", "ca" => 0.85f32, "CA" => 0.85f32 },
        "GSM" => dictionary! { "Type" => "ExtGState", "BM" => "Multiply", "ca" => 0.45f32, "CA" => 0.45f32 },
        "GSG" => dictionary! { "Type" => "ExtGState", "BM" => "Normal", "ca" => 0.65f32, "CA" => 0.65f32 },
    }
}

fn attach_overlay_to_existing_page(
    pdf: &mut Document,
    page_id: ObjectId,
    comp_overlay: Vec<u8>,
    q_save_id: ObjectId,
    q_restore_id: ObjectId,
    ext_gs_entries: &Dictionary,
) -> Result<()> {
    let overlay_id = pdf.add_object(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        comp_overlay,
    ));

    // Résout les `/Resources` actuelles en les clonant pour ne pas muter une ressource partagée
    let mut resources_dict = pdf
        .get_object(page_id)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Resources").ok())
        .and_then(|res_obj| match res_obj {
            Object::Reference(rid) => pdf.get_object(*rid).and_then(Object::as_dict).ok().cloned(),
            Object::Dictionary(dict) => Some(dict.clone()),
            _ => None,
        })
        .unwrap_or_else(Dictionary::new);

    let mut gs_dict = resources_dict
        .get(b"ExtGState")
        .ok()
        .and_then(|gs_obj| match gs_obj {
            Object::Reference(rid) => pdf.get_object(*rid).and_then(Object::as_dict).ok().cloned(),
            Object::Dictionary(dict) => Some(dict.clone()),
            _ => None,
        })
        .unwrap_or_else(Dictionary::new);

    for (k, v) in ext_gs_entries.iter() {
        gs_dict.set(k.clone(), v.clone());
    }
    resources_dict.set("ExtGState", Object::Dictionary(gs_dict));

    // Construit le nouveau tableau `/Contents` : [q_save, ...existants..., q_restore, overlay]
    let existing_contents = pdf
        .get_object(page_id)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Contents").ok())
        .cloned();

    let mut new_contents: Vec<Object> = Vec::with_capacity(6);
    match existing_contents {
        Some(Object::Reference(cid)) => {
            new_contents.push(Object::Reference(q_save_id));
            new_contents.push(Object::Reference(cid));
            new_contents.push(Object::Reference(q_restore_id));
        }
        Some(Object::Array(arr)) if !arr.is_empty() => {
            new_contents.push(Object::Reference(q_save_id));
            new_contents.extend(arr);
            new_contents.push(Object::Reference(q_restore_id));
        }
        Some(Object::Stream(st)) => {
            let sid = pdf.add_object(Object::Stream(st));
            new_contents.push(Object::Reference(q_save_id));
            new_contents.push(Object::Reference(sid));
            new_contents.push(Object::Reference(q_restore_id));
        }
        _ => {}
    }
    new_contents.push(Object::Reference(overlay_id));

    if let Ok(page_dict) = pdf.get_object_mut(page_id).and_then(Object::as_dict_mut) {
        page_dict.set("Resources", Object::Dictionary(resources_dict));
        page_dict.set("Contents", Object::Array(new_contents));
    }

    Ok(())
}

fn materialize_inherited_page_attrs(pdf: &mut Document, page_id: ObjectId) {
    const INHERITABLE: &[&[u8]] = &[b"Resources", b"MediaBox", b"CropBox", b"Rotate"];
    let mut missing: Vec<&[u8]> = Vec::new();
    let mut parent_opt: Option<ObjectId> = None;

    if let Ok(dict) = pdf.get_object(page_id).and_then(Object::as_dict) {
        for &key in INHERITABLE {
            if !dict.has(key) {
                missing.push(key);
            }
        }
        parent_opt = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    if missing.is_empty() {
        return;
    }

    let mut found: Vec<(&[u8], Object)> = Vec::new();
    let mut cur = parent_opt;
    let mut depth = 0;
    while let Some(pid) = cur {
        if depth > 16 || missing.is_empty() {
            break;
        }
        depth += 1;
        let Ok(pdict) = pdf.get_object(pid).and_then(Object::as_dict) else {
            break;
        };
        missing.retain(|&key| {
            if let Ok(val) = pdict.get(key) {
                found.push((key, val.clone()));
                false
            } else {
                true
            }
        });
        cur = pdict.get(b"Parent").and_then(Object::as_reference).ok();
    }

    if !found.is_empty() {
        if let Ok(dict) = pdf.get_object_mut(page_id).and_then(Object::as_dict_mut) {
            for (k, v) in found {
                dict.set(k.to_vec(), v);
            }
        }
    }
}

fn extract_page_box(pdf: &Document, page_id: ObjectId) -> (f32, f32, f32, f32) {
    let Ok(dict) = pdf.get_object(page_id).and_then(Object::as_dict) else {
        return (0.0, 0.0, 612.0, 792.0);
    };
    let box_obj = dict
        .get(b"CropBox")
        .or_else(|_| dict.get(b"MediaBox"))
        .ok();
    let arr_opt = match box_obj {
        Some(Object::Array(arr)) => Some(arr.clone()),
        Some(Object::Reference(rid)) => pdf
            .get_object(*rid)
            .and_then(Object::as_array)
            .ok()
            .cloned(),
        _ => None,
    };
    if let Some(arr) = arr_opt {
        if arr.len() >= 4 {
            let x0 = obj_as_f32(&arr[0]).unwrap_or(0.0);
            let y0 = obj_as_f32(&arr[1]).unwrap_or(0.0);
            let x1 = obj_as_f32(&arr[2]).unwrap_or(612.0);
            let y1 = obj_as_f32(&arr[3]).unwrap_or(792.0);
            let w = (x1 - x0).abs().max(1.0);
            let h = (y1 - y0).abs().max(1.0);
            return (x0.min(x1), y0.min(y1), w, h);
        }
    }
    (0.0, 0.0, 612.0, 792.0)
}

fn obj_as_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(v) => Some(*v as f32),
        Object::Integer(i) => Some(*i as f32),
        _ => None,
    }
}

fn escape_pdf_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if (ch as u32) > 126 || (ch as u32) < 32 {
            out.push('?');
        } else {
            if matches!(ch, '(' | ')' | '\\') {
                out.push('\\');
            }
            out.push(ch);
        }
    }
    out
}

fn zlib_empty_stream() -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let _ = enc.write_all(b"");
    enc.finish().unwrap_or_default()
}

pub fn write_bytes_atomic(dest: &Path, data: &[u8]) -> Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let fname = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output.pdf");
    let tmp = parent.join(format!(".{}.rust.tmp", fname));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, dest)?;
    Ok(())
}

/// Certains scanners PDF produisent des en-têtes d'objets non-standards avec retour à la ligne
/// au milieu de `<id>\n <gen> obj` (observé dans `Forma passiva`), sans décaler les offsets xref
/// si l'on remplace uniquement `\n` par `' '` (1 octet pour 1 octet, hors flux binaires `stream..endstream`) !
fn normalize_quirky_pdf_headers<'a>(raw: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
    // Détection rapide O(N) : cherche `<digit>\n` suivi d'espaces puis `<digit> obj`
    let mut needs_fix = false;
    let len = raw.len();
    let mut i = 0;
    while i + 6 < len {
        if (raw[i] == b'\n' || raw[i] == b'\r') && i > 0 && raw[i - 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < len && (raw[j] == b' ' || raw[j] == b'\n' || raw[j] == b'\r') {
                j += 1;
            }
            if j + 4 <= len && raw[j].is_ascii_digit() && raw[j + 1..].starts_with(b" obj") {
                needs_fix = true;
                break;
            }
        }
        i += 1;
    }
    if !needs_fix {
        return std::borrow::Cow::Borrowed(raw);
    }

    // Remplacement 1-pour-1 (conserve strictement tous les offsets d'octets de la table xref !)
    let mut fixed = raw.to_vec();
    let mut in_stream = false;
    let mut pos = 0;
    while pos + 6 < len {
        if !in_stream && fixed[pos..].starts_with(b"stream") {
            let after = fixed.get(pos + 6).copied().unwrap_or(0);
            if after == b'\n' || after == b'\r' {
                in_stream = true;
                pos += 6;
                continue;
            }
        } else if in_stream && fixed[pos..].starts_with(b"endstream") {
            in_stream = false;
            pos += 9;
            continue;
        }

        if !in_stream
            && (fixed[pos] == b'\n' || fixed[pos] == b'\r')
            && pos > 0
            && fixed[pos - 1].is_ascii_digit()
        {
            let mut j = pos + 1;
            while j < len && (fixed[j] == b' ' || fixed[j] == b'\n' || fixed[j] == b'\r') {
                j += 1;
            }
            if j + 4 <= len && fixed[j].is_ascii_digit() && fixed[j + 1..].starts_with(b" obj") {
                for b in &mut fixed[pos..j] {
                    *b = b' ';
                }
                pos = j + 4;
                continue;
            }
        }
        pos += 1;
    }
    std::borrow::Cow::Owned(fixed)
}
