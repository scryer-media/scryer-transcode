//! Builds class files, JARs and the small navigation files of a disc.

use crate::disc::MemoryDisc;
use std::collections::BTreeMap;

pub const PUBLIC: u16 = 0x0001;
pub const STATIC: u16 = 0x0008;
pub const SYNCHRONIZED: u16 = 0x0020;
pub const INTERFACE: u16 = 0x0200;
pub const ABSTRACT: u16 = 0x0400;

pub mod op {
    pub const ILOAD: u8 = 0x15;
    pub const LLOAD: u8 = 0x16;
    pub const ALOAD: u8 = 0x19;
    pub const FCONST_0: u8 = 0x0b;
    pub const ALOAD_0: u8 = 0x2a;
    pub const ALOAD_1: u8 = 0x2b;
    pub const ISTORE: u8 = 0x36;
    pub const LSTORE: u8 = 0x37;
    pub const ASTORE: u8 = 0x3a;
    pub const POP: u8 = 0x57;
    pub const DUP: u8 = 0x59;
    pub const IADD: u8 = 0x60;
    pub const ISUB: u8 = 0x64;
    pub const LSUB: u8 = 0x65;
    pub const IMUL: u8 = 0x68;
    pub const LMUL: u8 = 0x69;
    pub const IDIV: u8 = 0x6c;
    pub const FDIV: u8 = 0x6e;
    pub const IREM: u8 = 0x70;
    pub const INEG: u8 = 0x74;
    pub const ISHR: u8 = 0x7a;
    pub const IUSHR: u8 = 0x7c;
    pub const L2I: u8 = 0x88;
    pub const F2I: u8 = 0x8b;
    pub const I2B: u8 = 0x91;
    pub const FCMPG: u8 = 0x96;
    pub const FCMPL: u8 = 0x95;
    pub const IF_NE: u8 = 0x9a;
    pub const IF_GE: u8 = 0x9c;
    pub const IF_ICMPNE: u8 = 0xa0;
    pub const IF_ICMPGE: u8 = 0xa2;
    pub const GOTO: u8 = 0xa7;
    pub const IRETURN: u8 = 0xac;
    pub const RETURN: u8 = 0xb1;
    pub const GETSTATIC: u8 = 0xb2;
    pub const PUTSTATIC: u8 = 0xb3;
    pub const GETFIELD: u8 = 0xb4;
    pub const PUTFIELD: u8 = 0xb5;
    pub const VIRTUAL: u8 = 0xb6;
    pub const SPECIAL: u8 = 0xb7;
    pub const STATIC: u8 = 0xb8;
    pub const NEW: u8 = 0xbb;
    pub const ATHROW: u8 = 0xbf;
    pub const MONITOR_ENTER: u8 = 0xc2;
    pub const MONITOR_EXIT: u8 = 0xc3;
}

#[derive(Default)]
struct Pool {
    bytes: Vec<u8>,
    known: BTreeMap<Vec<u8>, u16>,
    next: u16,
}

impl Pool {
    fn add(&mut self, entry: Vec<u8>, slots: u16) -> u16 {
        if let Some(index) = self.known.get(&entry) {
            return *index;
        }
        self.next += 1;
        let index = self.next;
        self.next += slots - 1;
        self.bytes.extend(&entry);
        self.known.insert(entry, index);
        index
    }

    fn text(&mut self, text: &str) -> u16 {
        let mut entry = vec![1];
        entry.extend((text.len() as u16).to_be_bytes());
        entry.extend(text.as_bytes());
        self.add(entry, 1)
    }

    fn one(&mut self, tag: u8, index: u16) -> u16 {
        let [high, low] = index.to_be_bytes();
        self.add(vec![tag, high, low], 1)
    }

    fn class(&mut self, name: &str) -> u16 {
        let name = self.text(name);
        self.one(7, name)
    }

    fn string(&mut self, text: &str) -> u16 {
        let text = self.text(text);
        self.one(8, text)
    }

    fn two(&mut self, tag: u8, first: u16, second: u16) -> u16 {
        let mut entry = vec![tag];
        entry.extend(first.to_be_bytes());
        entry.extend(second.to_be_bytes());
        self.add(entry, 1)
    }

    fn member(&mut self, tag: u8, class: &str, name: &str, descriptor: &str) -> u16 {
        let class = self.class(class);
        let (name, descriptor) = (self.text(name), self.text(descriptor));
        let name = self.two(12, name, descriptor);
        self.two(tag, class, name)
    }
}

#[derive(Clone, Copy)]
pub struct Place(usize);

pub struct Code<'a> {
    pool: &'a mut Pool,
    bytes: Vec<u8>,
    places: Vec<Option<usize>>,
    jumps: Vec<(usize, Place)>,
    handlers: Vec<(Place, Place, Place, u16)>,
}

impl Code<'_> {
    pub fn op(&mut self, op: u8) -> &mut Self {
        self.bytes.push(op);
        self
    }

    pub fn ops(&mut self, ops: &[u8]) -> &mut Self {
        self.bytes.extend(ops);
        self
    }

    fn wide(&mut self, op: u8, index: u16) -> &mut Self {
        self.bytes.push(op);
        self.bytes.extend(index.to_be_bytes());
        self
    }

    pub fn local(&mut self, op: u8, index: u8) -> &mut Self {
        self.ops(&[op, index])
    }

    pub fn int(&mut self, value: i32) -> &mut Self {
        let mut entry = vec![3];
        entry.extend(value.to_be_bytes());
        let index = self.pool.add(entry, 1);
        self.wide(0x13, index)
    }

    pub fn long(&mut self, value: i64) -> &mut Self {
        let mut entry = vec![5];
        entry.extend(value.to_be_bytes());
        let index = self.pool.add(entry, 2);
        self.wide(0x14, index)
    }

    pub fn text(&mut self, text: &str) -> &mut Self {
        let index = self.pool.string(text);
        self.wide(0x13, index)
    }

    pub fn class(&mut self, op: u8, name: &str) -> &mut Self {
        let index = self.pool.class(name);
        self.wide(op, index)
    }

    pub fn field(&mut self, op: u8, class: &str, name: &str, descriptor: &str) -> &mut Self {
        let index = self.pool.member(9, class, name, descriptor);
        self.wide(op, index)
    }

    pub fn call(&mut self, op: u8, class: &str, name: &str, descriptor: &str) -> &mut Self {
        let index = self.pool.member(10, class, name, descriptor);
        self.wide(op, index)
    }

    pub fn interface(&mut self, class: &str, name: &str, descriptor: &str, slots: u8) -> &mut Self {
        let index = self.pool.member(11, class, name, descriptor);
        self.wide(0xb9, index).ops(&[slots, 0])
    }

    pub fn place(&mut self) -> Place {
        self.places.push(None);
        Place(self.places.len() - 1)
    }

    pub fn here(&mut self, place: Place) -> &mut Self {
        self.places[place.0] = Some(self.bytes.len());
        self
    }

    pub fn jump(&mut self, op: u8, to: Place) -> &mut Self {
        self.jumps.push((self.bytes.len(), to));
        self.wide(op, 0)
    }

    pub fn handler(&mut self, start: Place, end: Place, handler: Place, class: &str) -> &mut Self {
        let class = self.pool.class(class);
        self.handlers.push((start, end, handler, class));
        self
    }

    fn at(&self, place: Place) -> usize {
        self.places[place.0].expect("a place that was put somewhere")
    }

    fn finish(mut self) -> Vec<u8> {
        for (from, to) in &self.jumps {
            let away = self.at(*to) as i64 - *from as i64;
            self.bytes[from + 1..from + 3].copy_from_slice(&(away as i16).to_be_bytes());
        }
        let mut body = Vec::new();
        body.extend(64u16.to_be_bytes());
        body.extend(64u16.to_be_bytes());
        body.extend((self.bytes.len() as u32).to_be_bytes());
        body.extend(&self.bytes);
        body.extend((self.handlers.len() as u16).to_be_bytes());
        for (start, end, handler, class) in &self.handlers {
            for value in [self.at(*start) as u16, self.at(*end) as u16, self.at(*handler) as u16, *class] {
                body.extend(value.to_be_bytes());
            }
        }
        body.extend(0u16.to_be_bytes());
        body
    }
}

pub struct ClassBuilder {
    name: String,
    parent: String,
    access: u16,
    pool: Pool,
    interfaces: Vec<u16>,
    fields: Vec<[u16; 3]>,
    methods: Vec<([u16; 3], Option<Vec<u8>>)>,
}

impl ClassBuilder {
    pub fn new(name: &str, parent: &str) -> Self {
        ClassBuilder {
            name: name.into(),
            parent: parent.into(),
            access: PUBLIC,
            pool: Pool::default(),
            interfaces: Vec::new(),
            fields: Vec::new(),
            methods: Vec::new(),
        }
    }

    pub fn access(&mut self, access: u16) -> &mut Self {
        self.access = access;
        self
    }

    pub fn implements(&mut self, name: &str) -> &mut Self {
        let class = self.pool.class(name);
        self.interfaces.push(class);
        self
    }

    pub fn field(&mut self, access: u16, name: &str, descriptor: &str) -> &mut Self {
        let row = [access, self.pool.text(name), self.pool.text(descriptor)];
        self.fields.push(row);
        self
    }

    pub fn declare(&mut self, name: &str, descriptor: &str) -> &mut Self {
        let row = [PUBLIC | ABSTRACT, self.pool.text(name), self.pool.text(descriptor)];
        self.methods.push((row, None));
        self
    }

    pub fn method(&mut self, access: u16, name: &str, descriptor: &str, write: impl FnOnce(&mut Code)) -> &mut Self {
        let row = [access, self.pool.text(name), self.pool.text(descriptor)];
        let mut code = Code { pool: &mut self.pool, bytes: Vec::new(), places: Vec::new(), jumps: Vec::new(), handlers: Vec::new() };
        write(&mut code);
        let body = code.finish();
        self.methods.push((row, Some(body)));
        self
    }

    /// A constructor that only calls the parent's.
    pub fn constructor(&mut self) -> &mut Self {
        let parent = self.parent.clone();
        self.method(PUBLIC, "<init>", "()V", |code| {
            code.op(op::ALOAD_0).call(op::SPECIAL, &parent, "<init>", "()V").op(op::RETURN);
        })
    }

    pub fn build(&mut self) -> (String, Vec<u8>) {
        let (name, parent, code) = (self.pool.class(&self.name.clone()), self.pool.class(&self.parent.clone()), self.pool.text("Code"));
        let mut file = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 46];
        file.extend((self.pool.next + 1).to_be_bytes());
        file.extend(&self.pool.bytes);
        for value in [self.access, name, parent, self.interfaces.len() as u16] {
            file.extend(value.to_be_bytes());
        }
        for interface in &self.interfaces {
            file.extend(interface.to_be_bytes());
        }
        file.extend((self.fields.len() as u16).to_be_bytes());
        for field in &self.fields {
            for value in field {
                file.extend(value.to_be_bytes());
            }
            file.extend([0, 0]);
        }
        file.extend((self.methods.len() as u16).to_be_bytes());
        for (row, body) in &self.methods {
            for value in row {
                file.extend(value.to_be_bytes());
            }
            match body {
                Some(body) => {
                    file.extend(1u16.to_be_bytes());
                    file.extend(code.to_be_bytes());
                    file.extend((body.len() as u32).to_be_bytes());
                    file.extend(body);
                }
                None => file.extend([0, 0]),
            }
        }
        file.extend([0, 0]);
        (self.name.clone(), file)
    }
}

/// A JAR whose entries are stored as they are.
pub fn jar(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut file = Vec::new();
    let mut directory = Vec::new();
    for (name, data) in entries {
        let header = file.len() as u32;
        let size = (data.len() as u32).to_le_bytes();
        let name_size = (name.len() as u16).to_le_bytes();
        file.extend(0x0403_4b50u32.to_le_bytes());
        file.extend([0; 14]);
        file.extend(size);
        file.extend(size);
        file.extend(name_size);
        file.extend([0, 0]);
        file.extend(name.as_bytes());
        file.extend(data);
        directory.extend(0x0201_4b50u32.to_le_bytes());
        directory.extend([0; 16]);
        directory.extend(size);
        directory.extend(size);
        directory.extend(name_size);
        directory.extend([0; 12]);
        directory.extend(header.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let (at, size) = (file.len() as u32, directory.len() as u32);
    file.extend(directory);
    file.extend(0x0605_4b50u32.to_le_bytes());
    file.extend([0; 4]);
    for _ in 0..2 {
        file.extend((entries.len() as u16).to_le_bytes());
    }
    file.extend(size.to_le_bytes());
    file.extend(at.to_le_bytes());
    file.extend([0, 0]);
    file
}

fn title_entry(object: &str) -> Vec<u8> {
    let mut entry = vec![0x80, 0, 0, 0, 0xc0, 0];
    entry.extend(object.as_bytes());
    entry.push(0);
    entry
}

/// No first play title, a top menu, and one title.
pub fn index() -> Vec<u8> {
    let mut file = b"INDX0200".to_vec();
    file.extend(78u32.to_be_bytes());
    file.resize(78, 0);
    file.extend([0; 4]);
    file.extend([0; 12]);
    file.extend(title_entry("00000"));
    file.extend(1u16.to_be_bytes());
    file.extend(title_entry("00001"));
    file
}

fn text(file: &mut Vec<u8>, text: &str) {
    file.push(text.len() as u8);
    file.extend(text.as_bytes());
    if text.len().is_multiple_of(2) {
        file.push(0);
    }
}

pub fn java_object(main_class: &str) -> Vec<u8> {
    java_object_with(main_class, 1 << 20, &[])
}

/// An object with the flags beside the count of the playlists it lists.
pub fn java_object_with(main_class: &str, flags: u32, playlists: &[&str]) -> Vec<u8> {
    let mut fields = vec![0; 4];
    fields.extend(0x1000u16.to_be_bytes());
    fields.extend([0, 2, 2, 0, 0, 0]);
    fields.extend([128, 0]);
    fields.extend([0, 0]);
    text(&mut fields, "");
    fields.extend([0, 0]);
    text(&mut fields, "00001");
    text(&mut fields, "");
    text(&mut fields, main_class);
    fields.push(0);

    let mut table = vec![1, 0, 1, 0];
    table.extend(0x7fff_0001u32.to_be_bytes());
    table.extend(0x4001u16.to_be_bytes());
    table.extend([0, 0]);
    table.extend((fields.len() as u32).to_be_bytes());
    table.extend(fields);

    let mut file = b"BDJO0200".to_vec();
    file.resize(48, 0);
    let mut terminal = b"00000".to_vec();
    terminal.push(1 << 4);
    file.extend((terminal.len() as u32).to_be_bytes());
    file.extend(terminal);
    file.extend(0u32.to_be_bytes());
    file.extend((4 + 6 * playlists.len() as u32).to_be_bytes());
    file.extend(((playlists.len() as u32) << 21 | flags).to_be_bytes());
    for playlist in playlists {
        file.extend(playlist.as_bytes());
        file.push(0);
    }
    file.extend((table.len() as u32).to_be_bytes());
    file.extend(table);
    file.extend(u32::MAX.to_be_bytes());
    file
}

/// A playlist of one item.
pub fn playlist(seconds: u32) -> Vec<u8> {
    playlist_of(seconds, vec![0; 32])
}

/// A playlist of one item with streams in these languages.
pub fn playlist_with(seconds: u32, audio: &[&str], subtitles: &[&str]) -> Vec<u8> {
    let mut item = vec![0; 32 + 4];
    item.extend([0, audio.len() as u8, subtitles.len() as u8, 0, 0, 0, 0]);
    item.extend([0; 5]);
    for language in audio {
        item.extend([0, 5, 0x81, 0x31]);
        item.extend(language.as_bytes());
    }
    for language in subtitles {
        item.extend([0, 4, 0x90]);
        item.extend(language.as_bytes());
    }
    playlist_of(seconds, item)
}

pub fn playlist_of(seconds: u32, mut item: Vec<u8>) -> Vec<u8> {
    let length = item.len() as u16;
    item[16..20].copy_from_slice(&(seconds * 45_000).to_be_bytes());
    let mut file = b"MPLS0200".to_vec();
    file.extend(40u32.to_be_bytes());
    file.extend((40u32 + 12 + u32::from(length)).to_be_bytes());
    file.resize(40, 0);
    file.extend([0; 6]);
    file.extend([0, 1, 0, 0]);
    file.extend(length.to_be_bytes());
    file.extend(item);
    file.extend([0; 6]);
    file
}

pub fn disc(main_class: &str, classes: &[(String, Vec<u8>)]) -> MemoryDisc {
    let mut disc = MemoryDisc::new();
    disc.insert("BDMV/index.bdmv", index());
    disc.insert("BDMV/BDJO/00000.bdjo", java_object(main_class));
    disc.insert("BDMV/BDJO/00001.bdjo", java_object(main_class));
    let entries: Vec<_> = classes.iter().map(|(name, data)| (format!("{name}.class"), data.clone())).collect();
    disc.insert("BDMV/JAR/00001.jar", jar(&entries));
    disc
}
