//! A platform without a desktop here: nothing starts, so nothing below is
//! ever reached.

use std::path::{Path, PathBuf};

use super::{App, Look, MenuEntry, Question, RunError};
use crate::instance::Identity;

pub(super) enum Desk {}

#[derive(Clone)]
pub(super) enum Waker {}

impl Waker {
    pub(super) fn wake(&self) {
        match *self {}
    }
}

pub(super) fn run(_: Look, _: Identity, _: impl FnOnce(super::Waker) -> Box<dyn App>) -> Result<(), RunError> {
    Err(RunError::NoDesktop)
}

pub(super) fn tell(title: &str, text: &str) {
    eprintln!("{title}: {text}");
}

impl Desk {
    pub(super) fn set_tooltip(&self, _: &str) {
        match *self {}
    }
    pub(super) fn set_menu(&self, _: Vec<MenuEntry>) {
        match *self {}
    }
    pub(super) fn show_window(&self) {
        match *self {}
    }
    pub(super) fn window_shown(&self) -> bool {
        match *self {}
    }
    pub(super) fn post(&self, _: &str) {
        match *self {}
    }
    pub(super) fn tell(&self, _: &str, _: &str) {
        match *self {}
    }
    pub(super) fn confirm(&self, _: &Question<'_>) -> bool {
        match *self {}
    }
    pub(super) fn pick_folder(&self, _: &str, _: &Path) -> Option<PathBuf> {
        match *self {}
    }
    pub(super) fn open_folder(&self, _: &Path) -> bool {
        match *self {}
    }
    pub(super) fn open_address(&self, _: &'static str) -> bool {
        match *self {}
    }
    pub(super) fn quit(&self) {
        match *self {}
    }
}
