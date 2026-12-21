use super::*;
use crate::cmdline::{Args, Manifest};
use crate::coff::{
    CoffObject, FileHeader, FileRecord, IMAGE_FILE_MACHINE_AMD64, IMAGE_REL_AMD64_ADDR32NB, Reloc,
    SectionHeader, Symbol16, U16, U32,
};

const BASE: u32 = 0x6000;

fn resource_file(ty: &[u16], name: &[u16], lang: u16, data: &[u8]) -> Vec<u8> {
    let mut file = vec![0; 32];
    file[..16].copy_from_slice(b"\0\0\0\0\x20\0\0\0\xff\xff\0\0\xff\xff\0\0");
    file.extend_from_slice(&(data.len() as u32).to_le_bytes());
    let header_size = (24 + (ty.len() + name.len()) * 2).next_multiple_of(4);
    file.extend_from_slice(&(header_size as u32).to_le_bytes());
    for word in ty.iter().chain(name) {
        file.extend_from_slice(&word.to_le_bytes());
    }
    file.resize(32 + header_size, 0);
    write_ul16(&mut file[32 + header_size - 10..], lang);
    file.extend_from_slice(data);
    file.resize(file.len().next_multiple_of(4), 0);
    file
}

fn write(resources: &Resources) -> Vec<u8> {
    let mut bytes = vec![0xff; resources.size() as usize];
    resources.write(&mut bytes, BASE);
    bytes
}

#[test]
fn named_and_numeric_resources() {
    // Odd number of words in the two keys requires padding before LanguageId.
    let named = resource_file(&[0x7a2e, 0], &[65, 66, 0], 0x411, b"abc");
    let english = resource_file(&[0xffff, 10], &[0xffff, 7], 0x409, b"hello");
    let french = resource_file(&[0xffff, 10], &[0xffff, 7], 0x40c, b"bonjour");
    let mut a = Resources::default();
    let mut b = Resources::default();
    for file in [&named, &french, &english] {
        a.parse(file, "a.res").unwrap();
    }
    for file in [&english, &named, &french] {
        b.parse(file, "b.res").unwrap();
    }
    let bytes = write(&a);
    assert_eq!(bytes, write(&b));
    assert_eq!(read_ul16(&bytes[12..]), 1);
    assert_eq!(read_ul16(&bytes[14..]), 1);
    let ty = read_ul32(&bytes[16..]);
    assert_ne!(ty & TAG, 0);
    let p = (ty & !TAG) as usize;
    assert_eq!(&bytes[p..p + 4], &[1, 0, 0x2e, 0x7a]);
    let names = &bytes[(read_ul32(&bytes[20..]) & !TAG) as usize..];
    let langs = &bytes[(read_ul32(&names[20..]) & !TAG) as usize..];
    assert_eq!(read_ul32(&langs[16..]), 0x411);
    assert_eq!(read_ul32(&bytes[24..]), 10);
    let names = &bytes[(read_ul32(&bytes[28..]) & !TAG) as usize..];
    assert_eq!(read_ul32(&names[16..]), 7);
    let langs = &bytes[(read_ul32(&names[20..]) & !TAG) as usize..];
    assert_eq!(read_ul32(&langs[16..]), 0x409);
    assert_eq!(read_ul32(&langs[24..]), 0x40c);
    let data = &bytes[read_ul32(&langs[20..]) as usize..];
    let off = (read_ul32(data) - BASE) as usize;
    assert_eq!(off % 8, 0);
    assert_eq!(read_ul32(&data[4..]), 5);
    assert_eq!(&bytes[off..off + 8], b"hello\0\0\0");

    let err = a.parse(&english, "dup.res").unwrap_err();
    assert!(err.contains("a.res") && err.contains("dup.res"));
}

#[test]
fn truncated_resources() {
    let bytes = resource_file(&[0xffff, 10], &[0xffff, 2], 0x409, b"data");
    for n in 0..bytes.len() {
        let mut tree = Resources::default();
        let result = tree.parse(&bytes[..n], "test.res");
        assert_eq!(result.is_ok(), n == 32);
        assert!(write(&tree).is_empty());
    }
    let bad_name = resource_file(&[0xffff, 1], &[65, 66], 0x409, b"data");
    assert!(Resources::default().parse(&bad_name, "bad.res").is_err());
}

#[test]
fn manifest() {
    let mut resources = Resources::default();
    let dep = "type='win32' name='Example' version='1.0.0.0'".to_owned();
    let mut args = Args {
        manifest: Manifest::No,
        manifest_uac: Some(("asInvoker".to_owned(), "false".to_owned())),
        ..Default::default()
    };
    resources.add_manifest(&args, std::slice::from_ref(&dep)).unwrap();
    assert_eq!(resources.size(), 0);

    args.manifest = Manifest::Embed(2);
    resources.add_manifest(&args, &[dep.clone(), dep]).unwrap();
    let bytes = write(&resources);
    assert_eq!(read_ul32(&bytes[16..]), 24);
    assert_eq!(read_ul32(&bytes[40..]), 2);
    assert_eq!(read_ul32(&bytes[64..]), 0x409);
    let start = (read_ul32(&bytes[72..]) - BASE) as usize;
    let len = read_ul32(&bytes[76..]) as usize;
    let xml = std::str::from_utf8(&bytes[start..start + len]).unwrap();
    assert_eq!(xml.matches("<dependency>").count(), 1);
    assert!(xml.contains("level=\"asInvoker\""));
    assert!(xml.contains("name='Example'"));
}

#[test]
fn resource_object() {
    // Turn the directory of a single resource into a cvtres-like object.
    // Its ADDR32NB relocation references offset 1 with an addend of 2.
    let input = resource_file(&[0xffff, 10], &[0xffff, 42], 0, b"hello");
    let mut resources = Resources::default();
    resources.parse(&input, "test.res").unwrap();
    let expected = write(&resources);
    let mut tree = expected[..88].to_vec();
    write_ul32(&mut tree[72..], 2);

    let header = FileHeader {
        machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
        num_sections: U16::new(2),
        symbol_offset: U32::new(206),
        num_symbols: U32::new(1),
        ..Default::default()
    };
    let dir = SectionHeader {
        name: *b".rsrc$01",
        size: U32::new(88),
        data_offset: U32::new(100),
        num_relocs: U16::new(1),
        reloc_offset: U32::new(196),
        ..Default::default()
    };
    let data = SectionHeader {
        name: *b".rsrc$02",
        size: U32::new(8),
        data_offset: U32::new(188),
        ..Default::default()
    };
    let rel = Reloc {
        offset: U32::new(72),
        ty: U16::new(IMAGE_REL_AMD64_ADDR32NB),
        ..Default::default()
    };
    let sym = Symbol16 { value: U32::new(1), section_number: U16::new(2), ..Default::default() };
    let mut obj = [
        header.as_bytes(),
        dir.as_bytes(),
        data.as_bytes(),
        &tree,
        b"___hello",
        rel.as_bytes(),
        sym.as_bytes(),
        &[0; 4],
    ]
    .concat();
    let mut result = Resources::default();
    result.parse_coff(&CoffObject::parse(&obj).unwrap(), "a.obj").unwrap();
    assert_eq!(write(&result), expected);

    obj[196] = 73;
    let bad = CoffObject::parse(&obj).unwrap();
    assert!(Resources::default().parse_coff(&bad, "b.obj").is_err());

    // The same bytes interpreted as an auxiliary record of the previous
    // symbol must no longer be a valid target for the relocation.
    let mut header = header;
    header.num_symbols.set(2);
    let rel = Reloc { symbol: U32::new(1), ..rel };
    let parent = Symbol16 { num_aux: 1, ..Default::default() };
    let obj = [
        header.as_bytes(),
        &obj[20..196],
        rel.as_bytes(),
        parent.as_bytes(),
        sym.as_bytes(),
        &[0; 4],
    ]
    .concat();
    let bad = CoffObject::parse(&obj).unwrap();
    let err = Resources::default().parse_coff(&bad, "aux.obj").unwrap_err();
    assert!(err.contains("invalid resource symbol"));
}
