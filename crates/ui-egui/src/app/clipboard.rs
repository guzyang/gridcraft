use super::{Json, SheetApp, json};

impl SheetApp {
    /// Copy or cut the selected cells to the system clipboard. Engine-only commands keep
    /// their existing internal clipboard behavior and do not write to the host clipboard.
    pub fn copy_to_clipboard(&mut self, ctx: &egui::Context, command: &str) {
        // Only ask the engine for HTML when the host can publish it.
        let result = match self.run_command(command, json!({"html": self.services.copy_html.is_some()})) {
            Ok(result) => result,
            Err(e) => return self.alert(e),
        };
        let Some(text) = result.get("text").and_then(Json::as_str) else { return };
        // The system clipboard gets this copy, so its text decides what Paste pastes.
        self.clipboard_text_at_copy = None;
        self.cut_text = (command == "edit.cut").then(|| text.replace("\r\n", "\n"));
        if let Some(html) = result.get("html").and_then(Json::as_str)
            && let Some(copy_html) = &mut self.services.copy_html
        {
            match copy_html(html, text) {
                Ok(()) => return,
                Err(error) => log::warn!("HTML clipboard unavailable; copying plain text: {error}"),
            }
        }
        ctx.copy_text(text.to_string());
    }

    /// Paste text that came from the system clipboard (Cmd/Ctrl+V, or the ribbon and menu Paste),
    /// with the clipboard's HTML flavour when the host can read it.
    ///
    /// Excel pastes a cut once: after GridCraft's cut has been pasted, the system clipboard text
    /// that came with it is not pasted again over the moved block; GridCraft's own (empty)
    /// clipboard is pasted instead, which reports "Nothing to paste.". Other text means the
    /// clipboard has moved on, so the cut's text is forgotten and pastes normally later.
    pub fn paste_external(&mut self, text: String) {
        if Self::same_clipboard_text(Some(&text), self.cut_text.as_deref()) {
            if self.session.clipboard.is_none() {
                return self.run_or_alert("edit.paste", json!({}));
            }
        } else {
            self.cut_text = None;
        }
        let html = self.services.paste_html.as_mut().and_then(|read| read());
        let params = match html {
            Some(html) => json!({"text": text, "html": html}),
            None => json!({"text": text}),
        };
        self.run_or_alert("edit.paste", params);
    }

    /// Ribbon and menu Paste: paste the text on the system clipboard, as Cmd/Ctrl+V does. With no
    /// text there but a picture, the picture is pasted. With neither, no host clipboard (web), or
    /// the text that was there when GridCraft last copied without publishing, GridCraft's own
    /// clipboard is pasted.
    pub fn paste_from_clipboard(&mut self) {
        match self.system_clipboard_text() {
            Some(text) if self.session.clipboard.is_none() || self.clipboard_text_at_copy.as_ref() != Some(&text) => self.paste_external(text),
            Some(_) => self.run_or_alert("edit.paste", json!({})),
            None => match self.services.paste_image.as_mut().and_then(|read| read()) {
                Some(image) => self.paste_picture(image),
                None => self.run_or_alert("edit.paste", json!({})),
            },
        }
    }

    /// Paste a picture from the system clipboard (a screenshot, an image copied in a browser) into
    /// the active cell as an in-cell picture through the engine's `insert.picture` command.
    pub fn paste_picture(&mut self, image: image::RgbaImage) {
        match encode_png(&image) {
            Ok(png) => self.run_or_alert(
                "insert.picture",
                json!({"base64": gridcraft_engine::io::base64_encode(&png), "mime": "image/png", "placement": "cell"}),
            ),
            Err(e) => self.alert(e),
        }
    }

    /// Cmd/Ctrl+V with a picture and no text on the clipboard (egui's `Event::PasteImage`).
    pub fn paste_color_image(&mut self, image: &egui::ColorImage) {
        let [w, h] = image.size;
        // A side too large for u32 is too large to paste; check before copying the pixels.
        let (w, h) = (u32::try_from(w).unwrap_or(u32::MAX), u32::try_from(h).unwrap_or(u32::MAX));
        if let Err(e) = check_picture_size(w, h) {
            return self.alert(e);
        }
        let rgba = image.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
        match image::RgbaImage::from_raw(w, h, rgba) {
            Some(image) => self.paste_picture(image),
            None => self.alert("The picture on the clipboard can't be read.".into()),
        }
    }

    /// The system clipboard's plain text, with the line endings of egui's `Event::Paste` text.
    /// `None` when it holds no text or the host can't read it.
    pub(super) fn system_clipboard_text(&mut self) -> Option<String> {
        self.services.paste_text.as_mut().and_then(|read| read()).filter(|t| !t.is_empty()).map(|t| t.replace("\r\n", "\n"))
    }

    /// Whether two clipboard texts are the same copy: trailing line breaks don't count, as in the
    /// engine's `edit.paste`, and CRLF matches LF (egui's `Event::Paste` text may keep the host's).
    fn same_clipboard_text(a: Option<&str>, b: Option<&str>) -> bool {
        fn chars(t: &str) -> impl Iterator<Item = char> + '_ {
            t.trim_end_matches(['\r', '\n']).chars().filter(|c| *c != '\r')
        }
        match (a, b) {
            (Some(a), Some(b)) => chars(a).eq(chars(b)),
            _ => false,
        }
    }
}

/// Largest clipboard picture pasted, per side and in total (an 8K screenshot fits).
const MAX_PICTURE_SIDE: u32 = 16_384;
const MAX_PICTURE_PIXELS: u64 = 64 * 1024 * 1024;

/// Refuse empty clipboard pictures and sizes that would exhaust memory.
fn check_picture_size(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("The picture on the clipboard is empty.".into());
    }
    if w > MAX_PICTURE_SIDE || h > MAX_PICTURE_SIDE || u64::from(w) * u64::from(h) > MAX_PICTURE_PIXELS {
        return Err("The picture on the clipboard is too large to paste.".into());
    }
    Ok(())
}

/// PNG bytes of a clipboard picture, refusing sizes that would exhaust memory.
fn encode_png(image: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let (w, h) = image.dimensions();
    check_picture_size(w, h)?;
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("The picture on the clipboard can't be pasted: {e}"))?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use gridcraft_engine::Session;
    use gridcraft_engine::core::{CellRef, Value};

    use super::*;
    use crate::Services;

    fn app_with(services: Services) -> SheetApp {
        let mut session = Session::new();
        session.new_workbook();
        SheetApp::new(session, services)
    }

    #[test]
    fn clipboard_image_pastes_into_active_cell_while_text_and_formulas_stay_unchanged() {
        // 1. Pasting an image via system clipboard service creates an in-cell picture via `insert.picture`.
        let services = Services {
            paste_image: Some(Box::new(|| Some(image::RgbaImage::from_pixel(6, 4, image::Rgba([10, 180, 90, 255]))))),
            ..Default::default()
        };
        let mut app = app_with(services);
        app.run("selection.set", json!({"cell": "C4"})).unwrap();
        app.paste_from_clipboard();
        assert!(app.message.is_none(), "{:?}", app.message);

        let c4 = CellRef::parse("C4").unwrap();
        {
            let sh = app.session.active().unwrap().wb.active().unwrap();
            assert!(sh.images.is_empty(), "clipboard image should land inside the cell, not float");
            let pic = sh.cell_pictures.get(&c4).expect("C4 holds the pasted cell picture");
            assert_eq!(pic.mime, "image/png");
            let decoded = image::load_from_memory(&pic.data).unwrap().to_rgba8();
            assert_eq!(decoded.dimensions(), (6, 4));
            assert_eq!(decoded.get_pixel(0, 0).0, [10, 180, 90, 255]);
        }

        // One undo step removes the pasted cell picture.
        app.run("edit.undo", json!({})).unwrap();
        assert!(!app.session.active().unwrap().wb.active().unwrap().cell_pictures.contains_key(&c4));

        // 2. Cmd/Ctrl+V ColorImage path also inserts an in-cell picture at the active cell.
        app.run("selection.set", json!({"cell": "B2"})).unwrap();
        let color_img = egui::ColorImage::new([4, 2], vec![egui::Color32::from_rgb(200, 40, 40); 8]);
        app.paste_color_image(&color_img);
        let b2 = CellRef::parse("B2").unwrap();
        assert!(app.session.active().unwrap().wb.active().unwrap().cell_pictures.contains_key(&b2));
        assert!(app.session.active().unwrap().wb.active().unwrap().images.is_empty());

        // 3. Plain text and formula clipboard paste behavior stays completely unchanged.
        let text_services = Services {
            paste_text: Some(Box::new(|| Some("hello world".to_string()))),
            paste_image: Some(Box::new(|| Some(image::RgbaImage::new(2, 2)))),
            ..Default::default()
        };
        let mut text_app = app_with(text_services);
        text_app.run("selection.set", json!({"cell": "D2"})).unwrap();
        text_app.paste_from_clipboard();
        let d2 = CellRef::parse("D2").unwrap();
        let sh = text_app.session.active().unwrap().wb.active().unwrap();
        assert_eq!(sh.value(d2), Value::from("hello world"));
        assert!(sh.cell_pictures.is_empty());

        text_app.run("selection.set", json!({"cell": "D3"})).unwrap();
        text_app.paste_external("=6*7".to_string());
        let d3 = CellRef::parse("D3").unwrap();
        let sh = text_app.session.active().unwrap().wb.active().unwrap();
        assert_eq!(sh.value(d3), Value::Number(42.0));
        assert_eq!(sh.cell(d3).and_then(|c| c.formula.as_ref()).map(|f| f.text.as_str()), Some("6*7"));
        assert!(sh.cell_pictures.is_empty());
    }
}
