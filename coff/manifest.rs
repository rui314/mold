//! Generate the application's XML manifest. Embedded manifests share
//! the normal resource directory with .res inputs.

use std::collections::HashSet;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mold_common::fatal;

use crate::cmdline::{Args, Manifest};

/// Write a side-by-side manifest or return the resource ID and XML to
/// embed. A live archive member can supply /manifestdependency, so we
/// can only generate the manifest after archive extraction.
pub fn create(args: &Args) -> Option<(u16, Vec<u8>)> {
    match args.manifest {
        Manifest::No => return None,
        Manifest::Default if args.directives.manifest_dependencies.is_empty() => return None,
        _ => {}
    }

    let mut xml = manifest_xml(args);
    if !args.manifest_inputs.is_empty() {
        xml = merge_manifests(&xml, &args.manifest_inputs).unwrap_or_else(|e| fatal!("{e}"));
    }

    if let Manifest::Embed(id) = args.manifest {
        return Some((id, xml));
    }
    let path = args.manifest_file.clone().unwrap_or_else(|| {
        let mut name = args.output.as_os_str().to_owned();
        name.push(".manifest");
        PathBuf::from(name)
    });
    fs::write(&path, xml).unwrap_or_else(|e| fatal!("{}: {e}", path.display()));
    None
}

fn manifest_xml(args: &Args) -> Vec<u8> {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
"#,
    );
    if let Some((level, access)) = &args.manifest_uac {
        writeln!(
            xml,
            r#"  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="{level}" uiAccess="{access}"/>
      </requestedPrivileges>
    </security>
  </trustInfo>"#
        )
        .unwrap();
    }

    // A library can put identical /manifestdependency directives in
    // every member. Keep each distinct one in first-occurrence order.
    let mut seen = HashSet::new();
    for dep in &args.directives.manifest_dependencies {
        if seen.insert(dep) {
            writeln!(
                xml,
                r#"  <dependency>
    <dependentAssembly>
      <assemblyIdentity {dep}/>
    </dependentAssembly>
  </dependency>"#
            )
            .unwrap();
        }
    }
    xml.push_str("</assembly>\n");
    xml.into_bytes()
}

// Merging arbitrary XML documents requires the platform manifest tool.
// Look it up in absolute PATH entries so the input directory cannot
// supply an mt.exe through Windows' executable search order.
fn merge_manifests(xml: &[u8], inputs: &[PathBuf]) -> Result<Vec<u8>, String> {
    let name = if cfg!(windows) { "mt.exe" } else { "llvm-mt" };
    let tool = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .map(|p| p.join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("/manifestinput requires {name} on PATH"))?;

    let dir = temp_dir()?;
    let result = run_mt(&tool, &dir, xml, inputs);
    let _ = fs::remove_dir_all(&dir);
    result
}

// A previous link with a recycled process ID may have been interrupted.
fn temp_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
    for n in 0..100 {
        let dir = base.join(format!("mold-mt-{pid}-{n}"));
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    Err(format!("{}: cannot create temporary directory", base.display()))
}

fn run_mt(tool: &Path, dir: &Path, xml: &[u8], inputs: &[PathBuf]) -> Result<Vec<u8>, String> {
    let default = dir.join("default.manifest");
    let output = dir.join("merged.manifest");
    fs::write(&default, xml).map_err(|e| format!("{}: {e}", default.display()))?;

    let mut cmd = Command::new(tool);
    cmd.arg("/nologo").arg("/manifest").arg(default);
    for input in inputs {
        let path = std::path::absolute(input).map_err(|e| format!("{}: {e}", input.display()))?;
        cmd.arg("/manifest").arg(path);
    }
    let mut out = std::ffi::OsString::from("/out:");
    out.push(&output);
    let status = cmd.arg(out).status().map_err(|e| format!("{}: {e}", tool.display()))?;
    if !status.success() {
        return Err(format!("{} failed to merge manifests ({status})", tool.display()));
    }
    fs::read(&output).map_err(|e| format!("{}: {e}", output.display()))
}

#[test]
fn side_by_side() {
    let dir = std::env::temp_dir().join(format!("mold-manifest-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut args = Args { output: dir.join("app.exe"), ..Default::default() };
    assert!(create(&args).is_none());
    let path = dir.join("app.exe.manifest");
    assert!(!path.exists());
    args.directives.manifest_dependencies.push("name='Example'".to_owned());
    assert!(create(&args).is_none());
    let xml = fs::read_to_string(path).unwrap();
    assert!(xml.contains("name='Example'"));
    assert!(!xml.contains("trustInfo"));

    args.manifest = Manifest::SideBySide;
    args.directives.manifest_dependencies.clear();
    args.manifest_file = Some(dir.join("custom.manifest"));
    assert!(create(&args).is_none());
    assert!(dir.join("custom.manifest").exists());
    fs::remove_dir_all(dir).unwrap();
}
