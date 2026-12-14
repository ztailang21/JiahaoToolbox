use std::{collections::BTreeMap, env, fs, path::PathBuf};

type ResourceTree = BTreeMap<u32, BTreeMap<u32, Vec<u8>>>;

fn put16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn get16(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(buf[offset..offset + 2].try_into().unwrap())
}

fn get32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap())
}

fn resources() -> ResourceTree {
    let ico = include_bytes!("app.ico");
    let count = get16(ico, 4);
    let mut tree = ResourceTree::new();
    let mut group = ico[..6].to_vec();
    for i in 0..count {
        let offset = 6 + usize::from(i) * 16;
        let size = get32(ico, offset + 8) as usize;
        let start = get32(ico, offset + 12) as usize;
        let id = i + 1;
        tree.entry(3).or_default().insert(id.into(), ico[start..start + size].to_vec());
        group.extend_from_slice(&ico[offset..offset + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    tree.entry(14).or_default().insert(1, group);
    tree.entry(24).or_default().insert(1, include_bytes!("app.manifest").to_vec());
    tree
}

fn directory(section: &mut Vec<u8>, entries: usize) -> usize {
    let at = section.len();
    section.resize(at + 16 + entries * 8, 0);
    put16(section, at + 14, entries as u16);
    at
}

fn entry(section: &mut [u8], dir: usize, index: usize, id: u32, offset: usize, child: bool) {
    let at = dir + 16 + index * 8;
    put32(section, at, id);
    put32(section, at + 4, offset as u32 | if child { 1 << 31 } else { 0 });
}

fn coff(tree: ResourceTree) -> Vec<u8> {
    let mut section = Vec::new();
    let mut leaves = Vec::new();
    let root = directory(&mut section, tree.len());
    for (i, (kind, names)) in tree.into_iter().enumerate() {
        let type_dir = directory(&mut section, names.len());
        entry(&mut section, root, i, kind, type_dir, true);
        for (j, (id, data)) in names.into_iter().enumerate() {
            let lang_dir = directory(&mut section, 1);
            entry(&mut section, type_dir, j, id, lang_dir, true);
            leaves.push((lang_dir, data));
        }
    }
    let descriptors = section.len();
    section.resize(descriptors + leaves.len() * 16, 0);
    let mut relocations = Vec::new();
    for (i, (lang, data)) in leaves.into_iter().enumerate() {
        let descriptor = descriptors + i * 16;
        entry(&mut section, lang, 0, 0, descriptor, false);
        let data_offset = section.len();
        put32(&mut section, descriptor, data_offset as u32);
        put32(&mut section, descriptor + 4, data.len() as u32);
        section.extend_from_slice(&data);
        section.resize(section.len().next_multiple_of(4), 0);
        relocations.extend_from_slice(&(descriptor as u32).to_le_bytes());
        relocations.extend_from_slice(&0u32.to_le_bytes()); // .rsrc section symbol
        relocations.extend_from_slice(&3u16.to_le_bytes()); // IMAGE_REL_AMD64_ADDR32NB
    }

    let reloc_offset = 60 + section.len();
    let symbol_offset = reloc_offset + relocations.len();
    let mut obj = vec![0; 60];
    put16(&mut obj, 0, 0x8664);
    put16(&mut obj, 2, 1);
    put32(&mut obj, 8, symbol_offset as u32);
    put32(&mut obj, 12, 1);
    obj[20..25].copy_from_slice(b".rsrc");
    put32(&mut obj, 36, section.len() as u32);
    put32(&mut obj, 40, 60);
    put32(&mut obj, 44, reloc_offset as u32);
    put16(&mut obj, 52, (relocations.len() / 10) as u16);
    put32(&mut obj, 56, 0x4030_0040);
    obj.extend(section);
    obj.extend(relocations);
    let mut symbol = [0; 18];
    symbol[..5].copy_from_slice(b".rsrc");
    put16(&mut symbol, 12, 1);
    symbol[16] = 3; // IMAGE_SYM_CLASS_STATIC
    obj.extend(symbol);
    obj.extend_from_slice(&4u32.to_le_bytes());
    obj
}

fn main() {
    println!("cargo:rerun-if-changed=app.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("assets.o");
    fs::write(&out, coff(resources())).expect("write Windows resource COFF");
    println!("cargo:rustc-link-arg-bin=JiahaoToolbox={}", out.display());
}
