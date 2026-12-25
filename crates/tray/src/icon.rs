//! Tray / window icons drawn in code (no image files to ship).

/// Status dot in the corner of the cloud.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Badge {
    None,
    Ok,
    Error,
}

struct Circle(f32, f32, f32); // cx, cy, r (unit square)

const CIRCLES: [Circle; 3] = [
    Circle(0.54, 0.42, 0.24),
    Circle(0.30, 0.59, 0.17),
    Circle(0.75, 0.61, 0.15),
];
// Flat base of the cloud: x0, x1, y0, y1, corner radius.
const BASE: (f32, f32, f32, f32, f32) = (0.20, 0.84, 0.56, 0.76, 0.09);

fn inside_cloud(x: f32, y: f32, inset: f32) -> bool {
    for Circle(cx, cy, r) in CIRCLES {
        let r = r - inset;
        if (x - cx).powi(2) + (y - cy).powi(2) <= r * r {
            return true;
        }
    }
    let (x0, x1, y0, y1, rad) = BASE;
    let (x0, x1, y0, y1, rad) = (
        x0 + inset,
        x1 - inset,
        y0 + inset,
        y1 - inset,
        (rad - inset).max(0.0),
    );
    if x < x0 || x > x1 || y < y0 || y > y1 {
        return false;
    }
    // Rounded corners.
    let cx = x.clamp(x0 + rad, x1 - rad);
    let cy = y.clamp(y0 + rad, y1 - rad);
    (x - cx).powi(2) + (y - cy).powi(2) <= rad * rad
}

/// RGBA pixels of a `size`×`size` cloud icon.
pub fn cloud_rgba(size: u32, active: bool, badge: Badge) -> Vec<u8> {
    let (fill, edge): ([f32; 3], [f32; 3]) = if active {
        ([47.0, 128.0, 237.0], [22.0, 78.0, 160.0])
    } else {
        ([150.0, 156.0, 166.0], [96.0, 101.0, 110.0])
    };
    let badge_col: Option<[f32; 3]> = match badge {
        Badge::None => None,
        Badge::Ok => Some([39.0, 174.0, 96.0]),
        Badge::Error => Some([214.0, 48.0, 49.0]),
    };
    let border = 1.4 / size as f32;
    let ss = 4; // supersampling per axis
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let x = (px as f32 + (sx as f32 + 0.5) / ss as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / ss as f32) / size as f32;
                    // Badge: bottom-right dot with a white ring.
                    let (bx, by, br) = (0.78, 0.78, 0.2);
                    let bd = ((x - bx).powi(2) + (y - by).powi(2)).sqrt();
                    let col: Option<[f32; 3]> = match badge_col {
                        Some(c) if bd <= br - 0.05 => Some(c),
                        Some(_) if bd <= br => Some([255.0, 255.0, 255.0]),
                        _ if inside_cloud(x, y, border) => {
                            // Soft vertical gradient.
                            let t = 1.0 + (0.5 - y) * 0.25;
                            Some([fill[0] * t, fill[1] * t, fill[2] * t])
                        }
                        _ if inside_cloud(x, y, 0.0) => Some(edge),
                        _ => None,
                    };
                    if let Some(c) = col {
                        acc[0] += c[0].min(255.0);
                        acc[1] += c[1].min(255.0);
                        acc[2] += c[2].min(255.0);
                        acc[3] += 255.0;
                    }
                }
            }
            let n = (ss * ss) as f32;
            let a = acc[3] / n;
            if a > 0.0 {
                // Un-premultiply colour by coverage.
                let k = 255.0 / acc[3];
                out.extend_from_slice(&[
                    (acc[0] * k).round() as u8,
                    (acc[1] * k).round() as u8,
                    (acc[2] * k).round() as u8,
                    a.round() as u8,
                ]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    out
}

/// A Windows `.ico` file containing the cloud at the usual sizes
/// (32-bit BMP entries with alpha).
pub fn ico_bytes(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let rgba = cloud_rgba(s, true, Badge::None);
            let mask_row = s.div_ceil(32) * 4;
            let mut bmp = Vec::new();
            // BITMAPINFOHEADER (height is doubled: colour + AND mask).
            for v in [40u32, s, s * 2] {
                bmp.extend_from_slice(&v.to_le_bytes());
            }
            bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
            bmp.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
            for v in [0u32, s * s * 4 + mask_row * s, 0, 0, 0, 0] {
                bmp.extend_from_slice(&v.to_le_bytes());
            }
            // Pixels bottom-up, BGRA.
            for y in (0..s).rev() {
                for x in 0..s {
                    let i = ((y * s + x) * 4) as usize;
                    bmp.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
                }
            }
            bmp.extend(std::iter::repeat_n(0u8, (mask_row * s) as usize));
            bmp
        })
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&s, img) in sizes.iter().zip(&images) {
        let dim = if s >= 256 { 0 } else { s as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        out.extend(img);
    }
    out
}

pub const ICO_SIZES: [u32; 7] = [16, 20, 24, 32, 48, 64, 256];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_transparency() {
        let px = cloud_rgba(32, true, Badge::Ok);
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(px[3], 0, "corner must be transparent");
        let centre = ((16 * 32 + 14) * 4) as usize;
        assert_eq!(px[centre + 3], 255, "centre must be opaque");
    }

    /// The committed `assets/cloudmount.ico` must match the drawing code.
    /// Regenerate with `CLOUDMOUNT_WRITE_ICO=1 cargo test -p cloudmount-tray`.
    #[test]
    fn app_icon_is_current() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/cloudmount.ico");
        let ico = ico_bytes(&ICO_SIZES);
        if std::env::var_os("CLOUDMOUNT_WRITE_ICO").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &ico).unwrap();
        }
        let on_disk = std::fs::read(&path)
            .expect("assets/cloudmount.ico missing; run with CLOUDMOUNT_WRITE_ICO=1");
        assert!(
            on_disk == ico,
            "assets/cloudmount.ico is out of date; run with CLOUDMOUNT_WRITE_ICO=1"
        );
    }

    /// `CLOUDMOUNT_ICON_DUMP=dir cargo test` writes PAM previews.
    #[test]
    fn dump_previews() {
        let Some(dir) = std::env::var_os("CLOUDMOUNT_ICON_DUMP") else {
            return;
        };
        for (name, active, badge) in [
            ("mounted", true, Badge::Ok),
            ("idle", false, Badge::None),
            ("error", false, Badge::Error),
        ] {
            let s = 128;
            let mut f = format!(
                "P7\nWIDTH {s}\nHEIGHT {s}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
            )
            .into_bytes();
            f.extend(cloud_rgba(s, active, badge));
            std::fs::write(std::path::Path::new(&dir).join(format!("{name}.pam")), f).unwrap();
        }
    }
}
