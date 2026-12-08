//! External workbook links panel (`Data › Links`) and the New External Link / Change Source dialogs.

use std::path::Path;

use super::show::ok_cancel;
use super::{Dialog, Field, Json, Key, SheetApp, json};

/// Opens the Data › Links panel showing every external workbook link in the active workbook.
pub(super) fn open_external_links(app: &mut SheetApp) -> Dialog {
    let mut d = Dialog::custom("externalLinks", "Edit Links", json!({}));
    reload_links(app, &mut d);
    d
}

/// Opens the New External Link dialog (`links.addLink`), defaulting destination to the active cell.
pub(super) fn open_add_link(app: &mut SheetApp, params: &Json) -> Dialog {
    let active = app.session.active().map(|doc| doc.selection.active.a1()).unwrap_or_else(|| "A1".into());
    let path = params.get("path").and_then(Json::as_str).unwrap_or("").to_string();
    let sheet = params.get("sheet").and_then(Json::as_str).unwrap_or("Sheet1").to_string();
    let cell = params.get("cell").and_then(Json::as_str).unwrap_or("A1").to_string();
    let at = params.get("at").and_then(Json::as_str).filter(|s| !s.is_empty()).unwrap_or(&active).to_string();
    let mut d = Dialog::custom("addLink", "New External Link", json!({"path": path, "sheet": sheet, "cell": cell, "at": at}));
    d.command = Some("links.addLink");
    if !path.is_empty() {
        inspect_target_sheets(app, &mut d);
    }
    d
}

/// Fallback Change Source form dialog when no native file picker is configured (e.g. headless/web).
pub(super) fn open_change_source(params: &Json) -> Dialog {
    let link = params.get("link").and_then(Json::as_u64).unwrap_or(1);
    let path = params.get("path").and_then(Json::as_str).unwrap_or("").to_string();
    Dialog::form(
        "changeLinkSource",
        "Change Source",
        "links.changeSource",
        vec![Field::Text { key: "path", label: "Source workbook path:" }],
        json!({"link": link, "path": path}),
    )
}

/// Refreshes the cached `links.list` snapshot on the dialog and records the document revision.
fn reload_links(app: &mut SheetApp, d: &mut Dialog) {
    d.result = Some(app.session.run("links.list", json!({})).unwrap_or_else(|_| json!({"links": []})));
    let (uid, rev) = app.session.active().map(|doc| (doc.uid, doc.revision)).unwrap_or((0, 0));
    d.values.insert("_doc".into(), json!(uid));
    d.values.insert("_rev".into(), json!(rev));
}

/// Reads sheet names from the chosen source workbook into `_sheets`, avoiding repeated disk reads
/// while `path` is unchanged.
fn inspect_target_sheets(app: &SheetApp, d: &mut Dialog) {
    let path = d.values.get("path").and_then(Json::as_str).unwrap_or("").trim().to_string();
    let last = d.values.get("_sheets_for").and_then(Json::as_str).unwrap_or("");
    if path == last && d.values.contains_key("_sheets") {
        return;
    }
    d.values.insert("_sheets_for".into(), json!(path));
    if path.is_empty() {
        d.values.insert("_sheets".into(), json!([]));
        return;
    }
    let base = app
        .session
        .active()
        .and_then(|doc| doc.path.as_deref())
        .and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
    let sheets = gridcraft_engine::external_links::sheet_names(&path, base.as_deref()).unwrap_or_default();
    if let Some(first) = sheets.first() {
        let cur = d.values.get("sheet").and_then(Json::as_str).unwrap_or("");
        if cur.is_empty() || !sheets.iter().any(|s| s.eq_ignore_ascii_case(cur)) {
            d.values.insert("sheet".into(), json!(first));
        }
    }
    d.values.insert("_sheets".into(), json!(sheets));
}

fn file_basename(target: &str) -> &str {
    target.rsplit(['\\', '/']).next().filter(|s| !s.is_empty()).unwrap_or(target)
}

fn pick_workbook_path(app: &SheetApp) -> Option<String> {
    let pick = app.services.pick_link.as_ref().or(app.services.pick_open.as_ref())?;
    pick()
}

/// Draws the Data › Links panel: lists every external link with target file, sheet, reference,
/// source status, and current value, plus Refresh, Change Source, Break Link, and New Link actions.
pub(super) fn external_links(app: &mut SheetApp, ui: &mut egui::Ui, d: &mut Dialog, open: &mut bool) {
    let lang = crate::i18n::current(ui.ctx());
    let t = crate::theme::Tokens::get(ui.ctx());

    // Reload automatically when returning from Add Link / Change Source or after workbook edits.
    let (cur_uid, cur_rev) = app.session.active().map(|doc| (doc.uid, doc.revision)).unwrap_or((0, 0));
    let cached_uid = d.values.get("_doc").and_then(Json::as_u64).unwrap_or(u64::MAX);
    let cached_rev = d.values.get("_rev").and_then(Json::as_u64).unwrap_or(u64::MAX);
    if d.result.is_none() || cur_uid != cached_uid || cur_rev != cached_rev {
        reload_links(app, d);
    }

    let links: Vec<Json> = d
        .result
        .as_ref()
        .and_then(|r| r.get("links"))
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();

    let (down, up) = ui.input_mut(|i| (i.consume_key(egui::Modifiers::NONE, Key::ArrowDown), i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)));
    let last = links.len().saturating_sub(1);
    if down {
        d.list_index = (d.list_index + 1).min(last);
    }
    if up {
        d.list_index = d.list_index.saturating_sub(1);
    }
    d.list_index = d.list_index.min(last);

    let selected = links.get(d.list_index).cloned();
    let selected_link = selected.as_ref().and_then(|item| item.get("link")).and_then(Json::as_u64).unwrap_or(0);
    let selected_target = selected.as_ref().and_then(|item| item.get("target")).and_then(Json::as_str).unwrap_or("").to_string();

    ui.horizontal(|ui| {
        if ui.add_enabled(!links.is_empty(), egui::Button::new(lang.tr("Refresh Links"))).clicked() {
            match app.run("links.refreshExternal", json!({})) {
                Ok(res) => {
                    let cells = res.get("cells").and_then(Json::as_u64).unwrap_or(0);
                    let warning = res.get("warning").and_then(Json::as_str);
                    let status = match warning {
                        Some(w) => format!("Updated {cells} cell(s). Warning: {w}"),
                        None => format!("Updated {cells} cell(s)."),
                    };
                    d.values.insert("_status".into(), json!(status));
                    d.values.insert("_status_warn".into(), json!(warning.is_some()));
                }
                Err(e) => {
                    d.values.insert("_status".into(), json!(crate::clean_error(&e)));
                    d.values.insert("_status_warn".into(), json!(true));
                }
            }
            reload_links(app, d);
        }

        if ui.add_enabled(selected.is_some() && selected_link > 0, egui::Button::new(lang.tr("Change Source…"))).clicked() {
            if app.services.pick_link.is_some() || app.services.pick_open.is_some() {
                if let Some(new_path) = pick_workbook_path(app) {
                    match app.run("links.changeSource", json!({"link": selected_link, "path": new_path})) {
                        Ok(res) => {
                            let cells = res.get("cells").and_then(Json::as_u64).unwrap_or(0);
                            d.values.insert("_status".into(), json!(format!("Source changed ({cells} cell(s) updated).")));
                            d.values.insert("_status_warn".into(), json!(false));
                        }
                        Err(e) => {
                            d.values.insert("_status".into(), json!(crate::clean_error(&e)));
                            d.values.insert("_status_warn".into(), json!(true));
                        }
                    }
                    reload_links(app, d);
                }
            } else {
                app.open_dialog("changeLinkSource", json!({"link": selected_link, "path": selected_target}));
            }
        }

        if ui.add_enabled(selected.is_some(), egui::Button::new(lang.tr("Break Link"))).clicked() {
            let params = if selected_link > 0 { json!({"link": selected_link}) } else { json!({"link": 0}) };
            match app.run("links.breakLink", params) {
                Ok(res) => {
                    let cells = res.get("cells").and_then(Json::as_u64).unwrap_or(0);
                    d.values.insert("_status".into(), json!(format!("Broke link on {cells} cell(s).")));
                    d.values.insert("_status_warn".into(), json!(false));
                }
                Err(e) => {
                    d.values.insert("_status".into(), json!(crate::clean_error(&e)));
                    d.values.insert("_status_warn".into(), json!(true));
                }
            }
            reload_links(app, d);
        }

        if ui.button(lang.tr("New Link…")).clicked() {
            app.open_dialog("addLink", json!({}));
        }
    });

    ui.add_space(6.0);
    let active_sheet_name = app
        .session
        .active()
        .and_then(|doc| doc.wb.active())
        .map(|sh| sh.name.clone())
        .unwrap_or_default();

    egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
        egui::Grid::new("external_links_grid").striped(true).num_columns(6).spacing([10.0, 4.0]).show(ui, |ui| {
            ui.strong(lang.tr("Cell"));
            ui.strong(lang.tr("Source File"));
            ui.strong(lang.tr("Sheet"));
            ui.strong(lang.tr("Reference"));
            ui.strong(lang.tr("Status"));
            ui.strong(lang.tr("Value"));
            ui.end_row();

            if links.is_empty() {
                ui.label(egui::RichText::new(lang.tr("No external links in this workbook.")).italics().color(t.text_dim));
                ui.end_row();
            }

            for (i, item) in links.iter().enumerate() {
                let at = item.get("at").and_then(Json::as_str).unwrap_or("");
                let local_sheet = item.get("localSheet").and_then(Json::as_str).unwrap_or("");
                let loc = if !local_sheet.is_empty() && local_sheet != active_sheet_name {
                    format!("{local_sheet}!{at}")
                } else {
                    at.to_string()
                };
                if ui.selectable_label(i == d.list_index, loc).clicked() {
                    d.list_index = i;
                }

                let target = item.get("target").and_then(Json::as_str).unwrap_or("(unresolved)");
                let short = file_basename(target);
                ui.label(short).on_hover_text(target);

                let sheet = item.get("sheet").and_then(Json::as_str).unwrap_or("");
                ui.label(sheet);

                let cell = item.get("cell").and_then(Json::as_str).unwrap_or("");
                ui.label(cell);

                let found = item.get("found").and_then(Json::as_bool).unwrap_or(false);
                if found {
                    ui.label(egui::RichText::new(lang.tr("OK")).color(t.accent));
                } else {
                    ui.label(egui::RichText::new(lang.tr("Missing")).color(t.warning));
                }

                let val = item.get("value").and_then(Json::as_str).unwrap_or("");
                let shown: String = val.chars().take(28).collect();
                let resp = ui.label(if shown.len() < val.len() { format!("{shown}…") } else { shown });
                if val.len() > 28 {
                    resp.on_hover_text(val);
                }
                ui.end_row();
            }
        });
    });

    if let Some(status) = d.values.get("_status").and_then(Json::as_str).filter(|s| !s.is_empty()) {
        ui.add_space(4.0);
        let warn = d.values.get("_status_warn").and_then(Json::as_bool).unwrap_or(false);
        ui.label(egui::RichText::new(status).small().color(if warn { t.warning } else { t.text_dim }));
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button(format!(" {} ", lang.tr("Close"))).clicked() {
                *open = false;
            }
        });
    });
}

/// Draws the New External Link dialog: picks a source workbook (via native `rfd` file picker or
/// typed path), lets the user choose a sheet from the target workbook and a cell/range, and sets
/// the destination cell.
pub(super) fn add_link_dialog(app: &mut SheetApp, ui: &mut egui::Ui, d: &mut Dialog, confirm: &mut bool, open: &mut bool) {
    let lang = crate::i18n::current(ui.ctx());
    let t = crate::theme::Tokens::get(ui.ctx());

    // Source workbook path + native Browse… button.
    let path_label = ui.label(lang.tr("Source workbook:"));
    let mut path = d.values.get("path").and_then(Json::as_str).unwrap_or("").to_string();
    let mut path_changed = false;
    ui.horizontal(|ui| {
        let r = ui
            .add(egui::TextEdit::singleline(&mut path).desired_width(290.0).hint_text("path/to/Book.xlsx"))
            .labelled_by(path_label.id);
        if r.changed() {
            d.values.insert("path".into(), json!(path));
            path_changed = true;
        }
        if (app.services.pick_link.is_some() || app.services.pick_open.is_some())
            && ui.button(lang.tr("Browse…")).clicked()
            && let Some(picked) = pick_workbook_path(app)
        {
            d.values.insert("path".into(), json!(picked));
            path_changed = true;
        }
    });

    if path_changed || !d.values.contains_key("_sheets") {
        inspect_target_sheets(app, d);
    }

    let sheets: Vec<String> = d
        .values
        .get("_sheets")
        .and_then(Json::as_array)
        .map(|a| a.iter().filter_map(Json::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let cur_path = d.values.get("path").and_then(Json::as_str).unwrap_or("").trim();
    if !cur_path.is_empty() {
        if !sheets.is_empty() {
            ui.label(egui::RichText::new(format!("Found {} sheet(s).", sheets.len())).small().color(t.accent));
        } else {
            ui.label(
                egui::RichText::new(lang.tr("File not found — link will wait until the source file is available."))
                    .small()
                    .color(t.warning),
            );
        }
    }

    ui.add_space(4.0);
    // Source sheet selector (dropdown from target workbook when readable, else editable text).
    let sheet_label = ui.label(lang.tr("Source sheet:"));
    let mut sheet = d.values.get("sheet").and_then(Json::as_str).unwrap_or("Sheet1").to_string();
    if !sheets.is_empty() {
        craft_ui::ComboBox::from_id_salt("add_link_sheet")
            .selected_text(&sheet)
            .width(240.0)
            .show_ui(ui, |ui| {
                for name in &sheets {
                    if ui.selectable_label(sheet == *name, name).clicked() {
                        d.values.insert("sheet".into(), json!(name));
                    }
                }
            })
            .response
            .labelled_by(sheet_label.id);
    } else if ui.add(egui::TextEdit::singleline(&mut sheet).desired_width(240.0)).labelled_by(sheet_label.id).changed() {
        d.values.insert("sheet".into(), json!(sheet));
    }

    ui.add_space(4.0);
    // Source cell or range.
    let cell_label = ui.label(lang.tr("Source cell or range:"));
    let mut cell = d.values.get("cell").and_then(Json::as_str).unwrap_or("A1").to_string();
    if ui
        .add(egui::TextEdit::singleline(&mut cell).desired_width(180.0).hint_text("A1 or A1:B5"))
        .labelled_by(cell_label.id)
        .changed()
    {
        d.values.insert("cell".into(), json!(cell));
    }

    ui.add_space(4.0);
    // Destination cell in current sheet.
    let at_label = ui.label(lang.tr("Destination cell:"));
    let mut at = d.values.get("at").and_then(Json::as_str).unwrap_or("A1").to_string();
    if ui
        .add(egui::TextEdit::singleline(&mut at).desired_width(180.0).hint_text("B2"))
        .labelled_by(at_label.id)
        .changed()
    {
        d.values.insert("at".into(), json!(at));
    }

    ok_cancel(ui, confirm, open);
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gridcraft_engine::Session;
    use gridcraft_engine::core::{CellRef, Value};
    use gridcraft_engine::model::{Cell, Sheet, Workbook};

    use super::*;

    fn write_source(path: &Path, sheet_name: &str, cell: &str, num: f64) {
        let mut wb = Workbook::new();
        wb.sheets.clear();
        let mut sh = Sheet::new(sheet_name);
        sh.set_cell(CellRef::parse(cell).unwrap(), Cell::value(Value::Number(num)));
        wb.sheets.push(std::sync::Arc::new(sh));
        let bytes = gridcraft_xlsx::write_xlsx(&wb).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn links_dialogs_inspect_sheets_create_refresh_and_break_links() {
        let dir = std::env::temp_dir().join(format!("gridcraft-ui-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("Data.xlsx");
        write_source(&src, "Sales", "B2", 50.0);

        let mut session = Session::new();
        session.new_workbook();
        let mut app = SheetApp::new(session, Default::default());

        // Open addLink dialog with a pre-filled source path; it discovers the "Sales" sheet.
        app.open_dialog("addLink", json!({"path": src.to_string_lossy(), "cell": "B2", "at": "C3"}));
        let d = app.dialog.as_ref().unwrap();
        assert_eq!(d.name, "addLink");
        assert_eq!(d.values["sheet"], json!("Sales"));
        assert_eq!(d.values["_sheets"], json!(["Sales"]));

        // Confirm through build_params + command dispatch (same path as OK in dialogs::show).
        let params = crate::dialogs::build_params(d);
        assert!(params.get("_sheets").is_none());
        let cmd = d.command.unwrap();
        app.run(cmd, params).unwrap();

        // Open externalLinks panel and verify the structured list is populated.
        app.open_dialog("externalLinks", json!({}));
        let panel = app.dialog.as_ref().unwrap();
        assert_eq!(panel.name, "externalLinks");
        let rows = panel.result.as_ref().unwrap()["links"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sheet"], json!("Sales"));
        assert_eq!(rows[0]["cell"], json!("B2"));
        assert_eq!(rows[0]["value"], json!("50"));
        assert_eq!(rows[0]["found"], json!(true));

        // Update source, refresh via command, then break link.
        write_source(&src, "Sales", "B2", 80.0);
        app.run("links.refreshExternal", json!({})).unwrap();
        let val = app.session.active().unwrap().wb.sheet(0).unwrap().value(CellRef::parse("C3").unwrap());
        assert_eq!(val, Value::Number(80.0));

        app.run("links.breakLink", json!({"link": 1})).unwrap();
        let cell = app.session.active().unwrap().wb.sheet(0).unwrap().cell(CellRef::parse("C3").unwrap()).unwrap();
        assert_eq!(cell.value, Value::Number(80.0));
        assert!(cell.formula.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
