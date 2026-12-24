//! Builds the preload library that mold embeds for `mold -run`.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=c/mold-wrapper.c");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    if !matches!(target_os.as_str(), "linux" | "android" | "freebsd") {
        return;
    }

    // The library is loaded into the processes that `mold -run` starts,
    // which are not built with sanitizers, so we leave them out even if
    // CFLAGS asks for them.
    let compiler = cc::Build::new().opt_level(2).pic(true).get_compiler();
    let mut command = Command::new(compiler.path());
    command.args(
        compiler
            .args()
            .iter()
            .filter(|arg| !arg.to_str().is_some_and(|arg| arg.starts_with("-fsanitize"))),
    );

    // The executable embeds the library as plain bytes, which strip and
    // debuginfo extraction tools cannot see, so we omit debug info even if
    // CFLAGS asks for it. -g0 overrides any -g option that comes before it.
    command.arg("-g0");

    let wrapper = out_dir.join("mold-wrapper.so");
    command.args(["-shared", "-o"]);
    command.arg(&wrapper).arg("c/mold-wrapper.c");
    if target_os == "android" || target_os == "linux" {
        command.arg("-ldl");
    }
    let status = command.status();
    if !matches!(status, Ok(s) if s.success()) {
        println!("cargo:warning=could not build mold-wrapper.so; `mold -run` will not work");
        // The executable embeds the file, and `-run` fails if it is empty.
        std::fs::write(&wrapper, b"").unwrap();
    }
}
