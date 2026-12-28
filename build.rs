use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
      processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
  </dependentAssembly></dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
    <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
  </requestedPrivileges></security></trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1"><application>
    <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
  </application></compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
    <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
    <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
  </windowsSettings></application>
</assembly>"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=libs");
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=kep_helper");

    // Windows пам'ятає значок за номером у файлі, тож нова картинка має отримати новий номер (див. `shortcuts`).
    let picture = fs::read("assets/icon.ico").unwrap();
    let hash = picture.iter().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(*b)).wrapping_mul(0x0100_0193));
    let icon = (100 + hash % 30_000).to_string();
    println!("cargo:rustc-env=ICON_ID={icon}");

    winresource::WindowsResource::new()
        .set_manifest(MANIFEST)
        .set_icon_with_id("assets/icon.ico", &icon)
        // Цю назву Windows показує у «Відкрити за допомогою» й диспетчері завдань.
        .set("FileDescription", env!("CARGO_PKG_DESCRIPTION"))
        .set("ProductName", env!("CARGO_PKG_DESCRIPTION"))
        .compile()
        .expect("не вдалося вбудувати ресурси Windows (потрібен Windows SDK)");

    // Глибина OUT_DIR залежить від версії Cargo (`<profile>/build/<pkg>-<hash>/out` або
    // `<profile>/build/<pkg>/<hash>/out`), тому шукаємо саму папку `build`.
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let build_dir = out.ancestors().skip(1).find(|p| p.file_name().is_some_and(|n| n == "build"));
    let profile_dir = build_dir.and_then(Path::parent).expect("неочікувана структура OUT_DIR");
    fs::create_dir_all(profile_dir.join("tessdata")).unwrap();
    for name in [
        "pdfium.dll",
        "tesseract50.dll",
        "leptonica-1.82.0.dll",
        "tessdata/ukr.traineddata",
        "tessdata/eng.traineddata",
    ] {
        let (src, dst) = (Path::new("libs").join(name), profile_dir.join(name));
        let same = matches!((fs::metadata(&src), fs::metadata(&dst)), (Ok(a), Ok(b)) if a.len() == b.len());
        if !same {
            fs::copy(&src, &dst).unwrap_or_else(|e| panic!("не вдалося скопіювати {}: {e}", src.display()));
        }
    }

    build_kep_helper(&out, profile_dir);
}

/// Помічник для 32-бітної `EUSignCP.dll` збирається разом із застосунком.
/// Власна папка збірки: спільну зараз тримає зовнішній Cargo.
fn build_kep_helper(out: &Path, profile_dir: &Path) {
    const TARGET: &str = "i686-pc-windows-msvc";
    let dir = out.join("kep_helper");
    let status = Command::new(env::var_os("CARGO").unwrap())
        .args(["build", "--release", "--locked", "--package", "kep_helper", "--bin", "kep_helper", "--target", TARGET, "--target-dir"])
        .arg(&dir)
        // Прапорці зовнішньої збірки призначені для 64-бітної цілі.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        // Поруч лежать 64-бітні DLL середовища Visual C++, тож 32-бітний помічник має обходитися без них.
        .env("RUSTFLAGS", "-C target-feature=+crt-static")
        .status()
        .expect("не вдалося запустити Cargo для kep_helper");
    assert!(status.success(), "не вдалося зібрати kep_helper; виконайте: rustup target add {TARGET}");
    let built = dir.join(TARGET).join("release/kep_helper.exe");
    println!("cargo:rustc-env=KEP_HELPER={}", built.display());
    fs::copy(&built, profile_dir.join("kep_helper.exe")).expect("не вдалося скопіювати kep_helper.exe");
}
