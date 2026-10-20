# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Overview

A standalone, keyboard-driven viewer for quickly flipping through many PDFs and PNGs in one folder (or a set of glob patterns). Built with `eframe`/`egui` for the UI and `mupdf` for rendering. It watches files on disk and re-renders automatically when they change, which makes it useful as a live preview for PDFs that other tools regenerate.

## Commands

```bash
cargo run --release                           # view PDFs/PNGs in the current directory
cargo run --release -- /path/to/dir           # view PDFs/PNGs in a directory
cargo run --release -- 'out/*.pdf' 'a/{x,y}.pdf'  # glob/brace patterns (quote them so the shell doesn't expand them)
cargo build --release
cargo clippy
cargo run --release --bin profile             # mupdf render timing harness (benches/profile.rs)
cross build --release --target x86_64-pc-windows-gnu   # Windows cross-build (Cross.toml installs libclang for mupdf-sys)
```

There are no tests. `mupdf` builds MuPDF from source through `mupdf-sys`, so the first build is slow and needs clang/libclang installed.

`benches/profile.rs` is a regular binary, not a criterion bench. It has a hardcoded input directory (`dir` at the top of `main`) that you need to change before running it on another machine. Because of `default-run = "pdfviewer"` in Cargo.toml, a plain `cargo run` still starts the viewer.

## Architecture

All app code is in `src/main.rs`. It is one `PdfViewerApp` struct that implements `eframe::App`.

**Source modes.** `main` picks a `Source`. With no args, or a single argument that is an existing directory with no glob characters, it uses `Directory`. Anything else becomes `Patterns`. The app keeps the result as `directory: Option<PathBuf>` or `patterns: Option<Vec<String>>`, and only one of them is set at a time. Pattern mode runs a custom `expand_braces` step (the `glob` crate doesn't support `{a,b}`) before `glob::glob`, then canonicalizes and dedupes the paths. Opening a folder with Ctrl+O switches the app to directory mode. Favorites are stored in `.pdfviewer_favorites.json` inside the directory, or in the CWD in pattern mode.

**Per-frame loop** (`update`):
1. `check_file_changes`: polls mtimes every 1s, invalidates caches for changed files, and reloads the current file if it changed. It rescans the directory every 2s, but only in directory mode.
2. `handle_input`: gathers `Action`s inside the `ctx.input` closure, then applies them afterwards. This avoids borrowing `self` mutably while egui's input lock is held. Sidebar clicks use the same two-phase pattern through local flags.
3. `render_if_needed`: renders only when `needs_render` is set, and only after the zoom debounce (`zoom_dirty_since`, 120ms) has passed. Until then the old texture is drawn scaled by `display_scale / rendered_scale`, so zooming stays smooth.
4. Precache: `queue_precache` queues page 0 of the previous and next visible files. `process_precache` renders one item per frame and calls `request_repaint` until the queue is empty. When idle, the app repaints every 1s.

**Scale model.** `fit_scale` fits the page to the viewport width. `display_scale = fit_scale * zoom` is in egui points. `effective_scale = display_scale * pixels_per_point` is the pixel scale passed to mupdf, so HiDPI renders stay sharp. `pan` and `center_offset` are in points. `zoom_around` keeps the page point under the focal position fixed.

**Caching.**
- `RenderCache` is an LRU of `egui::ColorImage` (30 entries). Its key is `(path, page, scale rounded to 1/1000)`.
- `page_info_cache` stores page count and the bounds of page 0.
- Both caches are invalidated per path when an mtime changes. `refresh()` (R/F5) always clears them for the current file.
- `render_page` and `load_page_info` re-read the file and reopen the mupdf `Document` on every call. No documents are kept open. That keeps file-change handling simple, and `benches/profile.rs` exists to measure what it costs.

**File list.** `pdf_files` holds the sorted list (`SortMode`). `visible_indices()` applies the favorites-only flag and the text filter. File navigation (`switch_file`) and precaching both go through the visible list. Code that reorders `pdf_files` must look up `current_file_idx` again by path, as `sort_files` and `refresh` do.

The status bar shows the file's mtime as a local timestamp. It is computed by hand (`libc::localtime_r` for the UTC offset, plus `days_to_ymd`) so the project doesn't need a date-time crate. The offset is 0 on non-Unix platforms.

**File types.** `SUPPORTED_EXTENSIONS` lists the file types the app picks up (case-insensitive). Every type goes through the same mupdf `Document` path. `doc_magic` passes the file extension as the mupdf magic, so PNGs open with MuPDF's image handler as one-page documents. No other code needs to know the file type. To add another image format that MuPDF supports, add its extension to `SUPPORTED_EXTENSIONS`.

When you add or change a keyboard shortcut, update the `Action` enum, `handle_input`, and the shortcut table in the help window in `update`.
