//! `java.net`: URLs of the disc's own files. There is no network; every
//! attempt to use one fails at once, as it does on a player without a
//! connection, and is recorded.

use super::io::{drain, entry_data, input_stream, open_archive};
use super::lang::{byte_array, units_of};
use super::text::{Encoding, decode_text, encode_text};
use super::{NativeFn, Natives, no, nothing, null};
use crate::record::Refusal;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::value::{Arguments, NULL, Ref, Value};
use std::rc::Rc;

const LOCAL_ADDRESS: i32 = 0x7f00_0001;

fn refuse(vm: &mut Vm, exception: Exc, message: &str) -> Outcome {
    vm.record.refuse(vm.now, Refusal::Network);
    raise(exception, message)
}

fn no_socket(vm: &mut Vm, _: &[Value]) -> Outcome {
    refuse(vm, Exc::Socket, "Network is unreachable")
}

/// Where the text of a URL leads.
enum Place<'a> {
    File(&'a str),
    Entry { archive: &'a str, name: &'a str },
    Elsewhere,
}

fn place(text: &str) -> Place<'_> {
    let file = |text| str::strip_prefix(text, "file://localhost").or_else(|| str::strip_prefix(text, "file://")).or_else(|| str::strip_prefix(text, "file:"));
    if let Some((archive, name)) = text.strip_prefix("jar:").and_then(|rest| rest.split_once("!/")) {
        return Place::Entry { archive: file(archive).unwrap_or(archive), name };
    }
    match file(text) {
        Some(path) => Place::File(path),
        None => Place::Elsewhere,
    }
}

/// The content behind a URL.
pub(super) fn read_url(vm: &mut Vm, text: &str) -> Outcome<Rc<[u8]>> {
    match place(text) {
        Place::File(path) => vm.read_file(path),
        Place::Entry { archive, name } => {
            let jar = open_archive(vm, archive)?;
            match entry_data(vm, &jar, name)? {
                Some(data) => Ok(data),
                None => raise(Exc::FileNotFound, name),
            }
        }
        Place::Elsewhere => {
            vm.record.refuse(vm.now, Refusal::Network);
            raise(Exc::UnknownHost, "no network")
        }
    }
}

/// The name in the record of the file behind a URL.
pub(super) fn url_source(vm: &Vm, text: &str) -> String {
    match place(text) {
        Place::File(path) => vm.source_name(path),
        Place::Entry { archive, name } => crate::files::name_in_archive(&vm.source_name(archive), name),
        Place::Elsewhere => text.to_string(),
    }
}

/// The path of a `file:` URL.
pub(super) fn url_path(text: &str) -> Option<&str> {
    match place(text) {
        Place::File(path) => Some(path),
        Place::Entry { archive, .. } => Some(archive),
        Place::Elsewhere => None,
    }
}

/// The parts of a URL: protocol, host, port and file.
fn parts(text: &str) -> (&str, &str, i32, &str) {
    let (protocol, rest) = text.split_once(':').unwrap_or(("", text));
    let Some(rest) = rest.strip_prefix("//") else { return (protocol, "", -1, rest) };
    let (authority, file) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match authority.rsplit_once(':') {
        Some((host, port)) => (protocol, host, port.parse().unwrap_or(-1), file),
        None => (protocol, authority, -1, file),
    }
}

pub(super) fn url_text(vm: &Vm, r: Ref) -> Outcome<String> {
    if r.is_null() {
        return raise(Exc::NullPointer, "");
    }
    vm.text(vm.field_ref(r, "text"))
}

fn set_url(vm: &mut Vm, r: Ref, text: &str) -> Outcome {
    if !matches!(parts(text).0, "file" | "jar" | "http" | "https" | "ftp" | "bd" | "dvb") {
        return raise(Exc::MalformedUrl, "no protocol");
    }
    let text = vm.string(text)?;
    vm.set_field(r, "text", text);
    Ok(Value::Nothing)
}

/// A relative address against its context.
fn resolved(context: &str, text: &str) -> String {
    if matches!(parts(text).0, "file" | "jar" | "http" | "https" | "ftp" | "bd" | "dvb") {
        return text.to_string();
    }
    let root = match context.find("!/") {
        Some(at) => at + 1,
        None => context.len() - parts(context).3.len(),
    };
    let (root, path) = context.split_at(root);
    match text.strip_prefix('/') {
        Some(_) => format!("{root}{text}"),
        None => format!("{root}{}/{text}", path.rsplit_once('/').map(|(folder, _)| folder).unwrap_or("")),
    }
}

fn host_text(address: i32) -> String {
    let [a, b, c, d] = address.to_be_bytes();
    format!("{a}.{b}.{c}.{d}")
}

fn local_host(vm: &mut Vm) -> Outcome {
    let name = vm.string("localhost")?;
    vm.make("java/net/Inet4Address", &[("name", name), ("address", Value::Int(LOCAL_ADDRESS))]).map(Value::Ref)
}

fn by_name(vm: &mut Vm, r: Ref) -> Outcome {
    let name = vm.text_or_empty(r);
    if matches!(name.as_str(), "" | "localhost" | "127.0.0.1") {
        return local_host(vm);
    }
    let numbers: Vec<u8> = name.split('.').filter_map(|part| part.parse().ok()).collect();
    if let [a, b, c, d] = numbers.as_slice()
        && name.split('.').count() == 4
    {
        let address = Value::Int(i32::from_be_bytes([*a, *b, *c, *d]));
        return vm.make("java/net/Inet4Address", &[("name", Value::Ref(r)), ("address", address)]).map(Value::Ref);
    }
    refuse(vm, Exc::UnknownHost, &name)
}

fn host_address(vm: &mut Vm, a: &[Value]) -> Outcome {
    vm.string(&host_text(vm.field_int(a.this(), "address")))
}

/// A field of the receiver.
macro_rules! getter {
    ($field:literal) => {
        |vm: &mut Vm, a: &[Value]| Ok(vm.field(a.this(), $field))
    };
}

const REFUSED: &[(&str, &str, NativeFn)] = &[("<init>", "()", nothing), ("<init>", "", no_socket)];

const OPEN: &[(&str, &str, NativeFn)] = &[
    ("getInputStream", "", no_socket),
    ("getOutputStream", "", no_socket),
    ("connect", "", no_socket),
    ("accept", "", no_socket),
    ("bind", "", no_socket),
    ("send", "", no_socket),
    ("receive", "", no_socket),
    ("joinGroup", "", no_socket),
    ("leaveGroup", "", no_socket),
    ("getInterface", "", |vm, _| local_host(vm)),
    ("getInetAddress", "", null),
    ("getLocalAddress", "", |vm, _| local_host(vm)),
    ("getPort", "", |_, _| Ok(Value::Int(0))),
    ("getLocalPort", "", |_, _| Ok(Value::Int(-1))),
    ("setTimeToLive", "", nothing),
    ("setSoTimeout", "", nothing),
    ("setInterface", "", nothing),
    ("setReuseAddress", "", nothing),
    ("setKeepAlive", "", nothing),
    ("setTcpNoDelay", "", nothing),
    ("isConnected", "", no),
    ("isClosed", "", super::yes),
    ("close", "", nothing),
];

pub(super) const NATIVES: Natives = &[
    (
        "java/net/URL",
        &[
            ("<init>", "(Ljava/lang/String;)", |vm, a| {
                let text = vm.text_or_empty(a.at(1));
                set_url(vm, a.this(), &text)
            }),
            ("<init>", "(Ljava/net/URL;Ljava/lang/String;)", |vm, a| {
                let context = if a.at(1).is_null() { String::new() } else { url_text(vm, a.at(1))? };
                let text = resolved(&context, &vm.text_or_empty(a.at(2)));
                set_url(vm, a.this(), &text)
            }),
            ("<init>", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)", |vm, a| {
                let (protocol, host, file) = (vm.text(a.at(1))?, vm.text_or_empty(a.at(2)), vm.text(a.at(3))?);
                let slashes = if host.is_empty() { "" } else { "//" };
                set_url(vm, a.this(), &format!("{protocol}:{slashes}{host}{file}"))
            }),
            ("<init>", "(Ljava/lang/String;Ljava/lang/String;I", |vm, a| {
                let (protocol, host, file) = (vm.text(a.at(1))?, vm.text_or_empty(a.at(2)), vm.text(a.at(4))?);
                set_url(vm, a.this(), &format!("{protocol}://{host}:{}{file}", a.int(3)))
            }),
            ("toString", "", getter!("text")),
            ("toExternalForm", "", getter!("text")),
            ("getProtocol", "", |vm, a| {
                let text = url_text(vm, a.this())?;
                vm.string(parts(&text).0)
            }),
            ("getHost", "", |vm, a| {
                let text = url_text(vm, a.this())?;
                vm.string(parts(&text).1)
            }),
            ("getPort", "", |vm, a| Ok(Value::Int(parts(&url_text(vm, a.this())?).2))),
            ("getFile", "", |vm, a| {
                let text = url_text(vm, a.this())?;
                vm.string(parts(&text).3)
            }),
            ("getPath", "", |vm, a| {
                let text = url_text(vm, a.this())?;
                vm.string(parts(&text).3.split('?').next().unwrap_or(""))
            }),
            ("getRef", "", null),
            ("getQuery", "", null),
            ("equals", "", |vm, a| {
                let other = a.at(1);
                Ok(Value::of(vm.is_instance(other, "java/net/URL") && url_text(vm, a.this())? == url_text(vm, other)?))
            }),
            ("hashCode", "", |vm, a| Ok(Value::Int(super::lang::text_hash(&units_of(&url_text(vm, a.this())?))))),
            ("openStream", "", |vm, a| {
                let text = url_text(vm, a.this())?;
                let data = read_url(vm, &text)?;
                input_stream(vm, data).map(Value::Ref)
            }),
            ("openConnection", "", |vm, a| {
                let is_remote = url_text(vm, a.this())?.starts_with("http");
                let class = if is_remote { "java/net/HttpURLConnection" } else { "java/net/URLConnection" };
                vm.make(class, &[("url", a.value(0))]).map(Value::Ref)
            }),
        ],
    ),
    (
        "java/net/URLConnection",
        &[
            ("getURL", "", getter!("url")),
            ("getInputStream", "", |vm, a| {
                let text = url_text(vm, vm.field_ref(a.this(), "url"))?;
                let data = read_url(vm, &text)?;
                input_stream(vm, data).map(Value::Ref)
            }),
            ("connect", "", |vm, a| {
                let text = url_text(vm, vm.field_ref(a.this(), "url"))?;
                read_url(vm, &text).map(|_| Value::Nothing)
            }),
            ("getOutputStream", "", |vm, _| refuse(vm, Exc::UnknownHost, "no network")),
            ("getContentLength", "", |vm, a| {
                let text = url_text(vm, vm.field_ref(a.this(), "url"))?;
                Ok(Value::Int(match place(&text) {
                    Place::File(_) | Place::Entry { .. } => read_url(vm, &text)?.len() as i32,
                    Place::Elsewhere => -1,
                }))
            }),
            ("getHeaderField", "", null),
            ("getHeaderFieldKey", "", null),
            ("getContentType", "", null),
            ("getContentEncoding", "", null),
            ("getLastModified", "", |_, _| Ok(Value::Long(0))),
            ("setDoInput", "", nothing),
            ("setDoOutput", "", nothing),
            ("setUseCaches", "", nothing),
            ("setDefaultUseCaches", "", nothing),
            ("setAllowUserInteraction", "", nothing),
            ("setIfModifiedSince", "", nothing),
            ("setRequestProperty", "", nothing),
        ],
    ),
    (
        "java/net/HttpURLConnection",
        &[
            ("getResponseCode", "", |vm, _| refuse(vm, Exc::UnknownHost, "no network")),
            ("getResponseMessage", "", |vm, _| refuse(vm, Exc::UnknownHost, "no network")),
            ("getErrorStream", "", null),
            ("setRequestMethod", "", nothing),
            ("setInstanceFollowRedirects", "", nothing),
            ("setFollowRedirects", "", nothing),
            ("disconnect", "", nothing),
        ],
    ),
    (
        "java/net/InetAddress",
        &[
            ("getByName", "", |vm, a| by_name(vm, a.at(0))),
            ("getAllByName", "", |vm, a| {
                let Value::Ref(address) = by_name(vm, a.at(0))? else { return Ok(NULL) };
                super::lang::object_array(vm, "java/net/InetAddress", vec![address]).map(Value::Ref)
            }),
            ("getLocalHost", "", |vm, _| local_host(vm)),
            ("getAddress", "", |vm, a| {
                let bytes = vm.field_int(a.this(), "address").to_be_bytes();
                byte_array(vm, &bytes).map(Value::Ref)
            }),
            ("getHostAddress", "", host_address),
            ("getHostName", "", getter!("name")),
            ("toString", "", |vm, a| {
                let text = format!("{}/{}", vm.text_or_empty(vm.field_ref(a.this(), "name")), host_text(vm.field_int(a.this(), "address")));
                vm.string(&text)
            }),
            ("equals", "", |vm, a| {
                let is_address = vm.is_instance(a.at(1), "java/net/InetAddress");
                Ok(Value::of(is_address && vm.field_int(a.this(), "address") == vm.field_int(a.at(1), "address")))
            }),
            ("hashCode", "", |vm, a| Ok(vm.field(a.this(), "address"))),
            ("isMulticastAddress", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "address") as u32 >> 28 == 0xe))),
            ("isLoopbackAddress", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "address") as u32 >> 24 == 127))),
        ],
    ),
    (
        "java/net/DatagramPacket",
        &[
            ("<init>", "([BII", |vm, a| {
                for (name, at) in [("data", 1), ("offset", 2), ("length", 3), ("address", 4), ("port", 5)] {
                    if at < a.len() {
                        vm.set_field(a.this(), name, a.value(at));
                    }
                }
                Ok(Value::Nothing)
            }),
            ("<init>", "", |vm, a| {
                for (name, at) in [("data", 1), ("length", 2), ("address", 3), ("port", 4)] {
                    if at < a.len() {
                        vm.set_field(a.this(), name, a.value(at));
                    }
                }
                Ok(Value::Nothing)
            }),
            ("getAddress", "", getter!("address")),
            ("getData", "", getter!("data")),
            ("getLength", "", getter!("length")),
            ("getOffset", "", getter!("offset")),
            ("getPort", "", getter!("port")),
            ("setLength", "", |vm, a| {
                vm.set_field(a.this(), "length", a.value(1));
                Ok(Value::Nothing)
            }),
            ("setAddress", "", |vm, a| {
                vm.set_field(a.this(), "address", a.value(1));
                Ok(Value::Nothing)
            }),
            ("setPort", "", |vm, a| {
                vm.set_field(a.this(), "port", a.value(1));
                Ok(Value::Nothing)
            }),
            ("setData", "", |vm, a| {
                vm.set_field(a.this(), "data", a.value(1));
                Ok(Value::Nothing)
            }),
        ],
    ),
    ("java/net/DatagramSocket", &[("<init>", "", no_socket)]),
    ("java/net/DatagramSocket", OPEN),
    ("java/net/Socket", REFUSED),
    ("java/net/Socket", OPEN),
    ("java/net/ServerSocket", &[("<init>", "", no_socket)]),
    ("java/net/ServerSocket", OPEN),
    ("java/net/NetworkInterface", &[("getNetworkInterfaces", "", null), ("getByName", "", null), ("getByInetAddress", "", null)]),
    (
        "java/net/URLEncoder",
        &[("encode", "", |vm, a| {
            let mut out = String::new();
            for byte in encode_text(&vm.units(a.at(0))?, Encoding::Utf8) {
                match byte {
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => out.push(char::from(byte)),
                    b' ' => out.push('+'),
                    _ => out.push_str(&format!("%{byte:02X}")),
                }
            }
            vm.string(&out)
        })],
    ),
    (
        "java/net/URLDecoder",
        &[("decode", "", |vm, a| {
            let text = vm.text(a.at(0))?.into_bytes();
            let mut out = Vec::new();
            let mut at = 0;
            while let Some(byte) = text.get(at) {
                let hex = text.get(at + 1..at + 3).and_then(|hex| std::str::from_utf8(hex).ok()).and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match (byte, hex) {
                    (b'%', Some(value)) => {
                        out.push(value);
                        at += 2;
                    }
                    (b'+', _) => out.push(b' '),
                    _ => out.push(*byte),
                }
                at += 1;
            }
            vm.string_of(decode_text(&out, Encoding::Utf8)).map(Value::Ref)
        })],
    ),
];

/// The bytes of a stream or URL an image or font is made from.
pub(super) fn content(vm: &mut Vm, source: Ref) -> Outcome<Vec<u8>> {
    if vm.is_instance(source, "java/net/URL") {
        let text = url_text(vm, source)?;
        return read_url(vm, &text).map(|data| data.to_vec());
    }
    drain(vm, source)
}
