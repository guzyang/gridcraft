//! The commands that work with links to other workbooks.

use gridcraft_core::{CellRef, RangeRef};
use serde_json::Value as Json;

use crate::{Result, Session};

pub fn specs() -> Vec<crate::cmd::CommandSpec> {
    vec![
        crate::cmd::cmd!(
            query "links.externalList",
            "External Links…",
            ["Data", "Links"],
            None,
            "{} → the links to other workbooks this file has",
            crate::cmd::has_doc,
            list
        ),
        crate::cmd::cmd!(
            query "links.list",
            "List External Links",
            ["Data", "Links"],
            None,
            "{} → structured list of links ({target, sheet, cell, found, value, at})",
            crate::cmd::has_doc,
            list
        ),
        crate::cmd::cmd!(
            noundo "links.addLink",
            "New External Link…",
            ["Data", "Links"],
            None,
            "{path: source workbook path, sheet?: source sheet, cell?: source cell or range, target?: \"Sheet1!A1\", at?: destination cell, localSheet?: destination sheet} → the created link",
            crate::cmd::has_doc,
            add_link
        ),
        crate::cmd::cmd!(
            noundo "links.refreshExternal",
            "Refresh External Links",
            ["Data", "Links"],
            None,
            "{link?: 1-based link index, path?: the file the link points at; all links when left out} → the number of cells updated",
            crate::cmd::has_doc,
            refresh
        ),
        crate::cmd::cmd!(
            noundo "links.changeSource",
            "Change Source…",
            ["Data", "Links"],
            None,
            "{link?: 1-based link index, path: the file it should read} → the link's new target and the cells updated",
            crate::cmd::has_doc,
            change_source
        ),
        crate::cmd::cmd!(
            noundo "links.breakLink",
            "Break Link",
            ["Data", "Links"],
            None,
            "{link?: 1-based link index} → the values the formulas held, now without a link",
            crate::cmd::has_doc,
            break_link
        ),
    ]
}

/// The links this workbook has, for the user to see what a refresh would read.
fn list(s: &mut Session, _: &Json) -> Result<Json> {
    crate::external_links::links(s)
}

/// Parses an optional `target` like `"Sheet1!A1"`, `"'My Sheet'!B2:C4"` or `"A1"` into
/// `(sheet, cell_or_range)`.
fn split_target(target: &str) -> (Option<String>, Option<String>) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if let Some((raw_sheet, raw_cell)) = trimmed.rsplit_once('!') {
        let s = raw_sheet.trim();
        let unquoted = s.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')).map(|x| x.replace("''", "'")).unwrap_or_else(|| s.to_string());
        let sheet = (!unquoted.is_empty()).then_some(unquoted);
        let cell = (!raw_cell.trim().is_empty()).then(|| raw_cell.trim().to_string());
        (sheet, cell)
    } else {
        (None, Some(trimmed.to_string()))
    }
}

/// Creates a link from the active (or `at`) cell to another workbook's sheet and cell/range,
/// registers the link on the workbook, caches current values if reachable, and recalculates.
fn add_link(s: &mut Session, p: &Json) -> Result<Json> {
    let path = crate::cmd::str_param(p, "path")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crate::cmd::bad("links.addLink", "missing `path`"))?
        .to_string();

    let (target_sheet, target_cell) = crate::cmd::str_param(p, "target").map(split_target).unwrap_or((None, None));
    let in_sheet = crate::cmd::str_param(p, "sheet")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(target_sheet);
    let in_cell_str = crate::cmd::str_param(p, "cell")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(target_cell)
        .unwrap_or_else(|| "A1".to_string());
    let in_range = RangeRef::parse(&in_cell_str)
        .ok_or_else(|| crate::cmd::bad("links.addLink", format!("invalid source cell or range: {in_cell_str}")))?;

    let local_sheet = match p.get("localSheet") {
        Some(Json::String(name)) if !name.is_empty() => s
            .doc()?
            .wb
            .sheet_index(name)
            .ok_or_else(|| crate::cmd::bad("links.addLink", format!("no such sheet: {name}")))?,
        Some(Json::Number(n)) => n
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i < s.doc().map(|d| d.wb.sheets.len()).unwrap_or(0))
            .ok_or_else(|| crate::cmd::bad("links.addLink", "invalid `localSheet` index"))?,
        _ => s.doc()?.wb.active_sheet(),
    };
    let at = match crate::cmd::str_param(p, "at").map(str::trim).filter(|s| !s.is_empty()) {
        Some(a) => CellRef::parse(a).ok_or_else(|| crate::cmd::bad("links.addLink", format!("invalid destination cell: {a}")))?,
        None => s.doc()?.selection.active,
    };

    crate::external_links::add_link(s, &path, in_sheet.as_deref(), in_range, local_sheet, at)
}

/// Refreshes the values that come from a link to another workbook: the file named, the link
/// selected, or every link the workbook records when neither is given.
fn refresh(s: &mut Session, p: &Json) -> Result<Json> {
    let link = crate::cmd::u32_param(p, "link");
    match crate::cmd::str_param(p, "path").map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => crate::external_links::refresh_for_link(s, link, path),
        None => match link {
            Some(i) => {
                let wb = s.doc()?.wb.clone();
                let target = wb
                    .external_links
                    .iter()
                    .find(|l| l.index == i)
                    .and_then(|l| l.target.clone())
                    .ok_or_else(|| crate::EngineError::Other("links.refreshExternal needs the file the link points at".into()))?;
                crate::external_links::refresh_for_link(s, Some(i), &target)
            }
            None => crate::external_links::refresh_all(s),
        },
    }
}

/// Points a link at another file and reads it.
fn change_source(s: &mut Session, p: &Json) -> Result<Json> {
    let path = crate::cmd::str_param(p, "path")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crate::EngineError::Other("links.changeSource needs the file the link should read".into()))?
        .to_string();
    let link = crate::cmd::u32_param(p, "link");
    let open = crate::external_links::open_workbooks(s);
    let doc = s.doc_mut()?;
    let mut wb = (*doc.wb).clone();
    let Some(entry) = wb.external_links.iter_mut().find(|l| link.is_none_or(|i| l.index == i)) else {
        return Err(crate::EngineError::Other("this workbook has no such link".into()));
    };
    entry.target = Some(path.clone());
    let index = entry.index;
    let base = doc
        .path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).parent().filter(|parent| !parent.as_os_str().is_empty()).map(std::path::Path::to_path_buf))
        .or_else(|| wb.source_dir.clone());
    let (cells, _) = crate::external_links::refresh_link_values_with_open(&mut wb, Some(index), &path, base.as_deref(), &open);
    doc.calc.recalc_all(&mut wb);
    doc.wb = std::sync::Arc::new(wb);
    doc.revision += 1;
    Ok(serde_json::json!({"link": index, "target": path, "cells": cells}))
}

/// Drops a link, keeping the values its formulas held.
fn break_link(s: &mut Session, p: &Json) -> Result<Json> {
    let link = crate::cmd::u32_param(p, "link");
    let doc = s.doc_mut()?;
    let mut wb = (*doc.wb).clone();
    let cells = crate::external_links::break_link(&mut wb, link);
    if cells > 0 || wb.external_links.len() != doc.wb.external_links.len() {
        doc.calc.rebuild(&wb);
        doc.wb = std::sync::Arc::new(wb);
        doc.revision += 1;
    }
    Ok(serde_json::json!({"cells": cells}))
}
