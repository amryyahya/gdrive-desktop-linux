//! Status icons for the tray: the app icon with a badge.

use resvg::{tiny_skia, usvg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    Ok,
    Busy,
    Paused,
    Error,
}

/// The app icon moved up and left a little, to leave room for the badge.
fn logo() -> String {
    let icon = include_str!("../data/app.svg");
    let (_, rest) = icon.split_once("viewBox=\"").expect("the icon has a viewBox");
    let (view, rest) = rest.split_once('"').expect("the viewBox ends");
    let (_, shapes) = rest.split_once('>').expect("the svg tag ends");
    let view: Vec<f32> = view.split_whitespace().filter_map(|n| n.parse().ok()).collect();
    let [x, y, width, _] = view[..] else { panic!("the viewBox has four numbers") };
    format!(r#"<g transform="translate(-1 -3) scale({}) translate({} {})">{}</g>"#, 62.0 / width, -x, -y, shapes.replace("</svg>", ""))
}

fn svg(badge: Badge) -> String {
    let (color, path) = match badge {
        Badge::Ok => ("#2e9e5b", "M41 47l4.500 4.500 8-9"),
        Badge::Busy => ("#2f7de1", "M41 44a7 7 0 0 1 12-3m1 7a7 7 0 0 1-12 3M53.500 36v5.500H48M41 56v-5.500h5.500"),
        Badge::Paused => ("#8a8f98", "M44 41.500v11M51 41.500v11"),
        Badge::Error => ("#d64545", "M47.500 40v8M47.500 53.200v.1"),
    };
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">{}<circle cx="47.500" cy="47" r="15" fill="{color}" stroke="#fff" stroke-width="2"/><path d="{path}" fill="none" stroke="#fff" stroke-width="4" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
        logo()
    )
}

/// The icon in the sizes panels commonly use, as ARGB in network byte order.
pub fn tray_pixmaps(badge: Badge) -> Vec<ksni::Icon> {
    let tree = usvg::Tree::from_str(&svg(badge), &usvg::Options::default(), &usvg::Resolvers::default()).expect("built-in icon is valid");
    [22u32, 32, 48, 64]
        .into_iter()
        .filter_map(|size| {
            let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
            let scale = size as f32 / 64.0;
            resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
            let data = pixmap
                .pixels()
                .iter()
                .flat_map(|p| {
                    let c = p.demultiply();
                    [c.alpha(), c.red(), c.green(), c.blue()]
                })
                .collect();
            Some(ksni::Icon { width: size as i32, height: size as i32, data })
        })
        .collect()
}
