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
use std::path::{Path, PathBuf};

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

/// The workbook a link points at, opened and read.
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

/// Sheet names of the linked workbook at `path`, if it can be opened.
pub fn sheet_names(path: &str, base: Option<&Path>) -> Option<Vec<String>> {
    let wb = open_linked(path, base)?;
    Some(wb.sheets.iter().map(|s| s.name.clone()).collect())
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
    refresh_link_values(wb, None, path, base)
}

/// Replaces cached values for `link_filter` (or the link(s) matching `path` when `None`) from the
/// workbook at `path`. Returns how many local formula cells changed and how many source cells the
/// linked file did not have.
pub fn refresh_link_values(wb: &mut Workbook, link_filter: Option<u32>, path: &str, base: Option<&Path>) -> (usize, usize) {
    let Some(linked) = open_linked(path, base) else { return (0, 0) };
    let mut missing = 0usize;
    let allowed: Option<BTreeSet<u32>> = match link_filter {
        Some(i) => Some(BTreeSet::from([i])),
        None => {
            let path_name = path.rsplit(['\\', '/']).next().unwrap_or(path);
            let matched: BTreeSet<u32> = wb
                .external_links
                .iter()
                .filter(|l| l.target.as_deref().is_some_and(|t| t == path || file_name_is(t, path_name)))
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
            let Some(value) = linked_value(&linked, &read.in_sheet, in_cell) else {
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
    let doc = s.doc_mut()?;
    let base = doc.path.as_deref().and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
    if open_linked(path, base.as_deref()).is_none() {
        return Ok(json!({"cells": 0, "missing": 0, "warning": format!("the linked file '{path}' could not be opened")}));
    }
    let mut wb = (*doc.wb).clone();
    let (changed, missing) = refresh_link_values(&mut wb, link, path, base.as_deref());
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
    let doc = s.doc_mut()?;
    let base = doc.path.as_deref().and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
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
        if open_linked(&target, base.as_deref()).is_none() {
            warnings.push(format!("the linked file '{target}' could not be opened"));
            continue;
        }
        let (changed, missing) = refresh_link_values(&mut wb, Some(index), &target, base.as_deref());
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
    let base = doc.path.as_deref().and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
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
    let doc = s.doc_mut()?;
    let base = doc.path.as_deref().and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
    let linked = open_linked(path, base.as_deref());
    let found = linked.is_some();

    let resolved_sheet = match (in_sheet.map(str::trim).filter(|s| !s.is_empty()), &linked) {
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

    if let Some(src) = &linked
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
    let wb = s.doc()?.wb.clone();
    let base = s.doc()?.path.as_deref().and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
    let mut found_cache: HashMap<String, bool> = HashMap::new();
    let mut rows: Vec<((u32, usize, u32, u32), Json)> = Vec::new();
    for read in external_reads(&wb) {
        let (link, target) = match &read.link {
            LinkRef::Index(i) => (*i, wb.external_links.iter().find(|l| l.index == *i).and_then(|l| l.target.clone())),
            LinkRef::File(name) => (0, Some(name.clone())),
        };
        let found = target
            .as_deref()
            .is_some_and(|t| *found_cache.entry(t.to_string()).or_insert_with(|| open_linked(t, base.as_deref()).is_some()));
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
}
