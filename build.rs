//! Windows-only build script: embeds `assets/icon.ico` as the executable icon
//! and writes version-info strings (ProductName "Svarog Tracer", etc.) via
//! `winresource`. On non-Windows hosts this is a no-op.
//!
//! `winresource` drives the Windows SDK resource compiler (`rc.exe`); the SDK
//! `bin` directory is located here and handed to it through `set_toolkit_path`
//! so no environment variable has to be mutated. If no `rc.exe` is found the
//! resource step is skipped with a `cargo:warning` instead of failing the
//! build, so the app still compiles on machines without the SDK.

fn main() {
    prerender_footer_icons();

    #[cfg(windows)]
    windows_resources();
}

/// Rasterizes the Simple Icons SVGs (assets/icons/*.svg) into 16 px PNGs in
/// OUT_DIR, recolored to the footer's muted link color, so the runtime does
/// not need an SVG engine (resvg/usvg removed from dependencies).
///
/// Visual output replicates the previous runtime rasterizer exactly:
/// 24x24 source viewport scaled to 16 px (ICON_SCALE = 16/24 in footer.rs),
/// solid fill #A19C98 (theme::MUTED — keep in sync), premultiplied alpha.
fn prerender_footer_icons() {
    let out_dir = std::env::var("OUT_DIR").unwrap_or_else(|_| ".".to_owned());
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_owned());
    let (mr, mg, mb) = (0xA1u32, 0x9Cu32, 0x98u32); // theme::MUTED

    for (name, file) in [
        ("discord", "discord.svg"),
        ("twitch", "twitch.svg"),
        ("youtube", "youtube.svg"),
        ("globe", "globe.svg"),
    ] {
        let src = format!("{}/assets/icons/{}", manifest.replace('\\', "/"), file);
        let svg = match std::fs::read(&src) {
            Ok(bytes) => bytes,
            Err(e) => {
                println!("cargo:warning=footer icon {src} unreadable: {e}");
                continue;
            }
        };
        let tree = match resvg::usvg::Tree::from_data(
            &svg,
            &resvg::usvg::Options::default(),
            &resvg::usvg::Resolvers::default(),
        ) {
            Ok(tree) => tree,
            Err(e) => {
                println!("cargo:warning=footer icon {src} failed to parse: {e}");
                continue;
            }
        };
        let px = 16u32;
        let scale = px as f32 / 24.0;
        let mut buf = vec![0u8; (px * px * 4) as usize];
        let Some(mut pixmap) = resvg::tiny_skia::PixmapMut::from_bytes(&mut buf, px, px) else {
            println!("cargo:warning=footer icon {src}: bad buffer size");
            continue;
        };
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap,
        );
        // Recolor covered pixels to MUTED (Simple Icons paths carry no fill).
        for c in buf.chunks_exact_mut(4) {
            let a = c[3] as u32;
            c[0] = (mr * a / 255) as u8;
            c[1] = (mg * a / 255) as u8;
            c[2] = (mb * a / 255) as u8;
        }
        if let Some(img) = image::RgbaImage::from_raw(px, px, buf) {
            let mut cursor = std::io::Cursor::new(Vec::new());
            let enc = image::codecs::png::PngEncoder::new(&mut cursor);
            match image::ImageEncoder::write_image(
                enc,
                img.as_raw(),
                px,
                px,
                image::ExtendedColorType::Rgba8,
            ) {
                Ok(()) => {
                    let dst = format!("{}/footer_{}.png", out_dir, name);
                    if let Err(e) = std::fs::write(&dst, cursor.into_inner()) {
                        println!("cargo:warning=could not write {dst}: {e}");
                    }
                }
                Err(e) => println!("cargo:warning=could not encode footer icon {src}: {e}"),
            }
        }
    }
    println!("cargo:rerun-if-changed=assets/icons/");
}

#[cfg(windows)]
fn windows_resources() {
    // Absolute, forward-slashed icon path: rc.exe resolves it regardless of
    // the working directory it is invoked from.
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_owned());
    let icon = format!("{}/assets/icon.ico", manifest.replace('\\', "/"));

    let mut res = winresource::WindowsResource::new();
    res.set_icon(&icon);

    // Version comes from the single source of truth: Cargo.toml.
    let version = env!("CARGO_PKG_VERSION");
    let (major, minor, patch) = parse_triple(version);

    // String-table fields (winresource `set` writes these into StringFileInfo;
    // `set_version_info` only covers the numeric fields).
    res.set("ProductName", "Svarog Tracer");
    res.set("FileDescription", "Svarog Tracer");
    res.set("CompanyName", "Genius Society");
    res.set("FileVersion", &format!("{version}.0"));
    res.set("ProductVersion", &format!("{version}.0"));
    res.set("InternalName", "svarog-tracer");
    res.set("OriginalFilename", "svarog-tracer.exe");

    // Numeric VERSIONINFO fields: MAJOR<<48|MINOR<<32|PATCH<<16|RELEASE.
    use winresource::VersionInfo;
    let ver = ((major as u64) << 48) | ((minor as u64) << 32) | ((patch as u64) << 16);
    res.set_version_info(VersionInfo::FILEVERSION, ver);
    res.set_version_info(VersionInfo::PRODUCTVERSION, ver);
    res.set_version_info(VersionInfo::FILEOS, 0x4_0004); // VOS_NT_WINDOWS32
    res.set_version_info(VersionInfo::FILETYPE, 1); // VFT_APP
    res.set_version_info(VersionInfo::FILEFLAGSMASK, 0x3f);
    res.set_version_info(VersionInfo::FILEFLAGS, 0);
    res.set_version_info(VersionInfo::FILESUBTYPE, 0);

    // Point winresource at the directory holding rc.exe (its MSVC path then
    // finds `<toolkit>/rc.exe` directly).
    if let Some(rc) = find_rc_exe()
        && let Some(dir) = rc.parent()
    {
        res.set_toolkit_path(&dir.to_string_lossy());
    }

    if let Err(e) = res.compile() {
        println!(
            "cargo:warning=skipping embedded exe icon/version info: {e} \
             (Windows SDK resource compiler not found)"
        );
    }
}

/// Locates the newest `rc.exe` in the Windows Kits `bin` directories,
/// preferring the x64 host tools. Returns `None` when the SDK is absent.
#[cfg(windows)]
fn find_rc_exe() -> Option<std::path::PathBuf> {
    // (version, is_x64, path); higher tuple wins, so x64 beats x86 and a
    // newer SDK beats an older one.
    let mut best: Option<([u32; 4], bool, std::path::PathBuf)> = None;
    for base in [
        "C:/Program Files (x86)/Windows Kits/10/bin",
        "C:/Program Files/Windows Kits/10/bin",
    ] {
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            // Only versioned directories (e.g. `10.0.26100.0`) hold rc.exe.
            let Some(ver) = parse_version(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            for (arch, is_x64) in [("x64", true), ("x86", false), ("arm64", false)] {
                let rc = entry.path().join(arch).join("rc.exe");
                if !rc.exists() {
                    continue;
                }
                let better = match &best {
                    None => true,
                    Some((bv, bx, _)) => (is_x64, ver) > (*bx, *bv),
                };
                if better {
                    best = Some((ver, is_x64, rc));
                }
            }
        }
    }
    best.map(|(_, _, path)| path)
}

/// Parses `MAJOR.MINOR.PATCH` (extra parts ignored) into three u32 parts,
/// falling back to zeros for anything unparseable.
#[cfg(windows)]
fn parse_triple(version: &str) -> (u32, u32, u32) {
    let mut parts = version.split('.').map(|p| p.parse().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// Parses a `10.0.26100.0`-style version directory name into four u32 parts.
#[cfg(windows)]
fn parse_version(name: &str) -> Option<[u32; 4]> {
    let mut parts = [0u32; 4];
    for (slot, field) in parts.iter_mut().zip(name.split('.')) {
        *slot = field.parse().ok()?;
    }
    Some(parts)
}