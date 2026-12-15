//! Application logo embedded from `assets/copernicus_viewer_logo.png`.

use eframe::egui::{self, ColorImage, IconData};

// const LOGO_PNG: &[u8] = include_bytes!("../assets/copernicus_viewer_logo.png");
const LOGO_PNG: &[u8] = include_bytes!("../assets/cp-viewer-icon-logo.jpg");
const APP_LOGO_TEXTURE_ID: &str = "copernicus_viewer_logo";
pub const APP_ID: &str = "io.github.vlevasseur073.CopernicusViewer";

const ICON_SIZES: [u32; 5] = [32, 48, 64, 128, 256];
const WINDOW_ICON_SIZE: u32 = ICON_SIZES[4];

fn logo_rgba_image() -> image::RgbaImage {
    image::load_from_memory(LOGO_PNG)
        .expect("failed to decode application logo")
        .into_rgba8()
}

fn square_source() -> image::RgbaImage {
    let img = logo_rgba_image();
    let (width, height) = img.dimensions();
    let side = width.min(height);
    let x = (width - side) / 2;
    let y = (height - side) / 2;
    image::imageops::crop_imm(&img, x, y, side, side).to_image()
}

fn resize_square(source: &image::RgbaImage, size: u32) -> image::RgbaImage {
    image::imageops::resize(source, size, size, image::imageops::FilterType::Lanczos3)
}

/// Window and taskbar icon for the native viewport (X11 / Windows).
pub fn window_icon() -> IconData {
    let resized = resize_square(&square_source(), WINDOW_ICON_SIZE);
    IconData {
        width: WINDOW_ICON_SIZE,
        height: WINDOW_ICON_SIZE,
        rgba: resized.into_raw(),
    }
}

/// Load (or reuse) the logo texture for in-app UI.
pub fn logo_texture(ctx: &egui::Context) -> egui::TextureHandle {
    ctx.data(|data| data.get_temp::<egui::TextureHandle>(egui::Id::new(APP_LOGO_TEXTURE_ID)))
        .unwrap_or_else(|| {
            let img = logo_rgba_image();
            let (width, height) = img.dimensions();
            let color_image = ColorImage::from_rgba_unmultiplied(
                [width as usize, height as usize],
                &img.into_raw(),
            );
            let texture = ctx.load_texture(
                APP_LOGO_TEXTURE_ID,
                color_image,
                egui::TextureOptions::LINEAR,
            );
            ctx.data_mut(|data| {
                data.insert_temp(egui::Id::new(APP_LOGO_TEXTURE_ID), texture.clone());
            });
            texture
        })
}

/// On GNOME/Wayland the title-bar icon comes from a matching `.desktop` entry,
/// not from `set_window_icon`. Install/update one under `~/.local/share`.
#[cfg(target_os = "linux")]
pub fn ensure_linux_desktop_integration() {
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };

    let apps_dir = home.join(".local/share/applications");
    let icons_root = home.join(".local/share/icons/hicolor");
    let desktop_path = apps_dir.join(format!("{APP_ID}.desktop"));
    let icon_basename = format!("{APP_ID}.png");

    if fs::create_dir_all(&apps_dir).is_err() {
        return;
    }

    remove_legacy_hicolor_index(&icons_root);

    let source = square_source();
    for size in ICON_SIZES {
        let dir = icons_root.join(format!("{size}x{size}/apps"));
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let path = dir.join(&icon_basename);
        if resize_square(&source, size).save(&path).is_err() {
            return;
        }
    }

    let exec = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "copernicus_viewer".to_string());

    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Copernicus Viewer\n\
         GenericName=EOPF Zarr viewer\n\
         Comment=GUI viewer for Copernicus EOPF Zarr products\n\
         Exec={exec} %F\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Science;Education;\n\
         StartupNotify=true\n\
         StartupWMClass={APP_ID}\n"
    );

    if fs::File::create(&desktop_path)
        .and_then(|mut file| file.write_all(desktop.as_bytes()))
        .is_err()
    {
        return;
    }

    touch_icon_theme_dir(&icons_root);
    refresh_linux_desktop_database(&apps_dir);
}

/// Releases <= 0.3.0 wrote a minimal `index.theme` into the user's hicolor
/// directory. Icon lookup uses the first `index.theme` found for a theme, so
/// it shadowed the system hicolor theme and broke icon lookup for other
/// applications (issue #9). Remove it, and the icon cache built from it, but
/// only when the file is exactly the one we generated.
#[cfg(target_os = "linux")]
fn remove_legacy_hicolor_index(icons_root: &std::path::Path) {
    use std::fs;

    let index_path = icons_root.join("index.theme");
    let Ok(contents) = fs::read_to_string(&index_path) else {
        return;
    };
    if !is_legacy_generated_index(&contents) {
        return;
    }
    if fs::remove_file(&index_path).is_ok() {
        let _ = fs::remove_file(icons_root.join("icon-theme.cache"));
    }
}

/// Exact body of the `index.theme` written by releases <= 0.3.0.
#[cfg(target_os = "linux")]
fn legacy_generated_index() -> String {
    let directories = ICON_SIZES
        .iter()
        .map(|size| format!("{size}x{size}/apps"))
        .collect::<Vec<_>>()
        .join(",");

    let mut body = format!(
        "[Icon Theme]\n\
         Name=Hicolor\n\
         Comment=Fallback icon theme\n\
         Directories={directories}\n\n"
    );
    for size in ICON_SIZES {
        body.push_str(&format!(
            "[{size}x{size}/apps]\n\
             Size={size}\n\
             Type=Fixed\n\n"
        ));
    }
    body
}

#[cfg(target_os = "linux")]
fn is_legacy_generated_index(contents: &str) -> bool {
    contents == legacy_generated_index()
}

/// Bump the theme directory's mtime so icon lookups notice new icons, as the
/// icon theme spec recommends, without generating a theme cache ourselves.
#[cfg(target_os = "linux")]
fn touch_icon_theme_dir(icons_root: &std::path::Path) {
    let _ = std::fs::File::open(icons_root)
        .and_then(|dir| dir.set_modified(std::time::SystemTime::now()));
}

#[cfg(target_os = "linux")]
fn refresh_linux_desktop_database(apps_dir: &std::path::Path) {
    use std::process::Command;

    let _ = Command::new("update-desktop-database")
        .arg(apps_dir)
        .status();
}

#[cfg(not(target_os = "linux"))]
pub fn ensure_linux_desktop_integration() {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    const SYSTEM_HICOLOR_SNIPPET: &str = "[Icon Theme]\n\
        Name=Hicolor\n\
        Comment=Fallback icon theme\n\
        Hidden=true\n\
        Directories=16x16/apps,32x32/apps,scalable/apps\n";

    #[test]
    fn detects_only_the_legacy_generated_index() {
        assert!(is_legacy_generated_index(&legacy_generated_index()));
        assert!(!is_legacy_generated_index(SYSTEM_HICOLOR_SNIPPET));
        let modified = legacy_generated_index().replace("Type=Fixed", "Type=Scalable");
        assert!(!is_legacy_generated_index(&modified));
    }

    #[test]
    fn removes_legacy_index_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.theme"), legacy_generated_index()).unwrap();
        fs::write(dir.path().join("icon-theme.cache"), b"cache").unwrap();

        remove_legacy_hicolor_index(dir.path());

        assert!(!dir.path().join("index.theme").exists());
        assert!(!dir.path().join("icon-theme.cache").exists());
    }

    #[test]
    fn keeps_foreign_index_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.theme"), SYSTEM_HICOLOR_SNIPPET).unwrap();
        fs::write(dir.path().join("icon-theme.cache"), b"cache").unwrap();

        remove_legacy_hicolor_index(dir.path());

        assert_eq!(
            fs::read_to_string(dir.path().join("index.theme")).unwrap(),
            SYSTEM_HICOLOR_SNIPPET
        );
        assert!(dir.path().join("icon-theme.cache").exists());
    }

    #[test]
    fn missing_index_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("icon-theme.cache"), b"cache").unwrap();

        remove_legacy_hicolor_index(dir.path());

        assert!(dir.path().join("icon-theme.cache").exists());
    }
}
