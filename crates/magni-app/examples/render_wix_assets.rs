use resvg::usvg;
use std::fs;
use std::path::{Path, PathBuf};
use tiny_skia::{Pixmap, Transform};

fn main() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");

    let mut opt = usvg::Options::default();
    opt.fontdb_mut().load_system_fonts();

    // 1. Render WiX banner (493x58, 24-bit BMP)
    render_svg_to_bmp24(
        &repo_root.join("wix/banner.svg"),
        &repo_root.join("wix/banner.bmp"),
        493,
        58,
        &opt,
    );

    // 2. Render WiX dialog (493x312, 24-bit BMP)
    render_svg_to_bmp24(
        &repo_root.join("wix/dialog.svg"),
        &repo_root.join("wix/dialog.bmp"),
        493,
        312,
        &opt,
    );

    // 3. Render assets/icon.ico (16, 32, 48, 256 px PNG-in-ICO) and assets/icon_64.png
    let icon_svg = fs::read(repo_root.join("assets/icon.svg")).expect("read assets/icon.svg");
    let icon_tree = usvg::Tree::from_data(&icon_svg, &opt).expect("parse assets/icon.svg");

    let icon_64 = render_svg_png(&icon_tree, 64);
    fs::write(repo_root.join("assets/icon_64.png"), &icon_64).expect("write icon_64.png");

    let ico_frames: Vec<(u32, Vec<u8>)> = [16u32, 32, 48, 256]
        .iter()
        .map(|&s| (s, render_svg_png(&icon_tree, s)))
        .collect();
    let ico_bytes = build_png_ico(&ico_frames);
    fs::write(repo_root.join("assets/icon.ico"), &ico_bytes).expect("write icon.ico");

    println!("Rendered wix/banner.bmp, wix/dialog.bmp, assets/icon.ico, assets/icon_64.png");
}

fn render_svg_to_bmp24(
    svg_path: &Path,
    bmp_path: &Path,
    width: u32,
    height: u32,
    opt: &usvg::Options,
) {
    let data = fs::read(svg_path).expect("read svg");
    let tree = usvg::Tree::from_data(&data, opt).expect("parse svg");

    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    // Fill opaque white background first so alpha blends cleanly onto white.
    pixmap.fill(tiny_skia::Color::WHITE);

    let src = tree.size();
    let sx = width as f32 / src.width();
    let sy = height as f32 / src.height();
    resvg::render(&tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());

    // Also write temporary preview PNG in target/ so we can inspect if desired.
    let bmp_bytes = encode_bmp24(width, height, pixmap.data());
    fs::write(bmp_path, bmp_bytes).expect("write bmp");
}

/// Encode premultiplied RGBA pixels into standard Windows 24-bit bottom-up BMP (BI_RGB).
fn encode_bmp24(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let row_raw = (width as usize) * 3;
    let row_stride = (row_raw + 3) & !3; // 4-byte aligned scanlines
    let pixel_bytes = row_stride * (height as usize);
    let file_size = 14 + 40 + pixel_bytes;

    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes()); // positive = bottom-up
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&24u16.to_le_bytes()); // 24 bpp
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes()); // 72 DPI X
    out.extend_from_slice(&2835i32.to_le_bytes()); // 72 DPI Y
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let pad = row_stride - row_raw;
    for y in (0..height as usize).rev() {
        let row_start = y * (width as usize) * 4;
        for x in 0..width as usize {
            let p = row_start + x * 4;
            let r = rgba[p];
            let g = rgba[p + 1];
            let b = rgba[p + 2];
            out.push(b);
            out.push(g);
            out.push(r);
        }
        for _ in 0..pad {
            out.push(0);
        }
    }
    out
}

fn render_svg_png(tree: &usvg::Tree, size: u32) -> Vec<u8> {
    let mut pixmap = Pixmap::new(size, size).expect("pixmap");
    let src = tree.size();
    let sx = size as f32 / src.width();
    let sy = size as f32 / src.height();
    resvg::render(tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());
    pixmap.encode_png().expect("encode png")
}

fn build_png_ico(frames: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = frames.len() as u16;
    let header_len = 6 + (frames.len() * 16);
    let total_payload: usize = frames.iter().map(|(_, p)| p.len()).sum();
    let mut out = Vec::with_capacity(header_len + total_payload);

    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (dim, png) in frames {
        let b_dim: u8 = if *dim >= 256 { 0 } else { *dim as u8 };
        out.push(b_dim);
        out.push(b_dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }

    for (_, png) in frames {
        out.extend_from_slice(png);
    }
    out
}
