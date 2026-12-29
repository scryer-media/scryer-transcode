//! The worker's state folder (private): `worker.key` (the ML-DSA-87 seed)
//! and the enrolment: the core's address (either form of
//! [`CoreAddress`], as its text), the core key pinned at enrolment
//! and `enrol.mac`. The one-time enrolment token is never written anywhere;
//! `enrol.mac` is a BLAKE3 keyed hash of the enrolment string under a key
//! derived from the worker's seed, kept so a later start can tell the
//! string it enrolled with from a new one.
//!
//! `worker.key` is written first and alone, before the first dial or when
//! the control channel first asks which key it is ([`load_or_make`]), so a
//! Welcome lost after the core burned the token is retried with the same
//! key. The enrolment's three values are one file, `core.json`, replaced
//! atomically with one rename, so a crash leaves either the whole old
//! enrolment or the whole new one. The same values are then written to the
//! older layout (`core.addr`, `enrol.mac`, `core.pub`) for builds that read
//! it. Which certificate is taken from the core's web address
//! ([`CoreCertificate`]) is in `core.json` only: an enrolment sets it, and
//! [`take_any_certificate`] changes it alone. A folder with `core.json` is
//! read from it alone, and one without it (written by an older build) from
//! the older layout.
//!
//! `jobs.json` is the job ledger ([`JobLedger`]): the passes under way, the
//! failures in a row per job, and the jobs parked for the operator.
//!
//! `paused.json` says whether the person at this machine paused the worker
//! ([`load_paused`]); only a worker with a control channel reads it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use anyhow::{anyhow, bail};
use scryer_transcode_link::Identity;
use scryer_transcode_link::crypto::{hex, secret_eq, unhex};
use scryer_transcode_link::enrol::{CoreAddress, CoreCertificate};
use scryer_transcode_link::park::{ParkReason, ParkReport};
use serde::{Deserialize, Serialize};

use crate::fsx::{check_private_dir, private_dir, read_optional, write_private};

/// The file holding the enrolment as one unit.
const CORE_FILE: &str = "core.json";

#[derive(Serialize, Deserialize)]
struct CoreFile {
    addr: String,
    /// The pinned core key, hex.
    core_pub: String,
    /// Empty when none was recorded.
    enrol_mac: String,
    /// Absent in a file written before it, and passed over by a build before
    /// it: either way a trusted certificate is needed.
    #[serde(default, skip_serializing_if = "CoreCertificate::is_trusted")]
    any_certificate: CoreCertificate,
}

/// The core this worker is enrolled with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedCore {
    /// Its pinned key.
    pub public: Vec<u8>,
    /// Where it was reached.
    pub address: CoreAddress,
    /// The certificate taken there, over `https`.
    pub certificate: CoreCertificate,
}

pub struct Saved {
    pub id: Identity,
    /// `None` until a Welcome arrived.
    pub core: Option<PinnedCore>,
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
/// this user and, on Unix, closed to every other user. On Windows it and the
/// identity in it may be the administrators' or the system's too, and its
/// protected DACL is applied again: a folder another account made beforehand
/// could hold a key and a core of its choosing. A missing folder is
/// `Ok(false)`.
fn check_state_dir(dir: &Path) -> anyhow::Result<bool> {
    match check_private_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            bail!("the state folder is not private to this user ({e}); it must be a folder owned by this user with no access for anyone else (chmod 700)")
        }
    }
    #[cfg(windows)]
    {
        use crate::fsx::check_trusted_owner;
        use anyhow::Context;
        const WHY: &str = "the state folder and its files must belong to this user, the administrators or the system";
        check_trusted_owner(dir).context(WHY)?;
        private_dir(dir)?;
        // Nothing is added by another account from here on.
        for file in ["worker.key", CORE_FILE, "core.pub", "core.addr", "enrol.mac"] {
            match check_trusted_owner(&dir.join(file)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                checked => checked.context(WHY)?,
            }
        }
    }
    Ok(true)
}

/// The state folder, made when missing, to write into.
fn make_state_dir(dir: &Path) -> anyhow::Result<()> {
    private_dir(dir)?;
    // One made between the look for it and now may be another account's.
    #[cfg(windows)]
    crate::fsx::check_trusted_owner(dir)?;
    Ok(())
}

pub fn load(dir: &Path) -> anyhow::Result<Option<Saved>> {
    if !check_state_dir(dir)? {
        return Ok(None);
    }
    let Some(key) = read_optional(&dir.join("worker.key"))? else { return Ok(None) };
    let seed: [u8; 32] = unhex(key.trim()).and_then(|v| v.try_into().ok()).ok_or_else(|| anyhow!("worker.key is not a key"))?;
    let (core, enrol_mac) = match read_optional(&dir.join(CORE_FILE))? {
        Some(t) => {
            let f: CoreFile = serde_json::from_str(&t).map_err(|_| anyhow!("{CORE_FILE} is not an enrolment"))?;
            let public = unhex(&f.core_pub).ok_or_else(|| anyhow!("{CORE_FILE} holds no core key"))?;
            (Some(PinnedCore { public, address: address_in(CORE_FILE, &f.addr)?, certificate: f.any_certificate }), Some(f.enrol_mac).filter(|m| !m.is_empty()))
        }
        None => load_older_layout(dir)?,
    };
    Ok(Some(Saved { id: Identity::from_seed(seed), core, enrol_mac }))
}

fn address_in(file: &str, text: &str) -> anyhow::Result<CoreAddress> {
    text.parse().map_err(|_| anyhow!("{file} holds no core address"))
}

/// The enrolment as builds before `core.json` wrote it: three files, with
/// `core.pub` marking the enrolment done.
fn load_older_layout(dir: &Path) -> anyhow::Result<(Option<PinnedCore>, Option<String>)> {
    let core = match read_optional(&dir.join("core.pub"))? {
        None => None,
        Some(p) => {
            let public = unhex(p.trim()).ok_or_else(|| anyhow!("core.pub is not a key"))?;
            let addr = read_optional(&dir.join("core.addr"))?.ok_or_else(|| anyhow!("core.pub without core.addr"))?;
            Some(PinnedCore { public, address: address_in("core.addr", addr.trim())?, certificate: CoreCertificate::Trusted })
        }
    };
    let enrol_mac = match &core {
        Some(_) => read_optional(&dir.join("enrol.mac"))?.map(|m| m.trim().to_string()),
        None => None,
    };
    Ok((core, enrol_mac))
}

pub fn save_key(dir: &Path, id: &Identity) -> anyhow::Result<()> {
    make_state_dir(dir)?;
    write_private(&dir.join("worker.key"), hex(id.seed()).as_bytes())?;
    Ok(())
}

/// The saved state, with a key made and saved first if there is none. The
/// run loop and the control channel may both be the first to need the key:
/// one after the other, so both see the same.
pub fn load_or_make(dir: &Path) -> anyhow::Result<Saved> {
    static MAKING: Mutex<()> = Mutex::new(());
    let _one = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(saved) = load(dir)? {
        return Ok(saved);
    }
    let id = Identity::generate();
    save_key(dir, &id)?;
    Ok(Saved { id, core: None, enrol_mac: None })
}

/// Held while `core.json` is written: the run loop saves an enrolment, the
/// control channel the choice of certificate.
static CORE_SAVE: Mutex<()> = Mutex::new(());

/// Save an enrolment, in place of the one before with all that was chosen
/// for it.
pub fn save_core(dir: &Path, core: &PinnedCore, enrol_mac: &str) -> anyhow::Result<()> {
    let _one = CORE_SAVE.lock().unwrap_or_else(PoisonError::into_inner);
    make_state_dir(dir)?;
    write_core_file(dir, core, enrol_mac)?;
    write_older_layout(dir, &core.public, &core.address.to_string(), enrol_mac)
}

fn write_core_file(dir: &Path, core: &PinnedCore, enrol_mac: &str) -> anyhow::Result<()> {
    let unit = CoreFile { addr: core.address.to_string(), core_pub: hex(&core.public), enrol_mac: enrol_mac.to_string(), any_certificate: core.certificate };
    write_private(&dir.join(CORE_FILE), &serde_json::to_vec(&unit)?)?;
    Ok(())
}

/// What [`take_any_certificate`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertificateChoice {
    Saved,
    /// It was the choice before.
    Already,
    /// There is no core it could be for.
    NotEnrolled,
}

/// Take any certificate from the saved core until the next enrolment.
/// Blocking.
pub fn take_any_certificate(dir: &Path) -> anyhow::Result<CertificateChoice> {
    let _one = CORE_SAVE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(Saved { core: Some(mut core), enrol_mac, .. }) = load(dir)? else { return Ok(CertificateChoice::NotEnrolled) };
    match core.certificate {
        CoreCertificate::Any => Ok(CertificateChoice::Already),
        CoreCertificate::Trusted => {
            core.certificate = CoreCertificate::Any;
            write_core_file(dir, &core, enrol_mac.as_deref().unwrap_or_default())?;
            Ok(CertificateChoice::Saved)
        }
    }
}

/// The older three-file layout, written after `core.json` and never read
/// while `core.json` is there.
fn write_older_layout(dir: &Path, core_public: &[u8], addr: &str, enrol_mac: &str) -> anyhow::Result<()> {
    write_private(&dir.join("core.addr"), addr.as_bytes())?;
    write_private(&dir.join("enrol.mac"), enrol_mac.as_bytes())?;
    write_private(&dir.join("core.pub"), hex(core_public).as_bytes())?;
    Ok(())
}

/// The file holding the pause.
const PAUSED_FILE: &str = "paused.json";

#[derive(Serialize, Deserialize)]
struct PausedFile {
    paused: bool,
}

/// Whether the worker was paused when it last ran.
pub fn load_paused(dir: &Path) -> anyhow::Result<bool> {
    if !check_state_dir(dir)? {
        return Ok(false);
    }
    match read_optional(&dir.join(PAUSED_FILE))? {
        None => Ok(false),
        Some(t) => Ok(serde_json::from_str::<PausedFile>(&t)?.paused),
    }
}

/// Blocking.
pub fn save_paused(dir: &Path, paused: bool) -> anyhow::Result<()> {
    make_state_dir(dir)?;
    write_private(&dir.join(PAUSED_FILE), &serde_json::to_vec(&PausedFile { paused })?)?;
    Ok(())
}

/// The file holding the job ledger.
const JOBS_FILE: &str = "jobs.json";
/// Failures in a row (panics, or the process stopping) that park a job.
pub const PARK_STRIKES: u32 = 3;
/// Most parked jobs kept in the ledger; the oldest are kept and later ones
/// are still reported.
pub const MAX_PARKED: usize = 64;
/// Most jobs with failures counted; past it the oldest count is dropped.
pub const MAX_STRIKE_JOBS: usize = 1024;
/// Most reports waiting to be sent for jobs the parked list had no room for.
pub const MAX_UNLISTED_REPORTS: usize = 64;

/// A pass marked as under way before it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub job: String,
    pub run: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parked {
    pub report: ParkReport,
    /// The core acknowledged the report.
    pub reported: bool,
}

/// What the worker keeps about passes across restarts: the passes under way,
/// failures in a row per job (cleared by a pass that ends in any reported
/// way), and the jobs parked after [`PARK_STRIKES`] of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLedger {
    /// Read the single attempt from workers predating concurrent jobs.
    #[serde(default, skip_serializing)]
    attempt: Option<Attempt>,
    /// Active run by job id. A pass only clears its own entry.
    #[serde(default)]
    pub attempts: BTreeMap<String, u32>,
    /// Failures in a row per job, with the order they were first counted in.
    #[serde(default)]
    strikes: BTreeMap<String, (u64, u32)>,
    #[serde(default)]
    strike_seq: u64,
    #[serde(default)]
    pub parked: Vec<Parked>,
    /// Reports for jobs parked while the list was full, until acknowledged.
    #[serde(default)]
    pub unlisted: Vec<ParkReport>,
    /// Jobs parked since the ledger was created, listed or not.
    #[serde(default)]
    pub parked_total: u64,
}

impl JobLedger {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        if !check_state_dir(dir)? {
            return Ok(Self::default());
        }
        match read_optional(&dir.join(JOBS_FILE))? {
            None => Ok(Self::default()),
            Some(t) => {
                let mut ledger: Self = serde_json::from_str(&t).map_err(|_| anyhow!("{JOBS_FILE} is not a job ledger"))?;
                if let Some(old) = ledger.attempt.take() {
                    ledger.attempts.entry(old.job).or_insert(old.run);
                }
                Ok(ledger)
            }
        }
    }

    /// Replace the file in one step.
    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        private_dir(dir)?;
        write_private(&dir.join(JOBS_FILE), &serde_json::to_vec(self)?)?;
        Ok(())
    }

    /// A pass of `job` run `run` is about to start; saved before it does.
    pub fn begin(&mut self, dir: &Path, job: &str, run: u32) -> anyhow::Result<()> {
        self.attempts.insert(job.to_string(), run);
        self.save(dir)
    }

    /// The pass ended in a way the worker reported. Its failures in a row
    /// end with it.
    pub fn end(&mut self, dir: &Path, job: &str) -> anyhow::Result<()> {
        let was = self.attempts.remove(job).is_some();
        let had = self.strikes.remove(job).is_some();
        if was || had { self.save(dir) } else { Ok(()) }
    }

    pub fn strikes(&self, job: &str) -> u32 {
        self.strikes.get(job).map_or(0, |s| s.1)
    }

    pub fn is_parked(&self, job: &str) -> bool {
        self.parked.iter().any(|p| p.report.job == job) || self.unlisted.iter().any(|r| r.job == job)
    }

    /// The parked jobs listed, oldest first.
    pub fn parked_jobs(&self) -> Vec<String> {
        self.parked.iter().map(|p| p.report.job.clone()).collect()
    }

    /// The pass of `job` run `run` failed for `reason`. Counts a failure in
    /// a row and, at [`PARK_STRIKES`], parks the job and returns its report.
    /// Saved either way.
    pub fn strike(&mut self, dir: &Path, job: &str, run: u32, reason: ParkReason, error: &str, at_ms: u64) -> anyhow::Result<Option<ParkReport>> {
        self.attempts.remove(job);
        let report = self.count_failure(job, run, reason, error, at_ms);
        self.save(dir)?;
        Ok(report)
    }

    fn count_failure(&mut self, job: &str, run: u32, reason: ParkReason, error: &str, at_ms: u64) -> Option<ParkReport> {
        self.strike_seq += 1;
        let seq = self.strike_seq;
        let n = {
            let e = self.strikes.entry(job.to_string()).or_insert((seq, 0));
            e.1 += 1;
            e.1
        };
        if self.strikes.len() > MAX_STRIKE_JOBS
            && let Some(oldest) = self.strikes.iter().filter(|(j, _)| *j != job).min_by_key(|(_, s)| s.0).map(|(j, _)| j.clone())
        {
            self.strikes.remove(&oldest);
        }
        crate::metrics::m::strikes(reason.code()).inc();
        let report = (n >= PARK_STRIKES).then(|| self.park(ParkReport::new(job, run, reason, n, error, at_ms)));
        crate::metrics::m::parked_jobs().set((self.parked.len() + self.unlisted.len()) as i64);
        report
    }

    fn park(&mut self, report: ParkReport) -> ParkReport {
        self.strikes.remove(&report.job);
        self.parked_total += 1;
        if self.parked.len() < MAX_PARKED {
            self.parked.push(Parked { report: report.clone(), reported: false });
        } else if self.unlisted.len() < MAX_UNLISTED_REPORTS {
            self.unlisted.push(report.clone());
        }
        report
    }

    /// Count every interrupted job once, committing the recovery in one write.
    pub fn recover(&mut self, dir: &Path, at_ms: u64) -> anyhow::Result<Vec<ParkReport>> {
        if self.attempts.is_empty() {
            return Ok(vec![]);
        }
        let reports = std::mem::take(&mut self.attempts)
            .into_iter()
            .filter_map(|(job, run)| self.count_failure(&job, run, ParkReason::CrashLoop, "the worker process stopped during the pass", at_ms))
            .collect();
        self.save(dir)?;
        Ok(reports)
    }

    /// Reports the core has not acknowledged yet.
    pub fn unreported(&self) -> Vec<ParkReport> {
        self.parked.iter().filter(|p| !p.reported).map(|p| p.report.clone()).chain(self.unlisted.iter().cloned()).collect()
    }

    /// The core acknowledged the report for `job` parked at `at_ms`.
    pub fn acknowledged(&mut self, dir: &Path, job: &str, at_ms: u64) -> anyhow::Result<()> {
        let mut changed = false;
        for p in self.parked.iter_mut().filter(|p| p.report.job == job && p.report.at_ms == at_ms && !p.reported) {
            p.reported = true;
            changed = true;
        }
        let before = self.unlisted.len();
        self.unlisted.retain(|r| !(r.job == job && r.at_ms == at_ms));
        if changed || self.unlisted.len() != before { self.save(dir) } else { Ok(()) }
    }

    /// The operator released `job`: it is no longer parked and its failures
    /// start again from none. Returns whether anything changed.
    pub fn release(&mut self, dir: &Path, job: &str) -> anyhow::Result<bool> {
        let before = (self.parked.len(), self.unlisted.len());
        self.parked.retain(|p| p.report.job != job);
        self.unlisted.retain(|r| r.job != job);
        let had = self.strikes.remove(job).is_some();
        let changed = had || before != (self.parked.len(), self.unlisted.len());
        crate::metrics::m::parked_jobs().set((self.parked.len() + self.unlisted.len()) as i64);
        if changed {
            self.save(dir)?;
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp;

    fn core(public: &[u8], address: &str) -> PinnedCore {
        PinnedCore { public: public.to_vec(), address: address.parse().unwrap(), certificate: CoreCertificate::Trusted }
    }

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
        save_core(&dir, &core(b"core key", "127.0.0.1:1"), &mac).unwrap();
        let s = load(&dir).unwrap().unwrap();
        assert_eq!(s.core, Some(core(b"core key", "127.0.0.1:1")));
        assert!(s.enrolled_with(&mac) && !s.enrolled_with(&enrol_mac(&id, "another string")));
        std::fs::write(dir.join("worker.key"), "zz").unwrap();
        assert!(load(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every point a crash can stop `save_core` at loads as the whole old
    /// enrolment or the whole new one, whether the old one was written by
    /// this build or in the older three-file layout.
    #[test]
    fn a_crash_while_saving_an_enrolment_loads_the_old_or_the_new_one_whole() {
        let d = temp("state-crash");
        let id = Identity::generate();
        let old = (core(b"old core key", "127.0.0.1:1"), "old-mac".to_string());
        let new = (core(b"new core key", "https://media.example/scryer"), "new-mac".to_string());
        let loaded = |dir: &Path| {
            let s = load(dir).unwrap().unwrap();
            (s.core.unwrap(), s.enrol_mac.unwrap())
        };
        let (new_addr, new_pub) = (new.0.address.to_string(), hex(&new.0.public));
        // As a build before the choice of certificate wrote it.
        let new_unit = || format!(r#"{{"addr":"{new_addr}","core_pub":"{new_pub}","enrol_mac":"{}"}}"#, new.1).into_bytes();
        for this_build in [false, true] {
            let dir = d.join(format!("start-{this_build}"));
            save_key(&dir, &id).unwrap();
            if this_build {
                save_core(&dir, &old.0, &old.1).unwrap();
            } else {
                write_older_layout(&dir, &old.0.public, &old.0.address.to_string(), &old.1).unwrap();
            }
            assert_eq!(loaded(&dir), old);
            // Stopped with the new unit only in its temporary file.
            std::fs::write(dir.join("core.tmp"), new_unit()).unwrap();
            assert_eq!(loaded(&dir), old, "before the rename: the old enrolment");
            // The rename done; the older files then replaced one by one.
            write_private(&dir.join(CORE_FILE), &new_unit()).unwrap();
            assert_eq!(loaded(&dir), new, "after the rename: the new enrolment");
            for (file, value) in [("core.addr", &new_addr), ("enrol.mac", &new.1), ("core.pub", &new_pub)] {
                write_private(&dir.join(file), value.as_bytes()).unwrap();
                assert_eq!(loaded(&dir), new, "after {file}");
            }
            // And the whole save, start to end.
            save_core(&dir, &old.0, &old.1).unwrap();
            assert_eq!(loaded(&dir), old);
        }
        // A damaged unit is an error, not a fall back to the older files.
        let dir = d.join("start-false");
        std::fs::write(dir.join(CORE_FILE), b"{").unwrap();
        assert!(load(&dir).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The choice of certificate is kept, leaves the rest of the enrolment as
    /// it was, and goes with the next one.
    #[test]
    fn any_certificate_is_taken_until_the_next_enrolment() {
        let d = temp("state-certificate");
        let taken = |dir: &Path| load(dir).unwrap().unwrap().core.map(|c| c.certificate);
        for (n, mac) in ["mac", ""].into_iter().enumerate() {
            let dir = d.join(n.to_string());
            assert_eq!(take_any_certificate(&dir).unwrap(), CertificateChoice::NotEnrolled);
            save_key(&dir, &Identity::generate()).unwrap();
            assert_eq!(take_any_certificate(&dir).unwrap(), CertificateChoice::NotEnrolled);
            let first = core(b"core key", "https://media.example/scryer");
            if mac.is_empty() {
                // Enrolled by a build that kept no hash.
                write_older_layout(&dir, &first.public, &first.address.to_string(), mac).unwrap();
                std::fs::remove_file(dir.join("enrol.mac")).unwrap();
            } else {
                save_core(&dir, &first, mac).unwrap();
            }
            assert_eq!(taken(&dir), Some(CoreCertificate::Trusted));
            assert_eq!(take_any_certificate(&dir).unwrap(), CertificateChoice::Saved);
            assert_eq!(take_any_certificate(&dir).unwrap(), CertificateChoice::Already);
            let saved = load(&dir).unwrap().unwrap();
            assert_eq!(saved.core, Some(PinnedCore { certificate: CoreCertificate::Any, ..first.clone() }));
            assert_eq!(saved.enrol_mac.as_deref(), (!mac.is_empty()).then_some(mac));
            save_core(&dir, &first, "next-mac").unwrap();
            assert_eq!(taken(&dir), Some(CoreCertificate::Trusted));
            save_core(&dir, &PinnedCore { certificate: CoreCertificate::Any, ..first }, "next-mac").unwrap();
            assert_eq!(taken(&dir), Some(CoreCertificate::Any));
        }
        let _ = std::fs::remove_dir_all(&d);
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

    fn state_dir(name: &str) -> std::path::PathBuf {
        let dir = temp(name).join("state");
        save_key(&dir, &Identity::generate()).unwrap();
        dir
    }

    /// A pass marked as under way when the process stops counts once against
    /// its job at the next start; a pass that ends clears the count.
    #[test]
    fn a_pass_left_under_way_counts_one_failure_at_the_next_start() {
        let dir = state_dir("ledger-crash");
        let l = JobLedger::load(&dir).unwrap();
        assert_eq!(l, JobLedger::default());
        write_private(&dir.join(JOBS_FILE), br#"{"attempt":{"job":"job_1","run":2}}"#).unwrap();
        let mut l = JobLedger::load(&dir).unwrap();
        assert_eq!(l.attempts.get("job_1"), Some(&2));
        assert!(l.recover(&dir, 10).unwrap().is_empty());
        let mut l = JobLedger::load(&dir).unwrap();
        assert!(l.attempts.is_empty());
        assert!(l.recover(&dir, 11).unwrap().is_empty(), "counted once");
        assert_eq!(JobLedger::load(&dir).unwrap().strikes("job_1"), 1);
        l.begin(&dir, "job_1", 2).unwrap();
        l.end(&dir, "job_1").unwrap();
        let l = JobLedger::load(&dir).unwrap();
        assert!(l.attempts.is_empty());
        assert_eq!(l.strikes("job_1"), 0);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn concurrent_attempts_end_and_recover_independently() {
        let dir = state_dir("concurrent-attempts");
        let mut l = JobLedger::default();
        for n in 1..=PARK_STRIKES {
            l.begin(&dir, "read", n).unwrap();
            l.begin(&dir, "encode", n + 5).unwrap();
            l.begin(&dir, "preview", n).unwrap();
            l.end(&dir, "preview").unwrap();
            l = JobLedger::load(&dir).unwrap();
            let reports = l.recover(&dir, 100).unwrap();
            assert_eq!(l.strikes("preview"), 0);
            if n < PARK_STRIKES {
                assert!(reports.is_empty());
                assert_eq!((l.strikes("encode"), l.strikes("read")), (n, n));
            } else {
                assert_eq!(reports.len(), 2);
                assert_eq!((reports[0].job.as_str(), reports[0].run), ("encode", n + 5));
                assert_eq!((reports[1].job.as_str(), reports[1].run), ("read", n));
            }
            assert!(JobLedger::load(&dir).unwrap().attempts.is_empty());
        }
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// The third failure in a row parks the job with its report; the job is
    /// then not the one under way, another job starts clean, and a release
    /// clears it.
    #[test]
    fn the_third_failure_in_a_row_parks_the_job() {
        let dir = state_dir("ledger-park");
        let mut l = JobLedger::load(&dir).unwrap();
        for n in 1..PARK_STRIKES {
            l.begin(&dir, "job_1", 1).unwrap();
            assert_eq!(l.strike(&dir, "job_1", 1, ParkReason::PanicLoop, "boom", n as u64).unwrap(), None);
        }
        l.begin(&dir, "job_1", 1).unwrap();
        let r = l.strike(&dir, "job_1", 1, ParkReason::PanicLoop, "boom at src/x.rs:1", 99).unwrap().expect("parked");
        assert_eq!((r.reason, r.strikes, r.error.as_str(), r.at_ms), (ParkReason::PanicLoop, PARK_STRIKES, "boom at src/x.rs:1", 99));
        let mut l = JobLedger::load(&dir).unwrap();
        assert!(l.is_parked("job_1") && l.attempts.is_empty() && l.strikes("job_1") == 0);
        assert_eq!(l.parked_jobs(), vec!["job_1".to_string()]);
        assert_eq!(l.unreported(), vec![r.clone()]);
        l.begin(&dir, "job_2", 1).unwrap();
        assert!(!l.is_parked("job_2"));
        l.end(&dir, "job_2").unwrap();
        l.acknowledged(&dir, "job_1", 99).unwrap();
        let mut l = JobLedger::load(&dir).unwrap();
        assert!(l.unreported().is_empty() && l.is_parked("job_1"), "acknowledged, still parked");
        assert!(l.release(&dir, "job_1").unwrap());
        assert!(!JobLedger::load(&dir).unwrap().is_parked("job_1"));
        assert!(!l.release(&dir, "job_1").unwrap());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_pause_is_kept_until_it_ends() {
        let dir = state_dir("paused");
        assert!(!load_paused(&dir).unwrap());
        save_paused(&dir, true).unwrap();
        assert!(load_paused(&dir).unwrap());
        save_paused(&dir, false).unwrap();
        assert!(!load_paused(&dir).unwrap());
        std::fs::write(dir.join(PAUSED_FILE), b"{").unwrap();
        assert!(load_paused(&dir).is_err());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// The parked list keeps the oldest `MAX_PARKED` jobs; later parks are
    /// still reported until acknowledged, and counted.
    #[test]
    fn the_parked_list_is_bounded_and_later_parks_are_still_reported() {
        let dir = state_dir("ledger-bounds");
        let mut l = JobLedger::default();
        let total = MAX_PARKED + 3;
        for i in 0..total {
            let job = format!("job_{i}");
            for _ in 0..PARK_STRIKES {
                l.strike(&dir, &job, 0, ParkReason::CrashLoop, "", i as u64).unwrap();
            }
        }
        let l = JobLedger::load(&dir).unwrap();
        assert_eq!(l.parked.len(), MAX_PARKED);
        assert_eq!(l.parked[0].report.job, "job_0", "the oldest kept");
        assert_eq!(l.unlisted.len(), 3);
        assert_eq!(l.unreported().len(), total);
        assert_eq!(l.parked_total, total as u64);
        assert!(l.is_parked(&format!("job_{}", total - 1)));
        std::fs::write(dir.join(JOBS_FILE), b"{").unwrap();
        assert!(JobLedger::load(&dir).is_err());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
