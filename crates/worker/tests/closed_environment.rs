//! The worker binary in the image's conditions: no environment at all (no
//! `PATH`, `HOME` or `TMPDIR`), a working folder it cannot write, and
//! nothing but the folders and files it is given. It must start, keep its
//! state and scratch where it was told, and get as far as dialing the core.

use std::io::Read;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use scryer_transcode_link::enrol::Enrolment;

/// Bound on reaching the core: a failure bound only.
const LIMIT: Duration = Duration::from_secs(120);

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("scryer-tx-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
fn set_mode(p: &Path, m: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

#[test]
#[cfg_attr(not(unix), ignore = "a working folder this user cannot write is made with Unix permissions")]
fn the_worker_starts_with_no_environment_in_a_read_only_folder() {
    #[cfg(unix)]
    {
        let base = temp("closed");
        let (cwd, state, scratch) = (base.join("ro"), base.join("state"), base.join("scratch"));
        std::fs::create_dir(&cwd).unwrap();
        set_mode(&cwd, 0o555);

        // A core that is only a listener: the worker's first connection
        // shows it got through start-up.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let enrol = base.join("enrol");
        std::fs::write(&enrol, Enrolment { address, fingerprint: "ab".repeat(32), token: "closed-test".into() }.encode()).unwrap();

        let log = std::fs::File::create(base.join("worker.log")).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_scryer-transcode-worker"))
            .env_clear()
            .current_dir(&cwd)
            .args(["--state".as_ref(), state.as_os_str(), "--scratch".as_ref(), scratch.as_os_str(), "--no-optical".as_ref()])
            // An absolute path that does not exist: the check-in reports it
            // missing; nothing is searched.
            .args(["--ffmpeg".as_ref(), base.join("no-ffmpeg").as_os_str(), "--enrol-file".as_ref(), enrol.as_os_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(listener.accept().map(|(s, _)| s));
        });
        // Whichever comes first: the connection, or the worker exiting.
        let until = std::time::Instant::now() + LIMIT;
        let (dialed, status) = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => break (r.is_ok(), child.try_wait().unwrap()),
                Err(_) => {
                    if let Some(s) = child.try_wait().unwrap() {
                        break (false, Some(s));
                    }
                    if std::time::Instant::now() > until {
                        break (false, None);
                    }
                }
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        let mut text = String::new();
        let _ = std::fs::File::open(base.join("worker.log")).and_then(|mut f| f.read_to_string(&mut text));
        assert!(status.is_none(), "the worker exited: {status:?}\n{text}");
        assert!(dialed, "the worker did not dial the core\n{text}");

        assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 0, "nothing is written to the working folder");
        assert_eq!(mode(&state), 0o700, "the state folder is private");
        assert_eq!(mode(&state.join("worker.key")), 0o600, "the key is saved, private, before the first dial");
        assert!(!state.join("core.pub").exists(), "not enrolled: the listener is not a core");
        let work: Vec<_> = std::fs::read_dir(&scratch).unwrap().flatten().collect();
        assert!(!work.is_empty(), "the worker's folder is made inside the scratch folder");

        set_mode(&cwd, 0o755);
        let _ = std::fs::remove_dir_all(&base);
    }
}
