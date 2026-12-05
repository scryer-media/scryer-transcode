//! The worker's state folder (private): `worker.key` (the ML-DSA-87 seed),
//! `core.addr` and `core.pub` (the core key pinned at enrolment). The
//! one-time enrolment token is never written anywhere.
//!
//! `worker.key` is written first and alone, before the first dial, so a
//! Welcome lost after the core burned the token is retried with the same
//! key. Then `core.addr`, then `core.pub`: `core.pub` marks the enrolment
//! done. Each file is replaced atomically, so any crash leaves a loadable
//! state.

use std::path::Path;

use anyhow::anyhow;
use scryer_transcode_link::Identity;
use scryer_transcode_link::crypto::{hex, unhex};

use crate::fsx::{private_dir, read_optional, write_private};

pub struct Saved {
    pub id: Identity,
    /// The pinned core key and its address; `None` until a Welcome arrived.
    pub core: Option<(Vec<u8>, String)>,
}

pub fn load(dir: &Path) -> anyhow::Result<Option<Saved>> {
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
    Ok(Some(Saved { id: Identity::from_seed(seed), core }))
}

pub fn save_key(dir: &Path, id: &Identity) -> anyhow::Result<()> {
    private_dir(dir)?;
    write_private(&dir.join("worker.key"), hex(id.seed()).as_bytes())?;
    Ok(())
}

pub fn save_core(dir: &Path, core_public: &[u8], addr: &str) -> anyhow::Result<()> {
    private_dir(dir)?;
    write_private(&dir.join("core.addr"), addr.as_bytes())?;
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
        save_core(&dir, b"core key", "127.0.0.1:1").unwrap();
        let s = load(&dir).unwrap().unwrap();
        assert_eq!(s.core, Some((b"core key".to_vec(), "127.0.0.1:1".to_string())));
        std::fs::write(dir.join("worker.key"), "zz").unwrap();
        assert!(load(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
