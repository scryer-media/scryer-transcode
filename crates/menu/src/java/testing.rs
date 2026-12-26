//! Menus made up for tests, as a walk would have found them.

use scryer_transcode_bdj::{KeyLed, KeySelected, KeyWait, Label, Labelled, MenuMap, MenuScreen, MenuStep, Played, Rect, RemoteKey, StreamChoice, Usage};

pub fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect { x, y, width, height }
}

/// A filled area; its colour tells it from others.
pub fn fill(color: u32, place: Rect) -> Labelled {
    Labelled { label: Label::Fill { color, alpha: 255 }, place, seen: vec![place] }
}

pub fn written(text: &str, place: Rect) -> Labelled {
    Labelled { label: Label::Text { text: text.into(), is_cut: false, size: 20, color: 0, alpha: 255 }, place, seen: vec![place] }
}

pub fn image(name: &str, source: Rect, place: Rect) -> Labelled {
    Labelled { label: Label::Image { name: name.into(), source, alpha: 255, xor: 0 }, place, seen: vec![place] }
}

/// A screen of 400 by 300 whose keys did nothing.
pub fn screen(labels: Vec<Labelled>) -> MenuScreen {
    MenuScreen { width: 400, height: 300, title: 1, playing: None, labels, more_labels: 0, highlighted: Vec::new(), steps: Vec::new(), untried: None }
}

pub fn step(key: RemoteKey, plays: &[u32], led: KeyLed) -> MenuStep {
    let plays = plays
        .iter()
        .map(|&playlist| Played { playlist, title: 1, play_item: None, mark: None, choice: StreamChoice::default(), selected: KeySelected::default() })
        .collect();
    MenuStep { key, wait: KeyWait::Rest, plays, more_plays: 0, led }
}

/// A page whose items lie at `places`, one screen for each, every one drawn
/// one way when it is chosen and another when it is not, over a background
/// of the colour `ground` and two more things. Its first screen is `first`
/// of the map; `along` and its opposite move the highlight. The item at each
/// place plays the playlist beside it and comes back.
pub fn page(ground: u32, first: usize, (along, back): (RemoteKey, RemoteKey), places: &[(Rect, u32)]) -> Vec<MenuScreen> {
    (0..places.len())
        .map(|chosen| {
            let mut labels = vec![fill(ground, rect(0, 0, 400, 300)), fill(ground + 1, rect(0, 0, 9, 9)), fill(ground + 2, rect(390, 290, 9, 9))];
            for (n, (place, _)) in places.iter().enumerate() {
                let colour = 0x10_00_00 * u32::from(n == chosen) + 0x100 * (n as u32 + 1);
                labels.push(fill(ground + colour, *place));
            }
            let mut screen = screen(labels);
            if chosen + 1 < places.len() {
                screen.steps.push(step(along, &[], KeyLed::Screen(first + chosen + 1)));
            }
            if chosen > 0 {
                screen.steps.push(step(back, &[], KeyLed::Screen(first + chosen - 1)));
            }
            screen.steps.push(step(RemoteKey::Enter, &[places[chosen].1], KeyLed::Screen(first + chosen)));
            screen
        })
        .collect()
}

pub fn map(screens: Vec<MenuScreen>) -> MenuMap {
    MenuMap {
        playlists: Vec::new(),
        startup: Vec::new(),
        background: Vec::new(),
        unreached: Vec::new(),
        other_titles: Vec::new(),
        faults: Vec::new(),
        stopped: None,
        untried: screens.iter().filter(|screen| screen.untried.is_some()).count(),
        screens,
        tries: 0,
        missing: Vec::new(),
        refused: Vec::new(),
        usage: Usage::default(),
    }
}
