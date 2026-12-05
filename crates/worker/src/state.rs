//! The worker's state folder (private): `worker.key` (the ML-DSA-87 seed),
//! `core.addr`, `enrol.mac` and `core.pub` (the core key pinned at
//! enrolment). The one-time enrolment token is never written anywhere;
//! `enrol.mac` is a BLAKE3 keyed hash of the enrolment string under a key
//! derived from the worker's seed, kept so a later start can tell the
//! string it enrolled with from a new one.
//!
//! `worker.key` is written first and alone, before the first dial, so a
//! Welcome lost after the core burned the token is retried with the same
//! key. Then `core.addr`, `enrol.mac`, then `core.pub`: `core.pub` marks the enrolment
//! done. Each file is replaced atomically, so any crash leaves a loadable
//! state.

use std::path::Path;

use anyhow::{anyhow, bail};
use scryer_transcode_link::Identity;
use scryer_transcode_link::crypto::{hex, secret_eq, unhex};

use crate::fsx::{check_private_dir, private_dir, read_optional, write_private};

pub struct Saved {
    pub id: Identity,
    /// The pinned core key and its address; `None` until a Welcome arrived.
    pub core: Option<(Vec<u8>, String)>,
    /// The keyed hash of the enrolment string `core` was enrolled with;
    /// `None` when there is no enrolment or none was recorded.
    pub enrol_mac: Option<String>,
}

/// The keyed hash of an enrolment string for this worker, in hex.
pub fn enrol_mac(id: &Identity, enrolment: &str) -> String {
    let key = blake3::derive_key("scryer-transcode worker enrolment string v1", id.seed());
    hex(blake3::keyed_hash(&key, enrolment.trim().as_bytes()).as_bytes())
}

impl Saved {
    /// Whether `mac` is the hash recorded at enrolment.
    pub fn enrolled_with(&self, mac: &str) -> bool {
        self.enrol_mac.as_deref().is_some_and(|m| secret_eq(m.as_bytes(), mac.as_bytes()))
    }
}

/// The state folder may be trusted: a real folder (not a link), owned by
/// this user and, on Unix, closed to every other user. On Windows its
/// protected DACL is applied again. A missing folder is `Ok(false)`.
fn check_state_dir(dir: &Path) -> anyhow::Result<bool> {
    match check_private_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            bail!("the state folder is not private to this user ({e}); it must be a folder owned by this user with no access for anyone else (chmod 700)")
        }
    }
    #[cfg(windows)]
    private_dir(dir)?;
    Ok(true)
}

pub fn load(dir: &Path) -> anyhow::Result<Option<Saved>> {
    if !check_state_dir(dir)? {
        return Ok(None);
    }
    let Some(key) = read_optional(&dir.join("worker.key"))? else { return Ok(None) };
    let seed: [u8; 32] = unhex(key.trim()).and_then(|v| v.try_into().ok()).ok_or_else(|| anyhow!("worker.key is not a key"))?;
    let core = match read_optional(&dir.join("core.pub"))? {
        None => None,
        Some(p) => {
            let public = unhex(p.trim()).ok_or_else(|| anyhow!("core.pub is not a key"))?;
            let addr = read_optional(&dir.join("core.addr"))?.ok_or_else(|| anyhow!("core.pub without core.addr"))?.trim().to_string();
            Some((public, addr))
        }
    };
    let enrol_mac = match &core {
        Some(_) => read_optional(&dir.join("enrol.mac"))?.map(|m| m.trim().to_string()),
        None => None,
    };
    Ok(Some(Saved { id: Identity::from_seed(seed), core, enrol_mac }))
}

pub fn save_key(dir: &Path, id: &Identity) -> anyhow::Result<()> {
    private_dir(dir)?;
    write_private(&dir.join("worker.key"), hex(id.seed()).as_bytes())?;
    Ok(())
}

pub fn save_core(dir: &Path, core_public: &[u8], addr: &str, enrol_mac: &str) -> anyhow::Result<()> {
    private_dir(dir)?;
    write_private(&dir.join("core.addr"), addr.as_bytes())?;
    write_private(&dir.join("enrol.mac"), enrol_mac.as_bytes())?;
    write_private(&dir.join("core.pub"), hex(core_public).as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp;

    /// A key written before the first dial loads as "key, not enrolled".
    #[test]
    fn a_key_saved_before_enrolment_loads_without_a_core() {
        let dir = temp("state");
        let id = Identity::generate();
        save_key(&dir, &id).unwrap();
        let s = load(&dir).unwrap().expect("key kept");
        assert_eq!(s.id.seed(), id.seed());
        assert!(s.core.is_none());
        let mac = enrol_mac(&id, " the string\n");
        assert_eq!(mac, enrol_mac(&id, "the string"), "surrounding space is not part of the string");
        assert_ne!(mac, enrol_mac(&id, "another string"));
        assert_ne!(mac, enrol_mac(&Identity::generate(), "the string"), "keyed by the worker");
        save_core(&dir, b"core key", "127.0.0.1:1", &mac).unwrap();
        let s = load(&dir).unwrap().unwrap();
        assert_eq!(s.core, Some((b"core key".to_vec(), "127.0.0.1:1".to_string())));
        assert!(s.enrolled_with(&mac) && !s.enrolled_with(&enrol_mac(&id, "another string")));
        std::fs::write(dir.join("worker.key"), "zz").unwrap();
        assert!(load(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing state folder is a first start; one that other users may
    /// open, or a link to a folder, is refused before anything in it is read.
    #[cfg(unix)]
    #[test]
    fn a_state_folder_open_to_others_or_reached_by_a_link_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp("state-private");
        assert!(load(&d.join("absent")).unwrap().is_none());
        let dir = d.join("state");
        save_key(&dir, &Identity::generate()).unwrap();
        assert!(load(&dir).unwrap().is_some());
        for mode in [0o750, 0o705, 0o777] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let e = load(&dir).err().expect("refused");
            assert!(format!("{e:#}").contains("not private"), "{e:#}");
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, mode, "left as it was");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(load(&link).is_err());
        assert!(load(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
