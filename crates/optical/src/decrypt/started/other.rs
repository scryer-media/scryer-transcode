//! A system MakeMKV is not built for: nothing is owned, so nothing is begun.
pub(super) enum Held {}

pub(super) fn adopt() -> bool {
    false
}

pub(super) fn started() -> Vec<Held> {
    Vec::new()
}

pub(super) fn runs(held: &Held) -> bool {
    match *held {}
}

pub(super) fn kill(held: &Held) {
    match *held {}
}

pub(super) fn input() -> Option<std::io::Empty> {
    None
}

pub(super) fn leave() {}
