//! Refreshing the values that come from links to other workbooks.
//!
//! A workbook that reads cells of another file keeps two things: the formula text
//! (`[1]Sheet1!A1`, the index of the link in the file's `<externalReferences>`) and the linked
//! workbook's last known values, which Excel caches in the link's own part
//! (`xl/externalLinks/externalLink1.xml`). GridCraft reads both, so a file opened here shows the
//! values Excel last saw even when the source is not there.
//!
//! Opening a workbook follows the links it can find, as Excel does by default: the values are
//! replaced by the linked files' own and the cells that read them are calculated again. A link
//! whose file is missing keeps the values the file saved, which is what Excel shows too.
//!
//! Only the values are taken, never the linked workbook's formulas: a link reads a cell's result,
//! which is what Excel refreshes too.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gridcraft_core::{CellRef, RangeRef, Value};
use gridcraft_formula::{Expr, SheetSel};
use gridcraft_model::{Cell, ExternalLink, Formula, Workbook};
use serde_json::{Value as Json, json};

use crate::{DocState, EngineError, Result, Session};

/// What a formula names: the link's position, or the file it points at.
#[derive(Clone, PartialEq)]
enum LinkRef {
    Index(u32),
    File(String),
}

/// A reference to another workbook in a formula: what it names, the sheet it reads and the cell
/// there.
///
/// Excel writes the index form (`[1]Sheet1!A1`); a formula typed by hand may name the file
/// (`'[Book2.xlsx]Sheet1'!A1`), which is matched to a link by the file's name.
fn external_reference(text: &str) -> Option<(LinkRef, String, String)> {
    let start = text.find('[')?;
    let end = start + text.get(start..)?.find(']')?;
    let inner = text.get(start + 1..end)?.trim();
    let link = match inner.parse::<u32>() {
        Ok(i) => LinkRef::Index(i),
        Err(_) => LinkRef::File(inner.rsplit(['\\', '/']).next()?.to_string()),
    };
    let rest = text.get(end + 1..)?;
    let sheet_end = rest.find('!')?;
    let sheet = rest.get(..sheet_end)?.trim().trim_matches('\'').replace("''", "'");
    // The cell or range the reference reads: `A1`, `$A$1`, `A1:B2`.
    let cell_part = rest.get(sheet_end + 1..)?.trim_start_matches('=');
    let cell_end = cell_part.find(|c: char| !c.is_ascii_alphanumeric() && c != '$' && c != ':').unwrap_or(cell_part.len());
    Some((link, sheet, cell_part.get(..cell_end)?.to_string()))
}

/// A cell of the workbook whose formula reads another workbook's cell or range.
struct ExternalRead {
    /// The sheet and cell that hold the formula.
    sheet: usize,
    cell: CellRef,
    /// What the formula names, and the sheet and cell/range it reads.
    link: LinkRef,
    in_sheet: String,
    in_range: RangeRef,
    /// True when the whole formula is a single direct single-cell reference (`[1]Sheet1!A1`).
    direct_single: bool,
}

/// Every external reference in the workbook's formulas.
fn external_reads(wb: &Workbook) -> Vec<ExternalRead> {
    let mut out = Vec::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (cell, value) in sh.cells.iter() {
            let Some(formula) = &value.formula else { continue };
            let mut found_in_ast = false;
            let parsed = formula.with_expr(|expr| {
                let is_direct_ref = matches!(expr, Expr::Ref(_));
                expr.walk(&mut |node| {
                    if let Expr::Ref(r) = node {
                        let range = r.range();
                        match &r.sheet {
                            SheetSel::External { link, sheet } => {
                                found_in_ast = true;
                                out.push(ExternalRead {
                                    sheet: si,
                                    cell,
                                    link: LinkRef::Index(*link),
                                    in_sheet: sheet.clone(),
                                    in_range: range,
                                    direct_single: is_direct_ref && range.is_single(),
                                });
                            }
                            SheetSel::ExternalFile { file, sheet, .. } => {
                                found_in_ast = true;
                                let name = file.rsplit(['\\', '/']).next().unwrap_or(file).to_string();
                                out.push(ExternalRead {
                                    sheet: si,
                                    cell,
                                    link: LinkRef::File(name),
                                    in_sheet: sheet.clone(),
                                    in_range: range,
                                    direct_single: is_direct_ref && range.is_single(),
                                });
                            }
                            _ => {}
                        }
                    }
                });
            });
            if parsed.is_none()
                && !found_in_ast
                && let Some((link, in_sheet, in_cell)) = external_reference(&formula.text)
                && let Some(in_range) = RangeRef::parse(&in_cell)
            {
                out.push(ExternalRead {
                    sheet: si,
                    cell,
                    link,
                    in_sheet,
                    in_range,
                    direct_single: in_range.is_single(),
                });
            }
        }
    }
    // A formula that names its file reads the link whose target has that file name.
    for read in &mut out {
        if let LinkRef::File(name) = &read.link
            && let Some(link) = wb.external_links.iter().find(|l| l.target.as_deref().is_some_and(|t| file_name_is(t, name)))
        {
            read.link = LinkRef::Index(link.index);
        }
    }
    out
}

/// Whether `target` (a path or a bare name) ends with the file name `name`.
fn file_name_is(target: &str, name: &str) -> bool {
    let base = target.rsplit(['\\', '/']).next().unwrap_or(target);
    base.eq_ignore_ascii_case(name)
}

/// Snapshot of an open workbook in a [`Session`], used to resolve external links against live
/// in-memory state (including unsaved edits) before falling back to disk.
#[derive(Clone)]
pub struct OpenWorkbook {
    pub uid: u64,
    pub path: Option<String>,
    pub title: String,
    pub display_title: String,
    pub wb: Arc<Workbook>,
}

/// Collects lightweight snapshots of every open workbook in `s` other than the active document.
pub fn open_workbooks(s: &Session) -> Vec<OpenWorkbook> {
    open_workbooks_except(s, s.active().map(|d| d.uid))
}

/// Collects lightweight snapshots of every open workbook in `s`, excluding `exclude_uid` if given.
pub(crate) fn open_workbooks_except(s: &Session, exclude_uid: Option<u64>) -> Vec<OpenWorkbook> {
    let docs = s.documents();
    if docs.is_empty() || (docs.len() == 1 && exclude_uid == Some(docs[0].uid)) {
        return Vec::new();
    }
    docs.iter()
        .filter(|d| exclude_uid != Some(d.uid))
        .map(|d| OpenWorkbook {
            uid: d.uid,
            path: d.path.clone(),
            title: d.title.clone(),
            display_title: d.display_title(),
            wb: d.wb.clone(),
        })
        .collect()
}

fn doc_base_dir(doc: &DocState) -> Option<PathBuf> {
    doc.path
        .as_deref()
        .and_then(|p| Path::new(p).parent().filter(|parent| !parent.as_os_str().is_empty()).map(Path::to_path_buf))
        .or_else(|| doc.wb.source_dir.clone())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn path_matches(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let na = normalize_lexical(a);
    let nb = normalize_lexical(b);
    if na == nb {
        return true;
    }
    if let (Ok(aa), Ok(ab)) = (std::path::absolute(&na), std::path::absolute(&nb))
        && normalize_lexical(&aa) == normalize_lexical(&ab)
    {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b))
        && ca == cb
    {
        return true;
    }
    false
}

fn open_doc_name_matches(doc: &OpenWorkbook, name: &str) -> bool {
    doc.display_title.eq_ignore_ascii_case(name)
        || doc.title.eq_ignore_ascii_case(name)
        || doc.path.as_deref().is_some_and(|p| file_name_is(p, name))
}

/// Resolves `path` against open workbooks in the current session.
///
/// Matching order:
/// 1. Exact/resolved full-path match against an open workbook's path (disambiguates when multiple
///    open workbooks share the same file name in different directories).
/// 2. Case-insensitive file-name / title match when `path` is a bare workbook name (no directory
///    component). When multiple open workbooks share the same name and none matches by full path,
///    this intentionally picks the first matching open document in session order as a deterministic
///    tie-breaker.
fn find_open_workbook<'a>(open: &'a [OpenWorkbook], path: &str, base: Option<&Path>) -> Option<&'a OpenWorkbook> {
    let trimmed = path.trim();
    if trimmed.is_empty() || open.is_empty() {
        return None;
    }
    let cands = candidates(trimmed, base);
    let doc_paths = |d: &OpenWorkbook| -> Vec<PathBuf> {
        let mut ps = Vec::new();
        if let Some(p) = d.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            ps.push(PathBuf::from(p));
            if p.contains('\\') && !cfg!(windows) {
                ps.push(PathBuf::from(p.replace('\\', "/")));
            }
        }
        if d.path.is_some()
            && let Some(sp) = d.wb.source_path.as_ref()
        {
            ps.push(sp.clone());
        }
        ps
    };

    // Pass 1: exact / resolved path match (resolves same-name ambiguity across directories).
    for doc in open {
        let dpaths = doc_paths(doc);
        if dpaths.is_empty() {
            continue;
        }
        if cands.iter().any(|cand| dpaths.iter().any(|dp| path_matches(cand, dp))) {
            return Some(doc);
        }
    }

    // Pass 2: case-insensitive file-name match for bare workbook names (no directory part).
    // Ambiguity policy: if multiple open documents share the same file name and none matched by
    // full path above, choose the first matching open document in session order.
    if !trimmed.contains(['/', '\\']) {
        let decoded = trimmed.replace("%20", " ").replace("%25", "%");
        if let Some(doc) = open.iter().find(|d| open_doc_name_matches(d, &decoded)) {
            return Some(doc);
        }
    }
    None
}

enum ResolvedWorkbook {
    Open(OpenWorkbook),
    Disk(Box<Workbook>),
}

impl ResolvedWorkbook {
    fn workbook(&self) -> &Workbook {
        match self {
            Self::Open(doc) => &doc.wb,
            Self::Disk(wb) => wb,
        }
    }
}

/// Resolves a linked workbook, preferring open workbooks in the current session (live in-memory
/// state, including unsaved edits) and falling back to disk via [`open_linked`].
fn resolve_linked(open: &[OpenWorkbook], path: &str, base: Option<&Path>) -> Option<ResolvedWorkbook> {
    if let Some(doc) = find_open_workbook(open, path, base) {
        return Some(ResolvedWorkbook::Open(doc.clone()));
    }
    open_linked(path, base).map(Box::new).map(ResolvedWorkbook::Disk)
}

/// The workbook a link points at, opened and read from disk.
///
/// The path is the user's or the link's: a link's target may be relative to the file that holds
/// it, so a path that does not exist as given is tried next to the file that was open.
fn open_linked(path: &str, base: Option<&Path>) -> Option<Workbook> {
    let read = |p: &Path| {
        let bytes = std::fs::read(p).ok()?;
        let (wb, _) = gridcraft_xlsx::read_xlsx(&bytes).ok()?;
        Some(wb)
    };
    for candidate in candidates(path, base) {
        if candidate.is_file()
            && let Some(wb) = read(&candidate)
        {
            return Some(wb);
        }
    }
    None
}

/// The paths a link target may mean: as written, without its `file://` prefix or URI escapes, and
/// with the separators of this system.
fn candidates(target: &str, base: Option<&Path>) -> Vec<PathBuf> {
    let trimmed = target.trim();
    let mut forms = vec![trimmed.to_string()];
    if let Some(rest) = trimmed.strip_prefix("file://") {
        forms.push(rest.to_string());
        if rest.contains('\\') && !cfg!(windows) {
            forms.push(rest.replace('\\', "/"));
        }
        // `file:///C:/dir/Book.xlsx` comes back to a path without the leading slash.
        if let Some(rest) = rest.strip_prefix('/')
            && rest.get(1..2) == Some(":")
        {
            forms.push(rest.to_string());
        }
    }
    if trimmed.contains('\\') && !cfg!(windows) {
        forms.push(trimmed.replace('\\', "/"));
    }
    let mut out = Vec::new();
    for form in forms {
        let decoded = form.replace("%20", " ").replace("%25", "%");
        let p = PathBuf::from(&decoded);
        if p.is_absolute() {
            out.push(p);
        } else {
            if let Some(base) = base {
                out.push(base.join(&decoded));
            }
            out.push(p);
        }
    }
    out
}

/// Sheet names of the linked workbook at `path`, if it can be opened from disk.
pub fn sheet_names(path: &str, base: Option<&Path>) -> Option<Vec<String>> {
    let wb = open_linked(path, base)?;
    Some(wb.sheets.iter().map(|s| s.name.clone()).collect())
}

/// Sheet names of the linked workbook at `path`, checking open workbooks in `s` before disk.
pub fn sheet_names_in_session(s: &Session, path: &str) -> Option<Vec<String>> {
    let open = open_workbooks(s);
    let base = s.active().and_then(doc_base_dir);
    let resolved = resolve_linked(&open, path, base.as_deref())?;
    Some(resolved.workbook().sheets.iter().map(|sh| sh.name.clone()).collect())
}

/// The value of a cell of another workbook, read from the linked file.
fn linked_value(wb: &Workbook, sheet: &str, cell: CellRef) -> Option<Value> {
    let sh = wb.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(sheet))?;
    Some(sh.value(cell))
}

/// Maximum number of source cells read per external range reference.
const MAX_LINK_CELLS: usize = 100_000;

/// Replaces the values of the cells that read the linked file `path`: their formula is kept (a
/// link stays a link) and only the value changes. Returns how many cells changed and how many
/// cells the linked file did not have.
pub fn refresh_values(wb: &mut Workbook, path: &str, base: Option<&Path>) -> (usize, usize) {
    refresh_values_with_open(wb, path, base, &[])
}

/// Like [`refresh_values`], checking open session workbooks before falling back to disk.
pub fn refresh_values_with_open(wb: &mut Workbook, path: &str, base: Option<&Path>, open: &[OpenWorkbook]) -> (usize, usize) {
    refresh_link_values_with_open(wb, None, path, base, open)
}

/// Replaces cached values for `link_filter` (or the link(s) matching `path` when `None`) from the
/// workbook at `path`. Returns how many local formula cells changed and how many source cells the
/// linked file did not have.
pub fn refresh_link_values(wb: &mut Workbook, link_filter: Option<u32>, path: &str, base: Option<&Path>) -> (usize, usize) {
    refresh_link_values_with_open(wb, link_filter, path, base, &[])
}

/// Like [`refresh_link_values`], checking open session workbooks before falling back to disk.
pub fn refresh_link_values_with_open(
    wb: &mut Workbook,
    link_filter: Option<u32>,
    path: &str,
    base: Option<&Path>,
    open: &[OpenWorkbook],
) -> (usize, usize) {
    let Some(resolved) = resolve_linked(open, path, base) else { return (0, 0) };
    let matched_uid = match &resolved {
        ResolvedWorkbook::Open(doc) => Some(doc.uid),
        ResolvedWorkbook::Disk(_) => None,
    };
    refresh_link_values_from(wb, link_filter, path, base, open, matched_uid, resolved.workbook())
}

fn refresh_link_values_from(
    wb: &mut Workbook,
    link_filter: Option<u32>,
    path: &str,
    base: Option<&Path>,
    open: &[OpenWorkbook],
    matched_uid: Option<u64>,
    linked: &Workbook,
) -> (usize, usize) {
    let mut missing = 0usize;
    let allowed: Option<BTreeSet<u32>> = match link_filter {
        Some(i) => Some(BTreeSet::from([i])),
        None => {
            let exact: BTreeSet<u32> = wb
                .external_links
                .iter()
                .filter(|l| {
                    l.target.as_deref().is_some_and(|t| {
                        t == path
                            || (matched_uid.is_some()
                                && find_open_workbook(open, t, base).map(|d| d.uid) == matched_uid)
                    })
                })
                .map(|l| l.index)
                .collect();
            if !exact.is_empty() {
                Some(exact)
            } else {
                let path_name = path.rsplit(['\\', '/']).next().unwrap_or(path);
                let matched: BTreeSet<u32> = wb
                    .external_links
                    .iter()
                    .filter(|l| l.target.as_deref().is_some_and(|t| file_name_is(t, path_name)))
                    .map(|l| l.index)
                    .collect();
                if !matched.is_empty() {
                    Some(matched)
                } else if wb.external_links.len() == 1 {
                    wb.external_links.first().map(|l| BTreeSet::from([l.index]))
                } else {
                    None
                }
            }
        }
    };
    struct CacheUpdate {
        link: u32,
        in_sheet: String,
        in_cell: CellRef,
        value: Value,
    }
    struct DirectCellUpdate {
        sheet: usize,
        cell: CellRef,
        value: Value,
    }
    let mut cache_updates: Vec<CacheUpdate> = Vec::new();
    let mut direct_updates: Vec<DirectCellUpdate> = Vec::new();
    let mut changed_cells: BTreeSet<(usize, CellRef)> = BTreeSet::new();

    for read in external_reads(wb) {
        let LinkRef::Index(link) = read.link else { continue };
        if let Some(allowed) = &allowed
            && !allowed.contains(&link)
        {
            continue;
        }
        for in_cell in read.in_range.iter().take(MAX_LINK_CELLS) {
            let Some(value) = linked_value(linked, &read.in_sheet, in_cell) else {
                missing += 1;
                continue;
            };
            let cached = wb.external_value(link, &read.in_sheet, in_cell);
            let current = wb.sheet(read.sheet).map(|sh| sh.value(read.cell)).unwrap_or(Value::Empty);
            let differs = cached.as_ref() != Some(&value) || (read.direct_single && current != value);
            if differs {
                changed_cells.insert((read.sheet, read.cell));
                cache_updates.push(CacheUpdate { link, in_sheet: read.in_sheet.clone(), in_cell, value: value.clone() });
                if read.direct_single {
                    direct_updates.push(DirectCellUpdate { sheet: read.sheet, cell: read.cell, value });
                }
            }
        }
    }
    for upd in cache_updates {
        // The link's own cache is what a calculation reads, so it takes the new value too.
        if let Some(l) = wb.external_links.iter_mut().find(|l| l.index == upd.link) {
            l.values.entry(upd.in_sheet).or_default().insert(upd.in_cell, upd.value);
        }
    }
    for upd in direct_updates {
        let Some(sh) = wb.sheet_mut(upd.sheet) else { continue };
        let formula = sh.cell(upd.cell).and_then(|c| c.formula.clone());
        let style = sh.cell(upd.cell).map(|c| c.style).unwrap_or_default();
        let mut new = Cell::value(upd.value);
        new.formula = formula;
        new.style = style;
        sh.set_cell(upd.cell, new);
    }
    (changed_cells.len(), missing)
}

/// Refreshes the values of the cells that read another workbook, then calculates what reads them.
///
/// `path` is the file the link points at: the user names it, since a link's target may be
/// relative to the file that holds it and may name a file that has moved. Returns how many cells
/// were updated and how many the linked file did not have.
pub fn refresh(s: &mut Session, path: &str) -> Result<Json> {
    refresh_for_link(s, None, path)
}

/// Refreshes one link (when `link` is `Some`) or matching links from `path`, then recalculates.
pub fn refresh_for_link(s: &mut Session, link: Option<u32>, path: &str) -> Result<Json> {
    let open = open_workbooks(s);
    let doc = s.doc_mut()?;
    let base = doc_base_dir(doc);
    let Some(resolved) = resolve_linked(&open, path, base.as_deref()) else {
        return Ok(json!({"cells": 0, "missing": 0, "warning": format!("the linked file '{path}' could not be opened")}));
    };
    let matched_uid = match &resolved {
        ResolvedWorkbook::Open(d) => Some(d.uid),
        ResolvedWorkbook::Disk(_) => None,
    };
    let mut wb = (*doc.wb).clone();
    let (changed, missing) = refresh_link_values_from(&mut wb, link, path, base.as_deref(), &open, matched_uid, resolved.workbook());
    if changed > 0 {
        doc.calc.recalc_all(&mut wb);
        doc.wb = std::sync::Arc::new(wb);
        doc.revision += 1;
    }
    Ok(json!({"cells": changed, "missing": missing}))
}

/// Refreshes every external link recorded on the workbook from its own target path, then
/// recalculates the workbook so dependent formulas update too.
pub fn refresh_all(s: &mut Session) -> Result<Json> {
    let open = open_workbooks(s);
    let doc = s.doc_mut()?;
    let base = doc_base_dir(doc);
    let entries: Vec<(u32, String)> =
        doc.wb.external_links.iter().filter_map(|l| l.target.clone().map(|t| (l.index, t))).collect();
    if entries.is_empty() {
        return Err(EngineError::Other("links.refreshExternal needs the file the link points at".into()));
    }
    let mut wb = (*doc.wb).clone();
    let mut total_changed = 0usize;
    let mut total_missing = 0usize;
    let mut warnings: Vec<String> = Vec::new();
    for (index, target) in entries {
        let Some(resolved) = resolve_linked(&open, &target, base.as_deref()) else {
            warnings.push(format!("the linked file '{target}' could not be opened"));
            continue;
        };
        let matched_uid = match &resolved {
            ResolvedWorkbook::Open(d) => Some(d.uid),
            ResolvedWorkbook::Disk(_) => None,
        };
        let (changed, missing) =
            refresh_link_values_from(&mut wb, Some(index), &target, base.as_deref(), &open, matched_uid, resolved.workbook());
        total_changed += changed;
        total_missing += missing;
    }
    if total_changed > 0 {
        doc.calc.recalc_all(&mut wb);
        doc.wb = std::sync::Arc::new(wb);
        doc.revision += 1;
    }
    if warnings.is_empty() {
        Ok(json!({"cells": total_changed, "missing": total_missing}))
    } else {
        Ok(json!({"cells": total_changed, "missing": total_missing, "warning": warnings.join("; ")}))
    }
}

/// Follows every link whose target can be found, as opening a workbook in Excel does: the values
/// the file saved are replaced by the linked files' own, and the cells that read them are
/// calculated again. A link whose file is missing keeps the values the file saved.
///
/// Returns how many cells changed.
pub fn auto_refresh_doc(doc: &mut DocState) -> usize {
    let base = doc_base_dir(doc);
    let targets: Vec<(u32, String)> =
        doc.wb.external_links.iter().filter_map(|l| l.target.clone().map(|t| (l.index, t))).collect();
    if targets.is_empty() {
        return 0;
    }
    let mut wb = (*doc.wb).clone();
    let mut changed = 0;
    for (index, target) in targets {
        changed += refresh_link_values(&mut wb, Some(index), &target, base.as_deref()).0;
    }
    if changed > 0 {
        doc.calc.recalc_all(&mut wb);
        doc.wb = std::sync::Arc::new(wb);
    }
    changed
}

/// Refreshes any links in `doc` whose target is already open in `s`, so an opened workbook picks
/// up live in-memory values (including unsaved edits and cross-directory open workbooks).
pub fn auto_refresh_doc_in_session(s: &Session, doc: &mut DocState) -> usize {
    let open = open_workbooks_except(s, Some(doc.uid));
    if open.is_empty() || doc.wb.external_links.is_empty() {
        return 0;
    }
    let base = doc_base_dir(doc);
    let targets: Vec<(u32, String)> =
        doc.wb.external_links.iter().filter_map(|l| l.target.clone().map(|t| (l.index, t))).collect();
    if targets.is_empty() {
        return 0;
    }
    let mut wb = (*doc.wb).clone();
    let mut changed = 0;
    for (index, target) in targets {
        if let Some(open_doc) = find_open_workbook(&open, &target, base.as_deref()) {
            changed +=
                refresh_link_values_from(&mut wb, Some(index), &target, base.as_deref(), &open, Some(open_doc.uid), &open_doc.wb).0;
        }
    }
    if changed > 0 {
        doc.calc.recalc_all(&mut wb);
        doc.wb = std::sync::Arc::new(wb);
    }
    changed
}

/// Finds an existing external link on `wb` matching `file` (exact normalized target, same open
/// workbook in session, same resolved file on disk, or matching bare file name when `file` has no
/// directory part and does not point to a different open workbook).
fn find_matching_link(wb: &Workbook, file: &str, base: Option<&Path>, open: &[OpenWorkbook]) -> Option<u32> {
    let norm = |s: &str| s.trim().replace('\\', "/");
    let file_norm = norm(file);
    if let Some(l) = wb.external_links.iter().find(|l| l.target.as_deref().is_some_and(|t| norm(t).eq_ignore_ascii_case(&file_norm))) {
        return Some(l.index);
    }
    let file_open_uid = find_open_workbook(open, file, base).map(|d| d.uid);
    if let Some(uid) = file_open_uid
        && let Some(l) = wb
            .external_links
            .iter()
            .find(|l| l.target.as_deref().and_then(|t| find_open_workbook(open, t, base)).is_some_and(|d| d.uid == uid))
    {
        return Some(l.index);
    }
    let resolve = |target: &str| -> Option<PathBuf> {
        candidates(target, base)
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
    };
    if let Some(resolved_file) = resolve(file)
        && let Some(l) = wb.external_links.iter().find(|l| l.target.as_deref().and_then(resolve).is_some_and(|p| p == resolved_file))
    {
        return Some(l.index);
    }
    if !file.contains(['/', '\\'])
        && let Some(l) = wb.external_links.iter().find(|l| {
            l.target.as_deref().is_some_and(|t| {
                if !file_name_is(t, file) {
                    return false;
                }
                // Do not collapse two links that resolve to different open workbooks with the same name.
                match (file_open_uid, find_open_workbook(open, t, base).map(|d| d.uid)) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
            })
        })
    {
        return Some(l.index);
    }
    None
}

/// Populates `wb`'s external link cache for `link_index`, `sheet` and `range` from an opened
/// source workbook `src`. Returns the canonical sheet name in `src` (or `sheet` if absent) and
/// whether any previously cached cell changed value.
fn cache_range_from_source(wb: &mut Workbook, link_index: u32, src: &Workbook, sheet: &str, range: RangeRef) -> (String, bool) {
    let resolved_sheet = src
        .sheets
        .iter()
        .find(|sh| sh.name.eq_ignore_ascii_case(sheet))
        .map(|sh| sh.name.clone())
        .unwrap_or_else(|| sheet.to_string());
    let mut existing_changed = false;
    let Some(entry) = wb.external_links.iter_mut().find(|l| l.index == link_index) else {
        return (resolved_sheet, false);
    };
    let sheet_cache = entry.values.entry(resolved_sheet.clone()).or_default();
    if range.count() <= 1024 {
        for c in range.iter() {
            if let Some(v) = linked_value(src, &resolved_sheet, c)
                && let Some(old) = sheet_cache.insert(c, v.clone())
                && old != v
            {
                existing_changed = true;
            }
        }
    } else if let Some(src_sh) = src.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(&resolved_sheet)) {
        let mut present: BTreeSet<CellRef> = BTreeSet::new();
        for (c, _) in src_sh.cells.iter_range(range).take(MAX_LINK_CELLS) {
            present.insert(c);
            let v = src_sh.value(c);
            if let Some(old) = sheet_cache.insert(c, v.clone())
                && old != v
            {
                existing_changed = true;
            }
        }
        let stale: Vec<CellRef> =
            sheet_cache.keys().copied().filter(|c| range.contains(*c) && !present.contains(c)).collect();
        for c in stale {
            if sheet_cache.get(&c).is_some_and(|v| !v.is_empty()) {
                existing_changed = true;
            }
            sheet_cache.insert(c, Value::Empty);
        }
    }
    (resolved_sheet, existing_changed)
}

/// Ensures every external workbook reference in the `changed` cells' formulas is registered on
/// `wb.external_links`, caches live source values when the target file can be opened (leaving any
/// saved cache intact when the source is missing), and normalizes file-named references onto the
/// workbook's `[n]` link table so `links.list`, `links.refreshExternal`, `links.changeSource`,
/// `links.breakLink` and XLSX saving all share one table.
///
/// Returns any additional cells in `wb` whose formulas read a link whose cached values changed.
pub(crate) fn bind_formula_links(
    wb: &mut Workbook,
    changed: &[gridcraft_calc::Key],
    base: Option<&Path>,
    open: &[OpenWorkbook],
) -> Vec<gridcraft_calc::Key> {
    let has_candidate = changed.iter().any(|&(si, c)| {
        wb.sheet(si)
            .and_then(|sh| sh.cell(c))
            .and_then(|cell| cell.formula.as_ref())
            .is_some_and(|f| f.text.contains('['))
    });
    if !has_candidate {
        return Vec::new();
    }

    let mut opened: HashMap<u32, Option<ResolvedWorkbook>> = HashMap::new();
    let mut updated_links: BTreeSet<u32> = BTreeSet::new();

    for &(si, cell_ref) in changed {
        let Some(formula) = wb.sheet(si).and_then(|sh| sh.cell(cell_ref)).and_then(|c| c.formula.clone()) else {
            continue;
        };
        if !formula.text.contains('[') {
            continue;
        }
        let Some(expr) = formula.expr() else {
            continue;
        };
        let mut has_ext = false;
        expr.walk(&mut |node| {
            if let Expr::Ref(r) = node
                && matches!(r.sheet, SheetSel::External { .. } | SheetSel::ExternalFile { .. })
            {
                has_ext = true;
            }
        });
        if !has_ext {
            continue;
        }

        let mut rewritten = false;
        let new_expr = expr.map(&mut |node| match node {
            Expr::Ref(mut r) => {
                let range = r.range();
                match r.sheet {
                    SheetSel::ExternalFile { file, sheet, .. } => {
                        let index = match find_matching_link(wb, &file, base, open) {
                            Some(i) => i,
                            None => {
                                let next = wb.external_links.iter().map(|l| l.index).max().unwrap_or(0).saturating_add(1);
                                wb.external_links.push(ExternalLink {
                                    index: next,
                                    target: Some(file.clone()),
                                    values: BTreeMap::new(),
                                });
                                next
                            }
                        };
                        opened.entry(index).or_insert_with(|| {
                            wb.external_links
                                .iter()
                                .find(|l| l.index == index)
                                .and_then(|l| l.target.as_deref())
                                .and_then(|t| resolve_linked(open, t, base))
                        });
                        let resolved_sheet = match opened.get(&index).and_then(Option::as_ref) {
                            Some(src) => {
                                let (rs, chg) = cache_range_from_source(wb, index, src.workbook(), &sheet, range);
                                if chg {
                                    updated_links.insert(index);
                                }
                                rs
                            }
                            None => sheet,
                        };
                        r.sheet = SheetSel::External { link: index, sheet: resolved_sheet };
                        rewritten = true;
                        Expr::Ref(r)
                    }
                    SheetSel::External { link, sheet } => {
                        let resolved_sheet = if wb.external_links.iter().any(|l| l.index == link) {
                            opened.entry(link).or_insert_with(|| {
                                wb.external_links
                                    .iter()
                                    .find(|l| l.index == link)
                                    .and_then(|l| l.target.as_deref())
                                    .and_then(|t| resolve_linked(open, t, base))
                            });
                            match opened.get(&link).and_then(Option::as_ref) {
                                Some(src) => {
                                    let (rs, chg) = cache_range_from_source(wb, link, src.workbook(), &sheet, range);
                                    if chg {
                                        updated_links.insert(link);
                                    }
                                    rs
                                }
                                None => sheet.clone(),
                            }
                        } else {
                            sheet.clone()
                        };
                        if resolved_sheet != sheet {
                            rewritten = true;
                        }
                        r.sheet = SheetSel::External { link, sheet: resolved_sheet };
                        Expr::Ref(r)
                    }
                    other => {
                        r.sheet = other;
                        Expr::Ref(r)
                    }
                }
            }
            other => other,
        });

        if rewritten && let Some(sh) = wb.sheet_mut(si) && let Some(cell) = sh.cells.get_mut(cell_ref) {
            let mut next_formula = Formula::from_expr(new_expr);
            next_formula.array = formula.array;
            next_formula.dynamic = formula.dynamic;
            cell.formula = Some(std::sync::Arc::new(next_formula));
        }
    }

    if updated_links.is_empty() {
        return Vec::new();
    }
    let already: BTreeSet<gridcraft_calc::Key> = changed.iter().copied().collect();
    let mut extra = Vec::new();
    for read in external_reads(wb) {
        if let LinkRef::Index(i) = read.link
            && updated_links.contains(&i)
            && !already.contains(&(read.sheet, read.cell))
        {
            extra.push((read.sheet, read.cell));
        }
    }
    extra
}

/// Registers an external link to `path` (reusing an existing entry for the same target) and writes
/// its reference formula into `local_sheet!at`, caching current source values when the file opens
/// and recalculating the workbook.
pub fn add_link(
    s: &mut Session,
    path: &str,
    in_sheet: Option<&str>,
    in_range: RangeRef,
    local_sheet: usize,
    at: CellRef,
) -> Result<Json> {
    let open = open_workbooks(s);
    let doc = s.doc_mut()?;
    let base = doc_base_dir(doc);
    let resolved = resolve_linked(&open, path, base.as_deref());
    let found = resolved.is_some();
    let linked = resolved.as_ref().map(ResolvedWorkbook::workbook);

    let resolved_sheet = match (in_sheet.map(str::trim).filter(|s| !s.is_empty()), linked) {
        (Some(name), Some(src)) => src
            .sheets
            .iter()
            .find(|sh| sh.name.eq_ignore_ascii_case(name))
            .map(|sh| sh.name.clone())
            .unwrap_or_else(|| name.to_string()),
        (Some(name), None) => name.to_string(),
        (None, Some(src)) => src.sheets.first().map(|sh| sh.name.clone()).unwrap_or_else(|| "Sheet1".to_string()),
        (None, None) => "Sheet1".to_string(),
    };

    let mut wb = (*doc.wb).clone();
    if wb.sheet(local_sheet).is_none() {
        return Err(EngineError::Other("no such sheet".into()));
    }
    let index = match wb.external_links.iter().find(|l| l.target.as_deref() == Some(path)) {
        Some(existing) => existing.index,
        None => {
            let next = wb.external_links.iter().map(|l| l.index).max().unwrap_or(0).saturating_add(1);
            wb.external_links.push(ExternalLink { index: next, target: Some(path.to_string()), values: BTreeMap::new() });
            next
        }
    };

    if let Some(src) = linked
        && let Some(entry) = wb.external_links.iter_mut().find(|l| l.index == index)
    {
        let sheet_cache = entry.values.entry(resolved_sheet.clone()).or_default();
        for c in in_range.iter().take(MAX_LINK_CELLS) {
            if let Some(v) = linked_value(src, &resolved_sheet, c) {
                sheet_cache.insert(c, v);
            }
        }
    }

    let prefix = if gridcraft_core::sheet_needs_quotes(&resolved_sheet) {
        format!("'{}'!", format!("[{index}]{resolved_sheet}").replace('\'', "''"))
    } else {
        format!("[{index}]{resolved_sheet}!")
    };
    let formula_text = format!("{prefix}{}", in_range.a1());

    let local_sheet_name = wb.sheet(local_sheet).map(|sh| sh.name.clone()).unwrap_or_default();
    if let Some(sh) = wb.sheet_mut(local_sheet) {
        let style = sh.style_id(at);
        let mut cell = Cell::formula(Formula::new(&formula_text));
        cell.style = style;
        sh.set_cell(at, cell);
    }

    doc.calc.recalc_all(&mut wb);
    let value_display = wb.sheet(local_sheet).map(|sh| sh.value(at).display()).unwrap_or_default();
    doc.wb = std::sync::Arc::new(wb);
    doc.revision += 1;

    Ok(json!({
        "link": index,
        "target": path,
        "sheet": resolved_sheet,
        "cell": in_range.a1(),
        "at": at.a1(),
        "localSheet": local_sheet_name,
        "formula": format!("={formula_text}"),
        "value": value_display,
        "found": found,
    }))
}

/// Drops the cells' link, keeping the value each formula held: what Excel's Break Link does.
/// `link` names one link; `None` drops every link the workbook has.
pub fn break_link(wb: &mut Workbook, link: Option<u32>) -> usize {
    let reads = external_reads(wb);
    let mut seen: BTreeSet<(usize, CellRef)> = BTreeSet::new();
    let mut broken = 0;
    for read in reads {
        let hit = match (&read.link, link) {
            (LinkRef::Index(i), Some(l)) => *i == l,
            (LinkRef::Index(_), None) => true,
            (LinkRef::File(_), None) | (LinkRef::File(_), Some(0)) => true,
            _ => false,
        };
        if !hit || !seen.insert((read.sheet, read.cell)) {
            continue;
        }
        let Some(sh) = wb.sheet_mut(read.sheet) else { continue };
        let Some(cell) = sh.cells.get(read.cell) else { continue };
        let (value, style) = (cell.value.clone(), cell.style);
        let mut new = Cell::value(value);
        new.style = style;
        sh.set_cell(read.cell, new);
        broken += 1;
    }
    match link {
        Some(l) => {
            let still_used = external_reads(wb).iter().any(|r| matches!(r.link, LinkRef::Index(i) if i == l));
            if !still_used {
                wb.external_links.retain(|e| e.index != l);
            }
        }
        None => {
            wb.external_links.clear();
        }
    }
    broken
}

/// The links of a workbook: the file each points at, the sheet and cell/range it reads, whether
/// the file was found, and the current computed value in this workbook.
pub fn links(s: &mut Session) -> Result<Json> {
    let open = open_workbooks(s);
    let doc = s.doc()?;
    let wb = doc.wb.clone();
    let base = doc_base_dir(doc);
    let mut status_cache: HashMap<String, (bool, Option<String>)> = HashMap::new();
    let mut rows: Vec<((u32, usize, u32, u32), Json)> = Vec::new();
    for read in external_reads(&wb) {
        let (link, stored_target) = match &read.link {
            LinkRef::Index(i) => (*i, wb.external_links.iter().find(|l| l.index == *i).and_then(|l| l.target.clone())),
            LinkRef::File(name) => (0, Some(name.clone())),
        };
        let (found, target) = match stored_target {
            Some(t) => {
                let (f, resolved_target) = status_cache.entry(t.clone()).or_insert_with(|| {
                    if let Some(open_doc) = find_open_workbook(&open, &t, base.as_deref()) {
                        let has_dir = t.trim().contains(['/', '\\']);
                        let display = if has_dir {
                            open_doc.path.clone().unwrap_or_else(|| t.clone())
                        } else {
                            open_doc.display_title.clone()
                        };
                        (true, Some(display))
                    } else {
                        (open_linked(&t, base.as_deref()).is_some(), Some(t.clone()))
                    }
                });
                (*f, resolved_target.clone())
            }
            None => (false, None),
        };
        let (local_sheet, value, formula) = wb
            .sheet(read.sheet)
            .map(|sh| {
                let val = sh.value(read.cell).display();
                let form = sh.cell(read.cell).and_then(|c| c.formula.as_ref()).map(|f| format!("={}", f.text)).unwrap_or_default();
                (sh.name.clone(), val, form)
            })
            .unwrap_or_default();
        rows.push((
            (link, read.sheet, read.cell.row, read.cell.col),
            json!({
                "link": link,
                "target": target,
                "sheet": read.in_sheet,
                "cell": read.in_range.a1(),
                "found": found,
                "value": value,
                "at": read.cell.a1(),
                "localSheet": local_sheet,
                "formula": formula,
            }),
        ));
    }
    rows.sort_by_key(|(k, _)| *k);
    let out: Vec<Json> = rows.into_iter().map(|(_, v)| v).collect();
    Ok(json!({"links": out}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_model::Sheet;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gridcraft-t03-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_source_xlsx(path: &Path, sheets: &[(&str, &str, f64)]) {
        let mut wb = Workbook::new();
        wb.sheets.clear();
        for (sheet_name, cell_a1, val) in sheets {
            let mut sh = Sheet::new(*sheet_name);
            let at = CellRef::parse(cell_a1).unwrap();
            sh.set_cell(at, Cell::value(Value::Number(*val)));
            wb.sheets.push(std::sync::Arc::new(sh));
        }
        let bytes = gridcraft_xlsx::write_xlsx(&wb).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn val_at(s: &Session, a1: &str) -> Value {
        let c = CellRef::parse(a1).unwrap();
        s.doc().unwrap().wb.sheet(0).unwrap().value(c)
    }

    #[test]
    fn add_link_refreshes_on_source_change_and_recalculates_dependents() {
        let dir = make_temp_dir("add-refresh");
        let source = dir.join("Source.xlsx");
        write_source_xlsx(&source, &[("Sheet1", "A1", 10.0)]);

        let mut s = Session::new();
        s.new_workbook();
        s.execute("selection.set", json!({"range": "B1"})).unwrap();

        let added = s
            .execute("links.addLink", json!({"path": source.to_string_lossy(), "sheet": "Sheet1", "cell": "A1"}))
            .unwrap();
        assert_eq!(added["link"], json!(1));
        assert_eq!(added["at"], json!("B1"));
        assert_eq!(added["formula"], json!("=[1]Sheet1!A1"));
        assert_eq!(added["value"], json!("10"));
        assert_eq!(added["found"], json!(true));
        assert_eq!(val_at(&s, "B1"), Value::Number(10.0));
        assert_eq!(s.doc().unwrap().undo.len(), 0, "links.addLink must not enter undo stack");

        // Dependent formula using the linked cell.
        s.execute("cell.set", json!({"cell": "C1", "input": "=B1*3"})).unwrap();
        assert_eq!(val_at(&s, "C1"), Value::Number(30.0));
        assert_eq!(s.doc().unwrap().undo.len(), 1, "cell.set remains undoable");

        // Structured list shows target, sheet, cell, found, value and local location.
        let listed = s.execute("links.list", json!({})).unwrap();
        let arr = listed["links"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["target"], json!(source.to_string_lossy()));
        assert_eq!(arr[0]["sheet"], json!("Sheet1"));
        assert_eq!(arr[0]["cell"], json!("A1"));
        assert_eq!(arr[0]["found"], json!(true));
        assert_eq!(arr[0]["value"], json!("10"));
        assert_eq!(arr[0]["at"], json!("B1"));

        // Source file changes on disk, then refresh propagates through dependency chain.
        write_source_xlsx(&source, &[("Sheet1", "A1", 25.0)]);
        let refreshed = s.execute("links.refreshExternal", json!({})).unwrap();
        assert_eq!(refreshed["cells"], json!(1));
        assert_eq!(val_at(&s, "B1"), Value::Number(25.0));
        assert_eq!(val_at(&s, "C1"), Value::Number(75.0));
        assert_eq!(s.doc().unwrap().undo.len(), 1, "links.refreshExternal must not enter undo stack");

        let b1 = s.doc().unwrap().wb.sheet(0).unwrap().cell(CellRef::parse("B1").unwrap()).unwrap();
        assert_eq!(b1.formula.as_ref().map(|f| f.text.as_str()), Some("[1]Sheet1!A1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn break_link_keeps_current_value_and_removes_formula() {
        let dir = make_temp_dir("break");
        let source = dir.join("Source.xlsx");
        write_source_xlsx(&source, &[("Sheet1", "A1", 42.0)]);

        let mut s = Session::new();
        s.new_workbook();
        s.execute("links.addLink", json!({"path": source.to_string_lossy(), "sheet": "Sheet1", "cell": "A1", "at": "B1"}))
            .unwrap();
        assert_eq!(val_at(&s, "B1"), Value::Number(42.0));

        let broken = s.execute("links.breakLink", json!({"link": 1})).unwrap();
        assert_eq!(broken["cells"], json!(1));
        assert_eq!(val_at(&s, "B1"), Value::Number(42.0), "value stays after break");
        let b1 = s.doc().unwrap().wb.sheet(0).unwrap().cell(CellRef::parse("B1").unwrap()).unwrap();
        assert!(b1.formula.is_none(), "formula must be removed after breakLink");
        assert!(s.doc().unwrap().wb.external_links.is_empty(), "link entry removed");
        assert_eq!(s.execute("links.list", json!({})).unwrap()["links"].as_array().unwrap().len(), 0);
        assert_eq!(s.doc().unwrap().undo.len(), 0, "links.breakLink must not enter undo stack");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn change_source_switches_target_file_and_loads_new_value() {
        let dir = make_temp_dir("change-source");
        let source_a = dir.join("SourceA.xlsx");
        let source_b = dir.join("SourceB.xlsx");
        write_source_xlsx(&source_a, &[("Sheet1", "A1", 10.0)]);
        write_source_xlsx(&source_b, &[("Sheet1", "A1", 99.0)]);

        let mut s = Session::new();
        s.new_workbook();
        s.execute("links.addLink", json!({"path": source_a.to_string_lossy(), "sheet": "Sheet1", "cell": "A1", "at": "B1"}))
            .unwrap();
        s.execute("cell.set", json!({"cell": "C1", "input": "=B1+1"})).unwrap();
        assert_eq!(val_at(&s, "B1"), Value::Number(10.0));
        assert_eq!(val_at(&s, "C1"), Value::Number(11.0));

        let changed = s
            .execute("links.changeSource", json!({"link": 1, "path": source_b.to_string_lossy()}))
            .unwrap();
        assert_eq!(changed["link"], json!(1));
        assert_eq!(changed["target"], json!(source_b.to_string_lossy()));
        assert_eq!(changed["cells"], json!(1));
        assert_eq!(val_at(&s, "B1"), Value::Number(99.0));
        assert_eq!(val_at(&s, "C1"), Value::Number(100.0));

        let listed = s.execute("links.list", json!({})).unwrap();
        assert_eq!(listed["links"][0]["target"], json!(source_b.to_string_lossy()));
        assert_eq!(listed["links"][0]["value"], json!("99"));
        assert_eq!(s.doc().unwrap().undo.len(), 1, "links.changeSource must not enter undo stack");

        // Undoing steps back over cell.set (C1), not the link operations.
        s.execute("edit.undo", json!({})).unwrap();
        assert_eq!(val_at(&s, "C1"), Value::Empty);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_link_supports_target_param_and_quoted_sheet_names() {
        let dir = make_temp_dir("quoted-sheet");
        let source = dir.join("Sales.xlsx");
        write_source_xlsx(&source, &[("Q1 Sales", "B2", 123.5)]);

        let mut s = Session::new();
        s.new_workbook();
        let added = s
            .execute("links.addLink", json!({"path": source.to_string_lossy(), "target": "'Q1 Sales'!B2", "at": "D4"}))
            .unwrap();
        assert_eq!(added["sheet"], json!("Q1 Sales"));
        assert_eq!(added["cell"], json!("B2"));
        assert_eq!(added["formula"], json!("='[1]Q1 Sales'!B2"));
        assert_eq!(val_at(&s, "D4"), Value::Number(123.5));

        write_source_xlsx(&source, &[("Q1 Sales", "B2", 200.0)]);
        let refreshed = s.execute("links.refreshExternal", json!({})).unwrap();
        assert_eq!(refreshed["cells"], json!(1));
        assert_eq!(val_at(&s, "D4"), Value::Number(200.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_refresh_on_open_follows_live_source_values() {
        let dir = make_temp_dir("auto-open");
        let source = dir.join("Source.xlsx");
        write_source_xlsx(&source, &[("Sheet1", "A1", 77.0)]);

        // Build a workbook with a stale cached value (5) pointing at Source.xlsx.
        let mut wb = Workbook::new();
        let mut cache = BTreeMap::new();
        cache.insert(CellRef::parse("A1").unwrap(), Value::Number(5.0));
        let mut values = BTreeMap::new();
        values.insert("Sheet1".to_string(), cache);
        wb.external_links.push(ExternalLink { index: 1, target: Some("Source.xlsx".to_string()), values });
        let sh = wb.sheet_mut(0).unwrap();
        sh.set_cell(CellRef::parse("B1").unwrap(), Cell::formula(Formula::new("[1]Sheet1!A1")));
        sh.set_cell(CellRef::parse("C1").unwrap(), Cell::formula(Formula::new("B1*2")));

        let linked_path = dir.join("Linked.xlsx");
        let doc = DocState::new(wb, Some(linked_path.to_string_lossy().to_string()), "Linked".into(), crate::Trust::FromFile);
        assert_eq!(doc.wb.sheet(0).unwrap().value(CellRef::parse("B1").unwrap()), Value::Number(77.0));
        assert_eq!(doc.wb.sheet(0).unwrap().value(CellRef::parse("C1").unwrap()), Value::Number(154.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn formula_entry_registers_external_links_across_all_syntaxes_and_roundtrips() {
        let dir = make_temp_dir("formula-entry-all");
        let source = dir.join("p_src.xlsx");
        write_source_xlsx(&source, &[("Sales", "A1", 555.0)]);
        let dst = dir.join("target.xlsx");
        // Create an empty target workbook in the same directory so relative file names resolve.
        let empty_bytes = gridcraft_xlsx::write_xlsx(&Workbook::new()).unwrap();
        std::fs::write(&dst, empty_bytes).unwrap();

        let open_session = |path: &Path, bytes: &[u8]| {
            let (wb, _) = crate::io::open_bytes(path.to_string_lossy().as_ref(), bytes).unwrap();
            let mut s = Session::new();
            s.add_document(DocState::new(wb, Some(path.to_string_lossy().to_string()), "target".into(), crate::Trust::FromFile));
            s
        };

        let bytes = std::fs::read(&dst).unwrap();
        let mut s = open_session(&dst, &bytes);

        // All 4 table forms + path form via cell.set.
        s.execute("cell.set", json!({"cell": "B1", "input": "=[p_src.xlsx]Sales!A1"})).unwrap();
        s.execute("cell.set", json!({"cell": "B2", "input": "=p_src.xlsx!Sales!A1"})).unwrap();
        s.execute("cell.set", json!({"cell": "B3", "input": "='[p_src.xlsx]Sales'!A1"})).unwrap();
        s.execute("cell.set", json!({"cell": "B4", "input": "=[1]Sales!A1"})).unwrap();
        let path_formula = format!("='{}[p_src.xlsx]Sales'!A1", format!("{}/", dir.to_string_lossy()));
        s.execute("cell.set", json!({"cell": "B5", "input": path_formula})).unwrap();

        for cell in ["B1", "B2", "B3", "B4", "B5"] {
            assert_eq!(val_at(&s, cell), Value::Number(555.0), "{cell} should evaluate to 555");
        }
        // All 5 share the single registered link [1].
        assert_eq!(s.doc().unwrap().wb.external_links.len(), 1);
        let listed = s.execute("links.list", json!({})).unwrap();
        let arr = listed["links"].as_array().unwrap();
        assert_eq!(arr.len(), 5);
        for row in arr {
            assert_eq!(row["link"], json!(1));
            assert_eq!(row["found"], json!(true));
            assert_eq!(row["value"], json!("555"));
            assert_eq!(row["sheet"], json!("Sales"));
            assert_eq!(row["cell"], json!("A1"));
        }

        // Save -> reopen -> still 555 and links intact.
        let saved = gridcraft_xlsx::write_xlsx(&s.doc().unwrap().wb).unwrap();
        std::fs::write(&dst, &saved).unwrap();

        let s2 = open_session(&dst, &saved);
        for cell in ["B1", "B2", "B3", "B4", "B5"] {
            assert_eq!(val_at(&s2, cell), Value::Number(555.0), "reopened {cell}");
        }

        // Source file changes -> reopen automatically follows new value (777).
        write_source_xlsx(&source, &[("Sales", "A1", 777.0)]);
        let s3 = open_session(&dst, &saved);
        for cell in ["B1", "B2", "B3", "B4", "B5"] {
            assert_eq!(val_at(&s3, cell), Value::Number(777.0), "auto-refreshed {cell}");
        }
        let saved_777 = gridcraft_xlsx::write_xlsx(&s3.doc().unwrap().wb).unwrap();

        // Source file deleted -> reopen keeps cached 777 and marks found:false without error.
        std::fs::remove_file(&source).unwrap();
        let mut s4 = open_session(&dst, &saved_777);
        for cell in ["B1", "B2", "B3", "B4", "B5"] {
            assert_eq!(val_at(&s4, cell), Value::Number(777.0), "cached {cell} when source missing");
        }
        let listed4 = s4.execute("links.list", json!({})).unwrap();
        for row in listed4["links"].as_array().unwrap() {
            assert_eq!(row["found"], json!(false));
            assert_eq!(row["value"], json!("777"));
        }

        // Local cross-sheet reference still works unchanged.
        s4.execute("home.insertSheet", json!({"name": "Sales"})).unwrap();
        s4.execute("cell.set", json!({"sheet": "Sales", "cell": "A1", "input": "123"})).unwrap();
        s4.execute("cell.set", json!({"sheet": "Sheet1", "cell": "C1", "input": "=Sales!A1"})).unwrap();
        assert_eq!(val_at(&s4, "C1"), Value::Number(123.0));

        // Typing a formula referencing a missing file does not error and reports found:false.
        s4.execute("cell.set", json!({"sheet": "Sheet1", "cell": "D1", "input": "=[no_such_book.xlsx]Sheet1!A1"})).unwrap();
        let listed5 = s4.execute("links.list", json!({})).unwrap();
        let missing_row = listed5["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["at"] == json!("D1"))
            .expect("missing link listed");
        assert_eq!(missing_row["found"], json!(false));
        assert_eq!(missing_row["target"], json!("no_such_book.xlsx"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_session_workbook_across_directories_resolves_for_formula_add_link_and_list() {
        let dir_a = make_temp_dir("t06-open-a");
        let dir_b = make_temp_dir("t06-open-b");
        let path_a = dir_a.join("BookA.xlsx");
        let path_b = dir_b.join("BookB.xlsx");
        std::fs::write(&path_a, gridcraft_xlsx::write_xlsx(&Workbook::new()).unwrap()).unwrap();
        write_source_xlsx(&path_b, &[("Sales", "A1", 666.0)]);

        let mut s = Session::new();
        s.execute("file.open", json!({"path": path_a.to_string_lossy()})).unwrap();
        let idx_a = s.active_index();
        s.execute("file.open", json!({"path": path_b.to_string_lossy()})).unwrap();
        s.set_active(idx_a);

        // Typing a bare workbook-name formula resolves the open workbook in another directory.
        s.execute("cell.set", json!({"cell": "C1", "input": "='[BookB.xlsx]Sales'!A1+3"})).unwrap();
        assert_eq!(val_at(&s, "C1"), Value::Number(669.0));

        // Case-insensitive workbook and sheet names also resolve to the open document.
        s.execute("cell.set", json!({"cell": "C2", "input": "='[bookb.xlsx]sales'!A1+1"})).unwrap();
        assert_eq!(val_at(&s, "C2"), Value::Number(667.0));

        // links.list reports found:true with target pointing to BookB.xlsx.
        let listed = s.execute("links.list", json!({})).unwrap();
        let rows = listed["links"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{listed}");
        for row in rows {
            assert_eq!(row["found"], json!(true), "{row}");
            assert_eq!(row["target"], json!("BookB.xlsx"), "{row}");
            assert_eq!(row["sheet"], json!("Sales"), "{row}");
        }

        // links.addLink also resolves the open workbook by bare file name.
        let added = s
            .execute("links.addLink", json!({"path": "BookB.xlsx", "sheet": "Sales", "cell": "A1", "at": "D1"}))
            .unwrap();
        assert_eq!(added["found"], json!(true), "{added}");
        assert_eq!(added["value"], json!("666"), "{added}");
        assert_eq!(val_at(&s, "D1"), Value::Number(666.0));

        // Session-aware sheet_names lookup finds sheets of the cross-directory open workbook.
        assert_eq!(sheet_names_in_session(&s, "BookB.xlsx"), Some(vec!["Sales".to_string()]));

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn open_session_workbook_unsaved_edits_take_precedence_over_disk() {
        let dir_a = make_temp_dir("t06-unsaved-a");
        let dir_b = make_temp_dir("t06-unsaved-b");
        let path_a = dir_a.join("BookA.xlsx");
        let path_b = dir_b.join("BookB.xlsx");
        let path_sib = dir_a.join("Sibling.xlsx");
        std::fs::write(&path_a, gridcraft_xlsx::write_xlsx(&Workbook::new()).unwrap()).unwrap();
        write_source_xlsx(&path_b, &[("Sheet1", "A1", 100.0)]);
        write_source_xlsx(&path_sib, &[("Sheet1", "A1", 10.0)]);

        let mut s = Session::new();
        s.execute("file.open", json!({"path": path_a.to_string_lossy()})).unwrap();
        let idx_a = s.active_index();
        s.execute("file.open", json!({"path": path_b.to_string_lossy()})).unwrap();
        let idx_b = s.active_index();
        s.execute("file.open", json!({"path": path_sib.to_string_lossy()})).unwrap();
        let idx_sib = s.active_index();

        // Edit both B (cross-dir) and Sibling (same-dir) in memory without saving to disk.
        s.set_active(idx_b);
        s.execute("cell.set", json!({"cell": "A1", "input": "666"})).unwrap();
        s.set_active(idx_sib);
        s.execute("cell.set", json!({"cell": "A1", "input": "50"})).unwrap();

        // Switch to A and read both via formulas: live in-memory values win over stale disk.
        s.set_active(idx_a);
        s.execute("cell.set", json!({"cell": "B1", "input": "='[BookB.xlsx]Sheet1'!A1+3"})).unwrap();
        s.execute("cell.set", json!({"cell": "B2", "input": "='[Sibling.xlsx]Sheet1'!A1+5"})).unwrap();
        assert_eq!(val_at(&s, "B1"), Value::Number(669.0), "cross-dir open workbook unsaved edit");
        assert_eq!(val_at(&s, "B2"), Value::Number(55.0), "same-dir open workbook unsaved edit beats disk");

        // Further unsaved edit in B -> links.refreshExternal reads the new in-memory value (800).
        s.set_active(idx_b);
        s.execute("cell.set", json!({"cell": "A1", "input": "800"})).unwrap();
        s.set_active(idx_a);
        let refreshed = s.execute("links.refreshExternal", json!({})).unwrap();
        assert_eq!(refreshed["cells"], json!(1), "{refreshed}");
        assert_eq!(val_at(&s, "B1"), Value::Number(803.0));

        // Direct refresh_values_with_open also reads live open-session state.
        s.set_active(idx_b);
        s.execute("cell.set", json!({"cell": "A1", "input": "900"})).unwrap();
        s.set_active(idx_a);
        let open = open_workbooks(&s);
        let mut wb_copy = (*s.doc().unwrap().wb).clone();
        let (chg, miss) = refresh_values_with_open(&mut wb_copy, "BookB.xlsx", Some(&dir_a), &open);
        assert_eq!((chg, miss), (1, 0));
        assert_eq!(wb_copy.external_value(1, "Sheet1", CellRef::parse("A1").unwrap()), Some(Value::Number(900.0)));

        // links.changeSource pointing to an open workbook reads its unsaved value.
        let switched = s.execute("links.changeSource", json!({"link": 2, "path": "BookB.xlsx"})).unwrap();
        assert_eq!(switched["cells"], json!(1), "{switched}");
        assert_eq!(val_at(&s, "B2"), Value::Number(905.0));

        // Saving A and reopening A in the same session while B still has unsaved 900 picks up 900.
        s.execute("file.save", json!({})).unwrap();
        s.close_document(idx_a);
        s.execute("file.open", json!({"path": path_a.to_string_lossy()})).unwrap();
        assert_eq!(val_at(&s, "B1"), Value::Number(903.0));

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn open_session_same_name_ambiguity_prefers_exact_path_otherwise_first_match() {
        let dir_1 = make_temp_dir("t06-dup-1");
        let dir_2 = make_temp_dir("t06-dup-2");
        let dir_3 = make_temp_dir("t06-dup-3");
        let dup_1 = dir_1.join("Dup.xlsx");
        let dup_2 = dir_2.join("Dup.xlsx");
        let path_a = dir_3.join("BookA.xlsx");
        write_source_xlsx(&dup_1, &[("Sheet1", "A1", 111.0)]);
        write_source_xlsx(&dup_2, &[("Sheet1", "A1", 222.0)]);
        std::fs::write(&path_a, gridcraft_xlsx::write_xlsx(&Workbook::new()).unwrap()).unwrap();

        let mut s = Session::new();
        s.execute("file.open", json!({"path": dup_1.to_string_lossy()})).unwrap();
        s.execute("file.open", json!({"path": dup_2.to_string_lossy()})).unwrap();
        let idx_2 = s.active_index();
        s.execute("file.open", json!({"path": path_a.to_string_lossy()})).unwrap();
        let idx_a = s.active_index();

        // Exact full path selects dir_2/Dup.xlsx even though dir_1/Dup.xlsx was opened first.
        let full_formula = format!("='{}/[Dup.xlsx]Sheet1'!A1", dir_2.to_string_lossy());
        s.execute("cell.set", json!({"cell": "B1", "input": full_formula})).unwrap();
        assert_eq!(val_at(&s, "B1"), Value::Number(222.0));

        // Bare file name with no exact path match falls back to the first matching open workbook (dir_1).
        s.execute("cell.set", json!({"cell": "B2", "input": "='[Dup.xlsx]Sheet1'!A1"})).unwrap();
        assert_eq!(val_at(&s, "B2"), Value::Number(111.0));

        // Both links are tracked separately and report found:true with their respective targets.
        let listed = s.execute("links.list", json!({})).unwrap();
        let rows = listed["links"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{listed}");
        let row_b1 = rows.iter().find(|r| r["at"] == json!("B1")).unwrap();
        let row_b2 = rows.iter().find(|r| r["at"] == json!("B2")).unwrap();
        assert_eq!(row_b1["found"], json!(true));
        assert_eq!(row_b1["target"], json!(dup_2.to_string_lossy()));
        assert_eq!(row_b2["found"], json!(true));
        assert_eq!(row_b2["target"], json!("Dup.xlsx"));

        // Edit dir_2/Dup.xlsx in memory and refresh by its full path: only B1 updates, B2 stays 111.
        s.set_active(idx_2);
        s.execute("cell.set", json!({"cell": "A1", "input": "333"})).unwrap();
        s.set_active(idx_a);
        let refreshed = s
            .execute("links.refreshExternal", json!({"path": dup_2.to_string_lossy()}))
            .unwrap();
        assert_eq!(refreshed["cells"], json!(1), "{refreshed}");
        assert_eq!(val_at(&s, "B1"), Value::Number(333.0));
        assert_eq!(val_at(&s, "B2"), Value::Number(111.0));

        let _ = std::fs::remove_dir_all(&dir_1);
        let _ = std::fs::remove_dir_all(&dir_2);
        let _ = std::fs::remove_dir_all(&dir_3);
    }

    #[test]
    fn missing_unopened_cross_dir_source_falls_back_to_zero_and_same_dir_disk_still_works() {
        let dir_a = make_temp_dir("t06-fallback-a");
        let dir_b = make_temp_dir("t06-fallback-b");
        let path_a = dir_a.join("BookA.xlsx");
        let same_dir = dir_a.join("SameDir.xlsx");
        let other_dir = dir_b.join("ClosedOther.xlsx");
        std::fs::write(&path_a, gridcraft_xlsx::write_xlsx(&Workbook::new()).unwrap()).unwrap();
        write_source_xlsx(&same_dir, &[("Sheet1", "A1", 50.0)]);
        write_source_xlsx(&other_dir, &[("Sheet1", "A1", 666.0)]);

        let mut s = Session::new();
        s.execute("file.open", json!({"path": path_a.to_string_lossy()})).unwrap();

        // Closed file in another directory is not found: evaluates to 0 (+3 = 3) with found:false.
        s.execute("cell.set", json!({"cell": "B1", "input": "='[ClosedOther.xlsx]Sheet1'!A1+3"})).unwrap();
        assert_eq!(val_at(&s, "B1"), Value::Number(3.0));

        // Closed file in the same directory still resolves via disk fallback.
        s.execute("cell.set", json!({"cell": "B2", "input": "='[SameDir.xlsx]Sheet1'!A1+3"})).unwrap();
        assert_eq!(val_at(&s, "B2"), Value::Number(53.0));

        let listed = s.execute("links.list", json!({})).unwrap();
        let rows = listed["links"].as_array().unwrap();
        let missing = rows.iter().find(|r| r["at"] == json!("B1")).unwrap();
        let disk = rows.iter().find(|r| r["at"] == json!("B2")).unwrap();
        assert_eq!(missing["found"], json!(false));
        assert_eq!(missing["target"], json!("ClosedOther.xlsx"));
        assert_eq!(disk["found"], json!(true));
        assert_eq!(disk["target"], json!("SameDir.xlsx"));

        // Refreshing when missing does not error and preserves existing values.
        let refreshed = s.execute("links.refreshExternal", json!({})).unwrap();
        assert_eq!(refreshed["cells"], json!(0));
        assert!(refreshed["warning"].as_str().is_some_and(|w| w.contains("ClosedOther.xlsx")));

        // Unsaved brand-new workbook in session resolves by its title.
        s.new_workbook();
        let new_title = s.doc().unwrap().display_title();
        s.execute("cell.set", json!({"cell": "A1", "input": "42"})).unwrap();
        s.set_active(0);
        let formula = format!("='[{new_title}]Sheet1'!A1+8");
        s.execute("cell.set", json!({"cell": "B3", "input": formula})).unwrap();
        assert_eq!(val_at(&s, "B3"), Value::Number(50.0));
        let listed2 = s.execute("links.list", json!({})).unwrap();
        let unsaved_row = listed2["links"].as_array().unwrap().iter().find(|r| r["at"] == json!("B3")).unwrap();
        assert_eq!(unsaved_row["found"], json!(true));
        assert_eq!(unsaved_row["target"], json!(new_title));

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}
