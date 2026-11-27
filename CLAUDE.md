# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Overview

A standalone, keyboard-driven viewer for quickly flipping through many PDFs, PNGs and SVGs in one folder (or a set of glob patterns). Built with `eframe`/`egui` for the UI and `mupdf` for rendering. It watches files on disk and re-renders automatically when they change, which makes it useful as a live preview for PDFs that other tools regenerate.

## Commands

```bash
cargo run --release                           # view PDFs/PNGs/SVGs in the current directory
cargo run --release -- /path/to/dir           # view PDFs/PNGs/SVGs in a directory
cargo run --release -- 'out/*.pdf' 'a/{x,y}.pdf'  # glob/brace patterns (quote them so the shell doesn't expand them)
cargo build --release
cargo clippy
cargo test --release                          # SVG rendering regression tests (end of src/main.rs)
cargo run --release --bin profile             # mupdf render timing harness (benches/profile.rs)
cross build --release --target x86_64-pc-windows-gnu   # Windows cross-build (Cross.toml installs libclang for mupdf-sys)
```

`mupdf` builds MuPDF from source through `mupdf-sys`, so the first build is slow and needs clang/libclang installed.

`benches/profile.rs` is a regular binary, not a criterion bench. It has a hardcoded input directory (`dir` at the top of `main`) that you need to change before running it on another machine. Because of `default-run = "pdfviewer"` in Cargo.toml, a plain `cargo run` still starts the viewer.

## Architecture

All app code is in `src/main.rs`. It is one `PdfViewerApp` struct that implements `eframe::App`.

**Source modes.** `main` picks a `Source`. With no args, or a single argument that is an existing directory with no glob characters, it uses `Directory`. Anything else becomes `Patterns`. The app keeps the result as `directory: Option<PathBuf>` or `patterns: Option<Vec<String>>`, and only one of them is set at a time. Pattern mode runs a custom `expand_braces` step (the `glob` crate doesn't support `{a,b}`) before `glob::glob`, then canonicalizes and dedupes the paths. Opening a folder with Ctrl+O switches the app to directory mode. Favorites are stored in `.pdfviewer_favorites.json` inside the directory, or in the CWD in pattern mode.

**Per-frame loop** (`update`):
1. `check_file_changes`: polls mtimes every 1s, invalidates caches for changed files, and reloads the current file if it changed. It rescans the directory every 2s, but only in directory mode.
2. `handle_input`: gathers `Action`s inside the `ctx.input` closure, then applies them afterwards. This avoids borrowing `self` mutably while egui's input lock is held. Sidebar clicks use the same two-phase pattern through local flags.
3. `render_if_needed`: renders only when `needs_render` is set, and only after the zoom debounce (`zoom_dirty_since`, 120ms) has passed. Until then the old texture is drawn scaled by `display_scale / rendered_scale`, so zooming stays smooth.
4. Precache: `queue_precache` queues the sheets before and after the current one, plus page 0 of the previous and next visible files. `precache_scale_for` must produce the same scale as `effective_scale`, or the cache key never matches. `process_precache` renders one item per frame and calls `request_repaint` until the queue is empty. When idle, the app repaints every 1s.

**Scale model.** `fit_scale` fits the page to the viewport width. `display_scale = fit_scale * zoom` is in egui points. `effective_scale = display_scale * pixels_per_point` is the pixel scale passed to mupdf, so HiDPI renders stay sharp. `pan` and `center_offset` are in points. `zoom_around` keeps the page point under the focal position fixed.

**Caching.**
- `RenderCache` is an LRU of `egui::ColorImage` (30 entries). Its key is `(path, page, scale rounded to 1/1000)`.
- `page_info_cache` stores the size of every page (`PageInfo::page_bounds`). Sheets in one PDF can differ in size and orientation, so `fit_scale` uses the current sheet's bounds (`page_bounds`, refreshed from `sheet_bounds` by `go_to_page`).
- Both caches are invalidated per path when an mtime changes. `refresh()` (R/F5) always clears them for the current file.
- `render_page` and `load_page_info` re-read the file and reopen the mupdf `Document` on every call. No documents are kept open. That keeps file-change handling simple, and `benches/profile.rs` exists to measure what it costs.

**File list.** `pdf_files` holds the sorted list (`SortMode`). `visible_indices()` applies the favorites-only flag and the text filter. File navigation (`switch_file`) and precaching both go through the visible list. Code that reorders `pdf_files` must look up `current_file_idx` again by path, as `sort_files` and `refresh` do.

The status bar shows the file's mtime as a local timestamp. It is computed by hand (`libc::localtime_r` for the UTC offset, plus `days_to_ymd`) so the project doesn't need a date-time crate. The offset is 0 on non-Unix platforms.

**File types.** `SUPPORTED_EXTENSIONS` lists the file types the app picks up (case-insensitive). PDF and PNG go through mupdf: `doc_magic` passes the file extension as the mupdf magic, so PNGs open with MuPDF's image handler as one-page documents. SVGs are routed to resvg in `load_page_info`/`render_page` (`load_svg`, `render_svg`) because MuPDF's SVG handler ignores `clip-path` and the `x`/`y` of nested `<svg>`, which scrambles CAD exports. No other code needs to know the file type. To add another image format that MuPDF supports, add its extension to `SUPPORTED_EXTENSIONS`.

resvg is pinned to a git commit in Cargo.toml because the released 0.50.0 drops content under three or more nested clip groups (linebender/resvg#1238). Move back to a crates.io release once one newer than 0.50.0 ships; `svg_deeply_nested_clips_keep_content` checks the fix is still there.

All page changes go through `go_to_page`, which updates the sheet bounds, resets pan, re-queues precache and scrolls the sidebar sheet list. The sheet list only appears when a file has more than one page. Switching files deliberately keeps `current_page` (clamped to the new file's last page in `load_current_file`), so you can compare the same sheet across files. Only opening a new folder resets it to 0.

When you add or change a keyboard shortcut, update the `Action` enum, `handle_input`, and the shortcut table in the help window in `update`.
