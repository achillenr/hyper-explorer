use eframe::egui;

/// Generates a crisp 64x64 RGBA icon for the window and taskbar.
pub fn create_app_icon() -> egui::IconData {
    let size = 64usize;
    let rgba = generate_icon_rgba(size);
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

pub fn generate_icon_rgba(size: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; size * size * 4];
    let s = size as f32;
    let center = s / 2.0;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let dx = (fx - center).abs();
            let dy = (fy - center).abs();

            // Rounded rectangle background
            let half = s * 0.45;
            let r = s * 0.22;
            let qx = (dx - (half - r)).max(0.0);
            let qy = (dy - (half - r)).max(0.0);
            let dist = (qx * qx + qy * qy).sqrt() - r;

            let idx = (y * size + x) * 4;
            if dist <= 0.0 {
                // Deep slate-blue gradient background
                let t = (fx + fy) / (2.0 * s);
                let mut bg_r = (18.0 + t * 14.0) as u8;
                let mut bg_g = (32.0 + t * 48.0) as u8;
                let mut bg_b = (68.0 + t * 90.0) as u8;

                // Subtle cyan border
                if dist > -2.2 {
                    bg_r = 56;
                    bg_g = 189;
                    bg_b = 248;
                }

                // Stylized lightning/folder glyph in bright cyan-white
                let nx = (fx - center) / s;
                let ny = (fy - center) / s;
                let in_bolt = (ny > -0.28
                    && ny < 0.04
                    && nx > (-0.06 - ny * 0.45)
                    && nx < (0.10 - ny * 0.45))
                    || ((-0.04..0.28).contains(&ny)
                        && nx > (-0.10 + (0.04 - ny) * 0.45)
                        && nx < (0.06 + (0.04 - ny) * 0.45));

                if in_bolt {
                    rgba[idx] = 224;
                    rgba[idx + 1] = 247;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = bg_r;
                    rgba[idx + 1] = bg_g;
                    rgba[idx + 2] = bg_b;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    rgba
}

/// Writes a valid Windows `.ico` file (64x64 32-bit BGRA) to `path`.
pub fn write_ico_file(path: &std::path::Path) -> std::io::Result<()> {
    let size = 64usize;
    let rgba = generate_icon_rgba(size);

    let mut out = Vec::with_capacity(6 + 16 + 40 + size * size * 4 + (size * size / 8));
    // ICONDIR header
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&1u16.to_le_bytes()); // count = 1

    let pixel_bytes = size * size * 4;
    let mask_bytes = (size * size) / 8;
    let image_size = 40 + pixel_bytes + mask_bytes;

    // ICONDIRENTRY
    out.push(size as u8); // width
    out.push(size as u8); // height
    out.push(0); // color count
    out.push(0); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bpp
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes()); // offset (6 + 16)

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression (BI_RGB)
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Bottom-up BGRA pixel data
    for y in (0..size).rev() {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            out.push(rgba[idx + 2]); // B
            out.push(rgba[idx + 1]); // G
            out.push(rgba[idx]); // R
            out.push(rgba[idx + 3]); // A
        }
    }

    // AND mask (all 0s since 32-bit alpha channel is used)
    out.resize(out.len() + mask_bytes, 0);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, out)
}
