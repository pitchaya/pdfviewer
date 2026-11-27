use eframe::egui;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

const ZOOM_STEP: f32 = 0.15;
const SCROLL_ZOOM_FACTOR: f32 = 0.001;
const PAN_STEP: f32 = 50.0;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 20.0;
const DIR_SCAN_INTERVAL_MS: u128 = 2000;
const FILE_CHECK_INTERVAL_MS: u128 = 1000;
const MAX_CACHE_ENTRIES: usize = 30;
const ZOOM_DEBOUNCE_MS: u128 = 120;

enum Source {
    Directory(PathBuf),
    Patterns(Vec<String>),
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    let source = if args.is_empty() {
        Source::Directory(std::env::current_dir().expect("cannot determine current directory"))
    } else if args.len() == 1
        && !has_glob_chars(&args[0])
        && PathBuf::from(&args[0]).is_dir()
    {
        Source::Directory(PathBuf::from(&args[0]))
    } else {
        Source::Patterns(args)
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PDF Viewer")
            .with_inner_size([1200.0, 800.0]),
        ..Default::default()
    };

    eframe::run_native(
        "PDF Viewer",
        options,
        Box::new(move |cc| Ok(Box::new(PdfViewerApp::new(source, cc)))),
    )
}

const SUPPORTED_EXTENSIONS: &[&str] = &["pdf", "png", "svg"];

fn is_supported_ext(ext: &std::ffi::OsStr) -> bool {
    let ext = ext.to_ascii_lowercase();
    SUPPORTED_EXTENSIONS.iter().any(|s| ext == *s)
}

// MuPDF picks a document handler (PDF, or its image handler for PNG) from this hint.
fn doc_magic(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "pdf".into())
}

fn has_glob_chars(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let bytes = pattern.as_bytes();
    let mut start = None;
    let mut depth = 0;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let s = start.unwrap();
                    let prefix = &pattern[..s];
                    let suffix = &pattern[i + 1..];
                    let inside = &pattern[s + 1..i];
                    let parts = split_top_comma(inside);
                    let mut out = Vec::new();
                    for part in parts {
                        let combined = format!("{}{}{}", prefix, part, suffix);
                        out.extend(expand_braces(&combined));
                    }
                    return out;
                }
            }
            _ => {}
        }
    }
    vec![pattern.to_string()]
}

fn split_top_comma(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut last = 0;
    for (i, c) in s.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&s[last..i]);
                last = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[last..]);
    parts
}

fn expand_patterns(patterns: &[String]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for pat in patterns {
        let expanded = expand_braces(pat);
        for sub in expanded {
            if has_glob_chars(&sub) {
                if let Ok(paths) = glob::glob(&sub) {
                    for p in paths.flatten() {
                        if p.extension()
                            .is_some_and(is_supported_ext)
                        {
                            let canon = std::fs::canonicalize(&p).unwrap_or(p);
                            if seen.insert(canon.clone()) {
                                found.push(canon);
                            }
                        }
                    }
                }
            } else {
                let p = PathBuf::from(&sub);
                if p.exists()
                    && p.extension()
                        .is_some_and(is_supported_ext)
                {
                    let canon = std::fs::canonicalize(&p).unwrap_or(p);
                    if seen.insert(canon.clone()) {
                        found.push(canon);
                    }
                }
            }
        }
    }
    found
}

#[derive(Hash, Eq, PartialEq, Clone)]
struct CacheKey {
    path: PathBuf,
    page: usize,
    scale_millths: i32,
}

impl CacheKey {
    fn new(path: &Path, page: usize, scale: f32) -> Self {
        Self {
            path: path.to_path_buf(),
            page,
            scale_millths: (scale * 1000.0).round() as i32,
        }
    }
}

struct RenderCache {
    images: HashMap<CacheKey, egui::ColorImage>,
    order: VecDeque<CacheKey>,
}

impl RenderCache {
    fn new() -> Self {
        Self {
            images: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<&egui::ColorImage> {
        if self.images.contains_key(key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.clone());
            self.images.get(key)
        } else {
            None
        }
    }

    fn insert(&mut self, key: CacheKey, image: egui::ColorImage) {
        if self.images.contains_key(&key) {
            self.order.retain(|k| k != &key);
        }
        self.order.push_back(key.clone());
        self.images.insert(key, image);
        while self.images.len() > MAX_CACHE_ENTRIES {
            if let Some(old) = self.order.pop_front() {
                self.images.remove(&old);
            }
        }
    }

    fn invalidate_path(&mut self, path: &Path) {
        self.order.retain(|k| k.path != path);
        self.images.retain(|k, _| k.path != path);
    }
}

struct PageInfo {
    // Size in points of every page; sheets in one PDF can differ in size and orientation.
    page_bounds: Vec<(f32, f32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    NameAsc,
    NameDesc,
    DateNewest,
    DateOldest,
}

impl SortMode {
    fn label(&self) -> &'static str {
        match self {
            SortMode::NameAsc => "Name ↑",
            SortMode::NameDesc => "Name ↓",
            SortMode::DateNewest => "Newest",
            SortMode::DateOldest => "Oldest",
        }
    }
}

struct PdfViewerApp {
    directory: Option<PathBuf>,
    patterns: Option<Vec<String>>,
    pdf_files: Vec<PathBuf>,
    current_file_idx: Option<usize>,
    current_page: usize,
    page_count: usize,
    page_bounds: (f32, f32),
    sheet_bounds: Vec<(f32, f32)>,
    scroll_to_sheet: bool,
    zoom: f32,
    pan: egui::Vec2,
    texture: Option<egui::TextureHandle>,
    rendered_scale: f32,
    needs_render: bool,
    zoom_dirty_since: Option<Instant>,
    viewport_size: egui::Vec2,
    viewport_rect: egui::Rect,
    pixels_per_point: f32,
    favorites: HashSet<PathBuf>,
    favorites_path: PathBuf,
    show_favorites_only: bool,
    sort_mode: SortMode,
    filter_text: String,
    last_dir_scan: Instant,
    last_file_check: Instant,
    file_mtimes: HashMap<PathBuf, SystemTime>,
    status_message: String,
    show_help: bool,
    cache: RenderCache,
    page_info_cache: HashMap<PathBuf, PageInfo>,
    pending_precache: Vec<(PathBuf, usize, f32)>,
}

impl PdfViewerApp {
    fn new(source: Source, _cc: &eframe::CreationContext) -> Self {
        let (directory, patterns) = match source {
            Source::Directory(d) => (Some(d), None),
            Source::Patterns(p) => (None, Some(p)),
        };
        let favorites_path = directory
            .as_deref()
            .unwrap_or_else(|| Path::new("."))
            .join(".pdfviewer_favorites.json");
        let favorites = load_favorites(&favorites_path);
        let mut app = Self {
            directory,
            patterns,
            pdf_files: Vec::new(),
            current_file_idx: None,
            current_page: 0,
            page_count: 0,
            page_bounds: (612.0, 792.0),
            sheet_bounds: Vec::new(),
            scroll_to_sheet: false,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            texture: None,
            rendered_scale: 1.0,
            needs_render: false,
            zoom_dirty_since: None,
            viewport_size: egui::vec2(900.0, 700.0),
            viewport_rect: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(900.0, 700.0)),
            pixels_per_point: 1.0,
            favorites,
            favorites_path,
            show_favorites_only: false,
            sort_mode: SortMode::NameAsc,
            filter_text: String::new(),
            last_dir_scan: Instant::now(),
            last_file_check: Instant::now(),
            file_mtimes: HashMap::new(),
            status_message: "No file loaded".into(),
            show_help: false,
            cache: RenderCache::new(),
            page_info_cache: HashMap::new(),
            pending_precache: Vec::new(),
        };
        if let Some(ref pats) = app.patterns {
            app.pdf_files = expand_patterns(pats);
        } else {
            app.scan_directory();
        }
        app.sort_files();
        if !app.pdf_files.is_empty() {
            app.current_file_idx = Some(0);
            app.load_current_file();
        }
        app
    }

    fn refresh(&mut self) {
        let current_path = self
            .current_file_idx
            .and_then(|i| self.pdf_files.get(i).cloned());

        if let Some(pats) = self.patterns.clone() {
            self.pdf_files = expand_patterns(&pats);
        } else {
            let Some(ref directory) = self.directory else {
                return;
            };
            self.pdf_files = std::fs::read_dir(directory)
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .is_some_and(is_supported_ext)
                })
                .map(|e| e.path())
                .collect();
        }
        self.sort_files();
        self.current_file_idx = current_path
            .as_ref()
            .and_then(|p| self.pdf_files.iter().position(|x| x == p));
        if self.current_file_idx.is_none() && !self.pdf_files.is_empty() {
            self.current_file_idx = Some(0);
        }
        // Force reload of currently shown file (in case it was modified)
        if let Some(idx) = self.current_file_idx {
            if let Some(path) = self.pdf_files.get(idx).cloned() {
                self.cache.invalidate_path(&path);
                self.page_info_cache.remove(&path);
                self.file_mtimes.remove(&path);
            }
            self.load_current_file();
        }
        self.status_message = format!("Refreshed: {} files", self.pdf_files.len());
    }

    fn sort_files(&mut self) {
        let current_path = self
            .current_file_idx
            .and_then(|i| self.pdf_files.get(i).cloned());

        match self.sort_mode {
            SortMode::NameAsc => self.pdf_files.sort(),
            SortMode::NameDesc => {
                self.pdf_files.sort();
                self.pdf_files.reverse();
            }
            SortMode::DateNewest | SortMode::DateOldest => {
                let mtimes: HashMap<PathBuf, SystemTime> = self
                    .pdf_files
                    .iter()
                    .map(|p| {
                        let m = std::fs::metadata(p)
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        (p.clone(), m)
                    })
                    .collect();
                self.pdf_files.sort_by(|a, b| {
                    let ma = mtimes.get(a).copied().unwrap_or(SystemTime::UNIX_EPOCH);
                    let mb = mtimes.get(b).copied().unwrap_or(SystemTime::UNIX_EPOCH);
                    if matches!(self.sort_mode, SortMode::DateNewest) {
                        mb.cmp(&ma).then_with(|| a.cmp(b))
                    } else {
                        ma.cmp(&mb).then_with(|| a.cmp(b))
                    }
                });
            }
        }

        if let Some(path) = current_path {
            self.current_file_idx = self.pdf_files.iter().position(|p| p == &path);
        }
    }

    fn fit_scale(&self) -> f32 {
        let vw = self.viewport_size.x.max(100.0);
        vw / self.page_bounds.0
    }

    fn effective_scale(&self) -> f32 {
        self.fit_scale() * self.zoom * self.pixels_per_point
    }

    fn display_scale(&self) -> f32 {
        self.fit_scale() * self.zoom
    }

    fn scan_directory(&mut self) {
        let Some(ref directory) = self.directory else {
            return;
        };
        let files: Vec<PathBuf> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(is_supported_ext)
            })
            .map(|e| e.path())
            .collect();

        if files == self.pdf_files {
            return;
        }

        let current_path = self
            .current_file_idx
            .and_then(|i| self.pdf_files.get(i).cloned());
        self.pdf_files = files;
        self.sort_files();
        if let Some(path) = current_path {
            self.current_file_idx = self.pdf_files.iter().position(|p| p == &path);
        }
    }

    fn open_directory(&mut self, dir: PathBuf) {
        self.directory = Some(dir.clone());
        self.patterns = None;
        self.favorites_path = dir.join(".pdfviewer_favorites.json");
        self.favorites = load_favorites(&self.favorites_path);
        self.cache = RenderCache::new();
        self.page_info_cache.clear();
        self.file_mtimes.clear();
        self.pdf_files.clear();
        self.current_file_idx = None;
        self.current_page = 0;
        self.texture = None;
        self.pan = egui::Vec2::ZERO;
        self.zoom = 1.0;
        self.zoom_dirty_since = None;
        self.scan_directory();
        if !self.pdf_files.is_empty() {
            self.current_file_idx = Some(0);
            self.load_current_file();
        } else {
            self.status_message = format!("No PDF or PNG files in {}", dir.display());
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        let needle = self.filter_text.to_lowercase();
        self.pdf_files
            .iter()
            .enumerate()
            .filter(|(_, p)| !self.show_favorites_only || self.favorites.contains(*p))
            .filter(|(_, p)| {
                if needle.is_empty() {
                    return true;
                }
                p.file_name()
                    .map(|n| n.to_string_lossy().to_lowercase().contains(&needle))
                    .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn get_page_info_cached(&mut self, path: &Path) -> Result<&PageInfo, String> {
        if !self.page_info_cache.contains_key(path) {
            let info = load_page_info(path)?;
            self.page_info_cache.insert(path.to_path_buf(), info);
        }
        Ok(self.page_info_cache.get(path).unwrap())
    }

    fn load_current_file(&mut self) {
        let Some(idx) = self.current_file_idx else {
            return;
        };
        let Some(path) = self.pdf_files.get(idx).cloned() else {
            return;
        };

        if let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) {
            let stale = self
                .file_mtimes
                .get(&path)
                .map_or(false, |old| mtime > *old);
            if stale {
                self.cache.invalidate_path(&path);
                self.page_info_cache.remove(&path);
            }
            self.file_mtimes.insert(path.clone(), mtime);
        }

        let info_result = self.get_page_info_cached(&path)
            .map(|info| info.page_bounds.clone());
        match info_result {
            Ok(bounds) => {
                let count = bounds.len();
                self.page_count = count;
                self.sheet_bounds = bounds;
                if self.current_page >= count {
                    self.current_page = count.saturating_sub(1);
                }
                self.page_bounds = self.current_sheet_bounds();
                self.scroll_to_sheet = true;
                self.needs_render = true;
                self.zoom_dirty_since = None;
                self.queue_precache();
                self.update_status();
            }
            Err(e) => {
                self.status_message = format!(
                    "Error loading {}: {}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    e
                );
                self.page_count = 0;
                self.sheet_bounds.clear();
                self.texture = None;
            }
        }
    }

    fn queue_precache(&mut self) {
        self.pending_precache.clear();
        let visible = self.visible_indices();
        if visible.is_empty() {
            return;
        }
        let Some(current_idx) = self.current_file_idx else {
            return;
        };
        let Some(pos) = visible.iter().position(|&i| i == current_idx) else {
            return;
        };
        let current_path = self.pdf_files[current_idx].clone();

        // Neighbouring files (at the page that switching to them would land on) first,
        // then neighbouring sheets of the current file;
        // `process_precache` pops from the back, so sheets are rendered first.
        let neighbors = [
            pos.wrapping_sub(1),
            (pos + 1) % visible.len(),
        ];
        let mut targets: Vec<(PathBuf, usize)> = Vec::new();
        for &npos in &neighbors {
            if npos < visible.len() && visible[npos] != current_idx {
                let npath = self.pdf_files[visible[npos]].clone();
                let current_page = self.current_page;
                let Ok(info) = self.get_page_info_cached(&npath) else {
                    continue;
                };
                let npage = current_page.min(info.page_bounds.len().saturating_sub(1));
                targets.push((npath, npage));
            }
        }
        if self.current_page > 0 {
            targets.push((current_path.clone(), self.current_page - 1));
        }
        if self.current_page + 1 < self.page_count {
            targets.push((current_path, self.current_page + 1));
        }

        for (path, page) in targets {
            let Some(scale) = self.precache_scale_for(&path, page) else {
                continue;
            };
            let key = CacheKey::new(&path, page, scale);
            if !self.cache.images.contains_key(&key) {
                self.pending_precache.push((path, page, scale));
            }
        }
    }

    // Must match `effective_scale` for that sheet, or the precached image is never hit.
    fn precache_scale_for(&mut self, path: &Path, page: usize) -> Option<f32> {
        let width = self.get_page_info_cached(path).ok()?.page_bounds.get(page)?.0;
        let fit = self.viewport_size.x.max(100.0) / width;
        Some(fit * self.zoom * self.pixels_per_point)
    }

    fn current_sheet_bounds(&self) -> (f32, f32) {
        self.sheet_bounds
            .get(self.current_page)
            .copied()
            .unwrap_or((612.0, 792.0))
    }

    fn go_to_page(&mut self, page: usize) {
        if page >= self.page_count || page == self.current_page {
            return;
        }
        self.current_page = page;
        self.page_bounds = self.current_sheet_bounds();
        self.scroll_to_sheet = true;
        self.pan = egui::Vec2::ZERO;
        self.needs_render = true;
        self.zoom_dirty_since = None;
        self.queue_precache();
        self.update_status();
    }

    fn process_precache(&mut self) {
        if let Some((path, page, scale)) = self.pending_precache.pop() {
            let key = CacheKey::new(&path, page, scale);
            if !self.cache.images.contains_key(&key) {
                if let Ok(image) = render_page(&path, page, scale) {
                    self.cache.insert(key, image);
                }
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
                    self.zoom * 100.0,
                );
            }
        }
    }

    fn render_if_needed(&mut self, ctx: &egui::Context) {
        if let Some(dirty_since) = self.zoom_dirty_since {
            if dirty_since.elapsed().as_millis() < ZOOM_DEBOUNCE_MS {
                return;
            }
            self.zoom_dirty_since = None;
            self.needs_render = true;
        }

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

        let scale = self.effective_scale();
        let key = CacheKey::new(&path, self.current_page, scale);

        if let Some(image) = self.cache.get(&key) {
            self.texture = Some(ctx.load_texture(
                "pdf_page",
                image.clone(),
                egui::TextureOptions::LINEAR,
            ));
            self.rendered_scale = scale;
            return;
        }

        match render_page(&path, self.current_page, scale) {
            Ok(image) => {
                self.texture = Some(ctx.load_texture(
                    "pdf_page",
                    image.clone(),
                    egui::TextureOptions::LINEAR,
                ));
                self.rendered_scale = scale;
                self.cache.insert(key, image);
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

            let mut changed: Vec<PathBuf> = Vec::new();
            for path in &self.pdf_files {
                if let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified()) {
                    let is_new = self
                        .file_mtimes
                        .get(path)
                        .map_or(true, |old| mtime > *old);
                    if is_new {
                        self.file_mtimes.insert(path.clone(), mtime);
                        changed.push(path.clone());
                    }
                }
            }

            for path in &changed {
                self.cache.invalidate_path(path);
                self.page_info_cache.remove(path);
            }

            let current_changed = self.current_file_idx.is_some_and(|idx| {
                self.pdf_files
                    .get(idx)
                    .is_some_and(|p| changed.iter().any(|c| c == p))
            });
            if current_changed {
                self.load_current_file();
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

        // Keep the page number; `load_current_file` clamps it to the new file's page count.
        self.current_file_idx = Some(visible[new_pos]);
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

    fn center_offset(&self) -> egui::Vec2 {
        let ds = self.display_scale();
        let img_w = self.page_bounds.0 * ds;
        let img_h = self.page_bounds.1 * ds;
        egui::vec2(
            if img_w < self.viewport_size.x { (self.viewport_size.x - img_w) / 2.0 } else { 0.0 },
            if img_h < self.viewport_size.y { (self.viewport_size.y - img_h) / 2.0 } else { 0.0 },
        )
    }

    fn zoom_around(&mut self, focal_in_viewport: egui::Vec2, new_zoom: f32) {
        let new_zoom = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - self.zoom).abs() < f32::EPSILON {
            return;
        }

        let old_ds = self.display_scale();
        let old_center = self.center_offset();

        let page_point = (focal_in_viewport - old_center - self.pan) / old_ds;

        self.zoom = new_zoom;

        let new_ds = self.display_scale();
        let new_center = self.center_offset();

        self.pan = focal_in_viewport - new_center - page_point * new_ds;

        self.zoom_dirty_since = Some(Instant::now());
        self.update_status();
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let mut actions: Vec<Action> = Vec::new();
        let typing = ctx.wants_keyboard_input();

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

            let scroll = i.smooth_scroll_delta.y;
            if scroll.abs() > 0.1 {
                if let Some(mouse) = i.pointer.hover_pos() {
                    if self.viewport_rect.contains(mouse) {
                        actions.push(Action::ScrollZoom(scroll, mouse));
                    }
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

            if !typing && i.key_pressed(egui::Key::F) && !i.modifiers.ctrl {
                actions.push(Action::ToggleFavorite);
            }
            if !typing && i.key_pressed(egui::Key::Backslash) {
                actions.push(Action::ToggleFavoritesOnly);
            }
            if i.key_pressed(egui::Key::O) && i.modifiers.ctrl {
                actions.push(Action::OpenFolder);
            }
            if !typing && i.key_pressed(egui::Key::R) && !i.modifiers.ctrl {
                actions.push(Action::Refresh);
            }
            if i.key_pressed(egui::Key::F5) {
                actions.push(Action::Refresh);
            }
            if !typing && i.key_pressed(egui::Key::S) && !i.modifiers.ctrl {
                actions.push(Action::CycleSort);
            }
        });

        for action in actions {
            match action {
                Action::ToggleHelp => self.show_help = !self.show_help,
                Action::NextPage => self.go_to_page(self.current_page + 1),
                Action::PrevPage => {
                    if self.current_page > 0 {
                        self.go_to_page(self.current_page - 1);
                    }
                }
                Action::FirstPage => self.go_to_page(0),
                Action::LastPage => self.go_to_page(self.page_count.saturating_sub(1)),
                Action::NextFile => self.switch_file(1),
                Action::PrevFile => self.switch_file(-1),
                Action::ZoomIn => {
                    let center = self.viewport_size / 2.0;
                    self.zoom_around(center, self.zoom + ZOOM_STEP);
                }
                Action::ZoomOut => {
                    let center = self.viewport_size / 2.0;
                    self.zoom_around(center, self.zoom - ZOOM_STEP);
                }
                Action::ZoomReset => {
                    self.zoom = 1.0;
                    self.pan = egui::Vec2::ZERO;
                    self.zoom_dirty_since = Some(Instant::now());
                    self.update_status();
                }
                Action::ScrollZoom(scroll, mouse_pos) => {
                    let focal = (mouse_pos - self.viewport_rect.min).max(egui::Vec2::ZERO);
                    let factor = 1.0 + scroll * SCROLL_ZOOM_FACTOR;
                    self.zoom_around(focal, self.zoom * factor);
                }
                Action::Pan(delta) => self.pan += delta,
                Action::ToggleFavorite => {
                    if let Some(idx) = self.current_file_idx {
                        self.toggle_favorite_at(idx);
                    }
                }
                Action::ToggleFavoritesOnly => {
                    self.show_favorites_only = !self.show_favorites_only;
                }
                Action::OpenFolder => {
                    let starting = self
                        .directory
                        .clone()
                        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                    if let Some(picked) =
                        rfd::FileDialog::new().set_directory(&starting).pick_folder()
                    {
                        self.open_directory(picked);
                    }
                }
                Action::Refresh => self.refresh(),
                Action::CycleSort => {
                    self.sort_mode = match self.sort_mode {
                        SortMode::NameAsc => SortMode::NameDesc,
                        SortMode::NameDesc => SortMode::DateNewest,
                        SortMode::DateNewest => SortMode::DateOldest,
                        SortMode::DateOldest => SortMode::NameAsc,
                    };
                    self.sort_files();
                    self.status_message = format!("Sort: {}", self.sort_mode.label());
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
    ScrollZoom(f32, egui::Pos2),
    Pan(egui::Vec2),
    ToggleFavorite,
    ToggleFavoritesOnly,
    OpenFolder,
    Refresh,
    CycleSort,
}

impl eframe::App for PdfViewerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pixels_per_point = ctx.pixels_per_point();
        self.check_file_changes();
        self.handle_input(ctx);
        self.render_if_needed(ctx);

        if self.zoom_dirty_since.is_some() || !self.pending_precache.is_empty() {
            if !self.pending_precache.is_empty() {
                self.process_precache();
            }
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }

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
                                ("Scroll wheel", "Zoom"),
                                ("Arrow keys", "Pan"),
                                ("Mouse drag", "Pan"),
                                ("F", "Toggle favorite"),
                                ("\\", "Toggle favorites-only"),
                                ("Ctrl+O", "Open folder"),
                                ("R / F5", "Refresh file list"),
                                ("S", "Cycle sort mode"),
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

        let mtime_display = self
            .current_file_idx
            .and_then(|idx| self.pdf_files.get(idx))
            .and_then(|p| self.file_mtimes.get(p))
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| {
                let secs = d.as_secs() as i64;
                let local_secs = secs + chrono_local_offset_secs();
                let h = ((local_secs / 3600) % 24 + 24) % 24;
                let m = ((local_secs / 60) % 60 + 60) % 60;
                let sc = (local_secs % 60 + 60) % 60;
                let days = local_secs / 86400;
                let (y, mo, day) = days_to_ymd(days);
                format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, mo, day, h, m, sc)
            })
            .unwrap_or_default();

        egui::TopBottomPanel::bottom("status")
            .exact_height(36.0)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(&self.status_message);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label("F1/? for help");
                        ui.separator();
                        if !mtime_display.is_empty() {
                            ui.label(
                                egui::RichText::new(format!("⏱ {}", mtime_display))
                                    .size(16.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(120, 200, 255)),
                            );
                        }
                    });
                });
            });

        let mut sidebar_file_click: Option<usize> = None;
        let mut sheet_click: Option<usize> = None;
        let mut sidebar_fav_toggle: Option<usize> = None;
        let mut new_sort_mode: Option<SortMode> = None;
        let mut open_folder_clicked = false;
        let mut refresh_clicked = false;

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

                ui.horizontal(|ui| {
                    if ui.button("📂 Open").on_hover_text("Open folder (Ctrl+O)").clicked() {
                        open_folder_clicked = true;
                    }
                    if ui
                        .button("🔄 Refresh")
                        .on_hover_text("Refresh file list (R / F5)")
                        .clicked()
                    {
                        refresh_clicked = true;
                    }
                });
                if let Some(dir) = &self.directory {
                    ui.label(
                        egui::RichText::new(dir.display().to_string())
                            .small()
                            .weak(),
                    );
                } else if let Some(pats) = &self.patterns {
                    ui.label(
                        egui::RichText::new(format!("patterns: {}", pats.join(" ")))
                            .small()
                            .weak(),
                    )
                    .on_hover_text(pats.join("\n"));
                }

                ui.horizontal(|ui| {
                    ui.label("🔍");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.filter_text)
                            .hint_text("filter…")
                            .desired_width(f32::INFINITY),
                    );
                    if !self.filter_text.is_empty()
                        && resp.has_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        self.filter_text.clear();
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Sort:");
                    egui::ComboBox::from_id_salt("sort_mode")
                        .selected_text(self.sort_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in [
                                SortMode::NameAsc,
                                SortMode::NameDesc,
                                SortMode::DateNewest,
                                SortMode::DateOldest,
                            ] {
                                if ui
                                    .selectable_label(self.sort_mode == mode, mode.label())
                                    .clicked()
                                {
                                    new_sort_mode = Some(mode);
                                }
                            }
                        });
                });

                if self.page_count > 1 {
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.strong("Sheets");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let at_last = self.current_page + 1 >= self.page_count;
                            if ui
                                .add_enabled(!at_last, egui::Button::new("▶").small())
                                .on_hover_text("Next sheet (PgDown / Space)")
                                .clicked()
                            {
                                sheet_click = Some(self.current_page + 1);
                            }
                            ui.label(format!("{} / {}", self.current_page + 1, self.page_count));
                            if ui
                                .add_enabled(self.current_page > 0, egui::Button::new("◀").small())
                                .on_hover_text("Previous sheet (PgUp / Shift+Space)")
                                .clicked()
                            {
                                sheet_click = self.current_page.checked_sub(1);
                            }
                        });
                    });
                    egui::ScrollArea::vertical()
                        .id_salt("sheets")
                        .max_height(160.0)
                        .show(ui, |ui| {
                            for (i, &bounds) in self.sheet_bounds.iter().enumerate() {
                                let label = format!("{:>3}  {}", i + 1, sheet_size_label(bounds));
                                let resp = ui.selectable_label(
                                    self.current_page == i,
                                    egui::RichText::new(label).monospace(),
                                );
                                if self.current_page == i && self.scroll_to_sheet {
                                    resp.scroll_to_me(None);
                                    self.scroll_to_sheet = false;
                                }
                                if resp.clicked() {
                                    sheet_click = Some(i);
                                }
                            }
                        });
                }
                ui.separator();

                egui::ScrollArea::vertical().id_salt("files").show(ui, |ui| {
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

        if open_folder_clicked {
            let starting = self
                .directory
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            if let Some(picked) = rfd::FileDialog::new().set_directory(&starting).pick_folder() {
                self.open_directory(picked);
            }
        }
        if refresh_clicked {
            self.refresh();
        }
        if let Some(mode) = new_sort_mode {
            self.sort_mode = mode;
            self.sort_files();
        }
        if let Some(idx) = sidebar_fav_toggle {
            self.toggle_favorite_at(idx);
        }
        if let Some(page) = sheet_click {
            self.go_to_page(page);
        }
        if let Some(idx) = sidebar_file_click {
            self.current_file_idx = Some(idx);
            self.load_current_file();
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            let available = ui.available_size();
            if (available - self.viewport_size).length() > 1.0 {
                self.viewport_size = available;
                self.needs_render = true;
            }

            if self.pdf_files.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.heading("No PDF or PNG files found");
                });
                return;
            }

            let Some(texture) = &self.texture else {
                ui.centered_and_justified(|ui| {
                    ui.label("No page to display");
                });
                return;
            };

            let (response, painter) =
                ui.allocate_painter(available, egui::Sense::click_and_drag());

            self.viewport_rect = response.rect;

            let tex_size = texture.size_vec2() * (self.display_scale() / self.rendered_scale);
            let base = response.rect.min.to_vec2();
            let co = self.center_offset();

            let origin = egui::pos2(
                base.x + co.x + self.pan.x,
                base.y + co.y + self.pan.y,
            );
            let rect = egui::Rect::from_min_size(origin, tex_size);

            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );

            if response.dragged() {
                self.pan += response.drag_delta();
            }
        });
    }
}

fn load_page_info(path: &Path) -> Result<PageInfo, String> {
    if doc_magic(path) == "svg" {
        let size = load_svg(path)?.size();
        return Ok(PageInfo { page_bounds: vec![(size.width(), size.height())] });
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let doc = mupdf::Document::from_bytes(&bytes, &doc_magic(path)).map_err(|e| e.to_string())?;
    let count = doc.page_count().map_err(|e| e.to_string())?;
    let mut page_bounds = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let page = doc.load_page(i).map_err(|e| e.to_string())?;
        let b = page.bounds().map_err(|e| e.to_string())?;
        page_bounds.push((b.x1 - b.x0, b.y1 - b.y0));
    }
    if page_bounds.is_empty() {
        return Err("document has no pages".into());
    }
    Ok(PageInfo { page_bounds })
}

fn render_page(path: &Path, page_num: usize, scale: f32) -> Result<egui::ColorImage, String> {
    if doc_magic(path) == "svg" {
        return render_svg(path, scale);
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let doc = mupdf::Document::from_bytes(&bytes, &doc_magic(path)).map_err(|e| e.to_string())?;
    let page = doc.load_page(page_num as i32).map_err(|e| e.to_string())?;

    let matrix = mupdf::Matrix::new_scale(scale, scale);
    let cs = mupdf::Colorspace::device_rgb();
    let pixmap = page
        .to_pixmap(&matrix, &cs, false, true)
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

const PAPER_SIZES_MM: &[(&str, f32, f32)] = &[
    ("A0", 841.0, 1189.0),
    ("A1", 594.0, 841.0),
    ("A2", 420.0, 594.0),
    ("A3", 297.0, 420.0),
    ("A4", 210.0, 297.0),
    ("A5", 148.0, 210.0),
    ("Letter", 215.9, 279.4),
    ("Legal", 215.9, 355.6),
    ("Tabloid", 279.4, 431.8),
];

// e.g. "A3 landscape" or "500×300 mm portrait"; bounds are in PDF points (1/72 inch).
fn sheet_size_label(bounds: (f32, f32)) -> String {
    let to_mm = |pt: f32| pt * 25.4 / 72.0;
    let (w, h) = (to_mm(bounds.0), to_mm(bounds.1));
    let orientation = if w > h { "landscape" } else { "portrait" };
    let (short, long) = (w.min(h), w.max(h));
    let name = PAPER_SIZES_MM
        .iter()
        .find(|(_, a, b)| (short - a).abs() < 3.0 && (long - b).abs() < 3.0)
        .map(|(n, _, _)| n.to_string())
        .unwrap_or_else(|| format!("{:.0}×{:.0} mm", w, h));
    format!("{} {}", name, orientation)
}

// MuPDF's SVG handler ignores clip paths and the x/y of nested <svg> elements, which
// scrambles CAD exports, so SVGs are rendered with resvg instead.
fn load_svg(path: &Path) -> Result<resvg::usvg::Tree, String> {
    static FONTS: std::sync::OnceLock<std::sync::Arc<resvg::usvg::fontdb::Database>> =
        std::sync::OnceLock::new();
    let fontdb = FONTS.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        std::sync::Arc::new(db)
    });
    let options = resvg::usvg::Options {
        resources_dir: path.parent().map(Path::to_path_buf),
        fontdb: fontdb.clone(),
        ..Default::default()
    };
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    resvg::usvg::Tree::from_data(&data, &options).map_err(|e| e.to_string())
}

fn render_svg(path: &Path, scale: f32) -> Result<egui::ColorImage, String> {
    let tree = load_svg(path)?;
    let size = tree.size();
    let width = (size.width() * scale).ceil().max(1.0) as u32;
    let height = (size.height() * scale).ceil().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| format!("cannot allocate {}x{} image", width, height))?;
    // White background to match how MuPDF renders PDF pages.
    pixmap.fill(resvg::tiny_skia::Color::WHITE);
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    Ok(egui::ColorImage::from_rgba_premultiplied(
        [width as usize, height as usize],
        pixmap.data(),
    ))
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

fn chrono_local_offset_secs() -> i64 {
    // Use libc localtime to get UTC offset
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    #[cfg(unix)]
    {
        use std::mem::MaybeUninit;
        let mut tm = MaybeUninit::<libc::tm>::uninit();
        let t = now as libc::time_t;
        unsafe {
            libc::localtime_r(&t, tm.as_mut_ptr());
            (*tm.as_ptr()).tm_gmtoff
        }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn days_to_ymd(mut days: i64) -> (i64, i64, i64) {
    // Civil days from epoch to (year, month, day)
    days += 719468;
    let era = if days >= 0 { days } else { days - 146096 } / 146097;
    let doe = days - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_clip_paths_and_nested_svg_placement() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-svg");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.svg");
        // Red is clipped to the left 50x50; the blue nested <svg> sits at x=100 and clips its 100x100 rect to 50x50.
        std::fs::write(&path, r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100">
            <defs><clipPath id="c"><rect width="50" height="50"/></clipPath></defs>
            <rect width="200" height="100" fill="red" clip-path="url(#c)"/>
            <svg x="100" width="50" height="50"><rect width="100" height="100" fill="blue"/></svg>
        </svg>"#).unwrap();
        let info = load_page_info(&path).unwrap();
        let img = render_page(&path, 0, 1.0).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(info.page_bounds, vec![(200.0, 100.0)]);
        let px = |x: usize, y: usize| img.pixels[y * img.size[0] + x];
        assert_eq!(px(25, 25), egui::Color32::RED);
        assert_eq!(px(75, 75), egui::Color32::WHITE);
        assert_eq!(px(125, 25), egui::Color32::BLUE);
        assert_eq!(px(125, 75), egui::Color32::WHITE);
        assert_eq!(px(175, 25), egui::Color32::WHITE);
    }

    // Three nested clip groups plus far off-canvas content blanked everything in resvg 0.50.0
    // (fixed by linebender/resvg#1238); reduced from a CAD title block.
    #[test]
    fn svg_deeply_nested_clips_keep_content() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-svg-nested");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.svg");
        std::fs::write(&path, r#"<svg xmlns="http://www.w3.org/2000/svg" width="340" height="116" viewBox="0 0 340 116">
            <defs>
            <clipPath id="a"><path transform="matrix(1,0,0,-1,-2650.394,116.51369)" d="M0 0H2991.13V897.0901H0Z"/></clipPath>
            <clipPath id="b"><path transform="matrix(1,0,0,-1,-2677.7442,1576.0136)" d="M27.35 1459.5H3018.48V2356.59H27.35Z"/></clipPath>
            <clipPath id="c"><path transform="matrix(1,0,0,-1,-2677.7442,1576.0136)" d="M0 0H3370.4V2383.94H0Z"/></clipPath>
            </defs>
            <g clip-path="url(#a)"><g clip-path="url(#b)"><g clip-path="url(#c)">
            <path transform="matrix(1,0,0,-1,-2677.7442,1576.0136)" stroke="black" stroke-width="4" fill="none" d="M2723.39 2127.93H2657.4"/>
            <path transform="matrix(1,0,0,-1,-2677.7442,1576.0136)" stroke="black" stroke-width="4" fill="none" d="M2707.09 1528.53V1574.73"/>
            </g></g></g>
        </svg>"#).unwrap();
        let img = render_page(&path, 0, 2.0).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        // The vertical line runs along x = 29.35 from y = 1.3 to 47.5.
        assert_eq!(img.pixels[50 * img.size[0] + 59], egui::Color32::BLACK);
    }
}
