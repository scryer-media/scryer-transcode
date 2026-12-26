//! One run of a disc: starting it, letting time pass, pressing keys.

use crate::disc::DiscTree;
use crate::error::{BdjError, DiscFileKind};
use crate::limits::Limits;
use crate::player::formats::{FIRST_PLAY, Index, TitleObject};
use crate::player::media::Playing;
use crate::player::{Player, keys::RemoteKey};
use crate::record::{Detail, Recorder, RunEnd, RunEvent, RunRecord, Usage};
use crate::vm::Vm;
use std::rc::Rc;

/// What a key script does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Lets virtual time pass, in nanoseconds.
    Wait(u64),
    Press(RemoteKey),
}

/// A disc being run. A clone goes on from the same point on its own; what
/// both have in common and cannot change is shared.
#[derive(Clone)]
pub struct Machine {
    vm: Vm,
    failed: Option<BdjError>,
}

impl Machine {
    /// Reads the index and asks for the first title: the first play title,
    /// or else the top menu, or else the first title that is a Java title.
    pub fn start(disc: Rc<dyn DiscTree>, limits: Limits, detail: Detail) -> Result<Machine, BdjError> {
        let recorder = Recorder::new(detail, limits.events);
        let mut vm = Vm::new(disc, limits, Player::new(Index::default()), recorder);
        let mut found = None;
        for path in ["BDMV/index.bdmv", "BDMV/BACKUP/index.bdmv"] {
            if let Some(data) = vm.read_disc(path)? {
                found = Some(Index::parse(&data).map_err(|fault| BdjError::MalformedFile { file: DiscFileKind::Index, path: path.to_string(), fault })?);
                break;
            }
        }
        let Some(index) = found else { return Err(BdjError::MissingFile { path: "BDMV/index.bdmv".to_string() }) };
        let is_java = |title: &u16| matches!(index.object(*title), Some(TitleObject::Java(_)));
        let last = u16::try_from(index.titles.len()).unwrap_or(FIRST_PLAY - 1).min(FIRST_PLAY - 1);
        let Some(first) = std::iter::once(FIRST_PLAY).chain(0..=last).find(is_java) else { return Err(BdjError::NoJavaTitle) };
        vm.player = Player::new(index);
        vm.request_title(first, true);
        Ok(Machine { vm, failed: None })
    }

    /// Whether nothing more can happen.
    pub fn is_over(&self) -> bool {
        self.failed.is_some() || self.vm.player.is_over()
    }

    /// Lets virtual time pass, in nanoseconds. Stops early when the run is
    /// over.
    pub fn run_for(&mut self, time: u64) {
        if self.is_over() {
            return;
        }
        let until = self.vm.now.saturating_add(time);
        if let Err(error) = self.vm.run_until(until) {
            self.failed = Some(error);
        }
    }

    pub fn press(&mut self, key: RemoteKey) {
        if self.is_over() {
            return;
        }
        if let Err(flow) = self.vm.press(key) {
            self.failed = Some(self.vm.fail(flow));
        }
    }

    pub fn end(&self) -> RunEnd {
        match (&self.failed, self.vm.player.end()) {
            (Some(error), _) => RunEnd::Failed(error.clone()),
            (None, Some(end)) => end.clone(),
            (None, None) => RunEnd::Idle,
        }
    }

    pub fn usage(&self) -> Usage {
        Usage {
            instructions: self.vm.instructions,
            virtual_time_ns: self.vm.now,
            peak_heap_bytes: self.vm.heap.peak_bytes,
            collections: self.vm.heap.collections,
            classes: self.vm.linked_classes(),
            disc_bytes: self.vm.disc_bytes,
        }
    }

    /// What happened so far.
    pub fn events(&self) -> &[RunEvent] {
        self.vm.record.events()
    }

    pub fn record(&self) -> RunRecord {
        RunRecord {
            events: self.events().to_vec(),
            missing: self.vm.record.missing_members(),
            refused: self.vm.record.refusals(),
            end: self.end(),
            usage: self.usage(),
        }
    }

    /// Where each thread of the disc is, for a person looking into a menu
    /// that does not go on.
    pub fn threads(&self) -> Vec<String> {
        self.vm.threads.values().map(|thread| self.vm.describe(thread)).collect()
    }

    pub(crate) fn vm(&self) -> &Vm {
        &self.vm
    }

    pub(crate) fn playing(&self) -> Option<Playing> {
        self.vm.player.media.playing(self.vm.now)
    }

    /// 0 for a playlist the disc does not have or that is damaged.
    pub(crate) fn playlist_duration(&mut self, number: u32) -> u64 {
        self.vm.playlist(number).ok().flatten().map(|list| list.duration).unwrap_or(0)
    }

    /// Skips the part of the playlist in which nothing happens.
    pub(crate) fn hurry(&mut self) {
        self.vm.player.media.hurry(self.vm.now);
    }

    /// Whether a title change is under way.
    pub(crate) fn is_changing(&self) -> bool {
        self.vm.player.is_changing()
    }
}

/// Runs a disc with a fixed list of steps. A run that fails on the way gives
/// its record up to there.
pub fn run_script(disc: Rc<dyn DiscTree>, limits: Limits, steps: &[Step]) -> Result<RunRecord, BdjError> {
    let mut machine = Machine::start(disc, limits, Detail::Everything)?;
    for step in steps {
        match step {
            Step::Wait(time) => machine.run_for(*time),
            Step::Press(key) => machine.press(*key),
        }
    }
    Ok(machine.record())
}
