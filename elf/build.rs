//! Build the preload library that mold embeds for `mold -run`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=wrapper.rs");
    println!("cargo:rerun-if-changed=wrapper.toml");

    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    if !matches!(os.as_str(), "linux" | "android" | "freebsd") {
        return;
    }

    // Stable Cargo can't depend on a cdylib artifact. Build it in
    // OUT_DIR with its own target directory. Its only dependency,
    // libc, is already a dependency of mold-elf.
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = env::var("TARGET").unwrap();
    let manifest = out.join("Cargo.toml");
    fs::copy("wrapper.toml", &manifest).unwrap();
    fs::copy("wrapper.rs", out.join("wrapper.rs")).unwrap();

    let mut cmd = Command::new(env::var_os("CARGO").unwrap());
    cmd.args(["build", "--release", "--offline", "--target", &target]);
    cmd.arg("--manifest-path").arg(manifest).arg("--target-dir").arg(&out);
    // The library runs inside other programs, so don't instrument it
    // with mold's sanitizers or link in a static copy of libc.
    cmd.env("CARGO_ENCODED_RUSTFLAGS", "-Ctarget-feature=-crt-static");
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        cmd.env(
            format!("CARGO_TARGET_{}_LINKER", target.to_ascii_uppercase().replace('-', "_")),
            linker,
        );
    }

    assert!(cmd.status().unwrap().success(), "failed to build mold-wrapper.so");
    fs::copy(out.join(target).join("release/libmold_wrapper.so"), out.join("mold-wrapper.so"))
        .unwrap();
}
