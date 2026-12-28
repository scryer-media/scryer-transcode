//! What is done about an update, and when: one decision from what the
//! updater knows, what the worker does and what the person chose. It is made
//! anew after every change, so nothing here remembers anything.
//!
//! An update never ends a job. The worker is asked to take no new one, and
//! only once it says that nothing runs is it stopped and the app replaced.

use std::path::PathBuf;

use scryer_transcode_link::control::WorkerState;
use scryer_transcode_link::version::{ProtocolRange, Semver};

use crate::engine::Snapshot;
use crate::profile::{Desktop, UpdateMode};
use crate::status::Status;
use crate::update::{Offer, Standing, Trouble};

/// How the worker stands in the way of an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hands {
    /// It may take a job at any time, or has one.
    Free,
    /// It takes no new job and finishes those it has.
    Finishing,
    /// It takes no new job and has none.
    Empty,
    /// None runs, but one may be started.
    Gone,
    /// None runs and none is started.
    Away,
    /// It is starting or stopping, or does not answer: wait for more.
    Unsure,
}

impl Hands {
    pub fn of(now: &Snapshot) -> Self {
        match &now.status {
            Status::Updating => return Self::Away,
            Status::Stopped(_) | Status::Restarting { .. } | Status::ScratchInUse | Status::Incompatible => return Self::Gone,
            Status::Stopping | Status::Unknown => return Self::Unsure,
            Status::Starting
            | Status::Probing
            | Status::NotConnected
            | Status::Connecting { .. }
            | Status::Ready
            | Status::Working { .. }
            | Status::Paused(_)
            | Status::Draining
            | Status::Drained
            | Status::Attention(_)
            | Status::Refused(_) => {}
        }
        match &now.worker {
            None => Self::Unsure,
            Some(worker) if worker.state == WorkerState::Drained => Self::Empty,
            Some(worker) if worker.draining => Self::Finishing,
            Some(_) => Self::Free,
        }
    }
}

/// The one thing to do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Nothing,
    Fetch,
    /// Have the worker take no new job.
    Drain,
    /// Stop the empty worker and start none.
    MakeWay,
    Install,
    /// The app was replaced: start it, and end.
    Relaunch(PathBuf),
    /// No update comes of it after all: take jobs again.
    TakeJobs,
    /// The same, for a worker that was stopped.
    Restart,
}

impl Step {
    pub fn next(standing: &Standing, hands: Hands, desktop: &Desktop, asked: bool) -> Self {
        match standing {
            Standing::Found(offer) if wanted(offer, desktop, asked) => Self::Fetch,
            Standing::Ready(offer) if wanted(offer, desktop, asked) => match hands {
                Hands::Free => Self::Drain,
                Hands::Empty | Hands::Gone => Self::MakeWay,
                Hands::Away => Self::Install,
                Hands::Finishing | Hands::Unsure => Self::Nothing,
            },
            // The updater has the folder; the worker stays away.
            Standing::Installing(_) => Self::Nothing,
            Standing::Swapped(bundle) => Self::Relaunch(bundle.clone()),
            Standing::NotHere(_)
            | Standing::Unknown
            | Standing::Checking
            | Standing::CheckFailed(_)
            | Standing::Newest
            | Standing::NoInstaller(_)
            | Standing::Found(_)
            | Standing::Fetching(_)
            | Standing::Ready(_)
            | Standing::Unproven(_)
            | Standing::AfterReboot(_)
            | Standing::Failed { .. } => match hands {
                Hands::Finishing | Hands::Empty => Self::TakeJobs,
                Hands::Away => Self::Restart,
                Hands::Free | Hands::Gone | Hands::Unsure => Self::Nothing,
            },
        }
    }
}

impl Step {
    /// This step, remembered as taken, once the worker did not do as it was
    /// asked: what was asked of the worker is due again, the rest stays taken.
    pub fn not_done_by_the_worker(self) -> Self {
        match self {
            Self::Drain | Self::TakeJobs => Self::Nothing,
            Self::Nothing | Self::Fetch | Self::MakeWay | Self::Install | Self::Relaunch(_) | Self::Restart => self,
        }
    }
}

/// Whether `offer` is to be installed: asked for, or by the person's
/// standing choice unless it failed before. Never one whose worker could not
/// speak to their Scryer.
pub fn wanted(offer: &Offer, desktop: &Desktop, asked: bool) -> bool {
    let by_itself = match desktop.update {
        UpdateMode::Automatic => desktop.refused.as_ref() != Some(&offer.version),
        UpdateMode::Off | UpdateMode::Notify => false,
    };
    offer.fits(desktop.scryer) && (asked || by_itself)
}

/// What is kept from now on about a failed update, if anything new is.
pub fn refused(desktop: &Desktop, version: &Semver, why: Trouble) -> Option<Semver> {
    (!why.passes() && desktop.refused.as_ref() != Some(version)).then(|| version.clone())
}

/// The protocols Scryer speaks, where they are not those known already.
pub fn scryer(desktop: &Desktop, now: &Snapshot) -> Option<ProtocolRange> {
    now.worker.as_ref()?.core.as_ref()?.link.filter(|range| desktop.scryer != Some(*range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Unseen;

    fn offer() -> Offer {
        Offer { version: Semver::parse("9.1.0").unwrap(), link: Some(ProtocolRange { current: 4, min: 3 }) }
    }

    fn chose(update: UpdateMode) -> Desktop {
        Desktop { update, ..Desktop::default() }
    }

    #[test]
    fn a_new_version_is_fetched_only_when_chosen_or_asked_for() {
        let next = |desktop: &Desktop, asked| Step::next(&Standing::Found(offer()), Hands::Free, desktop, asked);
        for mode in [UpdateMode::Off, UpdateMode::Notify] {
            assert_eq!(next(&chose(mode), false), Step::Nothing);
            assert_eq!(next(&chose(mode), true), Step::Fetch);
        }
        assert_eq!(next(&chose(UpdateMode::Automatic), false), Step::Fetch);
    }

    #[test]
    fn a_running_job_is_waited_for() {
        let desktop = chose(UpdateMode::Automatic);
        let next = |hands| Step::next(&Standing::Ready(offer()), hands, &desktop, false);
        assert_eq!(next(Hands::Free), Step::Drain);
        assert_eq!(next(Hands::Finishing), Step::Nothing);
        assert_eq!(next(Hands::Unsure), Step::Nothing);
        assert_eq!(next(Hands::Empty), Step::MakeWay);
        assert_eq!(next(Hands::Gone), Step::MakeWay);
        assert_eq!(next(Hands::Away), Step::Install);
        // Asked for by hand it waits just the same.
        for hands in [Hands::Free, Hands::Finishing, Hands::Unsure, Hands::Empty, Hands::Gone, Hands::Away] {
            assert_eq!(Step::next(&Standing::Ready(offer()), hands, &chose(UpdateMode::Notify), true), next(hands), "{hands:?}");
        }
    }

    #[test]
    fn a_worker_kept_from_its_jobs_gets_them_back_when_no_update_comes() {
        let desktop = chose(UpdateMode::Notify);
        let failed = Standing::Failed { version: offer().version, offer: Some(offer()), why: Trouble::Swap };
        for standing in [failed, Standing::Ready(offer()), Standing::CheckFailed(Unseen::Unreachable)] {
            let next = |hands| Step::next(&standing, hands, &desktop, false);
            assert_eq!(next(Hands::Away), Step::Restart);
            assert_eq!(next(Hands::Empty), Step::TakeJobs);
            assert_eq!(next(Hands::Finishing), Step::TakeJobs);
            assert_eq!(next(Hands::Free), Step::Nothing);
        }
        assert_eq!(Step::next(&Standing::Installing(offer().version), Hands::Away, &desktop, false), Step::Nothing);
    }

    #[test]
    fn only_what_the_worker_did_not_do_is_due_again() {
        for step in [Step::Drain, Step::TakeJobs] {
            assert_eq!(step.not_done_by_the_worker(), Step::Nothing);
        }
        for step in [Step::Nothing, Step::Fetch, Step::MakeWay, Step::Install, Step::Relaunch("/app".into()), Step::Restart] {
            assert_eq!(step.clone().not_done_by_the_worker(), step);
        }
    }

    #[test]
    fn a_version_that_failed_for_good_comes_again_only_when_asked_for() {
        let mut desktop = chose(UpdateMode::Automatic);
        let version = offer().version;
        assert_eq!(refused(&desktop, &version, Trouble::Download), None);
        assert_eq!(refused(&desktop, &version, Trouble::Mismatch), Some(version.clone()));
        desktop.refused = Some(version.clone());
        assert_eq!(refused(&desktop, &version, Trouble::Mismatch), None);
        assert!(!wanted(&offer(), &desktop, false));
        assert!(wanted(&offer(), &desktop, true));
        let newer = Offer { version: Semver::parse("9.1.1").unwrap(), link: None };
        assert!(wanted(&newer, &desktop, false));
    }

    #[test]
    fn a_version_that_cannot_speak_to_scryer_is_held() {
        let desktop = Desktop { scryer: Some(ProtocolRange { current: 2, min: 1 }), ..chose(UpdateMode::Automatic) };
        for asked in [false, true] {
            assert_eq!(Step::next(&Standing::Found(offer()), Hands::Free, &desktop, asked), Step::Nothing);
        }
    }
}
