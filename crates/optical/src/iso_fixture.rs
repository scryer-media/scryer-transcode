//! A minimal ISO 9660 image for tests: one primary volume descriptor, one
//! sector per directory, every file contiguous. Enough for the disc reader
//! to list and read it; nothing a real mastering tool would need.
use std::collections::BTreeMap;

const SECTOR: usize = 2048;
/// The first sector after the descriptors (16 primary, 17 terminator).
const FIRST: u32 = 18;

fn both32(at: &mut [u8], value: u32) {
    at[..4].copy_from_slice(&value.to_le_bytes());
    at[4..8].copy_from_slice(&value.to_be_bytes());
}

fn record(name: &[u8], sector: u32, length: usize, directory: bool) -> Vec<u8> {
    let size = 33 + name.len() + (name.len() + 1) % 2;
    let mut bytes = vec![0; size];
    bytes[0] = size as u8;
    both32(&mut bytes[2..10], sector);
    both32(&mut bytes[10..18], length as u32);
    bytes[25] = if directory { 2 } else { 0 };
    bytes[28..32].copy_from_slice(&[1, 0, 0, 1]);
    bytes[32] = name.len() as u8;
    bytes[33..33 + name.len()].copy_from_slice(name);
    bytes
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// An image holding `files`, each `(path, bytes)` with `/` separators.
pub(crate) fn iso(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut directories = BTreeMap::from([(String::new(), 0_u32)]);
    for (path, _) in files {
        let mut dir = parent(path);
        while !dir.is_empty() {
            directories.insert(dir.to_owned(), 0);
            dir = parent(dir);
        }
    }
    for (index, sector) in directories.values_mut().enumerate() {
        *sector = FIRST + index as u32;
    }
    let mut next = FIRST + directories.len() as u32;
    let mut placed = Vec::new();
    for (path, bytes) in files {
        placed.push((*path, next, bytes));
        next += bytes.len().div_ceil(SECTOR).max(1) as u32;
    }
    let mut image = vec![0; next as usize * SECTOR];
    let primary = &mut image[16 * SECTOR..17 * SECTOR];
    primary[..7].copy_from_slice(b"\x01CD001\x01");
    both32(&mut primary[80..88], next);
    primary[128..132].copy_from_slice(&[0, 8, 8, 0]);
    primary[156..190].copy_from_slice(&record(&[0], directories[""], SECTOR, true));
    image[17 * SECTOR..17 * SECTOR + 7].copy_from_slice(b"\xffCD001\x01");
    for (dir, sector) in &directories {
        let mut contents = record(&[0], *sector, SECTOR, true);
        let up = directories[parent(dir)];
        contents.extend(record(&[1], up, SECTOR, true));
        for (child, child_sector) in &directories {
            if !child.is_empty() && parent(child) == dir {
                contents.extend(record(name(child).as_bytes(), *child_sector, SECTOR, true));
            }
        }
        for (path, file_sector, bytes) in &placed {
            if parent(path) == dir {
                let entry = format!("{};1", name(path));
                contents.extend(record(entry.as_bytes(), *file_sector, bytes.len(), false));
            }
        }
        assert!(contents.len() <= SECTOR, "the fixture keeps each directory in one sector");
        let at = *sector as usize * SECTOR;
        image[at..at + contents.len()].copy_from_slice(&contents);
    }
    for (_, sector, bytes) in placed {
        let at = sector as usize * SECTOR;
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }
    image
}
