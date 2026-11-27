use std::time::Instant;

fn main() {
    // Check what pixels_per_point would be
    println!("Note: fit-to-width renders at viewport_width * pixels_per_point resolution.");
    println!("On HiDPI (2x): 900px viewport → 1800px render. On 1x: 900px render.\n");
    let dir = "/home/pitchaya/foundation/jarvis/packages/sandboxes/reverse-drawing/CLAW_NX_output/1A012858_003";
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pdf"))
        .collect();
    files.sort();

    let viewport_w: f32 = 900.0;

    println!("=== PDF Performance Profile (fit-to-width) ===\n");

    // Get page bounds for each file
    println!("--- Page Info ---");
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        let doc = mupdf::Document::from_bytes(&bytes, "pdf").unwrap();
        let page = doc.load_page(0).unwrap();
        let bounds = page.bounds().unwrap();
        let pw = bounds.x1 - bounds.x0;
        let ph = bounds.y1 - bounds.y0;
        let fit_scale = viewport_w / pw;
        let render_w = (pw * fit_scale) as u32;
        let render_h = (ph * fit_scale) as u32;
        println!("  {:40} page={:.0}x{:.0}pts  fit_scale={:.3}  render={}x{}px",
            f.file_name().unwrap().to_string_lossy(), pw, ph, fit_scale, render_w, render_h);
    }

    // Render at fit-to-width scale
    println!("\n--- Render at fit-to-width (zoom=1.0) ---");
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        let doc = mupdf::Document::from_bytes(&bytes, "pdf").unwrap();
        let page = doc.load_page(0).unwrap();
        let bounds = page.bounds().unwrap();
        let scale = viewport_w / (bounds.x1 - bounds.x0);

        let t = Instant::now();
        let matrix = mupdf::Matrix::new_scale(scale, scale);
        let cs = mupdf::Colorspace::device_rgb();
        let pixmap = page.to_pixmap(&matrix, &cs, false, true).unwrap();
        let render_ms = t.elapsed().as_secs_f64() * 1000.0;

        let w = pixmap.width();
        let h = pixmap.height();
        let samples = pixmap.samples();
        let n = pixmap.n() as usize;

        let t2 = Instant::now();
        let _pixels: Vec<u32> = samples.chunks_exact(n)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255]))
            .collect();
        let convert_ms = t2.elapsed().as_secs_f64() * 1000.0;

        let mem_kb = (w as f64 * h as f64 * 4.0) / 1024.0;
        println!("  {:40} {}x{}  render={:6.2}ms  convert={:5.2}ms  mem={:.0}KB",
            f.file_name().unwrap().to_string_lossy(), w, h, render_ms, convert_ms, mem_kb);
    }

    // Full cold switch (read + parse + render + convert)
    println!("\n--- Full cold switch at fit-to-width ---");
    for f in &files {
        let t = Instant::now();
        let bytes = std::fs::read(f).unwrap();
        let doc = mupdf::Document::from_bytes(&bytes, "pdf").unwrap();
        let page = doc.load_page(0).unwrap();
        let bounds = page.bounds().unwrap();
        let scale = viewport_w / (bounds.x1 - bounds.x0);
        let matrix = mupdf::Matrix::new_scale(scale, scale);
        let cs = mupdf::Colorspace::device_rgb();
        let pixmap = page.to_pixmap(&matrix, &cs, false, true).unwrap();
        let n = pixmap.n() as usize;
        let samples = pixmap.samples();
        let _pixels: Vec<u32> = samples.chunks_exact(n)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255]))
            .collect();
        let total_ms = t.elapsed().as_secs_f64() * 1000.0;
        println!("  {:40} {:6.2} ms", f.file_name().unwrap().to_string_lossy(), total_ms);
    }

    // Rapid switching
    println!("\n--- Rapid switch (10x between file 0 and 1) ---");
    let t = Instant::now();
    for i in 0..10 {
        let f = if files.len() > 1 { &files[i % 2] } else { &files[0] };
        let bytes = std::fs::read(f).unwrap();
        let doc = mupdf::Document::from_bytes(&bytes, "pdf").unwrap();
        let page = doc.load_page(0).unwrap();
        let bounds = page.bounds().unwrap();
        let scale = viewport_w / (bounds.x1 - bounds.x0);
        let matrix = mupdf::Matrix::new_scale(scale, scale);
        let cs = mupdf::Colorspace::device_rgb();
        let pixmap = page.to_pixmap(&matrix, &cs, false, true).unwrap();
        let n = pixmap.n() as usize;
        let _pixels: Vec<u32> = pixmap.samples().chunks_exact(n)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255]))
            .collect();
    }
    let total = t.elapsed().as_secs_f64() * 1000.0;
    println!("  10 switches: {:.2} ms total ({:.2} ms/switch)", total, total / 10.0);

    // Zoom levels at fit-to-width base
    println!("\n--- Zoom levels (relative to fit-to-width) ---");
    let bytes = std::fs::read(&files[0]).unwrap();
    let doc = mupdf::Document::from_bytes(&bytes, "pdf").unwrap();
    let page = doc.load_page(0).unwrap();
    let bounds = page.bounds().unwrap();
    let base_scale = viewport_w / (bounds.x1 - bounds.x0);

    for zoom in [0.5, 1.0, 2.0, 3.0, 5.0, 8.0] {
        let scale = base_scale * zoom;
        let matrix = mupdf::Matrix::new_scale(scale, scale);
        let cs = mupdf::Colorspace::device_rgb();

        let t = Instant::now();
        let pixmap = page.to_pixmap(&matrix, &cs, false, true).unwrap();
        let render_ms = t.elapsed().as_secs_f64() * 1000.0;

        let w = pixmap.width();
        let h = pixmap.height();
        let mem_mb = (w as f64 * h as f64 * 4.0) / (1024.0 * 1024.0);
        println!("  zoom={:4.1}x  {}x{}  render={:7.2}ms  mem={:.1}MB",
            zoom, w, h, render_ms, mem_mb);
    }
}
