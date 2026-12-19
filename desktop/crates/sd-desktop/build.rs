use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let icon = manifest_dir.join("..").join("..").join("..").join("app.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", icon.display());

    #[cfg(target_os = "windows")]
    compile_windows_resources(&icon);
}

/// Icon resource ordinal 1 is what gpui's Windows `load_icon()` asks for, so the title bar,
/// taskbar and Alt+Tab all show the deck's icon.
#[cfg(target_os = "windows")]
fn compile_windows_resources(icon: &std::path::Path) {
    let icon = icon.canonicalize().unwrap_or_else(|e| panic!("app.ico not found at {}: {e}", icon.display()));
    let icon_rc_path = icon.to_string_lossy().trim_start_matches(r"\\?\").replace('\\', "\\\\");

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let mut parts = pkg_version.split(['.', '-']).filter_map(|p| p.parse::<u16>().ok());
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(1);
    let patch = parts.next().unwrap_or(0);

    let rc_content = format!(
        r#"1 ICON "{icon_rc_path}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Session Deck"
      VALUE "FileDescription", "Session Deck"
      VALUE "FileVersion", "{pkg_version}"
      VALUE "InternalName", "SessionDeckDesktop"
      VALUE "OriginalFilename", "sessiondeck-desktop.exe"
      VALUE "ProductName", "Session Deck"
      VALUE "ProductVersion", "{pkg_version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    let rc_path = out_dir.join("sessiondeck.rc");
    std::fs::write(&rc_path, rc_content).expect("write sessiondeck.rc");
    embed_resource::compile(&rc_path, embed_resource::NONE)
        .manifest_required()
        .expect("compile the Windows icon and version resources");
}
