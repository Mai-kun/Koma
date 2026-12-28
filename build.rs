//! Сборка media-player:
//!
//! 1. Компиляция Slint UI (`ui/main.slint`).
//! 2. Единый bindgen: биндинги libplacebo (`placebo_bindings.rs`) и libass
//!    (`libass_bindings.rs`) в `OUT_DIR`.
//! 3. Линковка с C-библиотеками: Linux — pkg-config; Windows — пути из
//!    `FFMPEG_DIR`, `LIBPLACEBO_DIR`, `LIBASS_DIR` (с поддержкой статической
//!    линковки через `LIBPLACEBO_STATIC=1` / `LIBASS_STATIC=1`).

use std::path::PathBuf;

use anyhow::{Context, Result};

const PLACEBO_HEADERS: &[&str] = &[
    "libplacebo/opengl.h",
    "libplacebo/dummy.h",
    "libplacebo/renderer.h",
    "libplacebo/utils/upload.h",
    "libplacebo/shaders/custom.h",
    // pl_deband_params (пресеты качества / переключатель дебандинга).
    "libplacebo/shaders/sampling.h",
];

const ASS_HEADERS: &[&str] = &["ass/ass.h"];

// log.h appends PL_API_VER to the exported C symbol. Preserve that link name
// while giving the wrapper one Rust name across supported header versions.
#[derive(Debug)]
struct PlaceboNames;
impl bindgen::callbacks::ParseCallbacks for PlaceboNames {
    fn generated_name_override(&self, item: bindgen::callbacks::ItemInfo<'_>) -> Option<String> {
        item.name
            .strip_prefix("pl_log_create_")?
            .parse::<u32>()
            .ok()?;
        Some("pl_log_create".to_owned())
    }
}

fn main() -> Result<()> {
    slint_build::compile("ui/main.slint").context("не удалось скомпилировать ui/main.slint")?;

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(placebo_dll)");
    for var in [
        "LIBCLANG_PATH",
        "BINDGEN_EXTRA_CLANG_ARGS",
        "FFMPEG_DIR",
        "LIBPLACEBO_DIR",
        "LIBASS_DIR",
        "LIBPLACEBO_STATIC",
        "LIBASS_STATIC",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let target = std::env::var("TARGET")?;
    if target.ends_with("windows-msvc") {
        windows_resources()?;
        // Slint window construction overflows the default 1 MiB main stack.
        // Reserve virtual space only. The linker keeps the default commit size.
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
    let include_dirs = if target.contains("windows") {
        setup_windows()?
    } else {
        setup_pkgconfig()?
    };

    generate_bindings(&include_dirs)?;
    Ok(())
}

/// Linux и прочие Unix-платформы: поиск библиотек через pkg-config.
fn setup_pkgconfig() -> Result<Vec<String>> {
    let mut include_dirs = Vec::new();
    for lib in ["libplacebo", "libass"] {
        let dep = pkg_config::Config::new()
            .atleast_version("0")
            .probe(lib)
            .with_context(|| format!("pkg-config: библиотека `{lib}` не найдена"))?;
        include_dirs.extend(dep.include_paths.iter().map(|p| p.display().to_string()));
        for path in &dep.link_paths {
            println!("cargo:rustc-link-search=native={}", path.display());
        }
    }
    println!("cargo:rustc-link-lib=dylib=placebo");
    println!("cargo:rustc-link-lib=dylib=ass");
    Ok(include_dirs)
}

/// Windows: пути берутся из переменных окружения, поддержка статической линковки.
/// FFmpeg (`ffmpeg-sys-next`) сам читает `FFMPEG_DIR`/vcpkg; здесь мы только
/// пробрасываем include-пути в bindgen.
fn setup_windows() -> Result<Vec<String>> {
    let mut include_dirs = Vec::new();

    if let Some(dir) = env_dir("FFMPEG_DIR") {
        include_dirs.push(include_dir_of(&dir));
    } else {
        tracing_build_note(
            "FFMPEG_DIR не задана — ffmpeg-sys-next будет искать FFmpeg через vcpkg",
        );
    }

    for (dir_var, static_var, lib, link_lib) in [
        ("LIBPLACEBO_DIR", "LIBPLACEBO_STATIC", "placebo", "placebo"),
        ("LIBASS_DIR", "LIBASS_STATIC", "libass", "ass"),
    ] {
        let dir = env_dir(dir_var)
            .with_context(|| format!("{dir_var} не задана: укажите путь к сборке {lib} (BUILDING.md, scripts/enter_msvc.ps1)"))?;
        include_dirs.push(include_dir_of(&dir));
        println!(
            "cargo:rustc-link-search=native={}",
            dir.join("lib").display()
        );
        let static_link = std::env::var(static_var).is_ok_and(|v| v == "1");
        if std::env::var("TARGET")?.ends_with("-msvc") {
            if !static_link && link_lib == "placebo" {
                println!("cargo:rustc-cfg=placebo_dll");
            }
            let import = dir.join("lib").join(format!("{link_lib}.lib"));
            anyhow::ensure!(
                import.is_file(),
                "{} missing, see BUILDING.md for MSVC import libraries",
                import.display()
            );
        }
        let kind = if static_link { "static" } else { "dylib" };
        println!("cargo:rustc-link-lib={kind}={link_lib}");
    }

    Ok(include_dirs)
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var(var).ok().map(PathBuf::from)
}

fn include_dir_of(dir: &std::path::Path) -> String {
    dir.join("include").display().to_string()
}

fn tracing_build_note(msg: &str) {
    println!("cargo:warning=build.rs: {msg}");
}

/// Единый bindgen: две библиотеки, два файла биндингов в `OUT_DIR`.
///
/// Use the upload API directly. ffmpeg-sys-next owns the AV types.
fn generate_bindings(include_dirs: &[String]) -> Result<()> {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let clang_args: Vec<String> = include_dirs.iter().map(|d| format!("-I{d}")).collect();

    // bindgen проверяет существование top-level заголовков относительно CWD,
    // поэтому в header() подставляем полные пути: резолвим по include-каталогам
    // pkg-config/env, с фолбэком на системный /usr/include.
    let mut candidate_dirs: Vec<PathBuf> = include_dirs.iter().map(PathBuf::from).collect();
    candidate_dirs.push(PathBuf::from("/usr/include"));

    let resolve = |headers: &[&str]| -> Result<Vec<String>> {
        headers
            .iter()
            .map(|h| {
                candidate_dirs
                    .iter()
                    .map(|dir| dir.join(h))
                    .find(|p| p.exists())
                    .map(|p| p.display().to_string())
                    .with_context(|| {
                        format!(
                            "заголовок `{h}` не найден ни в одном из каталогов: {}",
                            candidate_dirs
                                .iter()
                                .map(|d| d.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
            })
            .collect()
    };

    let base = bindgen::Builder::default()
        .clang_args(&clang_args)
        .default_enum_style(bindgen::EnumVariation::Consts)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate_comments(false);

    let placebo_headers = resolve(PLACEBO_HEADERS)?;
    let placebo = base
        .clone()
        .headers(placebo_headers.iter().map(String::as_str))
        .parse_callbacks(Box::new(PlaceboNames))
        .allowlist_function("pl_.*")
        .allowlist_type("pl_.*")
        .allowlist_var("PL_.*")
        .generate()
        .context("bindgen: не удалось сгенерировать биндинги libplacebo")?;
    placebo
        .write_to_file(out_dir.join("placebo_bindings.rs"))
        .context("запись placebo_bindings.rs")?;

    let ass_headers = resolve(ASS_HEADERS)?;
    let ass = base
        .headers(ass_headers.iter().map(String::as_str))
        .allowlist_function("ass_.*")
        .allowlist_type("ass_.*")
        .allowlist_var("ASS_.*")
        .generate()
        .context("bindgen: не удалось сгенерировать биндинги libass")?;
    ass.write_to_file(out_dir.join("libass_bindings.rs"))
        .context("запись libass_bindings.rs")?;

    Ok(())
}

fn windows_resources() -> Result<()> {
    use std::{env, fs, process::Command};

    println!("cargo:rerun-if-changed=packaging/assets/Koma.ico");
    println!("cargo:rerun-if-env-changed=KOMA_RC");
    let rc = if let Some(path) = env::var_os("KOMA_RC") {
        let path = PathBuf::from(path);
        anyhow::ensure!(path.is_absolute(), "KOMA_RC must be absolute");
        path
    } else {
        let bin = PathBuf::from(
            env::var_os("ProgramFiles(x86)").context("Set KOMA_RC to the Windows SDK rc.exe")?,
        )
        .join("Windows Kits/10/bin");
        fs::read_dir(bin)?
            .filter_map(|entry| entry.ok().map(|e| e.path().join("x64/rc.exe")))
            .filter(|file| file.is_file())
            .max()
            .context("Install the Windows SDK or set KOMA_RC to rc.exe")?
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").context("Missing OUT_DIR")?);
    let source = out.join("Koma.rc");
    let resource = out.join("Koma.res");
    let version = env!("CARGO_PKG_VERSION");
    let codecs = if env::var_os("CARGO_FEATURE_WINDOWS_SYSTEM_CODECS").is_some() {
        anyhow::ensure!(
            env::var_os("CARGO_FEATURE_SOFTWARE_AAC").is_none(),
            "Use --no-default-features with windows-system-codecs"
        );
        "Koma-MF-v1"
    } else {
        "Koma-development"
    };
    let numbers = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    fs::write(
        &source,
        format!(
            r#"1 ICON "packaging/assets/Koma.ico"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
FILEOS 0x40004
FILETYPE 1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "KomaCodecs", "{codecs}\0"
      VALUE "FileDescription", "Koma\0"
      VALUE "FileVersion", "{version}\0"
      VALUE "InternalName", "org.koma.Koma\0"
      VALUE "OriginalFilename", "Koma.exe\0"
      VALUE "ProductName", "Koma\0"
      VALUE "ProductVersion", "{version}\0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
        ),
    )?;
    let status = Command::new(rc)
        .args(["/nologo", "/fo"])
        .arg(&resource)
        .arg(source)
        .status()?;
    anyhow::ensure!(
        status.success(),
        "Windows resource compilation failed: {status}"
    );
    println!("cargo:rustc-link-arg-bins={}", resource.display());
    Ok(())
}
