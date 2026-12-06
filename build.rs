// Build script: compiles the .slint UI files into Rust, tells the linker where to find TDLib's
// JSON client library (libtdjson / tdjson.dll), and copies the runtime DLLs next to the built
// executable so `cargo run` works without extra setup.
//
// TDLib binaries used by this build are vendored under `tdlib/`:
//   tdlib/lib/libtdjson.dll.a  - MinGW import library for tdjson.dll
//   tdlib/bin/*.dll            - tdjson.dll and its OpenSSL/zlib runtime dependencies
// Set TDJSON_LIB_DIR to override the import-library directory (e.g. when building against your
// own TDLib build). See README.md "Building".

use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    // Private credentials live in a Rust source file, not in a separate runtime env file:
    //   src/private_credentials.rs  (gitignored, local build only)
    //       pub const API_ID: Option<i32> = Some(...);
    //       pub const API_HASH: Option<&str> = Some("...");
    // Build copies it into OUT_DIR so the normal crate compiles it without declaring a
    // module for a file that does not exist in a clean public checkout. CI/public builds
    // omit the file; app.rs then falls back to TG_API_ID / TG_API_HASH at runtime.
    let private = manifest_dir.join("src").join("private_credentials.rs");
    println!("cargo:rerun-if-changed={}", private.display());
    let generated = PathBuf::from(std::env::var("OUT_DIR").unwrap())
        .join("private_credentials.rs");
    if private.is_file() {
        std::fs::copy(&private, &generated).expect("copy private_credentials.rs");
    } else {
        std::fs::write(
            &generated,
            "pub const API_ID: Option<i32> = None;\n\
             pub const API_HASH: Option<&str> = None;\n",
        )
        .expect("write empty private_credentials.rs");
    }

    slint_build::compile("ui/main.slint").expect("Slint UI failed to compile");

    let default_lib_dir = manifest_dir.join("tdlib").join("lib");
    let lib_dir = std::env::var_os("TDJSON_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or(default_lib_dir);

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=tdjson");

    // The in-window player links libmpv (Linux only). The library and its non-distro runtime
    // dependencies are vendored under tdlib-linux/mpv and copied into dist-linux by
    // build-linux.sh. Windows builds compile the shell-open fallback instead.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        let mpv_dir = manifest_dir.join("tdlib-linux").join("mpv");
        println!("cargo:rustc-link-search=native={}", mpv_dir.display());
        println!("cargo:rustc-link-lib=dylib=mpv");
        println!("cargo:rerun-if-changed={}", mpv_dir.display());
    } else if target_os == "windows" {
        // mpv-dev x86_64 (MinGW import library + libmpv-2.dll). The DLL is copied next to the
        // executable below and into dist-win by build-windows.sh.
        let mpv_dir = manifest_dir.join("mpv-win");
        println!("cargo:rustc-link-search=native={}", mpv_dir.display());
        println!("cargo:rustc-link-lib=dylib=mpv");
        println!("cargo:rerun-if-changed={}", mpv_dir.display());
    }

    // Runtime DLLs are loaded from the executable's directory on Windows. Find the
    // target/<profile> folder by walking up from OUT_DIR (its depth differs between Cargo
    // versions: .../build/<pkg>/<hash>/out vs .../build/<pkg>-<hash>/out).
    let dll_dir = manifest_dir.join("tdlib").join("bin");
    if let Ok(out_dir) = std::env::var("OUT_DIR") {
        let profile_dir = Path::new(&out_dir).ancestors().find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n == "debug" || n == "release")
                .unwrap_or(false)
        });
        if let Some(profile_dir) = profile_dir {
            copy_dlls(&dll_dir, profile_dir);
            if target_os == "windows" {
                copy_dlls(&manifest_dir.join("mpv-win"), profile_dir);
            }
        }
    }

    if target_os == "windows" {
        // Embed the app icon in the PE so Explorer/taskbar show it even before the window is
        // created. windres comes from the MinGW toolchain that build-windows.sh puts on PATH.
        let res = Path::new(&std::env::var("OUT_DIR").unwrap_or_default()).join("app-icon.o");
        let rc = manifest_dir.join("resources").join("app.rc");
        // Use WINDRES when the build wrapper sets it, otherwise resolve it from PATH.
        let windres = std::env::var_os("WINDRES")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("x86_64-w64-mingw32-windres"));
        let status = std::process::Command::new(&windres)
            .current_dir(&manifest_dir)
            .args(["--preprocessor=cat", "-O", "coff", "-o"])
            .arg(&res)
            .arg(&rc)
            .status()
            .unwrap_or_else(|error| {
                panic!(
                    "windres not found ({}). Set WINDRES to the MinGW windres binary or add it to PATH: {error}",
                    windres.display()
                )
            });
        if !status.success() {
            panic!("windres failed while embedding {}, status {status}", rc.display());
        }
        println!("cargo:rustc-link-arg={}", res.display());
        println!("cargo:rerun-if-changed=resources/app.rc");
        println!("cargo:rerun-if-changed=assets/mortal.ico");
    }

    println!("cargo:rerun-if-env-changed=TDJSON_LIB_DIR");
    println!("cargo:rerun-if-env-changed=MORTAL_API_ID");
    println!("cargo:rerun-if-env-changed=MORTAL_API_HASH");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/chats.slint");
    println!("cargo:rerun-if-changed=ui/conversation.slint");
    println!("cargo:rerun-if-changed=ui/settings.slint");
    println!("cargo:rerun-if-changed=tdlib/bin");
    println!("cargo:rerun-if-changed=tdlib/lib");
}

fn copy_dlls(from: &Path, to: &Path) {
    let Ok(entries) = std::fs::read_dir(from) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("dll") {
            continue;
        }
        let Some(name) = path.file_name() else { continue };
        let dest = to.join(name);
        // Skip identical copies so repeated builds don't rewrite ~33 MB of DLLs.
        let same = std::fs::metadata(&path)
            .ok()
            .zip(std::fs::metadata(&dest).ok())
            .map(|(a, b)| a.len() == b.len())
            .unwrap_or(false);
        if !same {
            let _ = std::fs::copy(&path, &dest);
        }
    }
}
