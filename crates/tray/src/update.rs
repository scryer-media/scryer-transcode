//! New versions of this app: looked for, fetched, checked and put in place.
//!
//! One thread owns all of it and does one [`Order`] at a time; what it knows
//! is one [`Standing`], and the window is woken for a new one. When to do
//! what is decided elsewhere ([`crate::policy`]): nothing here knows of jobs
//! or of the person's choice. The thread ends with the program; a download
//! cut off by that is started anew the next time.
//!
//! A release is looked at only through its signed manifest. The signature
//! must be that of this repository's release workflow at that release's tag,
//! and a download has to match the manifest's hash; one that does not is
//! deleted unopened. The app's folder is swapped whole on macOS; on Windows
//! a copy of this program waits for the app to end and starts the installer
//! ([`run_helper`]).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use application_updater::installation::{EligibilityReason, InstallationKind};
use application_updater::journal::{self, ApplicationUpgradeJournal};
use application_updater::manifest::{UPGRADE_MANIFEST_MAX_BYTES, UpgradeArtifact, parse_and_validate_upgrade_manifest_v2};
use application_updater::pipeline::{self, DiscardProgress};
use application_updater::{ProductDescriptor, UpgradeDirectories, evidence, helper, macos_bundle, phases};
use scryer_desktop_shell::files;
use scryer_transcode_link::version::{ProtocolRange, Semver, negotiate};
use serde::Deserialize;

use crate::profile::{Log, Profile};

/// Who may sign a release of this app and how its files are named. The
/// names are read by released versions, so none is ever changed.
pub const PRODUCT: ProductDescriptor = ProductDescriptor {
    display_name: crate::TITLE,
    release_repository: "scryer-media/scryer-transcode",
    release_workflow: ".github/workflows/release.yml",
    // There was never a first form of this manifest, and none is asked for.
    manifest_asset_name: "scryer-transcode-upgrade-manifest.json",
    manifest_signature_asset_name: "scryer-transcode-upgrade-manifest.json.sigstore.json",
    manifest_schema: "scryer.transcode.upgrade.manifest.v1",
    manifest_v2_asset_name: "scryer-transcode-upgrade-manifest.v2.json",
    manifest_v2_signature_asset_name: "scryer-transcode-upgrade-manifest.v2.json.sigstore.json",
    manifest_v2_schema: "scryer.transcode.upgrade.manifest.v2",
    macos_bundle_name: "Scryer Transcode.app",
    journal_schema: "scryer.transcode.upgrade.journal.v1",
    helper_plan_schema: "scryer.transcode.upgrade.helper-plan.v1",
    windows_server_executable: "scryer-transcode-worker.exe",
    windows_tray_executable: "scryer-transcode-tray.exe",
    windows_helper_executable: "scryer-transcode-upgrade-helper.exe",
    windows_product_process_names: &["scryer-transcode-tray.exe", "scryer-transcode-worker.exe", "scryer-optical-freemkv.exe"],
    staged_replacement_prefix: ".scryer-transcode-upgrade-new-",
    disable_self_upgrade_env: "SCRYER_TRANSCODE_DISABLE_SELF_UPGRADE",
    package_env: "SCRYER_TRANSCODE_PACKAGE",
    tray_supervised_env: "SCRYER_TRANSCODE_TRAY_SUPERVISED",
    windows_registry_key: "Software\\Scryer Media\\Scryer Transcode",
    write_probe_prefix: ".scryer-transcode-probe-",
    http_operation_timeout: Duration::from_secs(60 * 60),
};

/// Every release and its files, for a person.
pub const RELEASES: &str = "https://github.com/scryer-media/scryer-transcode/releases";
const LATEST: &str = "https://api.github.com/repos/scryer-media/scryer-transcode/releases/latest";
/// What GitHub is told asks. It answers nobody without a name.
pub const ASKER: &str = concat!("scryer-transcode/", env!("CARGO_PKG_VERSION"));
/// The largest answer about a release that is read.
const MAX_RELEASE: usize = 256 << 10;
/// An answer about a release takes no longer; a download has the hour of
/// [`PRODUCT`].
const ANSWER: Duration = Duration::from_secs(60);
/// Finding out about a release, its signature included, takes no longer.
const LOOK: Duration = Duration::from_secs(180);
/// The first look comes after the worker had time to start.
const FIRST_LOOK: Duration = Duration::from_secs(45);
const BETWEEN_LOOKS: Duration = Duration::from_secs(6 * 3600);
/// Up to this much is added, so that not every app asks at once.
const SPREAD: Duration = Duration::from_secs(3600);
/// Orders that wait. The app gives one and follows what comes of it.
const MAX_ORDERS: usize = 8;

/// This program's own version, which is its worker's too.
pub fn own_version() -> Semver {
    Semver::this_build()
}

/// A newer release that has something for this installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub version: Semver,
    /// The link protocols its worker speaks; `None` when the release does
    /// not say, and then it is not judged.
    pub link: Option<ProtocolRange>,
}

impl Offer {
    /// Whether its worker could speak to a Scryer that speaks `core`. One
    /// that is not known yet is no reason to hold an update.
    pub fn fits(&self, core: Option<ProtocolRange>) -> bool {
        match (self.link, core) {
            (Some(worker), Some(core)) => negotiate(worker, core).is_ok(),
            (None, _) | (_, None) => true,
        }
    }
}

/// Why an update did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    NoSpace,
    Download,
    /// The download is not what the release says it is.
    Mismatch,
    /// The app's folder does not take the new version.
    Folder,
    /// The app was not replaced, and is as it was.
    Swap,
    /// The app was not replaced and the one before it could not be put back:
    /// it is beside its place, under its own name with `.pre-upgrade-`.
    Broken,
    /// The installer could not be started.
    Installer,
    /// The installer ended without installing it, or was declined.
    NotInstalled,
}

impl Trouble {
    /// Whether the same version may go well another time, so that it is
    /// tried again without anyone asking.
    pub fn passes(self) -> bool {
        match self {
            Self::NoSpace | Self::Download => true,
            Self::Mismatch | Self::Folder | Self::Swap | Self::Broken | Self::Installer | Self::NotInstalled => false,
        }
    }

    /// For the person to name it by.
    pub fn code(self) -> &'static str {
        match self {
            Self::NoSpace => "UPDATE_NO_SPACE",
            Self::Download => "UPDATE_DOWNLOAD",
            Self::Mismatch => "UPDATE_MISMATCH",
            Self::Folder => "UPDATE_FOLDER",
            Self::Swap => "UPDATE_NOT_REPLACED",
            Self::Broken => "UPDATE_NOT_RESTORED",
            Self::Installer => "UPDATE_INSTALLER_START",
            Self::NotInstalled => "UPDATE_NOT_INSTALLED",
        }
    }
}

/// Why this program is not replaced by an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotHere {
    /// It was not installed by its installer.
    NotInstalled,
    /// A package manager or whoever runs this computer updates it.
    Elsewhere,
    /// It runs from a folder it cannot change: the disk image it came on, or
    /// one this account may not write.
    Folder,
}

/// Why the newest version is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unseen {
    Unreachable,
    /// The release is not signed by this repository's release workflow.
    Unsigned,
    /// The release says something this version does not understand.
    Strange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    NotHere(NotHere),
    /// Not looked yet.
    Unknown,
    Checking,
    CheckFailed(Unseen),
    Newest,
    /// There is this newer one, and it has nothing for this installation.
    NoInstaller(Semver),
    Found(Offer),
    Fetching(Offer),
    /// Fetched and checked.
    Ready(Offer),
    Installing(Semver),
    /// The app's folder is the new version; this process is the old one.
    Swapped(PathBuf),
    /// This is the new version, and its worker was not seen yet.
    Unproven(Semver),
    /// The new version is there once the computer was started again.
    AfterReboot(Semver),
    /// `offer` is absent for one that failed before this start.
    Failed {
        version: Semver,
        offer: Option<Offer>,
        why: Trouble,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Check,
    /// Fetch what was found.
    Fetch,
    /// Put in place what was fetched. The worker must not run.
    Install,
    /// The worker of this new version runs: what was kept of the one before
    /// it is let go.
    Proven,
}

/// Looks by itself only while someone wants it to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Looks {
    ByItself,
    WhenAsked,
}

enum Input {
    Order(Order),
    Looks(Looks),
}

pub struct Updater {
    input: SyncSender<Input>,
    shared: Arc<Mutex<Standing>>,
}

impl Updater {
    /// `changed` is called from the updater's thread, which ends with this.
    pub fn start(profile: &Profile, by_itself: bool, changed: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let (input, inputs) = sync_channel(MAX_ORDERS);
        let place = if profile.is_own() { Place::here() } else { Err(NotHere::NotInstalled) };
        let shared = Arc::new(Mutex::new(place.map_or_else(Standing::NotHere, |_| Standing::Unknown)));
        if let Ok(place) = place {
            let runner = Runner {
                place,
                folders: UpgradeDirectories::new(profile.updates()),
                log: profile.log(),
                shared: shared.clone(),
                changed: Box::new(changed),
                found: None,
                looks: if by_itself { Looks::ByItself } else { Looks::WhenAsked },
                next: Instant::now() + FIRST_LOOK,
            };
            std::thread::Builder::new().name("updater".into()).spawn(move || runner.run(&inputs))?;
        }
        Ok(Self { input, shared })
    }

    pub fn standing(&self) -> Standing {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// False when it was not taken.
    pub fn order(&self, order: Order) -> bool {
        self.input.try_send(Input::Order(order)).is_ok()
    }

    pub fn looks_by_itself(&self, does: bool) -> bool {
        self.input.try_send(Input::Looks(if does { Looks::ByItself } else { Looks::WhenAsked })).is_ok()
    }
}

/// Where this app is installed, and how it is replaced there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// An app folder in a folder this account may write.
    MacApp,
    /// Installed by the MSI.
    Msi,
}

impl Place {
    fn here() -> Result<Self, NotHere> {
        let assessment = evidence::collect_installation_assessment(&PRODUCT);
        match assessment.reason {
            // Nothing supervises this program, which starts itself again.
            EligibilityReason::Eligible | EligibilityReason::AppBundleNotTraySupervised => match assessment.kind {
                InstallationKind::MacosAppBundle => Ok(Self::MacApp),
                InstallationKind::DirectMsi => Ok(Self::Msi),
                InstallationKind::Portable | InstallationKind::WindowsSupervised | InstallationKind::Unsupported => Err(NotHere::NotInstalled),
                InstallationKind::Docker | InstallationKind::Homebrew | InstallationKind::Winget | InstallationKind::Disabled => Err(NotHere::Elsewhere),
            },
            EligibilityReason::InstallDirNotWritable | EligibilityReason::AppBundleTranslocated | EligibilityReason::AppBundleReadOnlyVolume => {
                Err(NotHere::Folder)
            }
            EligibilityReason::DisabledByOperator
            | EligibilityReason::ManagedByDocker
            | EligibilityReason::ManagedByHomebrew
            | EligibilityReason::ManagedByWinget => Err(NotHere::Elsewhere),
            EligibilityReason::WindowsSupervised | EligibilityReason::UnsupportedLayout => Err(NotHere::NotInstalled),
        }
    }

    fn kind(self) -> InstallationKind {
        match self {
            Self::MacApp => InstallationKind::MacosAppBundle,
            Self::Msi => InstallationKind::DirectMsi,
        }
    }
}

struct Found {
    offer: Offer,
    tag: String,
    artifact: UpgradeArtifact,
}

struct Runner {
    place: Place,
    folders: UpgradeDirectories,
    log: Log,
    shared: Arc<Mutex<Standing>>,
    changed: Box<dyn Fn() + Send>,
    found: Option<Found>,
    looks: Looks,
    next: Instant,
}

/// Why something of the updater's crate failed, for the log only.
type Said = Box<dyn std::error::Error + Send + Sync>;
type Refused = (Trouble, Said);

/// What the newest release is to this installation.
enum Newest {
    /// No newer than this.
    None,
    NothingHere(Semver),
    Found(Box<Found>),
}

impl Runner {
    fn run(mut self, inputs: &Receiver<Input>) {
        self.recover();
        loop {
            let wait = match self.looks {
                Looks::ByItself => self.next.saturating_duration_since(Instant::now()),
                Looks::WhenAsked => BETWEEN_LOOKS,
            };
            match inputs.recv_timeout(wait) {
                Ok(Input::Order(Order::Check)) => self.check(),
                Ok(Input::Order(Order::Fetch)) => self.fetch(),
                Ok(Input::Order(Order::Install)) => self.install(),
                Ok(Input::Order(Order::Proven)) => self.proven(),
                Ok(Input::Looks(looks)) => self.looks = looks,
                Err(RecvTimeoutError::Timeout) if self.looks == Looks::ByItself => self.check(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn is(&self, standing: Standing) {
        *self.shared.lock().unwrap_or_else(PoisonError::into_inner) = standing;
        (self.changed)();
    }

    fn standing(&self) -> Standing {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn failed(&self, version: Semver, offer: Option<Offer>, why: Trouble, said: Said) {
        self.log.line(format_args!("the update to {version} failed, {}: {said}", why.code()));
        self.is(Standing::Failed { version, offer, why });
    }

    fn check(&mut self) {
        self.next = Instant::now() + BETWEEN_LOOKS + spread();
        match self.standing() {
            // What was fetched, or is not over yet, is not thrown away.
            Standing::NotHere(_) | Standing::Ready(_) | Standing::Unproven(_) | Standing::AfterReboot(_) | Standing::Swapped(_) => return,
            Standing::Unknown
            | Standing::Checking
            | Standing::CheckFailed(_)
            | Standing::Newest
            | Standing::NoInstaller(_)
            | Standing::Found(_)
            | Standing::Fetching(_)
            | Standing::Installing(_)
            | Standing::Failed { .. } => {}
        }
        self.is(Standing::Checking);
        let place = self.place;
        let seen = on_network(async move {
            match tokio::time::timeout(LOOK, newest(place)).await {
                Ok(seen) => seen,
                Err(late) => Err((Unseen::Unreachable, late.into())),
            }
        });
        match seen.unwrap_or_else(|e| Err((Unseen::Unreachable, e.into()))) {
            Ok(Newest::None) => self.is(Standing::Newest),
            Ok(Newest::NothingHere(version)) => self.is(Standing::NoInstaller(version)),
            Ok(Newest::Found(found)) => {
                let offer = found.offer.clone();
                self.found = Some(*found);
                self.is(Standing::Found(offer));
            }
            Err((why, said)) => {
                self.log.line(format_args!("the newest version was not found out: {said}"));
                self.is(Standing::CheckFailed(why));
            }
        }
    }

    fn fetch(&mut self) {
        self.fetch_by(|artifact, to| {
            let artifact = artifact.clone();
            let to = to.to_path_buf();
            on_network(async move {
                let client = pipeline::application_upgrade_http_client(&PRODUCT)?;
                pipeline::download_artifact(&client, &artifact, None, &to, &mut DiscardProgress).await
            })
            .map_err(|e| (Trouble::Download, Said::from(e)))?
            .map_err(|e| (if matches!(e, application_updater::Error::Validation(_)) { Trouble::Mismatch } else { Trouble::Download }, e.into()))
        });
    }

    /// Fetch what was found with `download`. What does not pass every check
    /// is removed again and can never be installed.
    fn fetch_by(&mut self, download: impl FnOnce(&UpgradeArtifact, &Path) -> Result<(), Refused>) {
        if !matches!(self.standing(), Standing::Found(_) | Standing::Failed { .. }) {
            // Asked twice, or not found yet.
            return;
        }
        let Some(found) = &self.found else { return };
        let offer = found.offer.clone();
        self.is(Standing::Fetching(offer.clone()));
        match self.staging(&offer.version).and_then(|folder| {
            let brought = self.bring(found, &folder, download);
            if brought.is_err() {
                self.clear(&folder);
            }
            brought
        }) {
            Ok(()) => self.is(Standing::Ready(offer)),
            Err((why, said)) => self.failed(offer.version.clone(), Some(offer), why, said),
        }
    }

    /// Where `version` is fetched to: a folder of the updater's own.
    fn staging(&self, version: &Semver) -> Result<PathBuf, Refused> {
        match self.place {
            // Beside the app, so that the swap is two renames on one disk.
            Place::MacApp => Ok(self.bundle_paths(version).map_err(|e| (Trouble::Folder, Said::from(e)))?.staging_dir),
            Place::Msi => Ok(self.folders.staging()),
        }
    }

    /// Remove such a folder.
    fn clear(&self, folder: &Path) {
        let removed = match self.place {
            Place::MacApp => macos_bundle::remove_upgrade_owned_directory(&PRODUCT, folder),
            Place::Msi => journal::remove_dir_if_exists(folder),
        };
        if let Err(said) = removed {
            self.log.line(format_args!("something of an update was left: {said}"));
        }
    }

    /// Download into `folder` and check everything that can be checked while
    /// the app still runs.
    fn bring(&self, found: &Found, folder: &Path, download: impl FnOnce(&UpgradeArtifact, &Path) -> Result<(), Refused>) -> Result<(), Refused> {
        let as_ = |why| move |e: application_updater::Error| (why, Said::from(e));
        pipeline::recreate_staging_dir(folder).map_err(as_(Trouble::Folder))?;
        if files::free_space(folder).is_ok_and(|free| free < pipeline::staging_space_requirement(&found.artifact)) {
            return Err((Trouble::NoSpace, "too little is free".into()));
        }
        let file = folder.join(self.file_name());
        download(&found.artifact, &file)?;
        pipeline::verify_artifact_hash(&file, &found.artifact).map_err(as_(Trouble::Mismatch))?;
        match self.place {
            Place::MacApp => {
                let paths = self.bundle_paths(&found.offer.version).map_err(as_(Trouble::Folder))?;
                pipeline::validate_archive_members(&file, &found.artifact).map_err(as_(Trouble::Mismatch))?;
                pipeline::extract_archive(&file, &found.artifact, &folder.join("extracted")).map_err(as_(Trouble::Folder))?;
                macos_bundle::verify_bundle_signature(&paths.staged_bundle_path).map_err(as_(Trouble::Mismatch))
            }
            Place::Msi => Ok(()),
        }
    }

    fn file_name(&self) -> &'static str {
        match self.place {
            Place::MacApp => "app.tar.gz",
            Place::Msi => "scryer-transcode.msi",
        }
    }

    fn bundle_paths(&self, version: &Semver) -> application_updater::Result<macos_bundle::MacosBundleUpgradePaths> {
        macos_bundle::macos_bundle_upgrade_paths(&PRODUCT, self.place.kind(), None, &own_version().to_string(), &version.to_string())
    }

    fn install(&mut self) {
        let Standing::Ready(_) = self.standing() else { return };
        let Some(found) = self.found.take() else { return };
        let offer = found.offer.clone();
        self.is(Standing::Installing(offer.version.clone()));
        let done = match self.place {
            Place::MacApp => self.swap(&found).map(|bundle| self.is(Standing::Swapped(bundle))),
            // The helper ends this program.
            Place::Msi => self.hand_over(&found),
        };
        if let Err((why, said)) = done {
            if why != Trouble::Broken
                && let Ok(folder) = self.staging(&offer.version)
            {
                self.clear(&folder);
            }
            self.found = Some(found);
            self.failed(offer.version.clone(), Some(offer), why, said);
        }
    }

    fn swap(&self, found: &Found) -> Result<PathBuf, Refused> {
        let paths = self.bundle_paths(&found.offer.version).map_err(|e| (Trouble::Folder, Said::from(e)))?;
        let journal = ApplicationUpgradeJournal {
            schema: PRODUCT.journal_schema.into(),
            run_id: run_id(),
            expected_version: found.offer.version.to_string(),
            expected_tag: found.tag.clone(),
            executable_path: paths.bundle_path.clone(),
            backup_path: paths.backup_path.clone(),
            backup_paths: vec![paths.backup_path.clone()],
            phase: phases::RESTARTING.into(),
            helper_error: None,
            written_at: Some(SystemTime::now().into()),
            macos_bundle_upgrade: true,
            staging_dir: Some(paths.staging_dir.clone()),
        };
        let at = self.folders.journal_path();
        journal::write_journal(&at, &journal).map_err(|e| (Trouble::Swap, Said::from(e)))?;
        match macos_bundle::apply_macos_bundle_upgrade(&paths, macos_bundle::verify_bundle_signature, pipeline::rename_path) {
            Ok(()) => Ok(paths.bundle_path),
            Err(failure) => {
                let (said, restored) = failure.into_parts();
                if !restored {
                    // The journal says where the version before is.
                    return Err((Trouble::Broken, said.into()));
                }
                if let Err(e) = journal::remove_file_if_exists(&at) {
                    self.log.line(format_args!("the update's journal was not removed: {e}"));
                }
                Err((Trouble::Swap, said.into()))
            }
        }
    }

    #[cfg(windows)]
    fn hand_over(&self, found: &Found) -> Result<(), Refused> {
        use application_updater::windows_handoff::{
            WindowsUpgradeHandoffInput, build_windows_upgrade_handoff, copy_and_spawn_windows_upgrade_helper, write_helper_plan,
        };
        let as_ = |e: application_updater::Error| (Trouble::Installer, Said::from(e));
        let io = |e: std::io::Error| (Trouble::Installer, Said::from(e));
        let msi = self.folders.staging().join(self.file_name());
        // It lay there a while.
        pipeline::verify_artifact_hash(&msi, &found.artifact).map_err(|e| (Trouble::Mismatch, Said::from(e)))?;
        let exe = std::env::current_exe().map_err(io)?;
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let handoff = build_windows_upgrade_handoff(
            &PRODUCT,
            WindowsUpgradeHandoffInput {
                run_id: &run_id(),
                expected_version: &found.offer.version.to_string(),
                expected_tag: &found.tag,
                installation_kind: self.place.kind(),
                // This program ends and starts itself when the helper asks.
                tray_supervised: true,
                executable_path: &exe,
                install_dir: &dir,
                backend_process_id: std::process::id(),
                artifact: Some(&found.artifact),
                extracted_dir: None,
                msi_path: Some(&msi),
                journal_path: self.folders.journal_path(),
                direct_relaunch_args: &[],
                direct_relaunch_cwd: &dir,
                current_version: &own_version().to_string(),
                written_at: SystemTime::now().into(),
            },
        )
        .map_err(as_)?;
        let helper = self.folders.helper();
        std::fs::create_dir_all(&helper).map_err(io)?;
        let plan = helper.join("plan.json");
        journal::write_journal(&self.folders.journal_path(), &handoff.journal).map_err(as_)?;
        write_helper_plan(&plan, &handoff.plan).map_err(as_)?;
        copy_and_spawn_windows_upgrade_helper(&helper.join(PRODUCT.windows_helper_executable), &plan).map_err(|e| {
            if let Err(left) = journal::remove_file_if_exists(&self.folders.journal_path()) {
                self.log.line(format_args!("the update's journal was not removed: {left}"));
            }
            as_(e)
        })
    }

    #[cfg(not(windows))]
    fn hand_over(&self, _found: &Found) -> Result<(), Refused> {
        Err((Trouble::Installer, "an MSI is installed on Windows only".into()))
    }

    /// See how the last update went, which ended the program that did it.
    fn recover(&self) {
        let journal = match journal::load_journal(&self.folders.journal_path()) {
            Ok(Some(journal)) => journal,
            Ok(None) => return,
            Err(said) => {
                self.log.line(format_args!("the last update's journal cannot be read: {said}"));
                return;
            }
        };
        let Some(version) = Semver::parse(&journal.expected_version) else {
            self.log.line(format_args!("the last update's journal names no version"));
            return;
        };
        match Ending::of(&journal, &version, &own_version()) {
            Ending::Here => self.is(Standing::Unproven(version)),
            Ending::AfterReboot => {
                self.forget_journal();
                self.is(Standing::AfterReboot(version));
            }
            Ending::NotHere => {
                self.forget_journal();
                let said = journal.helper_error.unwrap_or_else(|| "the version did not change".into());
                self.failed(version, None, Trouble::NotInstalled, said.into());
            }
        }
    }

    fn forget_journal(&self) {
        if let Err(said) = journal::remove_file_if_exists(&self.folders.journal_path()) {
            self.log.line(format_args!("the last update's journal was not removed: {said}"));
        }
    }

    /// Remove what the last update left: the app before it, and what was
    /// fetched for it. Only folders with the updater's own names are taken.
    fn proven(&self) {
        let Ok(Some(journal)) = journal::load_journal(&self.folders.journal_path()) else { return };
        if journal.macos_bundle_upgrade {
            for folder in journal.backup_paths.iter().chain(&journal.staging_dir) {
                if let Err(said) = macos_bundle::remove_upgrade_owned_directory(&PRODUCT, folder) {
                    self.log.line(format_args!("something of the last update was left: {said}"));
                }
            }
        } else {
            self.clear(&self.folders.staging());
        }
        self.forget_journal();
        self.log.line(format_args!("the update to {} is done", own_version()));
        self.is(Standing::Newest);
    }
}

/// How the last update ended, by what runs now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Here,
    AfterReboot,
    NotHere,
}

impl Ending {
    fn of(journal: &ApplicationUpgradeJournal, expected: &Semver, own: &Semver) -> Self {
        if own == expected {
            Self::Here
        } else if journal.helper_error.is_none() && journal.phase == phases::REBOOT_REQUIRED {
            Self::AfterReboot
        } else {
            Self::NotHere
        }
    }
}

/// The part of GitHub's answer that is read.
#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

/// The part of a manifest the updater's crate does not know.
#[derive(Deserialize)]
struct LinkOf {
    #[serde(default)]
    link: Option<ProtocolRange>,
}

/// The newest release. An older one that has something for this installation
/// is never looked at instead.
async fn newest(place: Place) -> Result<Newest, (Unseen, Said)> {
    let away = |e: reqwest::Error| (Unseen::Unreachable, Said::from(e));
    // Too much or too little of an answer, or none.
    let fetching = |e: application_updater::Error| {
        let why = match e {
            application_updater::Error::Validation(_) => Unseen::Strange,
            application_updater::Error::Repository(_) | application_updater::Error::NotFound(_) | application_updater::Error::Host(_) => Unseen::Unreachable,
        };
        (why, Said::from(e))
    };
    let strange = |said: &str| (Unseen::Strange, Said::from(said));
    let client = pipeline::application_upgrade_http_client(&PRODUCT).map_err(fetching)?;
    let answer = client.get(LATEST).header("User-Agent", ASKER).timeout(ANSWER).send().await.map_err(away)?;
    if answer.status() == reqwest::StatusCode::NOT_FOUND {
        // Nothing was released yet.
        return Ok(Newest::None);
    }
    let mut answer = answer.error_for_status().map_err(away)?;
    let mut body = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(away)? {
        if body.len().saturating_add(piece.len()) > MAX_RELEASE {
            return Err(strange("the answer about the release is too large"));
        }
        body.extend_from_slice(&piece);
    }
    let tag = serde_json::from_slice::<Release>(&body).map_err(|_| strange("the answer about the release is not understood"))?.tag_name;
    let version = tag.strip_prefix('v').and_then(Semver::parse).ok_or_else(|| strange("the release's tag is no version"))?;
    if version <= own_version() {
        return Ok(Newest::None);
    }
    let asset = |name| pipeline::release_asset_url(&PRODUCT, &tag, name).map_err(|e| (Unseen::Strange, Said::from(e)));
    let manifest = asset(PRODUCT.manifest_v2_asset_name)?;
    // A release may have no installers.
    let Some(raw) = pipeline::fetch_optional_capped_bytes(&client, manifest.as_str(), UPGRADE_MANIFEST_MAX_BYTES, "manifest").await.map_err(fetching)? else {
        return Ok(Newest::NothingHere(version));
    };
    let signature = asset(PRODUCT.manifest_v2_signature_asset_name)?;
    let signature = pipeline::fetch_optional_capped_bytes(&client, signature.as_str(), pipeline::UPGRADE_BUNDLE_MAX_BYTES, "signature")
        .await
        .map_err(fetching)?
        .ok_or_else(|| (Unseen::Unsigned, Said::from("the manifest has no signature")))?;
    // The keys that vouch for signers change at times. Without the newest
    // ones those this program was built with decide.
    let _ = tokio::time::timeout(ANSWER, artifact_trust::prime_sigstore_trust_roots()).await;
    pipeline::verify_upgrade_manifest_signature(&PRODUCT, raw.clone(), signature, &tag).await.map_err(|e| (Unseen::Unsigned, Said::from(e)))?;
    read_manifest(&raw, &tag, &version, place).map_err(|said| (Unseen::Strange, said))
}

/// What a manifest whose signature is good has for this installation.
fn read_manifest(raw: &[u8], tag: &str, version: &Semver, place: Place) -> Result<Newest, Said> {
    let manifest = parse_and_validate_upgrade_manifest_v2(&PRODUCT, raw)?.understood;
    if manifest.tag != tag || Semver::parse(&manifest.version).as_ref() != Some(version) {
        return Err("the manifest is another release's".into());
    }
    let link = serde_json::from_slice::<LinkOf>(raw)?.link.filter(|range| range.is_valid());
    let Ok(artifact) = pipeline::select_artifact(&manifest, place.kind()) else { return Ok(Newest::NothingHere(version.clone())) };
    Ok(Newest::Found(Box::new(Found { offer: Offer { version: version.clone(), link }, tag: tag.into(), artifact: artifact.clone() })))
}

/// Run `work` to its end on this thread.
pub fn on_network<T>(work: impl Future<Output = T>) -> std::io::Result<T> {
    // Nothing else in this program sets it, and a second time changes
    // nothing.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(work))
}

fn random() -> u64 {
    let mut bytes = [0u8; 8];
    // Without random numbers the looks are only less spread.
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    u64::from_le_bytes(bytes)
}

fn spread() -> Duration {
    Duration::from_secs(random() % SPREAD.as_secs())
}

fn run_id() -> String {
    format!("{:016x}", random())
}

/// On Windows, do the work of the copy that an update starts with
/// `--upgrade-helper PLAN`: wait for the app to end, run the installer and
/// start the app again. False when this was not started as one.
pub fn run_helper() -> Result<bool, String> {
    // The installer leaves the start at sign-in alone.
    helper::maybe_run_upgrade_helper(&PRODUCT, &helper::NoTrayStartup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use application_updater::manifest::{UpgradeArchitecture, UpgradeArchive, UpgradeChannel, UpgradePlatform};

    fn version(text: &str) -> Semver {
        Semver::parse(text).unwrap()
    }

    fn manifest(link: &str) -> Vec<u8> {
        let artifact = |platform: &str, arch: &str, channel: &str, archive: &str, name: &str, members: &str| {
            format!(
                r#"{{"platform":"{platform}","arch":"{arch}","channel":"{channel}","asset_name":"{name}","url":"https://github.com/scryer-media/scryer-transcode/releases/download/v9.1.0/{name}","size":5,"blake3":"{}","archive":"{archive}","members":[{members}]}}"#,
                "ab".repeat(32)
            )
        };
        let member = r#"{"path":"Scryer Transcode.app/Contents/Info.plist","size":1,"executable":false}"#;
        let app = "scryer-transcode-9.1.0-macos-universal.tar.gz";
        format!(
            r#"{{"schema":"scryer.transcode.upgrade.manifest.v2","tag":"v9.1.0","version":"9.1.0"{link},"artifacts":[{},{},{}]}}"#,
            artifact("darwin", "arm64", "app", "tar.gz", app, member),
            artifact("darwin", "x86_64", "app", "tar.gz", app, member),
            artifact("windows", "x86_64", "msi", "msi", "scryer-transcode-9.1.0-windows-x64.msi", ""),
        )
        .into_bytes()
    }

    #[test]
    fn a_manifest_says_what_there_is_and_which_scryer_it_speaks_to() {
        let raw = manifest(r#","link":{"current":4,"min":3}"#);
        let place = if cfg!(windows) { Place::Msi } else { Place::MacApp };
        let new = version("9.1.0");
        // The fixture's installers: both macOS architectures, Windows on x86_64 only.
        let offered = cfg!(target_os = "macos") || cfg!(all(windows, target_arch = "x86_64"));
        if cfg!(all(windows, not(target_arch = "x86_64"))) {
            assert!(matches!(read_manifest(&raw, "v9.1.0", &new, place).unwrap(), Newest::NothingHere(_)));
        }
        if offered {
            let link_of = |raw: &[u8]| match read_manifest(raw, "v9.1.0", &new, place).unwrap() {
                Newest::Found(found) => found.offer.link,
                Newest::None | Newest::NothingHere(_) => panic!("nothing was found"),
            };
            assert_eq!(link_of(&raw), Some(ProtocolRange { current: 4, min: 3 }));
            assert_eq!(link_of(&manifest("")), None);
        }
        assert!(read_manifest(&raw, "v9.2.0", &version("9.2.0"), place).is_err());
    }

    /// A runner that found an installer of the five bytes `right`.
    fn runner(name: &str) -> (Runner, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tray-update-{name}-{}", std::process::id()));
        let profile = Profile::find(Some(dir.clone())).unwrap();
        profile.prepare().unwrap();
        let offer = Offer { version: version("9.1.0"), link: None };
        let artifact = UpgradeArtifact {
            platform: UpgradePlatform::Windows,
            arch: UpgradeArchitecture::X86_64,
            channel: UpgradeChannel::Msi,
            asset_name: "a.msi".into(),
            url: "https://example.invalid/a.msi".into(),
            size: 5,
            // BLAKE3 of `right`.
            blake3: "744caf711c80a1e8bfac2972e9b12c216ef03ea16489e78981a415c6eb11373a".into(),
            archive: UpgradeArchive::Msi,
            members: Vec::new(),
        };
        let runner = Runner {
            place: Place::Msi,
            folders: UpgradeDirectories::new(profile.updates()),
            log: profile.log(),
            shared: Arc::new(Mutex::new(Standing::Found(offer.clone()))),
            changed: Box::new(|| ()),
            found: Some(Found { offer, tag: "v9.1.0".into(), artifact }),
            looks: Looks::WhenAsked,
            next: Instant::now(),
        };
        (runner, dir)
    }

    fn write(bytes: &'static [u8]) -> impl FnOnce(&UpgradeArtifact, &Path) -> Result<(), Refused> {
        move |_, to| std::fs::write(to, bytes).map_err(|e| (Trouble::Download, e.into()))
    }

    #[test]
    fn a_download_that_is_not_the_release_is_deleted_and_never_installed() {
        let (mut runner, dir) = runner("wrong");
        runner.fetch_by(write(b"wrong"));
        let failed = runner.standing();
        assert!(matches!(&failed, Standing::Failed { why: Trouble::Mismatch, offer: Some(_), .. }), "{failed:?}");
        assert!(!runner.folders.staging().exists());
        runner.install();
        assert_eq!(runner.standing(), failed);
        // Asked for again, it may be the right one.
        runner.fetch_by(write(b"right"));
        assert!(matches!(runner.standing(), Standing::Ready(_)));
        assert!(runner.folders.staging().join(runner.file_name()).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_is_ready_is_neither_fetched_nor_looked_for_again() {
        let (mut runner, dir) = runner("ready");
        runner.fetch_by(write(b"right"));
        let ready = runner.standing();
        assert!(matches!(ready, Standing::Ready(_)));
        runner.fetch_by(|_, _| panic!("it was fetched twice"));
        runner.check();
        assert_eq!(runner.standing(), ready);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_update_is_held_only_for_a_scryer_known_not_to_speak_with_it() {
        let offer = |link| Offer { version: version("9.1.0"), link };
        let range = |current, min| Some(ProtocolRange { current, min });
        assert!(!offer(range(4, 3)).fits(range(2, 1)));
        assert!(offer(range(4, 2)).fits(range(2, 1)));
        assert!(offer(range(4, 3)).fits(None));
        assert!(offer(None).fits(range(2, 1)));
    }

    #[test]
    fn the_version_that_runs_says_how_the_last_update_ended() {
        let journal = |phase: &str, helper_error: Option<&str>| ApplicationUpgradeJournal {
            schema: PRODUCT.journal_schema.into(),
            run_id: "1".into(),
            expected_version: "9.1.0".into(),
            expected_tag: "v9.1.0".into(),
            executable_path: "a".into(),
            backup_path: "b".into(),
            backup_paths: Vec::new(),
            phase: phase.into(),
            helper_error: helper_error.map(str::to_string),
            written_at: None,
            macos_bundle_upgrade: false,
            staging_dir: None,
        };
        let (old, new) = (version("9.0.0"), version("9.1.0"));
        assert_eq!(Ending::of(&journal(phases::RESTARTING, None), &new, &new), Ending::Here);
        assert_eq!(Ending::of(&journal(phases::RESTARTING, Some("declined")), &new, &old), Ending::NotHere);
        assert_eq!(Ending::of(&journal(phases::REBOOT_REQUIRED, None), &new, &old), Ending::AfterReboot);
        assert_eq!(Ending::of(&journal(phases::RESTARTING, None), &new, &old), Ending::NotHere);
    }
}
