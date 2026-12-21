//! Renders the macOS app icon (`.icns`) and the menu bar template image from
//! the application SVG, without any external tools.

use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow};
use resvg::{
    tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform},
    usvg,
};

/// Big Sur+ macOS icon template proportions, in a 1024 canvas.
const CANVAS: f32 = 1024.0;
/// The white rounded-square background, inset 100px so the Dock and Finder
/// render it at the same visual size as other first-party apps.
const SQUIRCLE: f32 = 824.0;
/// The artwork inside the squircle, with a generous margin.
const CONTENT: f32 = 560.0;
/// ~22.5% of the squircle, the characteristic curvature.
const RADIUS: f32 = 185.0;

/// Edge length of the menu bar template image (22pt @2x).
const MENUBAR_SIZE: u32 = 44;

/// The images that make up the `.icns` file: OSType and pixel size.
const ICNS_ENTRIES: &[(&[u8; 4], u32)] = &[
    (b"icp4", 16),
    (b"ic11", 32),
    (b"icp5", 32),
    (b"ic12", 64),
    (b"ic07", 128),
    (b"ic13", 256),
    (b"ic08", 256),
    (b"ic14", 512),
    (b"ic09", 512),
    (b"ic10", 1024),
];

/// Writes `icns` and, next to it, `menubar-template.png`.
pub fn make(svg: &Path, icns: &Path) -> Result<()> {
    let tree = load_svg(svg)?;

    let mut entries = Vec::with_capacity(ICNS_ENTRIES.len());
    for &(kind, size) in ICNS_ENTRIES {
        let png = render_icon(&tree, size)?
            .encode_png()
            .context("encoding icon PNG")?;
        entries.push((kind, png));
    }

    let out_dir = icns.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;

    fs::write(icns, encode_icns(&entries))
        .with_context(|| format!("writing {}", icns.display()))?;
    println!("Wrote {}", icns.display());

    let menubar = out_dir.join("menubar-template.png");
    let png = render_menubar_template(&tree)?
        .encode_png()
        .context("encoding menu bar PNG")?;
    fs::write(&menubar, png).with_context(|| format!("writing {}", menubar.display()))?;
    println!("Wrote {}", menubar.display());

    Ok(())
}

fn load_svg(svg: &Path) -> Result<usvg::Tree> {
    let data = fs::read(svg).with_context(|| format!("reading {}", svg.display()))?;
    let options = usvg::Options {
        resources_dir: svg.parent().map(Path::to_path_buf),
        ..Default::default()
    };
    usvg::Tree::from_data(&data, &options, &Default::default())
        .with_context(|| format!("parsing {}", svg.display()))
}

fn new_pixmap(size: u32) -> Result<Pixmap> {
    Pixmap::new(size, size).ok_or_else(|| anyhow!("invalid pixmap size {size}"))
}

/// Transform that fits the SVG into a `size` square at (`x`, `y`), keeping
/// its aspect ratio and centering it.
fn fit(tree: &usvg::Tree, x: f32, y: f32, size: f32) -> Transform {
    let svg = tree.size();
    let scale = (size / svg.width()).min(size / svg.height());
    let dx = x + (size - svg.width() * scale) / 2.0;
    let dy = y + (size - svg.height() * scale) / 2.0;
    Transform::from_scale(scale, scale).post_translate(dx, dy)
}

/// Renders the full icon at `size` pixels. Every size is rendered from the
/// vector sources rather than downscaled from a master, so all sizes share
/// the same squircle proportions.
fn render_icon(tree: &usvg::Tree, size: u32) -> Result<Pixmap> {
    let mut pixmap = new_pixmap(size)?;
    let scale = Transform::from_scale(size as f32 / CANVAS, size as f32 / CANVAS);

    let offset = (CANVAS - SQUIRCLE) / 2.0;
    let background = rounded_rect(offset, offset, SQUIRCLE, SQUIRCLE, RADIUS)?;
    let mut paint = Paint::default();
    paint.set_color_rgba8(0xff, 0xff, 0xff, 0xff);
    paint.anti_alias = true;
    pixmap.fill_path(&background, &paint, FillRule::Winding, scale, None);

    let offset = (CANVAS - CONTENT) / 2.0;
    let artwork = fit(tree, offset, offset, CONTENT).post_concat(scale);
    resvg::render(tree, artwork, &mut pixmap.as_mut());

    Ok(pixmap)
}

/// Renders the artwork as a black silhouette, keeping only its alpha.
/// `NSStatusBarButton` tints template images to match the menu bar in light
/// and dark mode.
fn render_menubar_template(tree: &usvg::Tree) -> Result<Pixmap> {
    let mut pixmap = new_pixmap(MENUBAR_SIZE)?;
    resvg::render(
        tree,
        fit(tree, 0.0, 0.0, MENUBAR_SIZE as f32),
        &mut pixmap.as_mut(),
    );
    // Pixels are premultiplied, so black with any alpha is still valid.
    for pixel in pixmap.data_mut().as_chunks_mut::<4>().0 {
        pixel[..3].fill(0);
    }
    Ok(pixmap)
}

/// A rounded rectangle, with the corners approximated by cubic Béziers.
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Result<resvg::tiny_skia::Path> {
    // Control point distance for a quarter circle.
    let k = r * 0.552_284_8;
    let (right, bottom) = (x + w, y + h);

    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(right - r, y);
    pb.cubic_to(right - r + k, y, right, y + r - k, right, y + r);
    pb.line_to(right, bottom - r);
    pb.cubic_to(
        right,
        bottom - r + k,
        right - r + k,
        bottom,
        right - r,
        bottom,
    );
    pb.line_to(x + r, bottom);
    pb.cubic_to(x + r - k, bottom, x, bottom - r + k, x, bottom - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();

    pb.finish()
        .ok_or_else(|| anyhow!("invalid rounded rectangle"))
}

/// Encodes an `.icns` container: a header followed by (type, length, PNG)
/// entries, all lengths big-endian and including their own 8-byte header.
fn encode_icns(entries: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let body_len: usize = entries.iter().map(|(_, png)| png.len() + 8).sum();
    let mut out = Vec::with_capacity(body_len + 8);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&icns_len(body_len + 8));
    for (kind, png) in entries {
        out.extend_from_slice(*kind);
        out.extend_from_slice(&icns_len(png.len() + 8));
        out.extend_from_slice(png);
    }
    out
}

fn icns_len(len: usize) -> [u8; 4] {
    u32::try_from(len)
        .expect("icns entries are far smaller than 4 GiB")
        .to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icns_layout() {
        let icns = encode_icns(&[(b"icp4", vec![1, 2, 3]), (b"ic10", vec![4])]);
        assert_eq!(
            icns,
            [
                b"icns".as_slice(),
                &[0, 0, 0, 28],
                b"icp4",
                &[0, 0, 0, 11],
                &[1, 2, 3],
                b"ic10",
                &[0, 0, 0, 9],
                &[4],
            ]
            .concat()
        );
    }

    #[test]
    fn renders_app_svg() {
        let svg = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../lan-mouse-gtk/resources/de.feschber.LanMouse.svg");
        let tree = load_svg(&svg).unwrap();

        let icon = render_icon(&tree, 1024).unwrap();
        let alpha = |x: u32, y: u32| icon.pixel(x, y).unwrap().alpha();
        // Transparent padding outside the squircle, opaque background inside.
        assert_eq!(alpha(50, 512), 0);
        assert_eq!(alpha(120, 512), 255);
        // Rounded corner: the squircle's bounding box corner stays empty.
        assert_eq!(alpha(101, 101), 0);

        let menubar = render_menubar_template(&tree).unwrap();
        assert!(menubar.pixels().iter().any(|p| p.alpha() > 0));
        assert!(
            menubar
                .pixels()
                .iter()
                .all(|p| p.red() == 0 && p.green() == 0 && p.blue() == 0)
        );
    }
}
