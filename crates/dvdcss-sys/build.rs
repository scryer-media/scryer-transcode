//! Compiles libdvdcss (`vendor/`, as upstream released it) and `shim.c` into
//! a static library, with the `config.h` and `dvdcss/version.h` upstream's own
//! build would make for the target. Nothing is looked for on the machine that
//! builds: what each system has is known.
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

const VERSION: [&str; 3] = ["1", "6", "0"];
const SOURCES: [&str; 7] = ["cpxm.c", "css.c", "device.c", "error.c", "ioctl.c", "libdvdcpxm.c", "libdvdcss.c"];

/// The headers every system has.
const EVERYWHERE: &[&str] = &["HAVE_ERRNO_H", "HAVE_FCNTL_H", "HAVE_SYS_STAT_H", "HAVE_SYS_TYPES_H"];
const UNIX: &[&str] = &["HAVE_PWD_H", "HAVE_SYS_IOCTL_H", "HAVE_SYS_PARAM_H", "HAVE_SYS_UIO_H", "HAVE_UNISTD_H"];
const LINUX: &[&str] = &["HAVE_SCSI_SG_H", "DVD_STRUCT_IN_LINUX_CDROM_H", "HAVE_LINUX_DVD_STRUCT"];
const MACOS: &[&str] = &["DARWIN_DVD_IOCTL"];
const WINDOWS: &[&str] = &["HAVE_IO_H", "HAVE_BROKEN_MKDIR"];

fn main() -> Result<(), Box<dyn Error>> {
    let here = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let out = PathBuf::from(env::var("OUT_DIR")?);
    let system = env::var("CARGO_CFG_TARGET_OS")?;
    let source = here.join("vendor").join(format!("libdvdcss-{}", VERSION.join("."))).join("src");
    for watched in ["build.rs", "shim.c", "vendor"] {
        println!("cargo::rerun-if-changed={watched}");
    }

    let has: &[&[&str]] = match system.as_str() {
        "linux" => &[EVERYWHERE, UNIX, LINUX],
        "macos" => &[EVERYWHERE, UNIX, MACOS],
        "windows" => &[EVERYWHERE, WINDOWS],
        other => return Err(format!("libdvdcss is not set up for {other}").into()),
    };
    write(&out.join("config.h"), &config(has))?;
    let version = fs::read_to_string(source.join("dvdcss/version.h.in"))?;
    let version =
        ["MAJOR", "MINOR", "MICRO"].iter().zip(VERSION).fold(version, |text, (part, number)| text.replace(&format!("@DVDCSS_VERSION_{part}@"), number));
    write(&out.join("dvdcss/version.h"), &version)?;

    let mut build = cc::Build::new();
    build
        .std("c17")
        .include(&out)
        .include(&source)
        .include(source.join("dvdcss"))
        .define("_DEFAULT_SOURCE", None)
        .files(SOURCES.map(|file| source.join(file)))
        .file(here.join("shim.c"))
        // Upstream's code, whose warnings are nobody's here.
        .warnings(false)
        .extra_warnings(false);
    match system.as_str() {
        "windows" => {
            for (name, value) in [
                ("_CRT_SECURE_NO_WARNINGS", None),
                ("_CRT_NONSTDC_NO_WARNINGS", None),
                ("_WIN32_IE", Some("0x0501")),
                ("WIN32_LEAN_AND_MEAN", None),
                ("PATH_MAX", Some("2048")),
            ] {
                build.define(name, value);
            }
        }
        _ => {
            build.flag("-fvisibility=hidden");
        }
    }
    if system == "linux" && env::var("CARGO_CFG_TARGET_ENV")? == "musl" {
        // A musl toolchain brings no kernel headers. The machine's own are
        // looked at last, so that nothing of its C library is taken.
        let machine = env::var("CARGO_CFG_TARGET_ARCH")?;
        for folder in ["/usr/include".to_owned(), format!("/usr/include/{machine}-linux-gnu")] {
            if Path::new(&folder).is_dir() {
                build.flag("-idirafter").flag(&folder);
            }
        }
    }
    build.try_compile("scryer_dvdcss")?;
    match system.as_str() {
        "macos" => {
            for framework in ["CoreFoundation", "IOKit"] {
                println!("cargo::rustc-link-lib=framework={framework}");
            }
        }
        "windows" => println!("cargo::rustc-link-lib=shell32"),
        _ => {}
    }
    Ok(())
}

/// The `config.h` with what the system `has`. It also takes the place of the
/// environment for all of the library: see `shim.c`.
fn config(has: &[&[&str]]) -> String {
    let mut text = format!("#ifndef SCRYER_DVDCSS_CONFIG_H\n#define SCRYER_DVDCSS_CONFIG_H 1\n#define PACKAGE_VERSION \"{}\"\n", VERSION.join("."));
    for name in has.iter().copied().flatten() {
        text += &format!("#define {name} 1\n");
    }
    // After the header that declares the real one.
    text += "#include <stdlib.h>\nchar *scryer_dvdcss_setting( const char * );\n#define getenv( name ) scryer_dvdcss_setting( name )\n#endif\n";
    text
}

fn write(path: &Path, text: &str) -> Result<(), Box<dyn Error>> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    Ok(fs::write(path, text)?)
}
