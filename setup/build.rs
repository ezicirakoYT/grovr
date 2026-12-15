//! Gathers what the installer carries into OUT_DIR: Grovr.exe (GROVR_EXE, else ../target/release/cpu.exe, so build
//! Grovr first), the C runtime it needs (vcruntime140.dll from Visual Studio's redistributable folder, or
//! VCRUNTIME_DLL), and the licence notices; and embeds the installer's icon, manifest and version (llvm-rc or rc).
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    for v in ["GROVR_EXE", "VCRUNTIME_DLL"] { println!("cargo:rerun-if-env-changed={v}"); }
    for f in ["setup.rc", "setup.manifest", "../assets/app.ico", "../THIRD_PARTY_NOTICES.md"] { println!("cargo:rerun-if-changed={f}"); }

    let exe = std::env::var("GROVR_EXE").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("../target/release/cpu.exe"));
    println!("cargo:rerun-if-changed={}", exe.display());
    copy(&exe, &out.join("Grovr.exe"));
    let crt = std::env::var("VCRUNTIME_DLL").map(PathBuf::from).ok().or_else(find_vcruntime).expect("vcruntime140.dll not found: install Visual Studio's C++ tools or set VCRUNTIME_DLL");
    copy(&crt, &out.join("vcruntime140.dll"));
    copy(Path::new("../THIRD_PARTY_NOTICES.md"), &out.join("THIRD_PARTY_NOTICES.md"));
    for l in ["Apache-2.0.txt", "libopus-BSD.txt"] { println!("cargo:rerun-if-changed=../LICENSES/{l}"); copy(&Path::new("../LICENSES").join(l), &out.join(l)); }

    let res = out.join("setup.res");
    for rc in ["llvm-rc", r"C:\Program Files\LLVM\bin\llvm-rc.exe", "rc"] {
        if Command::new(rc).args(["/fo", res.to_str().unwrap(), "setup.rc"]).status().is_ok_and(|s| s.success()) {
            println!("cargo:rustc-link-arg-bins={}", res.display());
            return;
        }
    }
    panic!("no resource compiler (llvm-rc or rc): the installer needs its manifest");
}

fn copy(from: &Path, to: &Path) { std::fs::copy(from, to).unwrap_or_else(|e| panic!("{}: {e}", from.display())); }

/// The newest x64 vcruntime140.dll in Visual Studio's redistributable folders.
fn find_vcruntime() -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for pf in ["C:\\Program Files", "C:\\Program Files (x86)"] {
        let Ok(vs) = std::fs::read_dir(Path::new(pf).join("Microsoft Visual Studio")) else { continue };
        for year in vs.flatten() {
            for ed in std::fs::read_dir(year.path()).into_iter().flatten().flatten() {
                for ver in std::fs::read_dir(ed.path().join(r"VC\Redist\MSVC")).into_iter().flatten().flatten() {
                    for crt in std::fs::read_dir(ver.path().join("x64")).into_iter().flatten().flatten() {
                        let p = crt.path().join("vcruntime140.dll");
                        if crt.file_name().to_string_lossy().ends_with(".CRT") && p.exists() { found.push(p); }
                    }
                }
            }
        }
    }
    found.sort();
    found.pop()
}
