//! Generates the macOS app icon, the menu bar template image and the Windows
//! icon from the application SVG, without any external tools.

use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow};
use ico::{IconDir, IconDirEntry, IconImage, ResourceType};
use resvg::{
    tiny_skia::{Pixmap, Transform},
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

/// Edge length of the logo in the window of the Windows setup, which shows it
/// at 64px and scales it with the display.
const SETUP_LOGO_SIZE: u32 = 256;

/// Edge lengths of the images in the Windows icon.
const ICO_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// Writes the macOS icon to `out` and, next to it, `menubar-template.png`.
/// cargo-bundle converts the icon to `.icns`.
pub fn make(svg: &Path, out: &Path) -> Result<()> {
    let source = fs::read_to_string(svg).with_context(|| format!("reading {}", svg.display()))?;
    let tree = parse_svg(&source).with_context(|| format!("parsing {}", svg.display()))?;

    let out_dir = out.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;

    fs::write(out, macos_svg(&source, &tree)?)
        .with_context(|| format!("writing {}", out.display()))?;
    println!("Wrote {}", out.display());

    let menubar = out_dir.join("menubar-template.png");
    let png = render_menubar_template(&tree)?
        .encode_png()
        .context("encoding menu bar PNG")?;
    fs::write(&menubar, png).with_context(|| format!("writing {}", menubar.display()))?;
    println!("Wrote {}", menubar.display());

    Ok(())
}

/// Writes the Windows icon to `out` and the logo of the setup to `logo`.
pub fn make_windows(svg: &Path, out: &Path, logo: &Path) -> Result<()> {
    let source = fs::read_to_string(svg).with_context(|| format!("reading {}", svg.display()))?;
    let tree = parse_svg(&source).with_context(|| format!("parsing {}", svg.display()))?;

    let out_dir = out.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
    let mut icon = Vec::new();
    windows_icon(&tree)?
        .write(&mut icon)
        .context("encoding icon")?;
    // Writing it unconditionally would rebuild the executable every time.
    if fs::read(out).ok().as_ref() != Some(&icon) {
        fs::write(out, icon).with_context(|| format!("writing {}", out.display()))?;
        println!("Wrote {}", out.display());
    }

    let png = render(&tree, SETUP_LOGO_SIZE)?
        .encode_png()
        .context("encoding setup logo")?;
    fs::write(logo, png).with_context(|| format!("writing {}", logo.display()))?;
    println!("Wrote {}", logo.display());
    Ok(())
}

fn windows_icon(tree: &usvg::Tree) -> Result<IconDir> {
    let mut icon = IconDir::new(ResourceType::Icon);
    for size in ICO_SIZES {
        let rgba = render(tree, size)?.take_demultiplied();
        let image = IconImage::from_rgba_data(size, size, rgba);
        icon.add_entry(IconDirEntry::encode(&image).context("encoding icon")?);
    }
    Ok(icon)
}

/// Renders the artwork into a square with edge length `size`.
fn render(tree: &usvg::Tree, size: u32) -> Result<Pixmap> {
    let mut pixmap =
        Pixmap::new(size, size).ok_or_else(|| anyhow!("invalid pixmap size {size}"))?;
    let (scale, dx, dy) = fit(tree, 0.0, size as f32);
    resvg::render(
        tree,
        Transform::from_scale(scale, scale).post_translate(dx, dy),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap)
}

fn parse_svg(source: &str) -> Result<usvg::Tree> {
    Ok(usvg::Tree::from_str(
        source,
        &Default::default(),
        &Default::default(),
    )?)
}

/// Scale and offsets that fit the SVG into a `size` square at (`origin`,
/// `origin`), keeping its aspect ratio and centering it.
fn fit(tree: &usvg::Tree, origin: f32, size: f32) -> (f32, f32, f32) {
    let svg = tree.size();
    let scale = (size / svg.width()).min(size / svg.height());
    let dx = origin + (size - svg.width() * scale) / 2.0;
    let dy = origin + (size - svg.height() * scale) / 2.0;
    (scale, dx, dy)
}

/// Embeds the artwork `source` (parsed as `tree`) in an SVG that puts it on
/// the macOS icon background.
fn macos_svg(source: &str, tree: &usvg::Tree) -> Result<String> {
    // The XML declaration is only allowed at the start of a document.
    let start = source.find("<svg").context("no <svg> element")?;
    let artwork = source[start..].trim_end();

    let inset = (CANVAS - SQUIRCLE) / 2.0;
    let (scale, dx, dy) = fit(tree, (CANVAS - CONTENT) / 2.0, CONTENT);
    Ok(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{CANVAS}" height="{CANVAS}">
<rect x="{inset}" y="{inset}" width="{SQUIRCLE}" height="{SQUIRCLE}" rx="{RADIUS}" fill="#ffffff"/>
<g transform="translate({dx} {dy}) scale({scale})">
{artwork}
</g>
</svg>
"##
    ))
}

/// Renders the artwork as a black silhouette, keeping only its alpha.
/// `NSStatusBarButton` tints template images to match the menu bar in light
/// and dark mode.
fn render_menubar_template(tree: &usvg::Tree) -> Result<Pixmap> {
    let mut pixmap = render(tree, MENUBAR_SIZE)?;
    // Pixels are premultiplied, so black with any alpha is still valid.
    for pixel in pixmap.data_mut().as_chunks_mut::<4>().0 {
        pixel[..3].fill(0);
    }
    Ok(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP_SVG: &str = include_str!("../../lan-mouse-gtk/resources/de.feschber.LanMouse.svg");

    #[test]
    fn macos_icon() {
        let svg = macos_svg(APP_SVG, &parse_svg(APP_SVG).unwrap()).unwrap();
        let tree = parse_svg(&svg).unwrap();
        assert_eq!(
            (tree.size().width(), tree.size().height()),
            (CANVAS, CANVAS)
        );

        let mut icon = Pixmap::new(1024, 1024).unwrap();
        resvg::render(&tree, Transform::identity(), &mut icon.as_mut());
        let alpha = |x: u32, y: u32| icon.pixel(x, y).unwrap().alpha();
        // Transparent padding outside the squircle, opaque background inside.
        assert_eq!(alpha(50, 512), 0);
        assert_eq!(alpha(120, 512), 255);
        // Rounded corner: the squircle's bounding box corner stays empty.
        assert_eq!(alpha(101, 101), 0);
        // The artwork is drawn on top of the background.
        assert!(
            icon.pixels()
                .iter()
                .any(|p| p.alpha() == 255 && p.red() == 0)
        );
    }

    #[test]
    fn windows_ico() {
        let mut bytes = Vec::new();
        windows_icon(&parse_svg(APP_SVG).unwrap())
            .unwrap()
            .write(&mut bytes)
            .unwrap();
        let icon = IconDir::read(std::io::Cursor::new(bytes)).unwrap();
        let sizes: Vec<u32> = icon.entries().iter().map(IconDirEntry::width).collect();
        assert_eq!(sizes, ICO_SIZES);
        for entry in icon.entries() {
            let image = entry.decode().unwrap();
            assert!(image.rgba_data().chunks(4).any(|p| p[3] == 255));
        }
    }

    #[test]
    fn menubar_template() {
        let menubar = render_menubar_template(&parse_svg(APP_SVG).unwrap()).unwrap();
        assert!(menubar.pixels().iter().any(|p| p.alpha() > 0));
        assert!(
            menubar
                .pixels()
                .iter()
                .all(|p| p.red() == 0 && p.green() == 0 && p.blue() == 0)
        );
    }
}
