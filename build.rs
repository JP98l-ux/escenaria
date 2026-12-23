/// Ajustes que se incrustan al compilar (los leen `option_env!`). No van en el
/// código: cada build usa los suyos, del entorno o de `.env.local` (ignorado por git).
const BUILD_SETTINGS: [&str; 3] =
    ["ESCENARIA_TWITCH_CLIENT_ID", "ESCENARIA_YOUTUBE_CLIENT_ID", "ESCENARIA_YOUTUBE_CLIENT_SECRET"];

fn main() {
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources(&root);
    }

    // Lo que ya viene en el entorno manda sobre `.env.local`. Si el archivo no
    // existe no se vigila (Cargo recompilaría siempre): tras crearlo, `touch build.rs`.
    for key in BUILD_SETTINGS {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let env_file = root.join(".env.local");
    let Ok(text) = std::fs::read_to_string(&env_file) else { return };
    println!("cargo:rerun-if-changed={}", env_file.display());
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        if BUILD_SETTINGS.contains(&key) && !value.is_empty() && std::env::var_os(key).is_none() {
            println!("cargo:rustc-env={key}={value}");
        }
    }
}

/// Icono (ID 1: el que GPUI pone a la ventana y el que muestra el Explorador) y
/// datos de versión del ejecutable de Windows. El manifiesto (DPI por monitor,
/// Windows 10+) ya lo incrusta GPUI.
///
/// Se compila con el `windres` de la toolchain GNU; sin él el ejecutable sale
/// sin icono, con un aviso.
fn embed_windows_resources(root: &std::path::Path) {
    let icon = root.join("resources/windows/Escenaria.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu") {
        println!("cargo:warning=Recursos de Windows sólo con la toolchain GNU: el ejecutable no tendrá icono");
        return;
    }
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let rc = out_dir.join("escenaria.rc");
    let object = out_dir.join("escenaria-resources.o");
    std::fs::write(&rc, resource_script(&icon)).expect("no se pudo escribir escenaria.rc");
    let compiled = std::process::Command::new("windres")
        .args(["--input-format=rc", "--output-format=coff", "--codepage=65001"])
        .arg("-i")
        .arg(&rc)
        .arg("-o")
        .arg(&object)
        .status();
    match compiled {
        Ok(status) if status.success() => println!("cargo:rustc-link-arg-bins={}", object.display()),
        Ok(status) => println!("cargo:warning=windres falló ({status}): el ejecutable no tendrá icono"),
        Err(e) => println!("cargo:warning=No se encontró windres ({e}): el ejecutable no tendrá icono"),
    }
}

fn resource_script(icon: &std::path::Path) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let numbers: Vec<u16> = version.split(['.', '-']).filter_map(|part| part.parse().ok()).collect();
    let number = |i: usize| numbers.get(i).copied().unwrap_or(0);
    let binary = format!("{},{},{},0", number(0), number(1), number(2));
    // windres acepta barras normales; las invertidas habría que escaparlas.
    let icon = icon.display().to_string().replace('\\', "/");
    format!(
        r#"#pragma code_page(65001)
1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {binary}
PRODUCTVERSION {binary}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Escenaria"
      VALUE "FileDescription", "Escenaria"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "escenaria"
      VALUE "LegalCopyright", "© 2026 Miguel Ángel Durán (midudev). GPL-3.0."
      VALUE "Comments", "Based on Midulive by midudev (https://github.com/midudev/midulive)"
      VALUE "OriginalFilename", "escenaria.exe"
      VALUE "ProductName", "Escenaria"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}
