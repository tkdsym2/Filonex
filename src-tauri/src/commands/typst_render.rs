//! Render-node pipeline: gather the Typst source of connected Note nodes,
//! translate Filonex graph references (`{@cite}`, `{{@image}}`, `{@table[r,c]}`)
//! into native Typst, and compile to a PDF preview (PNG pages) or a final PDF.
//!
//! Graph references are preserved (per the product decision) and translated at
//! compile time, so authors keep Content Pull / @Mention and the paper/image/
//! table node integration while writing in Typst.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use rusqlite::Connection;
use typst::syntax::{parse, LinkedNode, SyntaxKind};
use serde::Serialize;
use tauri::Manager;

use crate::db::Database;
use super::nodes::{node_from_row, NodeData, NODE_COLUMNS};
use super::pdf_export::{build_table_map, parse_table_cell_ref, preview_output_path, resolve_table_cell, split_citation_ids};
use super::typst_engine;

/// Preview resolution (points-per-pixel). 2.0 ≈ 144 dpi — crisp on-screen.
const PREVIEW_PIXEL_PER_PT: f32 = 2.0;

/// Typst document preamble shared by preview and export. Uses bundled fonts so
/// Latin (Liberation Serif) and Japanese (Noto Serif JP, via fallback) render.
const PREAMBLE: &str = "#set text(font: (\"Liberation Serif\", \"Noto Serif JP\"), size: 11pt)\n\
#set page(paper: \"a4\", margin: 2cm)\n\
#set par(justify: true)\n\n";

#[derive(Serialize, Clone)]
pub struct RenderPreviewResult {
    /// Absolute file paths to per-page PNG previews (use convertFileSrc to show).
    pub pages: Vec<String>,
    pub page_count: usize,
    /// Absolute file paths to per-page SVGs (vector; same order as `pages`).
    pub svg_pages: Vec<String>,
    /// Number of connected Note nodes that fed this render.
    pub note_count: usize,
    /// Fingerprint of the render inputs. Unchanged inputs give the same value,
    /// so the frontend can use it as an image cache-buster without reloading
    /// pages that did not change.
    pub revision: String,
}

/// Escape text coming from data (node titles, table cell values) so it is shown
/// literally in Typst markup rather than interpreted as Typst syntax.
pub(crate) fn escape_typst(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(
            ch,
            '\\' | '#' | '$' | '*' | '_' | '@' | '<' | '>' | '[' | ']' | '`' | '~'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Sanitize a string into a safe ASCII filename stem.
fn safe_filename(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect()
}

/// Rewrite a BibTeX entry's citation key so it matches `new_key` (the node's
/// display_id), guaranteeing that `@display_id` resolves against the generated
/// bibliography even if the stored entry used a different key.
fn rewrite_bibtex_key(bibtex: &str, new_key: &str) -> String {
    if let Some(brace) = bibtex.find('{') {
        if let Some(comma_rel) = bibtex[brace + 1..].find(',') {
            let comma = brace + 1 + comma_rel;
            let mut out = String::with_capacity(bibtex.len());
            out.push_str(&bibtex[..=brace]);
            out.push_str(new_key);
            out.push_str(&bibtex[comma..]);
            return out;
        }
    }
    bibtex.to_string()
}

/// Copy an Image node's file into the compile work dir; returns the file name
/// (relative to the work dir), or None if the image file is missing.
fn copy_image(conn: &Connection, node: &NodeData, did: &str, work_dir: &Path) -> Option<String> {
    let fp: String = conn
        .query_row(
            "SELECT file_path FROM node_images WHERE node_id = ?1 LIMIT 1",
            [&node.id],
            |row| row.get(0),
        )
        .ok()?;
    let src = Path::new(&fp);
    if !src.exists() {
        return None;
    }
    let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("png");
    let fname = format!("{}.{}", safe_filename(did), ext);
    let dest = work_dir.join(&fname);
    if !dest.exists() {
        std::fs::copy(src, &dest).ok()?;
    }
    Some(fname)
}

/// Replace Typst string literals `"@display_id"` (e.g. in
/// `#figure(image("@image_1", width: 60%), caption: [..])`) with the path that
/// `resolve` returns for that id. Only real string literals in code are
/// touched — never markup text, raw blocks or comments. Unresolved ids are
/// left as is (Typst then reports a missing file).
pub(crate) fn resolve_image_paths(src: &str, mut resolve: impl FnMut(&str) -> Option<String>) -> String {
    fn walk(n: &LinkedNode, out: &mut Vec<(std::ops::Range<usize>, String)>) {
        if n.kind() == SyntaxKind::Str {
            let t = n.text();
            if let Some(id) = t.strip_prefix("\"@").and_then(|r| r.strip_suffix('"')) {
                if !id.is_empty() && !id.contains(['\\', '"']) {
                    out.push((n.range(), id.to_string()));
                }
            }
        }
        for c in n.children() {
            walk(&c, out);
        }
    }
    if !src.contains("\"@") {
        return src.to_string();
    }
    let root = parse(src);
    let mut found = Vec::new();
    walk(&LinkedNode::new(&root), &mut found);
    let mut out = src.to_string();
    for (range, id) in found.into_iter().rev() {
        if let Some(path) = resolve(&id) {
            out.replace_range(range, &format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")));
        }
    }
    out
}

/// Typst markup citing the bibliography entry `key`.
///
/// NOT the `@key` shorthand: its lexer keeps consuming letters, digits, `_`,
/// `-`, `.`, `:` — and kana/kanji count as letters — so `{@smith2020}によると`
/// became the unknown label `smith2020によると` and failed the whole document.
/// `#cite(label(".."));` is self-terminating (the `;` ends the expression and
/// is not printed) and accepts keys with characters the shorthand cannot hold.
fn cite_markup(key: &str) -> String {
    let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
    format!("#cite(label(\"{escaped}\"));")
}

/// Plain text → Typst markup that prints it literally. Stricter than
/// `escape_typst`: the text may stand at the start of a content block, where
/// `=`, `-`, `1.` or `//` would be syntax. Quotes stay unescaped so they are
/// typeset as smart quotes.
fn literal_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.split_whitespace().collect::<Vec<_>>().join(" ").chars() {
        if ch.is_ascii_punctuation() && !matches!(ch, '\'' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Plain text → Typst string literal.
fn string_literal(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `title.typ`: the connected Title node as Typst bindings, so a Note can
/// `#import "title.typ": title, subtitle, authors` and hand them to a template.
/// Always generated (with placeholders when no Title node is connected), so
/// disconnecting the node does not break the import.
///
/// Authors are dictionaries `(name:, affiliation: (..,), location:, email:)`;
/// empty fields are omitted.
fn title_module(title_node: Option<&NodeData>) -> String {
    let meta: serde_json::Value = title_node
        .and_then(|n| n.metadata.as_deref())
        .and_then(|m| serde_json::from_str(m).ok())
        .unwrap_or_default();
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().trim().to_string();

    let title = title_node.map(|n| n.title.trim()).filter(|t| !t.is_empty()).unwrap_or("Paper Title");
    let subtitle = match text(&meta["subtitle"]) {
        s if s.is_empty() => "none".to_string(),
        s => format!("[{}]", literal_markup(&s)),
    };

    let mut authors = String::new();
    for author in meta["authors"].as_array().into_iter().flatten() {
        let name = text(&author["name"]);
        if name.is_empty() {
            continue;
        }
        let mut fields = format!("name: {}", string_literal(&name));
        let affiliations: String = author["affiliations"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .filter(|a| !a.is_empty())
            .map(|a| format!("{}, ", string_literal(&a)))
            .collect();
        if !affiliations.is_empty() {
            fields.push_str(&format!(", affiliation: ({affiliations})"));
        }
        for key in ["location", "email"] {
            let value = text(&author[key]);
            if !value.is_empty() {
                fields.push_str(&format!(", {key}: {}", string_literal(&value)));
            }
        }
        authors.push_str(&format!("  ({fields}),\n"));
    }

    format!(
        "#let title = [{}]\n#let subtitle = {subtitle}\n#let authors = (\n{authors})\n",
        literal_markup(title)
    )
}

/// Assemble a full Typst document from ordered Note nodes.
///
/// Side effects: copies referenced images and writes `refs.bib` into `work_dir`,
/// which must therefore be the file-system-resolver root used to compile.
pub(crate) fn assemble_typst_source(
    conn: &Connection,
    all_nodes: &[NodeData],
    notes: &[NodeData],
    title_node: Option<&NodeData>,
    work_dir: &Path,
    citation_style: &str,
) -> Result<String, String> {
    let tables = build_table_map(all_nodes);
    let ref_re = Regex::new(r"\{{1,2}@([^}]+)\}{1,2}").map_err(|e| e.to_string())?;

    let mut bib_entries: Vec<String> = Vec::new();
    let mut cited_keys: HashSet<String> = HashSet::new();

    // Bundled templates (`#import "acm.typ": acm`) live next to the images.
    super::templates::write_bundled_templates(work_dir)?;
    std::fs::write(work_dir.join("title.typ"), title_module(title_node))
        .map_err(|e| format!("Failed to write title data: {e}"))?;

    let mut body = String::new();
    body.push_str(PREAMBLE);

    for note in notes {
        let content = note.content.clone().unwrap_or_default();
        // `image("@image_1", ...)` written by the author → the copied file.
        let content = resolve_image_paths(&content, |did| {
            all_nodes
                .iter()
                .find(|n| n.node_type == "image" && n.display_id.as_deref() == Some(did))
                .and_then(|node| copy_image(conn, node, did, work_dir))
        });

        let translated = ref_re.replace_all(&content, |caps: &regex::Captures| {
            let raw = &caps[1];
            let mut parts: Vec<String> = Vec::new();
            for did in split_citation_ids(raw) {
                // Table cell reference: `table_1[0,1]` → inline cell value.
                if let Some((base, row, col)) = parse_table_cell_ref(did) {
                    if let Some(val) = resolve_table_cell(&tables, base, row, col) {
                        parts.push(escape_typst(&val));
                        continue;
                    }
                }
                // Resolve by display_id and dispatch by node type.
                match all_nodes.iter().find(|n| n.display_id.as_deref() == Some(did)) {
                    Some(node) if node.node_type == "paper" => {
                        let bib = node.bibtex.as_deref().map(str::trim).filter(|s| !s.is_empty());
                        if let Some(bib) = bib {
                            if cited_keys.insert(did.to_string()) {
                                bib_entries.push(rewrite_bibtex_key(bib, did));
                            }
                            parts.push(cite_markup(did));
                        } else {
                            // No BibTeX: fall back to the title in brackets.
                            parts.push(format!("[{}]", escape_typst(&node.title)));
                        }
                    }
                    Some(node) if node.node_type == "image" => {
                        match copy_image(conn, node, did, work_dir) {
                            Some(fname) => parts.push(format!(
                                "#figure(image(\"{}\", width: 80%), caption: [{}])",
                                fname,
                                escape_typst(&node.title)
                            )),
                            None => parts.push(format!("[{}]", escape_typst(&node.title))),
                        }
                    }
                    Some(_) | None => {
                        // Other node types (e.g. another note) or unresolved
                        // references: keep the display_id as literal text.
                        parts.push(escape_typst(did));
                    }
                }
            }
            parts.join(" ")
        });

        body.push_str(&translated);
        body.push_str("\n\n");
    }

    // Bibliography (only if at least one resolvable citation was found).
    if !bib_entries.is_empty() {
        std::fs::write(work_dir.join("refs.bib"), bib_entries.join("\n\n"))
            .map_err(|e| format!("Failed to write bibliography: {e}"))?;
        let style = match citation_style {
            "apa" => "apa",
            "acm" => "association-for-computing-machinery",
            _ => "ieee",
        };
        body.push_str(&format!("\n#bibliography(\"refs.bib\", style: \"{style}\")\n"));
    }

    Ok(body)
}

/// Fetch the active Note nodes connected to `node_id` (edges in either
/// direction), ordered top-to-bottom then left-to-right for a stable reading
/// order on the canvas.
pub(crate) fn connected_notes(conn: &Connection, node_id: &str) -> Result<Vec<NodeData>, String> {
    connected_nodes(conn, node_id, "user_doc")
}

/// The Title node connected to `node_id` (the topmost one if there are several).
pub(crate) fn connected_title(conn: &Connection, node_id: &str) -> Result<Option<NodeData>, String> {
    Ok(connected_nodes(conn, node_id, "title")?.into_iter().next())
}

fn connected_nodes(conn: &Connection, node_id: &str, node_type: &str) -> Result<Vec<NodeData>, String> {
    let query = format!(
        "SELECT {NODE_COLUMNS} FROM nodes WHERE id IN (
            SELECT source_node_id FROM edges WHERE target_node_id = ?1
            UNION
            SELECT target_node_id FROM edges WHERE source_node_id = ?1
        ) AND node_type = ?2 AND status = 'active'
        ORDER BY position_y, position_x"
    );
    let mut stmt = conn.prepare(&query).map_err(|e| e.to_string())?;
    let notes = stmt
        .query_map([node_id, node_type], node_from_row)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(notes)
}

pub(crate) fn all_active_nodes(conn: &Connection, layer_id: &str) -> Result<Vec<NodeData>, String> {
    let query = format!("SELECT {NODE_COLUMNS} FROM nodes WHERE layer_id = ?1 AND status = 'active'");
    let mut stmt = conn.prepare(&query).map_err(|e| e.to_string())?;
    let nodes = stmt
        .query_map([layer_id], node_from_row)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(nodes)
}

fn citation_style_of(node: &NodeData) -> String {
    node.metadata
        .as_deref()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get("citation_style").and_then(|s| s.as_str().map(String::from)))
        .unwrap_or_else(|| "ieee".to_string())
}

/// Last successful preview per render node, keyed by an input fingerprint so a
/// re-open (e.g. the detached window, or a layer switch) returns instantly when
/// nothing changed.
struct CachedRender {
    key: u64,
    result: RenderPreviewResult,
}

static RENDER_CACHE: LazyLock<Mutex<HashMap<String, CachedRender>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One lock per render node: two windows rendering the same node would
/// otherwise wipe/overwrite the same work dir concurrently. The second caller
/// waits and then usually hits the cache.
static RENDER_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn render_lock(node_id: &str) -> Arc<Mutex<()>> {
    let mut locks = RENDER_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(node_id.to_string()).or_default().clone()
}

/// Fingerprint everything the assembled source depends on: citation style,
/// the ordered Notes, every active node that a reference could resolve to
/// (papers, images, tables, ...) and the image files on disk.
fn render_inputs_key(
    conn: &Connection,
    citation_style: &str,
    notes: &[NodeData],
    title_node: Option<&NodeData>,
    all_nodes: &[NodeData],
) -> u64 {
    let mut h = DefaultHasher::new();
    citation_style.hash(&mut h);
    // Which Title node is connected (its text is hashed with `all_nodes`).
    title_node.map(|n| &n.id).hash(&mut h);
    for n in notes {
        n.id.hash(&mut h);
        n.content.hash(&mut h);
    }
    let mut others: Vec<&NodeData> = all_nodes.iter().collect();
    others.sort_by(|a, b| a.id.cmp(&b.id));
    for n in others {
        n.id.hash(&mut h);
        n.node_type.hash(&mut h);
        n.display_id.hash(&mut h);
        n.title.hash(&mut h);
        n.content.hash(&mut h);
        n.bibtex.hash(&mut h);
        n.metadata.hash(&mut h);
        if n.node_type == "image" {
            let fp: Option<String> = conn
                .query_row(
                    "SELECT file_path FROM node_images WHERE node_id = ?1 LIMIT 1",
                    [&n.id],
                    |row| row.get(0),
                )
                .ok();
            fp.hash(&mut h);
            if let Some(meta) = fp.as_ref().and_then(|p| std::fs::metadata(p).ok()) {
                meta.len().hash(&mut h);
                meta.modified().ok().hash(&mut h);
            }
        }
    }
    h.finish()
}

/// Compile the connected Notes of a render node into per-page PNG previews.
///
/// Async + `spawn_blocking`: a synchronous command runs on the main thread,
/// and the Typst compile (seconds in debug builds) would freeze every window
/// — including one that is just being opened.
#[tauri::command]
pub async fn render_typst_preview(
    app: tauri::AppHandle,
    render_node_id: String,
) -> Result<RenderPreviewResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let db = app.state::<Database>();
        render_preview_blocking(&db, &render_node_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn render_preview_blocking(db: &Database, render_node_id: &str) -> Result<RenderPreviewResult, String> {
    let node_lock = render_lock(render_node_id);
    let _guard = node_lock.lock().unwrap_or_else(|e| e.into_inner());

    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let query = format!("SELECT {NODE_COLUMNS} FROM nodes WHERE id = ?1");
    let render_node: NodeData = conn
        .query_row(&query, [render_node_id], node_from_row)
        .map_err(|e| format!("Render node not found: {e}"))?;
    if render_node.node_type != "render" {
        return Err("Node is not a render node".to_string());
    }

    let citation_style = citation_style_of(&render_node);
    let notes = connected_notes(&conn, render_node_id)?;
    let title_node = connected_title(&conn, render_node_id)?;
    let note_count = notes.len();

    let work_dir = std::env::temp_dir()
        .join("filonex-render")
        .join(safe_filename(render_node_id));

    if notes.is_empty() {
        RENDER_CACHE.lock().unwrap_or_else(|e| e.into_inner()).remove(render_node_id);
        let _ = std::fs::remove_dir_all(&work_dir);
        return Ok(RenderPreviewResult {
            pages: vec![],
            page_count: 0,
            svg_pages: vec![],
            note_count: 0,
            revision: String::new(),
        });
    }

    let all_nodes = all_active_nodes(&conn, &render_node.layer_id)?;
    let key = render_inputs_key(&conn, &citation_style, &notes, title_node.as_ref(), &all_nodes);
    if let Some(hit) = RENDER_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(render_node_id) {
        let files_exist = hit.result.pages.iter().chain(&hit.result.svg_pages).all(|p| Path::new(p).exists());
        if hit.key == key && files_exist {
            return Ok(hit.result.clone());
        }
    }

    // Fresh work dir per render (cleared each run to drop stale pages/images).
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;

    let source =
        assemble_typst_source(&conn, &all_nodes, &notes, title_node.as_ref(), &work_dir, &citation_style)?;
    drop(conn); // release the DB lock before the (heavier) Typst compile

    let rendered = typst_engine::compile_to_previews(source, Some(&work_dir), PREVIEW_PIXEL_PER_PT)?;
    let mut pages = Vec::with_capacity(rendered.len());
    let mut svg_pages = Vec::with_capacity(rendered.len());
    for (i, page) in rendered.iter().enumerate() {
        let png_path = work_dir.join(format!("page_{i:03}.png"));
        std::fs::write(&png_path, &page.png).map_err(|e| e.to_string())?;
        pages.push(png_path.to_string_lossy().into_owned());
        let svg_path = work_dir.join(format!("page_{i:03}.svg"));
        std::fs::write(&svg_path, &page.svg).map_err(|e| e.to_string())?;
        svg_pages.push(svg_path.to_string_lossy().into_owned());
    }

    let result = RenderPreviewResult {
        page_count: pages.len(),
        pages,
        svg_pages,
        note_count,
        revision: format!("{key:016x}"),
    };
    RENDER_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(render_node_id.to_string(), CachedRender { key, result: result.clone() });
    Ok(result)
}

/// Generate a final PDF from an export node connected to one or more render
/// nodes. Notes from all connected render nodes are gathered (ordered, dedup'd),
/// assembled into one Typst document, and compiled to `output_path`.
#[tauri::command]
pub async fn generate_typst_export_pdf(
    app: tauri::AppHandle,
    window: tauri::Window,
    export_node_id: String,
    output_path: Option<String>,
) -> Result<String, String> {
    // Off the main thread for the same reason as `render_typst_preview`.
    tauri::async_runtime::spawn_blocking(move || {
        let db = app.state::<Database>();
        export_pdf_blocking(&db, &window, export_node_id, output_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn export_pdf_blocking(
    db: &Database,
    window: &tauri::Window,
    export_node_id: String,
    output_path: Option<String>,
) -> Result<String, String> {
    use tauri::Emitter;
    let emit = |stage: &str, percent: u8, message: &str| {
        let _ = window.emit(
            "export-progress",
            serde_json::json!({ "stage": stage, "percent": percent, "message": message }),
        );
    };

    emit("init", 5, "Loading render nodes...");

    // No explicit path → preview flow: write into the app temp dir.
    let output_path = match output_path {
        Some(p) => p,
        None => preview_output_path(&export_node_id)?,
    };

    // Assemble the Typst source while holding the DB lock, then release it
    // before the (heavier) compile + file write.
    let (source, work_dir) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;

        let query = format!("SELECT {NODE_COLUMNS} FROM nodes WHERE id = ?1");
        let export_node: NodeData = conn
            .query_row(&query, [&export_node_id], node_from_row)
            .map_err(|e| format!("Export node not found: {e}"))?;
        if export_node.node_type != "export" {
            return Err("Node is not an export node".to_string());
        }
        let citation_style = citation_style_of(&export_node);

        // Connected render nodes, ordered top-to-bottom then left-to-right.
        let render_q = format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE id IN (
                SELECT source_node_id FROM edges WHERE target_node_id = ?1
                UNION
                SELECT target_node_id FROM edges WHERE source_node_id = ?1
            ) AND node_type = 'render' AND status = 'active'
            ORDER BY position_y, position_x"
        );
        let mut stmt = conn.prepare(&render_q).map_err(|e| e.to_string())?;
        let render_nodes: Vec<NodeData> = stmt
            .query_map([&export_node_id], node_from_row)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(stmt);

        if render_nodes.is_empty() {
            return Err("No render nodes are connected to this export node.".to_string());
        }

        emit("sections", 30, "Gathering notes from render nodes...");

        // Flatten notes across render nodes, dedup by id while preserving order.
        let mut seen: HashSet<String> = HashSet::new();
        let mut notes: Vec<NodeData> = Vec::new();
        let mut title_node: Option<NodeData> = None;
        for rn in &render_nodes {
            if title_node.is_none() {
                title_node = connected_title(&conn, &rn.id)?;
            }
            for note in connected_notes(&conn, &rn.id)? {
                if seen.insert(note.id.clone()) {
                    notes.push(note);
                }
            }
        }
        if notes.is_empty() {
            return Err("The connected render nodes have no Note nodes to export.".to_string());
        }

        let all_nodes = all_active_nodes(&conn, &export_node.layer_id)?;

        let work_dir = std::env::temp_dir()
            .join("filonex-export")
            .join(safe_filename(&export_node_id));
        let _ = std::fs::remove_dir_all(&work_dir);
        std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;

        emit("references", 55, "Translating references...");
        let source =
            assemble_typst_source(&conn, &all_nodes, &notes, title_node.as_ref(), &work_dir, &citation_style)?;
        (source, work_dir)
    };

    emit("writing", 80, "Compiling Typst → PDF...");
    let pdf = typst_engine::compile_to_pdf(source, Some(&work_dir))?;
    std::fs::write(&output_path, &pdf).map_err(|e| format!("Failed to write PDF: {e}"))?;

    emit("done", 100, "PDF export complete!");
    Ok(output_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_strings_resolve_only_in_code() {
        let src = "#figure(image(\"@image_1\", width: 60%), placement: top, caption: [図]) <fig:a>\n\n\"@image_1\" in text\n\n```\nimage(\"@image_1\")\n```\n#image(\"@image_9\")\n";
        let out = resolve_image_paths(src, |id| (id == "image_1").then(|| "image_1.png".to_string()));
        assert_eq!(
            out,
            "#figure(image(\"image_1.png\", width: 60%), placement: top, caption: [図]) <fig:a>\n\n\"@image_1\" in text\n\n```\nimage(\"@image_1\")\n```\n#image(\"@image_9\")\n"
        );
    }

    #[test]
    fn adjustable_figure_compiles() {
        let dir = std::env::temp_dir().join(format!("filonex-fig-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbImage::from_pixel(8, 6, image::Rgb([200, 30, 30]))
            .save(dir.join("image_1.png"))
            .unwrap();
        let src = "Before @fig:image_1.\n\n#figure(image(\"@image_1\", width: 40%), placement: top, caption: [Setup]) <fig:image_1>\n";
        let src = resolve_image_paths(src, |_| Some("image_1.png".to_string()));
        let pdf = typst_engine::compile_to_pdf(format!("{PREAMBLE}{src}"), Some(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(pdf.unwrap().starts_with(b"%PDF"));
    }

    #[test]
    fn title_text_is_literal() {
        assert_eq!(literal_markup("= A  #b\n[c]"), "\\= A \\#b \\[c\\]");
        assert_eq!(string_literal("a\"b\\"), "\"a\\\"b\\\\\"");
        let empty = title_module(None);
        assert!(empty.contains("[Paper Title]") && empty.contains("#let subtitle = none"));
    }

    #[test]
    fn citation_followed_by_japanese_compiles() {
        let dir = std::env::temp_dir().join(format!("filonex-cite-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("refs.bib"),
            "@article{smith2020,\n  title={A Study},\n  author={Smith, John},\n  journal={J},\n  year={2020}\n}\n",
        )
        .unwrap();
        // No space between the citation and the following text, as in Japanese prose.
        let src = format!(
            "{PREAMBLE}{c}によると、結果は{c}.final と{c}s である。\n\n#bibliography(\"refs.bib\", style: \"ieee\")\n",
            c = cite_markup("smith2020")
        );
        let pdf = typst_engine::compile_to_pdf(src, Some(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(pdf.unwrap().starts_with(b"%PDF"));
    }
}
