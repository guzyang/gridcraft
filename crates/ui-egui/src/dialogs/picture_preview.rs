//! Zoomable cell picture preview dialog: wheel zoom, drag pan, crisp pixel magnification,
//! proportional cell resize and Alt text editing. View zoom/pan live strictly in dialog state
//! and never enter the undo stack.

use std::sync::Arc;

use egui::{Color32, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2};
use gridcraft_engine::core::CellRef;
use gridcraft_engine::model::CellPicture;
use serde_json::json;

use super::Dialog;
use crate::SheetApp;
use crate::theme::Tokens;

/// Smallest and largest preview magnification relative to the fitted view (`1.0`).
pub(crate) const MIN_ZOOM: f32 = 0.25;
pub(crate) const MAX_ZOOM: f32 = 32.0;
const ZOOM_STEP: f32 = 1.25;
const MAX_COL_WIDTH: f32 = 1800.0;
const MAX_ROW_HEIGHT: f32 = 546.0;
const MIN_CELL_SIDE: f32 = 16.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct State {
    pub cell: CellRef,
    pub zoom: f32,
    pub pan: Vec2,
    pub alt: String,
    pub alt_dirty: bool,
    pub resize_width: f32,
    pub resize_height: f32,
    pub size_dirty: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            cell: CellRef::new(0, 0),
            zoom: 1.0,
            pan: Vec2::ZERO,
            alt: String::new(),
            alt_dirty: false,
            resize_width: 64.0,
            resize_height: 20.0,
            size_dirty: false,
        }
    }
}

impl State {
    /// Initializes preview state for a cell picture using the cell's current geometry and Alt text.
    pub(crate) fn for_cell(cell: CellRef, picture: &CellPicture, col_width: f32, row_height: f32) -> Self {
        Self {
            cell,
            zoom: 1.0,
            pan: Vec2::ZERO,
            alt: picture.alt.clone(),
            alt_dirty: false,
            resize_width: col_width.clamp(MIN_CELL_SIDE, MAX_COL_WIDTH),
            resize_height: row_height.clamp(MIN_CELL_SIDE, MAX_ROW_HEIGHT),
            size_dirty: false,
        }
    }

    /// Scales the preview by `factor` around `anchor_offset` (pointer offset from canvas center),
    /// clamping to [`MIN_ZOOM`]..=[`MAX_ZOOM`]. Pure view state: never touches the undo stack.
    pub(crate) fn zoom_by(&mut self, factor: f32, anchor_offset: Vec2) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let old = self.zoom;
        let next = (old * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if (next - old).abs() < f32::EPSILON {
            return;
        }
        let ratio = next / old;
        self.pan = anchor_offset + (self.pan - anchor_offset) * ratio;
        self.zoom = next;
    }

    /// Pans the preview by `delta`, clamped so the image stays reachable inside `viewport`.
    pub(crate) fn pan_by(&mut self, delta: Vec2, viewport: Vec2, content: Vec2) {
        self.pan += delta;
        self.clamp_pan(viewport, content);
    }

    /// Keeps part of the preview image inside the canvas even after large zooms or drags.
    pub(crate) fn clamp_pan(&mut self, viewport: Vec2, content: Vec2) {
        let max_x = ((content.x + viewport.x) * 0.5 - 24.0).max(0.0);
        let max_y = ((content.y + viewport.y) * 0.5 - 24.0).max(0.0);
        self.pan.x = self.pan.x.clamp(-max_x, max_x);
        self.pan.y = self.pan.y.clamp(-max_y, max_y);
    }

    /// Resets magnification and offset to fit the viewport.
    pub(crate) fn reset_view(&mut self) {
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
    }

    /// Zooms so each source pixel maps 1:1 to a screen point inside `viewport`.
    pub(crate) fn set_actual_pixels(&mut self, viewport: Vec2, native: [usize; 2]) {
        let fit = fit_size(viewport, native);
        if fit.x > 0.0 {
            self.zoom = (native[0] as f32 / fit.x).clamp(MIN_ZOOM, MAX_ZOOM);
            self.pan = Vec2::ZERO;
        }
    }

    /// Updates target cell width and computes the matching height to keep the image's aspect ratio.
    pub(crate) fn set_proportional_width(&mut self, width: f32, native: [usize; 2]) {
        if native[0] == 0 || native[1] == 0 || !width.is_finite() {
            return;
        }
        let ratio = native[1] as f32 / native[0] as f32;
        let mut w = width.clamp(MIN_CELL_SIDE, MAX_COL_WIDTH);
        let mut h = w * ratio;
        if h > MAX_ROW_HEIGHT {
            h = MAX_ROW_HEIGHT;
            w = (h / ratio).clamp(MIN_CELL_SIDE, MAX_COL_WIDTH);
        } else if h < MIN_CELL_SIDE {
            h = MIN_CELL_SIDE;
            w = (h / ratio).clamp(MIN_CELL_SIDE, MAX_COL_WIDTH);
        }
        self.resize_width = w.round();
        self.resize_height = h.round();
        self.size_dirty = true;
    }

    /// Updates target cell height and computes the matching width to keep the image's aspect ratio.
    pub(crate) fn set_proportional_height(&mut self, height: f32, native: [usize; 2]) {
        if native[0] == 0 || native[1] == 0 || !height.is_finite() {
            return;
        }
        let ratio = native[0] as f32 / native[1] as f32;
        let mut h = height.clamp(MIN_CELL_SIDE, MAX_ROW_HEIGHT);
        let mut w = h * ratio;
        if w > MAX_COL_WIDTH {
            w = MAX_COL_WIDTH;
            h = (w / ratio).clamp(MIN_CELL_SIDE, MAX_ROW_HEIGHT);
        } else if w < MIN_CELL_SIDE {
            w = MIN_CELL_SIDE;
            h = (w / ratio).clamp(MIN_CELL_SIDE, MAX_ROW_HEIGHT);
        }
        self.resize_width = w.round();
        self.resize_height = h.round();
        self.size_dirty = true;
    }
}

/// Size of the picture when fitted cleanly inside `viewport` at `zoom == 1.0`.
pub(crate) fn fit_size(viewport: Vec2, native: [usize; 2]) -> Vec2 {
    if viewport.x <= 0.0 || viewport.y <= 0.0 || native[0] == 0 || native[1] == 0 {
        return Vec2::ZERO;
    }
    let src = vec2(native[0] as f32, native[1] as f32);
    let scale = (viewport.x / src.x).min(viewport.y / src.y);
    src * scale
}

/// Draws the zoomable picture preview dialog body.
pub(super) fn show(app: &mut SheetApp, ui: &mut egui::Ui, d: &mut Dialog, open: &mut bool) {
    let cell = d.picture_preview.cell;
    let picture: Option<Arc<CellPicture>> =
        app.session.active().and_then(|doc| doc.wb.active()).and_then(|sh| sh.cell_pictures.get(&cell).cloned());
    let Some(picture) = picture else {
        ui.label("This cell no longer contains a picture.");
        ui.add_space(8.0);
        if ui.button("Close").clicked() {
            *open = false;
        }
        return;
    };

    let texture = crate::cell_pictures::preview_texture(ui.ctx(), &picture);
    let native = texture.as_ref().map(|t| t.size()).or_else(|| crate::cell_pictures::image_dimensions(&picture)).unwrap_or([1, 1]);
    let canvas_size = vec2(ui.available_width().max(320.0), 340.0);

    toolbar(ui, &mut d.picture_preview, cell, native, canvas_size);
    ui.add_space(4.0);
    canvas(ui, &mut d.picture_preview, texture.as_ref(), native, canvas_size);
    ui.add_space(8.0);
    properties_and_footer(app, ui, &mut d.picture_preview, &picture, native, open);
}

fn toolbar(ui: &mut egui::Ui, state: &mut State, cell: CellRef, native: [usize; 2], viewport: Vec2) {
    ui.horizontal(|ui| {
        if ui.button("−").on_hover_text("Zoom out").clicked() {
            state.zoom_by(1.0 / ZOOM_STEP, Vec2::ZERO);
            state.clamp_pan(viewport, fit_size(viewport, native) * state.zoom);
        }
        ui.label(format!("{:.0}%", state.zoom * 100.0));
        if ui.button("+").on_hover_text("Zoom in").clicked() {
            state.zoom_by(ZOOM_STEP, Vec2::ZERO);
            state.clamp_pan(viewport, fit_size(viewport, native) * state.zoom);
        }
        if ui.button("Fit").on_hover_text("Fit to preview window").clicked() {
            state.reset_view();
        }
        if ui.button("1:1").on_hover_text("Actual pixel size").clicked() {
            state.set_actual_pixels(viewport, native);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(format!("{} · {} × {} px", cell.a1(), native[0], native[1])).small());
        });
    });
}

fn canvas(ui: &mut egui::Ui, state: &mut State, texture: Option<&egui::TextureHandle>, native: [usize; 2], size: Vec2) {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let tokens = Tokens::get(ui.ctx());
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 4.0, tokens.desk);
    painter.rect_stroke(rect, 4.0, Stroke::new(1.0, tokens.ribbon_border), StrokeKind::Inside);

    let fit = fit_size(rect.size() - vec2(16.0, 16.0), native);
    if resp.hovered() {
        let (scroll_y, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
        let anchor = resp.hover_pos().map(|p| p - rect.center()).unwrap_or(Vec2::ZERO);
        if (pinch - 1.0).abs() > 0.001 {
            state.zoom_by(pinch, anchor);
            state.clamp_pan(rect.size(), fit * state.zoom);
        } else if scroll_y.abs() > 0.01 {
            let factor = (1.0_f32 + scroll_y * 0.0025).clamp(0.5, 2.0);
            state.zoom_by(factor, anchor);
            state.clamp_pan(rect.size(), fit * state.zoom);
        }
    }
    if resp.dragged_by(egui::PointerButton::Primary) {
        state.pan_by(resp.drag_delta(), rect.size(), fit * state.zoom);
    }
    if resp.double_clicked() {
        state.reset_view();
    }

    let content = fit * state.zoom;
    let img_rect = Rect::from_center_size(rect.center() + state.pan, content);
    if let Some(tex) = texture {
        painter.image(tex.id(), img_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    } else {
        crate::icons::paint_on_sheet(&painter, rect.shrink(24.0), crate::icons::Icon::Picture, tokens.sheet_control_border);
    }
}

fn properties_and_footer(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    state: &mut State,
    picture: &Arc<CellPicture>,
    native: [usize; 2],
    open: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.label("Cell size (proportional):");
        let mut w = state.resize_width;
        if ui.add(egui::DragValue::new(&mut w).range(MIN_CELL_SIDE..=MAX_COL_WIDTH).speed(1.0).suffix(" px")).changed() {
            state.set_proportional_width(w, native);
        }
        ui.label("×");
        let mut h = state.resize_height;
        if ui.add(egui::DragValue::new(&mut h).range(MIN_CELL_SIDE..=MAX_ROW_HEIGHT).speed(1.0).suffix(" px")).changed() {
            state.set_proportional_height(h, native);
        }
    });
    ui.horizontal(|ui| {
        ui.label("Alt text:");
        let resp = ui.add(egui::TextEdit::singleline(&mut state.alt).desired_width(ui.available_width() - 140.0));
        if resp.changed() {
            state.alt_dirty = true;
        }
        let dirty = state.alt_dirty || state.size_dirty;
        if ui.add_enabled(dirty, egui::Button::new("Apply")).clicked() {
            apply_picture_changes(app, state, picture);
        }
        if ui.button("Close").clicked() {
            *open = false;
        }
    });
    ui.label(egui::RichText::new("Scroll to zoom, drag to pan, double-click to reset view.").small());
}

/// Applies Alt text and/or proportional cell size changes through `insert.picture` as one undo step.
pub(crate) fn apply_picture_changes(app: &mut SheetApp, state: &mut State, picture: &Arc<CellPicture>) {
    let mut params = json!({
        "at": state.cell.a1(),
        "placement": "cell",
        "base64": gridcraft_engine::io::base64_encode(&picture.data),
        "alt": state.alt,
    });
    if state.size_dirty
        && let Some(map) = params.as_object_mut()
    {
        map.insert("width".into(), json!(state.resize_width));
        map.insert("height".into(), json!(state.resize_height));
    }
    match app.run("insert.picture", params) {
        Ok(_) => {
            state.alt_dirty = false;
            state.size_dirty = false;
        }
        Err(e) => app.message = Some(("Picture Preview".into(), crate::clean_error(&e))),
    }
}

#[cfg(test)]
mod tests {
    use gridcraft_engine::Session;

    use super::*;

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, y| {
            if (x + y) % 2 == 0 {
                image::Rgba([20, 120, 220, 255])
            } else {
                image::Rgba([240, 200, 40, 255])
            }
        });
        let mut bytes = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
        bytes
    }

    fn app_with_cell_picture(at: &str, w: u32, h: u32, alt: &str) -> SheetApp {
        let mut session = Session::new();
        session.new_workbook();
        let mut app = SheetApp::new(session, Default::default());
        let b64 = gridcraft_engine::io::base64_encode(&png_bytes(w, h));
        app.run("insert.picture", json!({"at": at, "placement": "cell", "base64": b64, "alt": alt})).unwrap();
        app
    }

    #[test]
    fn picture_preview_zoom_pan_and_close_never_enter_undo_stack() {
        let mut app = app_with_cell_picture("B2", 120, 60, "Checker detail");
        let b2 = CellRef::parse("B2").unwrap();
        let undo_before = app.session.active().unwrap().undo.len();
        let redo_before = app.session.active().unwrap().redo.len();
        let rev_before = app.session.active().unwrap().revision;

        assert!(app.open_picture_preview(b2));
        let dlg = app.dialog.as_mut().expect("picturePreview dialog opened");
        assert_eq!(dlg.name, "picturePreview");
        assert_eq!(dlg.picture_preview.zoom, 1.0);
        assert_eq!(dlg.picture_preview.pan, Vec2::ZERO);

        // Zoom in, pan around, switch to 1:1, reset view, and render a frame with egui.
        let viewport = vec2(600.0, 340.0);
        dlg.picture_preview.zoom_by(4.0, vec2(20.0, -10.0));
        assert!((dlg.picture_preview.zoom - 4.0).abs() < 0.001);
        assert_ne!(dlg.picture_preview.pan, Vec2::ZERO);

        let content = fit_size(viewport, [120, 60]) * dlg.picture_preview.zoom;
        let pan_before = dlg.picture_preview.pan;
        dlg.picture_preview.pan_by(vec2(50.0, -30.0), viewport, content);
        assert_ne!(dlg.picture_preview.pan, pan_before);

        dlg.picture_preview.set_actual_pixels(viewport, [120, 60]);
        assert!(dlg.picture_preview.zoom >= MIN_ZOOM && dlg.picture_preview.zoom <= MAX_ZOOM);

        dlg.picture_preview.reset_view();
        assert_eq!(dlg.picture_preview.zoom, 1.0);
        assert_eq!(dlg.picture_preview.pan, Vec2::ZERO);

        // Rendering the preview dialog and closing it never touches workbook revision or undo/redo.
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(Default::default(), |ui| {
            crate::dialogs::show(&mut app, ui.ctx());
        });
        out.textures_delta.clear();
        app.dialog = None;

        let doc = app.session.active().unwrap();
        assert_eq!(doc.undo.len(), undo_before, "preview zoom/pan must not push onto undo stack");
        assert_eq!(doc.redo.len(), redo_before);
        assert_eq!(doc.revision, rev_before);
    }

    #[test]
    fn picture_preview_proportional_resize_and_alt_update_roundtrip_with_undo() {
        let mut app = app_with_cell_picture("B2", 120, 60, "Original alt");
        let b2 = CellRef::parse("B2").unwrap();
        let undo_before = app.session.active().unwrap().undo.len();

        assert!(app.open_picture_preview(b2));
        let picture = app.session.active().unwrap().wb.active().unwrap().cell_pictures.get(&b2).unwrap().clone();
        let mut state = app.dialog.take().unwrap().picture_preview;

        // 120x60 has 2:1 aspect ratio -> setting width to 240 sets height to 120.
        state.set_proportional_width(240.0, [120, 60]);
        assert_eq!(state.resize_width, 240.0);
        assert_eq!(state.resize_height, 120.0);

        // Setting height to 90 sets width to 180.
        state.set_proportional_height(90.0, [120, 60]);
        assert_eq!(state.resize_width, 180.0);
        assert_eq!(state.resize_height, 90.0);

        state.alt = "Edited alt text".into();
        state.alt_dirty = true;
        apply_picture_changes(&mut app, &mut state, &picture);

        let sh = app.session.active().unwrap().wb.active().unwrap();
        assert_eq!(sh.cell_pictures.get(&b2).unwrap().alt, "Edited alt text");
        assert!((sh.col_width(b2.col) - 180.0).abs() < 0.5);
        assert!((sh.row_height(b2.row) - 90.0).abs() < 0.5);
        assert_eq!(app.session.active().unwrap().undo.len(), undo_before + 1);

        // Undo reverts both the Alt text and the proportional cell resize in one step.
        app.run("edit.undo", json!({})).unwrap();
        let sh = app.session.active().unwrap().wb.active().unwrap();
        assert_eq!(sh.cell_pictures.get(&b2).unwrap().alt, "Original alt");
    }

    #[test]
    fn insert_picture_dialog_defaults_to_cell_and_toggles_to_over_cells() {
        let mut session = Session::new();
        session.new_workbook();
        let mut app = SheetApp::new(session, Default::default());

        app.open_dialog("insertPicture", json!({}));
        let dlg = app.dialog.as_mut().expect("insertPicture dialog opened");
        assert_eq!(dlg.values.get("placement").and_then(serde_json::Value::as_str), Some("cell"));
        assert_eq!(dlg.title, "Place Picture in Cell");

        dlg.set_value("placement", json!("overCells"));
        assert_eq!(dlg.values.get("placement").and_then(serde_json::Value::as_str), Some("overCells"));
        assert_eq!(dlg.title, "Place Picture over Cells");

        dlg.set_value("placement", json!("cell"));
        assert_eq!(dlg.values.get("placement").and_then(serde_json::Value::as_str), Some("cell"));
        assert_eq!(dlg.title, "Place Picture in Cell");
    }

    #[test]
    fn open_picture_preview_resolves_merged_cells_and_ignores_plain_cells() {
        let mut app = app_with_cell_picture("B2", 40, 20, "Merged pic");
        app.run("home.mergeCells", json!({"range": "B2:C3"})).unwrap();

        // Opening preview on a non-anchor cell of the merged picture resolves to B2.
        assert!(app.open_picture_preview(CellRef::parse("C3").unwrap()));
        assert_eq!(app.dialog.as_ref().unwrap().picture_preview.cell, CellRef::parse("B2").unwrap());
        app.dialog = None;

        // Opening preview on an empty cell returns false and opens nothing.
        assert!(!app.open_picture_preview(CellRef::parse("E5").unwrap()));
        assert!(app.dialog.is_none());
    }
}
