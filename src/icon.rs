use cpui::Bitmap;
use std::path::Path;

/// Renders a crisp 64x64 RGBA macOS-style desktop console icon (rounded blue gradient tile
/// with minimalist monitor bezel, subtle screen highlight, and stand).
pub fn render_rgba(size: u32) -> Vec<u8> {
    let s = size as f32;
    let mut buf = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        for x in 0..size {
            let fx = (x as f32 + 0.5) / s;
            let fy = (y as f32 + 0.5) / s;

            // Outer rounded-square squircle SDF
            let pad = 0.06;
            let rad = 0.22;
            let cx = (fx - 0.5).abs() - (0.5 - pad - rad);
            let cy = (fy - 0.5).abs() - (0.5 - pad - rad);
            let d_outer = (cx.max(0.0).hypot(cy.max(0.0))) + cx.max(cy).min(0.0) - rad;
            let aa = 1.2 / s;
            let tile_alpha = ((0.0 - d_outer) / aa + 0.5).clamp(0.0, 1.0);

            if tile_alpha <= 0.0 {
                continue;
            }

            // Deep Apple-blue to indigo-cyan vertical/diagonal gradient
            let t = (fy * 0.8 + fx * 0.2).clamp(0.0, 1.0);
            let mut r = 30.0 + (20.0 - 30.0) * t;
            let mut g = 136.0 + (78.0 - 136.0) * t;
            let mut b = 248.0 + (216.0 - 248.0) * t;

            // Subtle top gloss highlight
            let gloss = (1.0 - fy * 2.1).clamp(0.0, 1.0) * 26.0;
            r = (r + gloss).min(255.0);
            g = (g + gloss).min(255.0);
            b = (b + gloss).min(255.0);

            // Monitor bezel (white rounded rect)
            let mx = (fx - 0.5).abs() - 0.23;
            let my = (fy - 0.44).abs() - 0.145;
            let d_mon = (mx.max(0.0).hypot(my.max(0.0))) + mx.max(my).min(0.0) - 0.06;
            let mon_alpha = ((0.0 - d_mon) / aa + 0.5).clamp(0.0, 1.0);

            // Inner dark glass display
            let ix = (fx - 0.5).abs() - 0.20;
            let iy = (fy - 0.44).abs() - 0.115;
            let d_inner = (ix.max(0.0).hypot(iy.max(0.0))) + ix.max(iy).min(0.0) - 0.035;
            let inner_alpha = ((0.0 - d_inner) / aa + 0.5).clamp(0.0, 1.0);

            // Monitor stand neck + base
            let in_neck = (fx - 0.5).abs() < 0.045 && fy > 0.635 && fy < 0.725;
            let bx = (fx - 0.5).abs() - 0.11;
            let by = (fy - 0.745).abs() - 0.008;
            let d_base = (bx.max(0.0).hypot(by.max(0.0))) + bx.max(by).min(0.0) - 0.02;
            let stand_alpha = if in_neck {
                1.0
            } else {
                ((0.0 - d_base) / aa + 0.5).clamp(0.0, 1.0)
            };

            let white_alpha = mon_alpha.max(stand_alpha * 0.92);
            r = r * (1.0 - white_alpha) + 248.0 * white_alpha;
            g = g * (1.0 - white_alpha) + 251.0 * white_alpha;
            b = b * (1.0 - white_alpha) + 255.0 * white_alpha;

            if inner_alpha > 0.0 {
                // Dark slate-blue screen with soft aurora accent
                let st = ((fx - 0.25) * 1.4 + (fy - 0.28) * 1.2).clamp(0.0, 1.0);
                let sr = 18.0 + 28.0 * st;
                let sg = 32.0 + 96.0 * (1.0 - (st - 0.5).abs() * 1.6).max(0.0);
                let sb = 64.0 + 130.0 * st;
                r = r * (1.0 - inner_alpha) + sr * inner_alpha;
                g = g * (1.0 - inner_alpha) + sg * inner_alpha;
                b = b * (1.0 - inner_alpha) + sb * inner_alpha;

                // Small green active indicator dot + terminal prompt glyph inside screen
                let dot_d = (fx - 0.34).hypot(fy - 0.36) - 0.022;
                let dot_a = ((0.0 - dot_d) / aa + 0.5).clamp(0.0, 1.0);
                if dot_a > 0.0 {
                    r = r * (1.0 - dot_a) + 74.0 * dot_a;
                    g = g * (1.0 - dot_a) + 222.0 * dot_a;
                    b = b * (1.0 - dot_a) + 128.0 * dot_a;
                }

                // Subtle white chevron + bar (control console cue)
                let bar = (fy - 0.50).abs() < 0.015 && fx > 0.44 && fx < 0.65;
                if bar {
                    r = r * 0.2 + 235.0 * 0.8;
                    g = g * 0.2 + 245.0 * 0.8;
                    b = b * 0.2 + 255.0 * 0.8;
                }
            }

            let idx = ((y * size + x) * 4) as usize;
            buf[idx] = r.round().clamp(0.0, 255.0) as u8;
            buf[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            buf[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            buf[idx + 3] = (tile_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    buf
}

pub fn app_bitmap() -> Option<Bitmap> {
    Bitmap::from_rgba(64, 64, render_rgba(64))
}

/// Renders a 32x32 tray icon bitmap with an optional bright green active badge when a VM runs.
pub fn tray_bitmap(running: bool) -> Bitmap {
    let size = 32u32;
    let mut rgba = render_rgba(size);
    if running {
        let s = size as f32;
        let aa = 1.1 / s;
        let cx = 0.78f32;
        let cy = 0.78f32;
        for y in 0..size {
            for x in 0..size {
                let fx = (x as f32 + 0.5) / s;
                let fy = (y as f32 + 0.5) / s;
                let dist = (fx - cx).hypot(fy - cy);
                let ring_a = ((0.20 - dist) / aa + 0.5).clamp(0.0, 1.0);
                if ring_a <= 0.0 {
                    continue;
                }
                let dot_a = ((0.145 - dist) / aa + 0.5).clamp(0.0, 1.0);
                let idx = ((y * size + x) * 4) as usize;
                let dst_a = rgba[idx + 3] as f32 / 255.0;
                let mut r = rgba[idx] as f32;
                let mut g = rgba[idx + 1] as f32;
                let mut b = rgba[idx + 2] as f32;
                // Dark outline ring for crisp contrast on light/dark Windows taskbars
                r = r * (1.0 - ring_a) + 15.0 * ring_a;
                g = g * (1.0 - ring_a) + 23.0 * ring_a;
                b = b * (1.0 - ring_a) + 42.0 * ring_a;
                // Emerald green running badge
                r = r * (1.0 - dot_a) + 34.0 * dot_a;
                g = g * (1.0 - dot_a) + 197.0 * dot_a;
                b = b * (1.0 - dot_a) + 94.0 * dot_a;
                let out_a = dst_a.max(ring_a);
                rgba[idx] = r.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Bitmap::from_rgba(size, size, rgba).expect("valid 32x32 RGBA bitmap")
}

/// Writes a standard uncompressed 32-bit BGRA Windows `.ico` file (64x64) for desktop shortcuts.
pub fn write_ico(path: &Path) -> std::io::Result<()> {
    let size: u32 = 64;
    let rgba = render_rgba(size);
    let xor_len = (size * size * 4) as usize;
    let and_row_bytes = (((size + 31) / 32) * 4) as usize;
    let and_len = and_row_bytes * size as usize;
    let dib_header_len = 40usize;
    let image_bytes = dib_header_len + xor_len + and_len;

    let mut out = Vec::with_capacity(6 + 16 + image_bytes);
    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&1u16.to_le_bytes()); // count = 1
    // ICONDIRENTRY
    out.push(size as u8);
    out.push(size as u8);
    out.push(0); // color count
    out.push(0); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bit count
    out.extend_from_slice(&(image_bytes as u32).to_le_bytes());
    out.extend_from_slice(&(22u32).to_le_bytes()); // offset = 6 + 16

    // BITMAPINFOHEADER (height = 2 * size for XOR + AND masks)
    out.extend_from_slice(&(dib_header_len as u32).to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bpp
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(xor_len as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-up BGRA pixels
    for y in (0..size).rev() {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            out.push(rgba[idx + 2]); // B
            out.push(rgba[idx + 1]); // G
            out.push(rgba[idx]); // R
            out.push(rgba[idx + 3]); // A
        }
    }

    // AND mask (all 0 since alpha channel handles transparency)
    out.resize(out.len() + and_len, 0);

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, out)
}
