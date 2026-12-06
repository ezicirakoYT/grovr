//! Embeds the app icon (assets/app.ico, the groove-and-arc mark) into the player's exe, so Explorer and the taskbar
//! show it. Needs llvm-rc (LLVM) or rc.exe (Windows SDK); without either the exe simply has no icon.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.res");
    let rc = ["llvm-rc", r"C:\Program Files\LLVM\bin\llvm-rc.exe", "rc"];
    for exe in rc {
        let ok = Command::new(exe).args(["/fo", out.to_str().unwrap(), "assets/app.rc"]).status().map(|s| s.success()).unwrap_or(false);
        if ok {
            println!("cargo:rustc-link-arg-bin=cpu={}", out.display());
            return;
        }
    }
    println!("cargo:warning=no resource compiler found: the exe has no icon");
}
