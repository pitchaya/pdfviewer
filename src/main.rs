use eframe::egui;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

const ZOOM_STEP: f32 = 0.15;
const PAN_STEP: f32 = 50.0;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 10.0;
const BASE_DPI: f32 = 150.0;
const DIR_SCAN_INTERVAL_MS: u128 = 2000;
const FILE_CHECK_INTERVAL_MS: u128 = 1000;

fn main() -> eframe::Result<()> {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().expect("cannot determine current directory"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PDF Viewer")
            .with_inner_size([1200.0, 800.0]),
        ..Default::default()
    };

    eframe::run_native(
        "PDF Viewer",
        options,
        Box::new(move |cc| Ok(Box::new(PdfViewerApp::new(dir, cc)))),
    )
}

struct PdfViewerApp {
    directory: PathBuf,
    pdf_files: Vec<PathBuf>,
    current_file_idx: Option<usize>,
    current_page: usize,
    page_count: usize,
    zoom: f32,
    pan: egui::Vec2,
    texture: Option<egui::TextureHandle>,
    needs_render: bool,
    favorites: HashSet<PathBuf>,
    favorites_path: PathBuf,
    show_favorites_only: bool,
    last_dir_scan: Instant,
    last_file_check: Instant,
    current_file_mtime: Option<SystemTime>,
    status_message: String,
    show_help: bool,
}

impl PdfViewerApp {
    fn new(directory: PathBuf, _cc: &eframe::CreationContext) -> Self {
        let favorites_path = directory.join(".pdfviewer_favorites.json");
        let favorites = load_favorites(&favorites_path);
        let mut app = Self {
            directory,
            pdf_files: Vec::new(),
            current_file_idx: None,
            current_page: 0,
            page_count: 0,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            texture: None,
            needs_render: false,
            favorites,
            favorites_path,
            show_favorites_only: false,
            last_dir_scan: Instant::now(),
            last_file_check: Instant::now(),
            current_file_mtime: None,
            status_message: "No PDF loaded".into(),
            show_help: false,
        };
        app.scan_directory();
        if !app.pdf_files.is_empty() {
            app.current_file_idx = Some(0);
            app.load_current_file();
        }
        app
    }

    fn scan_directory(&mut self) {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(|ext| ext.to_ascii_lowercase() == "pdf")
            })
            .map(|e| e.path())
            .collect();
        files.sort();

        let current_path = self
            .current_file_idx
            .and_then(|i| self.pdf_files.get(i).cloned());
        self.pdf_files = files;
        if let Some(path) = current_path {
            self.current_file_idx = self.pdf_files.iter().position(|p| p == &path);
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        self.pdf_files
            .iter()
            .enumerate()
            .filter(|(_, p)| !self.show_favorites_only || self.favorites.contains(*p))
            .map(|(i, _)| i)
            .collect()
    }

    fn load_current_file(&mut self) {
        let Some(idx) = self.current_file_idx else {
            return;
        };
        let Some(path) = self.pdf_files.get(idx).cloned() else {
            return;
        };

        self.current_file_mtime = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());

        match load_page_count(&path) {
            Ok(count) => {
                self.page_count = count;
                if self.current_page >= count {
                    self.current_page = count.saturating_sub(1);
                }
                self.needs_render = true;
                self.update_status();
            }
            Err(e) => {
                self.status_message = format!(
                    "Error loading {}: {}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    e
                );
                self.page_count = 0;
                self.texture = None;
            }
        }
    }

    fn update_status(&mut self) {
        if let Some(idx) = self.current_file_idx {
            if let Some(path) = self.pdf_files.get(idx) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let fav = if self.favorites.contains(path) {
                    " ★"
                } else {
                    ""
                };
                self.status_message = format!(
                    "{}{} — Page {}/{} — Zoom {:.0}%",
                    name,
                    fav,
                    self.current_page + 1,
                    self.page_count,
                    self.zoom * 100.0
                );
            }
        }
    }

    fn render_if_needed(&mut self, ctx: &egui::Context) {
        if !self.needs_render {
            return;
        }
        self.needs_render = false;

        let Some(idx) = self.current_file_idx else {
            return;
        };
        let Some(path) = self.pdf_files.get(idx).cloned() else {
            return;
        };

        match render_page(&path, self.current_page, self.zoom) {
            Ok(image) => {
                self.texture = Some(ctx.load_texture(
                    "pdf_page",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
            }
            Err(e) => {
                self.status_message = format!("Render error: {}", e);
                self.texture = None;
            }
        }
    }

    fn check_file_changes(&mut self) {
        if self.last_file_check.elapsed().as_millis() >= FILE_CHECK_INTERVAL_MS {
            self.last_file_check = Instant::now();

            if let Some(idx) = self.current_file_idx {
                if let Some(path) = self.pdf_files.get(idx) {
                    if let Ok(meta) = std::fs::metadata(path) {
                        if let Ok(mtime) = meta.modified() {
                            if self.current_file_mtime.map_or(false, |old| mtime > old) {
                                self.current_file_mtime = Some(mtime);
                                self.load_current_file();
                            }
                        }
                    }
                }
            }
        }

        if self.last_dir_scan.elapsed().as_millis() >= DIR_SCAN_INTERVAL_MS {
            self.last_dir_scan = Instant::now();
            self.scan_directory();
        }
    }

    fn switch_file(&mut self, delta: isize) {
        let visible = self.visible_indices();
        if visible.is_empty() {
            return;
        }

        let current_pos = self
            .current_file_idx
            .and_then(|ci| visible.iter().position(|&i| i == ci));

        let new_pos = match current_pos {
            Some(pos) => ((pos as isize + delta).rem_euclid(visible.len() as isize)) as usize,
            None => 0,
        };

        self.current_file_idx = Some(visible[new_pos]);
        self.current_page = 0;
        self.load_current_file();
    }

    fn toggle_favorite_at(&mut self, idx: usize) {
        if let Some(path) = self.pdf_files.get(idx).cloned() {
            if !self.favorites.remove(&path) {
                self.favorites.insert(path);
            }
            save_favorites(&self.favorites_path, &self.favorites);
            self.update_status();
        }
    }

    fn set_zoom(&mut self, new_zoom: f32) {
        let new_zoom = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - self.zoom).abs() > f32::EPSILON {
            self.zoom = new_zoom;
            self.needs_render = true;
            self.update_status();
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let mut actions: Vec<Action> = Vec::new();

        ctx.input(|i| {
            if i.key_pressed(egui::Key::F1)
                || (i.key_pressed(egui::Key::Slash) && i.modifiers.shift)
            {
                actions.push(Action::ToggleHelp);
            }

            if i.key_pressed(egui::Key::PageDown)
                || (i.key_pressed(egui::Key::Space) && !i.modifiers.shift)
            {
                actions.push(Action::NextPage);
            }
            if i.key_pressed(egui::Key::PageUp)
                || (i.key_pressed(egui::Key::Space) && i.modifiers.shift)
            {
                actions.push(Action::PrevPage);
            }
            if i.key_pressed(egui::Key::Home) && !i.modifiers.ctrl {
                actions.push(Action::FirstPage);
            }
            if i.key_pressed(egui::Key::End) && !i.modifiers.ctrl {
                actions.push(Action::LastPage);
            }

            if i.key_pressed(egui::Key::CloseBracket)
                || (i.modifiers.ctrl && i.key_pressed(egui::Key::PageDown))
            {
                actions.push(Action::NextFile);
            }
            if i.key_pressed(egui::Key::OpenBracket)
                || (i.modifiers.ctrl && i.key_pressed(egui::Key::PageUp))
            {
                actions.push(Action::PrevFile);
            }

            if i.key_pressed(egui::Key::Equals) || i.key_pressed(egui::Key::Plus) {
                actions.push(Action::ZoomIn);
            }
            if i.key_pressed(egui::Key::Minus) {
                actions.push(Action::ZoomOut);
            }
            if i.key_pressed(egui::Key::Num0) && i.modifiers.ctrl {
                actions.push(Action::ZoomReset);
            }

            if i.modifiers.ctrl {
                let scroll = i.smooth_scroll_delta.y;
                if scroll.abs() > 0.1 {
                    actions.push(Action::ZoomBy(scroll * 0.003));
                }
            }

            if !i.modifiers.ctrl {
                if i.key_pressed(egui::Key::ArrowUp) {
                    actions.push(Action::Pan(egui::vec2(0.0, PAN_STEP)));
                }
                if i.key_pressed(egui::Key::ArrowDown) {
                    actions.push(Action::Pan(egui::vec2(0.0, -PAN_STEP)));
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    actions.push(Action::Pan(egui::vec2(PAN_STEP, 0.0)));
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    actions.push(Action::Pan(egui::vec2(-PAN_STEP, 0.0)));
                }
            }

            if i.key_pressed(egui::Key::F) && !i.modifiers.ctrl {
                actions.push(Action::ToggleFavorite);
            }
            if i.key_pressed(egui::Key::Tab) {
                actions.push(Action::ToggleFavoritesOnly);
            }
        });

        for action in actions {
            match action {
                Action::ToggleHelp => self.show_help = !self.show_help,
                Action::NextPage => {
                    if self.current_page + 1 < self.page_count {
                        self.current_page += 1;
                        self.pan = egui::Vec2::ZERO;
                        self.needs_render = true;
                        self.update_status();
                    }
                }
                Action::PrevPage => {
                    if self.current_page > 0 {
                        self.current_page -= 1;
                        self.pan = egui::Vec2::ZERO;
                        self.needs_render = true;
                        self.update_status();
                    }
                }
                Action::FirstPage => {
                    self.current_page = 0;
                    self.pan = egui::Vec2::ZERO;
                    self.needs_render = true;
                    self.update_status();
                }
                Action::LastPage => {
                    if self.page_count > 0 {
                        self.current_page = self.page_count - 1;
                        self.pan = egui::Vec2::ZERO;
                        self.needs_render = true;
                        self.update_status();
                    }
                }
                Action::NextFile => self.switch_file(1),
                Action::PrevFile => self.switch_file(-1),
                Action::ZoomIn => self.set_zoom(self.zoom + ZOOM_STEP),
                Action::ZoomOut => self.set_zoom(self.zoom - ZOOM_STEP),
                Action::ZoomReset => {
                    self.set_zoom(1.0);
                    self.pan = egui::Vec2::ZERO;
                }
                Action::ZoomBy(delta) => self.set_zoom(self.zoom + delta),
                Action::Pan(delta) => self.pan += delta,
                Action::ToggleFavorite => {
                    if let Some(idx) = self.current_file_idx {
                        self.toggle_favorite_at(idx);
                    }
                }
                Action::ToggleFavoritesOnly => {
                    self.show_favorites_only = !self.show_favorites_only;
                }
            }
        }
    }
}

enum Action {
    ToggleHelp,
    NextPage,
    PrevPage,
    FirstPage,
    LastPage,
    NextFile,
    PrevFile,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ZoomBy(f32),
    Pan(egui::Vec2),
    ToggleFavorite,
    ToggleFavoritesOnly,
}

impl eframe::App for PdfViewerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.check_file_changes();
        self.handle_input(ctx);
        self.render_if_needed(ctx);

        ctx.request_repaint_after(std::time::Duration::from_secs(1));

        if self.show_help {
            egui::Window::new("Keyboard Shortcuts")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    egui::Grid::new("help_grid")
                        .num_columns(2)
                        .spacing([20.0, 4.0])
                        .show(ui, |ui| {
                            let shortcuts = [
                                ("PgDown / Space", "Next page"),
                                ("PgUp / Shift+Space", "Previous page"),
                                ("Home / End", "First / last page"),
                                ("] / Ctrl+PgDown", "Next file"),
                                ("[ / Ctrl+PgUp", "Previous file"),
                                ("+ / -", "Zoom in / out"),
                                ("Ctrl+0", "Reset zoom & pan"),
                                ("Ctrl+Scroll", "Scroll zoom"),
                                ("Arrow keys", "Pan"),
                                ("Mouse drag", "Pan"),
                                ("F", "Toggle favorite"),
                                ("Tab", "Toggle favorites-only"),
                                ("F1 / ?", "Toggle this help"),
                            ];
                            for (key, desc) in shortcuts {
                                ui.strong(key);
                                ui.label(desc);
                                ui.end_row();
                            }
                        });
                    ui.separator();
                    if ui.button("Close").clicked() {
                        self.show_help = false;
                    }
                });
        }

        egui::TopBottomPanel::bottom("status")
            .exact_height(24.0)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(&self.status_message);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label("F1/? for help");
                    });
                });
            });

        let mut sidebar_file_click: Option<usize> = None;
        let mut sidebar_fav_toggle: Option<usize> = None;

        egui::SidePanel::left("files")
            .default_width(250.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Files");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if self.show_favorites_only {
                            "★ All"
                        } else {
                            "☆ Fav"
                        };
                        if ui.small_button(label).clicked() {
                            self.show_favorites_only = !self.show_favorites_only;
                        }
                    });
                });
                ui.separator();

                egui::ScrollArea::vertical().show(ui, |ui| {
                    let visible = self.visible_indices();
                    if visible.is_empty() {
                        ui.label("No files to show");
                    }
                    for &idx in &visible {
                        let path = &self.pdf_files[idx];
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        let is_fav = self.favorites.contains(path);
                        let is_current = self.current_file_idx == Some(idx);

                        ui.horizontal(|ui| {
                            let star = if is_fav { "★" } else { "☆" };
                            if ui.small_button(star).clicked() {
                                sidebar_fav_toggle = Some(idx);
                            }
                            if ui.selectable_label(is_current, name.as_ref()).clicked() {
                                sidebar_file_click = Some(idx);
                            }
                        });
                    }
                });
            });

        if let Some(idx) = sidebar_fav_toggle {
            self.toggle_favorite_at(idx);
        }
        if let Some(idx) = sidebar_file_click {
            self.current_file_idx = Some(idx);
            self.current_page = 0;
            self.load_current_file();
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.pdf_files.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.heading("No PDF files found");
                });
                return;
            }

            if self.texture.is_none() {
                ui.centered_and_justified(|ui| {
                    ui.label("No page to display");
                });
                return;
            }

            let available = ui.available_size();
            let (response, painter) =
                ui.allocate_painter(available, egui::Sense::click_and_drag());

            if let Some(texture) = &self.texture {
                let tex_size = texture.size_vec2();
                let base = response.rect.min.to_vec2();

                let center_x = if tex_size.x < available.x {
                    (available.x - tex_size.x) / 2.0
                } else {
                    0.0
                };
                let center_y = if tex_size.y < available.y {
                    (available.y - tex_size.y) / 2.0
                } else {
                    0.0
                };

                let origin = egui::pos2(
                    base.x + center_x + self.pan.x,
                    base.y + center_y + self.pan.y,
                );
                let rect = egui::Rect::from_min_size(origin, tex_size);

                painter.image(
                    texture.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }

            if response.dragged() {
                self.pan += response.drag_delta();
            }
        });
    }
}

fn load_page_count(path: &Path) -> Result<usize, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let doc = mupdf::Document::from_bytes(&bytes, "pdf").map_err(|e| e.to_string())?;
    Ok(doc.page_count().map_err(|e| e.to_string())? as usize)
}

fn render_page(path: &Path, page_num: usize, zoom: f32) -> Result<egui::ColorImage, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let doc = mupdf::Document::from_bytes(&bytes, "pdf").map_err(|e| e.to_string())?;
    let page = doc.load_page(page_num as i32).map_err(|e| e.to_string())?;

    let scale = BASE_DPI / 72.0 * zoom;
    let matrix = mupdf::Matrix::new_scale(scale, scale);
    let cs = mupdf::Colorspace::device_rgb();
    let pixmap = page
        .to_pixmap(&matrix, &cs, 0.0, true)
        .map_err(|e| e.to_string())?;

    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    let n = pixmap.n() as usize;
    let samples = pixmap.samples();

    let pixels: Vec<egui::Color32> = if n >= 4 {
        samples
            .chunks_exact(n)
            .map(|c| egui::Color32::from_rgba_premultiplied(c[0], c[1], c[2], c[3]))
            .collect()
    } else if n == 3 {
        samples
            .chunks_exact(3)
            .map(|c| egui::Color32::from_rgb(c[0], c[1], c[2]))
            .collect()
    } else {
        vec![egui::Color32::BLACK; width * height]
    };

    Ok(egui::ColorImage {
        size: [width, height],
        pixels,
    })
}

fn load_favorites(path: &Path) -> HashSet<PathBuf> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_favorites(path: &Path, favorites: &HashSet<PathBuf>) {
    if let Ok(json) = serde_json::to_string_pretty(favorites) {
        let _ = std::fs::write(path, json);
    }
}
