//! Generate the application's XML manifest. Embedded manifests share
//! the normal resource directory with .res inputs.

use std::collections::HashSet;
use std::fmt::Write;
use std::fs;
use std::path::PathBuf;

use mold_common::fatal;
use xml::attribute::OwnedAttribute;
use xml::reader::XmlEvent;
use xml::writer::XmlEvent as WriteEvent;
use xml::{EmitterConfig, EventWriter, ParserConfig};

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

    let xml = manifest_xml(args).unwrap_or_else(|e| fatal!("{e}"));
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

const HEADER: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
const ASM: &str = "urn:schemas-microsoft-com:asm.v1";
const ASM2: &str = "urn:schemas-microsoft-com:asm.v2";
const ASM3: &str = "urn:schemas-microsoft-com:asm.v3";
const COMPAT: &str = "urn:schemas-microsoft-com:compatibility.v1";

fn manifest_xml(args: &Args) -> Result<Vec<u8>, String> {
    let mut xml = format!(r#"{HEADER}<assembly xmlns="{ASM}" manifestVersion="1.0">"#);
    if let Some((level, access)) = &args.manifest_uac {
        write!(xml, r#"<trustInfo xmlns="{ASM3}"><security><requestedPrivileges>"#).unwrap();
        write!(xml, r#"<requestedExecutionLevel level="{level}" uiAccess="{access}"/>"#).unwrap();
        xml.push_str("</requestedPrivileges></security></trustInfo>");
    }

    // A library can put identical /manifestdependency directives in
    // every member. Keep each distinct one in first-occurrence order.
    let mut seen = HashSet::new();
    for dep in &args.directives.manifest_dependencies {
        if seen.insert(dep) {
            xml.push_str("<dependency><dependentAssembly>");
            write!(xml, "<assemblyIdentity {dep}/>").unwrap();
            xml.push_str("</dependentAssembly></dependency>");
        }
    }
    xml.push_str("</assembly>");

    // Most links need no XML parsing at all.
    if args.manifest_inputs.is_empty() {
        return Ok(xml.into_bytes());
    }

    let mut root =
        Element::parse(xml.as_bytes()).map_err(|e| format!("/manifestdependency: {e}"))?;
    for path in &args.manifest_inputs {
        let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Element::parse(&data)
            .and_then(|input| root.merge(input))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }

    let mut out = EmitterConfig::new()
        .write_document_declaration(false)
        .pad_self_closing(false)
        .create_writer(HEADER.as_bytes().to_vec());
    root.write(&mut out, "");
    Ok(out.into_inner())
}

enum Node {
    Element(Element),
    Text(String),
}

// Compare elements by namespace URI, regardless of the prefix used in
// each input. Write them back using the default namespace.
struct Element {
    ns: String,
    name: String,
    attrs: Vec<OwnedAttribute>,
    children: Vec<Node>,
}

impl Element {
    fn parse(data: &[u8]) -> Result<Self, String> {
        let reader = ParserConfig::new()
            .allow_multiple_root_elements(false)
            .cdata_to_characters(true)
            .create_reader(data);
        let mut stack = Vec::new();
        let mut root = None;
        let mut default_ns = "";
        for event in reader {
            match event.map_err(|e| e.to_string())? {
                XmlEvent::StartElement { name, attributes, .. } => {
                    if stack.is_empty() {
                        if name.local_name != "assembly" {
                            return Err("expected <assembly> as the root element".into());
                        }
                        if name.namespace.is_none() {
                            default_ns = ASM;
                        }
                    }
                    if stack.len() >= 128 {
                        return Err("manifest nested too deeply".into());
                    }
                    stack.push(Self {
                        ns: name.namespace.unwrap_or_else(|| default_ns.into()),
                        name: name.local_name,
                        attrs: attributes,
                        children: Vec::new(),
                    });
                }
                XmlEvent::EndElement { .. } => {
                    let child = stack.pop().unwrap();
                    if let Some(parent) = stack.last_mut() {
                        parent.add(Node::Element(child))?;
                    } else {
                        root = Some(child);
                    }
                }
                XmlEvent::Characters(s) => {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(Node::Text(s));
                    }
                }
                XmlEvent::Doctype { .. } => return Err("unexpected DOCTYPE in manifest".into()),
                _ => {}
            }
        }
        root.ok_or_else(|| "missing <assembly> element".into())
    }

    fn merge(&mut self, other: Self) -> Result<(), String> {
        // mt.exe prefers the earliest assembly namespace used by either input.
        if other.is_asm() && other.ns < self.ns {
            self.ns = other.ns;
        }
        for attr in other.attrs {
            let name = &attr.name.local_name;
            if let Some(old) = self
                .attrs
                .iter()
                .find(|a| a.name.local_name == *name && a.name.namespace == attr.name.namespace)
            {
                if !old.value.eq_ignore_ascii_case(&attr.value) {
                    return Err(format!(
                        "conflicting {name} values in <{}>: {:?} and {:?}",
                        self.name, old.value, attr.value
                    ));
                }
            } else if self.name == "assemblyIdentity" {
                return Err(format!("missing {name} in previous <assemblyIdentity>"));
            } else {
                self.attrs.push(attr);
            }
        }
        for child in other.children {
            self.add(child)?;
        }
        Ok(())
    }

    fn is_asm(&self) -> bool {
        matches!(self.ns.as_str(), ASM | ASM2 | ASM3)
    }

    fn file_name(&self) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.name.local_name == "name" && a.name.namespace.is_none())
            .map(|a| a.value.as_str())
    }

    // mt.exe compares repeated entries in order, ignoring case in
    // attribute values and text. Keep the spelling of the first entry.
    fn is_equivalent_to(&self, other: &Self) -> bool {
        self.name == other.name
            && self.ns == other.ns
            && self.attrs.len() == other.attrs.len()
            && self
                .attrs
                .iter()
                .zip(&other.attrs)
                .all(|(a, b)| a.name == b.name && a.value.eq_ignore_ascii_case(&b.value))
            && self.children.len() == other.children.len()
            && self.children.iter().zip(&other.children).all(|(a, b)| match (a, b) {
                (Node::Element(a), Node::Element(b)) => a.is_equivalent_to(b),
                (Node::Text(a), Node::Text(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            })
    }

    fn add(&mut self, node: Node) -> Result<(), String> {
        let Node::Element(child) = node else {
            self.children.push(node);
            return Ok(());
        };
        for old in &mut self.children {
            let Node::Element(old) = old else { continue };
            if old.name != child.name || old.ns != child.ns && !(old.is_asm() && child.is_asm()) {
                continue;
            }

            // Merge containers, remove duplicates of repeatable entries,
            // and preserve unknown extensions as they are.
            let merge = match child.ns.as_str() {
                ASM | ASM2 | ASM3 => match child.name.as_str() {
                    "assemblyIdentity" if self.name == "assembly" => true,
                    "file" => {
                        let Some((a, b)) = old.file_name().zip(child.file_name()) else { continue };
                        if !a.eq_ignore_ascii_case(b) {
                            continue;
                        }
                        true
                    }
                    "trustInfo"
                    | "security"
                    | "requestedPrivileges"
                    | "requestedExecutionLevel"
                    | "applicationRequestMinimum"
                    | "application"
                    | "windowsSettings" => true,
                    "dependency"
                    | "description"
                    | "noInherit"
                    | "noInheritable"
                    | "comClass"
                    | "typelib"
                    | "comInterfaceExternalProxyStub"
                    | "comInterfaceProxyStub"
                    | "PermissionSet"
                    | "defaultAssemblyRequest" => false,
                    _ => continue,
                },
                COMPAT => match child.name.as_str() {
                    "compatibility" | "application" => true,
                    "supportedOS" | "maxversiontested" => false,
                    _ => continue,
                },
                ns if self.name == "windowsSettings" && ns.ends_with("/WindowsSettings") => false,
                _ => continue,
            };
            if merge {
                return old.merge(child);
            }
            if old.is_equivalent_to(&child) {
                return Ok(());
            }
        }
        self.children.push(Node::Element(child));
        Ok(())
    }

    // Follow the SDK's element order. In particular noInherit and
    // assemblyIdentity must come before the linker's dependencies.
    fn sort_children(&mut self) {
        let order: &[&str] = match (self.ns.as_str(), self.name.as_str()) {
            (ASM, "assembly") => &[
                "noInherit",
                "noInheritable",
                "assemblyIdentity",
                "description",
                "dependency",
                "file",
                "trustInfo",
                "application",
                "compatibility",
            ],
            (ASM | ASM2 | ASM3, "windowsSettings") => &[
                "dpiAware",
                "dpiAwareness",
                "disableTheming",
                "printerDriverIsolation",
                "disableWindowFiltering",
                "ultraHighResolutionScrollingAware",
                "highResolutionScrollingAware",
                "longPathAware",
                "gdiScaling",
                "activeCodePage",
                "heapType",
            ],
            (COMPAT, "application") => &["supportedOS", "maxversiontested"],
            _ => return,
        };
        self.children.sort_by_key(|node| match node {
            Node::Element(e) => order.iter().position(|&s| s == e.name).unwrap_or(order.len()),
            Node::Text(_) => order.len(),
        });
    }

    fn write(mut self, out: &mut EventWriter<Vec<u8>>, parent_ns: &str) {
        self.sort_children();
        let mut start = WriteEvent::start_element(self.name.as_str());
        if self.ns != parent_ns {
            start = start.attr("xmlns", &self.ns);
        }
        for attr in &self.attrs {
            if let (Some(prefix), Some(uri)) = (&attr.name.prefix, &attr.name.namespace) {
                start = start.ns(prefix.as_str(), uri.as_str());
            }
            start = start.attr(attr.name.borrow(), &attr.value);
        }
        out.write(start).unwrap();
        for child in self.children {
            match child {
                Node::Element(e) => e.write(out, &self.ns),
                Node::Text(s) => out.write(WriteEvent::characters(&s)).unwrap(),
            }
        }
        out.write(WriteEvent::end_element()).unwrap();
    }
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

#[test]
fn merge_manifests() {
    let dir = std::env::temp_dir().join(format!("mold-merge-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let first = dir.join("first.manifest");
    let second = dir.join("second.manifest");
    let args = Args {
        manifest: Manifest::Embed(1),
        manifest_uac: Some(("asInvoker".into(), "false".into())),
        manifest_inputs: vec![first.clone(), second.clone()],
        ..Default::default()
    };

    let input = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1">
      <description> 日本語 &amp; XML </description>
      <v:trustInfo xmlns:v="urn:schemas-microsoft-com:asm.v3">
        <v:security><v:requestedPrivileges>
          <v:requestedExecutionLevel level="asInvoker"/>
        </v:requestedPrivileges></v:security>
      </v:trustInfo>
      <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
        <application><supportedOS Id="foo"/></application>
      </compatibility>
    </assembly>"#;
    fs::write(&first, input).unwrap();
    let utf16: Vec<u8> = "\u{feff}"
        .encode_utf16()
        .chain(input.replace("foo", "bar").replace("XML", "xml").encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(&second, utf16).unwrap();

    let xml = String::from_utf8(manifest_xml(&args).unwrap()).unwrap();
    assert!(!xml.contains('\n'));
    assert_eq!(xml.matches("<description>").count(), 1);
    assert!(xml.contains("<description> 日本語 &amp; XML </description>"));
    assert_eq!(xml.matches("<requestedExecutionLevel").count(), 1);
    assert!(xml.contains(r#"uiAccess="false""#));
    assert_eq!(xml.matches("<application>").count(), 1);
    assert!(xml.contains(r#"<supportedOS Id="foo"/><supportedOS Id="bar"/>"#));

    fs::write(&second, input.replace("asInvoker", "requireAdministrator")).unwrap();
    let err = manifest_xml(&args).unwrap_err();
    assert!(err.contains("second.manifest") && err.contains("level"));
    fs::write(&second, "<assembly><description></assembly>").unwrap();
    let err = manifest_xml(&args).unwrap_err();
    assert!(err.contains("second.manifest"));
    fs::remove_dir_all(dir).unwrap();
}
