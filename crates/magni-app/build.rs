use resvg::usvg;
use std::env;
use std::f32::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use tiny_skia::{
    Color, FillRule, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let svg_path = manifest_dir.join("../../assets/icon.svg");
    println!("cargo:rerun-if-changed={}", svg_path.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let svg_data = fs::read(&svg_path).expect("failed reading assets/icon.svg");
    let tree = usvg::Tree::from_data(&svg_data, &usvg::Options::default())
        .expect("failed parsing assets/icon.svg");

    // 1. Render crisp 128x128 multicolor PNG for the in-app top-left logo.
    let logo_png = render_svg_png(&tree, 128);
    fs::write(out_dir.join("logo.png"), &logo_png).expect("failed writing logo.png");

    // 2. Render multi-resolution Windows ICO (16, 32, 48, 256 px PNG-in-ICO) and embed as resource ID 1
    //    so Windows Explorer, taskbar, Alt+Tab, and GPUI's `LoadImageW(..., 1, IMAGE_ICON)` display it.
    let ico_sizes: [u32; 4] = [16, 32, 48, 256];
    let png_frames: Vec<(u32, Vec<u8>)> = ico_sizes
        .iter()
        .map(|&s| (s, render_svg_png(&tree, s)))
        .collect();

    let ico_bytes = build_png_ico(&png_frames);
    let ico_path = out_dir.join("icon.ico");
    fs::write(&ico_path, &ico_bytes).expect("failed writing icon.ico");

    // 3. Render 32x32 BGRA frames for Windows System Tray:
    //    - `tray_idle.bgra`: crisp full-size MyMagni icon
    //    - `tray_anim_0..7.bgra`: 8-frame rotating cyan orbital progress ring around the MyMagni icon
    let idle_pm = render_svg_pixmap(&tree, 32, 1.0);
    fs::write(out_dir.join("tray_idle.bgra"), rgba_to_bgra(idle_pm.data()))
        .expect("failed writing tray_idle.bgra");

    for frame in 0..8usize {
        let pm = render_tray_anim_frame(&tree, 32, frame, 8);
        fs::write(
            out_dir.join(format!("tray_anim_{frame}.bgra")),
            rgba_to_bgra(pm.data()),
        )
        .expect("failed writing tray animation frame");
    }

    #[cfg(target_os = "windows")]
    embed_windows_icon(&out_dir, &ico_path);
}

fn render_svg_pixmap(tree: &usvg::Tree, size: u32, inset_scale: f32) -> Pixmap {
    let mut pixmap = Pixmap::new(size, size).expect("pixmap allocation failed");
    let src_size = tree.size();
    let target = (size as f32) * inset_scale;
    let offset = ((size as f32) - target) * 0.5;
    let sx = target / src_size.width();
    let sy = target / src_size.height();
    let transform = Transform::from_scale(sx, sy).post_translate(offset, offset);
    resvg::render(tree, transform, &mut pixmap.as_mut());
    pixmap
}

fn render_svg_png(tree: &usvg::Tree, size: u32) -> Vec<u8> {
    let pixmap = render_svg_pixmap(tree, size, 1.0);
    pixmap.encode_png().expect("png encoding failed")
}

/// Render a 32x32 animated tray icon frame: inset MyMagni icon + glowing rotating orbital arc.
fn render_tray_anim_frame(tree: &usvg::Tree, size: u32, frame: usize, total_frames: usize) -> Pixmap {
    let mut pixmap = render_svg_pixmap(tree, size, 0.68);
    let c = (size as f32) * 0.5;
    let r = (size as f32) * 0.43; // ~13.76 px radius on 32x32 canvas

    // Subtle dark-blue outer track ring so the bright orbital sweep pops on both light and dark taskbars.
    let mut track_pb = PathBuilder::new();
    track_pb.push_circle(c, c, r);
    if let Some(track_path) = track_pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(15, 23, 42, 175));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: 3.4,
            ..Stroke::default()
        };
        pixmap.stroke_path(&track_path, &paint, &stroke, Transform::identity(), None);
    }

    // Rotating glowing cyan-blue comet tail (drawn in 10 fading segments for a smooth gradient trail).
    let head_angle = -std::f32::consts::FRAC_PI_2 + TAU * (frame as f32 / total_frames as f32);
    let arc_span = TAU * 0.42; // ~150 degree sweep
    let segments = 10usize;

    for seg in 0..segments {
        let t0 = seg as f32 / segments as f32;
        let t1 = (seg + 1) as f32 / segments as f32;
        let a0 = head_angle - arc_span * (1.0 - t0);
        let a1 = head_angle - arc_span * (1.0 - t1);

        let mut pb = PathBuilder::new();
        pb.move_to(c + r * a0.cos(), c + r * a0.sin());
        let am = (a0 + a1) * 0.5;
        pb.quad_to(
            c + (r / ((a1 - a0) * 0.5).cos()) * am.cos(),
            c + (r / ((a1 - a0) * 0.5).cos()) * am.sin(),
            c + r * a1.cos(),
            c + r * a1.sin(),
        );
        if let Some(seg_path) = pb.finish() {
            let intensity = 0.20 + 0.80 * t1;
            let red = (56.0 + 140.0 * t1 * t1).min(255.0) as u8;
            let green = (189.0 + 55.0 * t1).min(255.0) as u8;
            let blue = 255u8;
            let alpha = (255.0 * intensity) as u8;

            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(red, green, blue, alpha));
            paint.anti_alias = true;
            let stroke = Stroke {
                width: 2.2 + 1.1 * t1,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pixmap.stroke_path(&seg_path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // Bright comet head dot at the leading tip.
    let hx = c + r * head_angle.cos();
    let hy = c + r * head_angle.sin();
    let mut dot_pb = PathBuilder::new();
    dot_pb.push_circle(hx, hy, 2.2);
    if let Some(dot_path) = dot_pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(224, 242, 254, 255));
        paint.anti_alias = true;
        pixmap.fill_path(
            &dot_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    pixmap
}

fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.push(px[2]); // B
        out.push(px[1]); // G
        out.push(px[0]); // R
        out.push(px[3]); // A (already premultiplied by tiny-skia)
    }
    out
}

/// Pack PNG frames into a standard Windows `.ico` container (supported natively since Windows Vista).
fn build_png_ico(frames: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = frames.len() as u16;
    let header_len = 6 + (frames.len() * 16);
    let total_payload: usize = frames.iter().map(|(_, p)| p.len()).sum();
    let mut out = Vec::with_capacity(header_len + total_payload);

    // ICONDIR header: reserved=0, type=1 (ICO), count
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (dim, png) in frames {
        let b_dim: u8 = if *dim >= 256 { 0 } else { *dim as u8 };
        out.push(b_dim); // width
        out.push(b_dim); // height
        out.push(0); // palette count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes()); // image data size
        out.extend_from_slice(&offset.to_le_bytes()); // offset from start of file
        offset += png.len() as u32;
    }

    for (_, png) in frames {
        out.extend_from_slice(png);
    }
    out
}

#[cfg(target_os = "windows")]
fn embed_windows_icon(out_dir: &Path, ico_path: &Path) {
    let rc_path = out_dir.join("app.rc");
    // Use forward slashes in `.rc` so rc.exe / windres handles escaping cleanly.
    let ico_escaped = ico_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 ICON \"{ico_escaped}\"\n");
    fs::write(&rc_path, rc_content).expect("failed writing app.rc");
    let _ = embed_resource::compile(&rc_path, embed_resource::NONE);
}
