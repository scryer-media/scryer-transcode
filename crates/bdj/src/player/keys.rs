//! The remote control.

/// A key of the remote control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RemoteKey {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Popup,
    /// Handled by the player: it starts title 0.
    TopMenu,
    Red,
    Green,
    Yellow,
    Blue,
    /// 0 to 9; a larger number counts as 9.
    Digit(u8),
    Play,
    Stop,
    Rewind,
    FastForward,
    Previous,
    Next,
    StillOff,
    SecondaryAudio,
    SecondaryVideo,
    Subtitles,
}

impl RemoteKey {
    /// The key's code as disc code sees it, `None` for the player's own key.
    pub fn code(self) -> Option<i32> {
        Some(match self {
            RemoteKey::Up => 38,
            RemoteKey::Down => 40,
            RemoteKey::Left => 37,
            RemoteKey::Right => 39,
            RemoteKey::Enter => 10,
            RemoteKey::Popup => 461,
            RemoteKey::TopMenu => return None,
            RemoteKey::Red => 403,
            RemoteKey::Green => 404,
            RemoteKey::Yellow => 405,
            RemoteKey::Blue => 406,
            RemoteKey::Digit(digit) => 48 + i32::from(digit.min(9)),
            RemoteKey::Play => 415,
            RemoteKey::Stop => 413,
            RemoteKey::Rewind => 412,
            RemoteKey::FastForward => 417,
            RemoteKey::Previous => 424,
            RemoteKey::Next => 425,
            RemoteKey::StillOff => 462,
            RemoteKey::SecondaryAudio => 463,
            RemoteKey::SecondaryVideo => 464,
            RemoteKey::Subtitles => 465,
        })
    }

    /// The bit of the key interest table that asks for a transport key.
    /// Other keys always reach disc code.
    pub(crate) fn interest(self) -> Option<u32> {
        let bit = match self {
            RemoteKey::Play => 31,
            RemoteKey::Stop => 30,
            RemoteKey::FastForward => 29,
            RemoteKey::Rewind => 28,
            RemoteKey::Next => 27,
            RemoteKey::Previous => 26,
            RemoteKey::StillOff => 24,
            RemoteKey::SecondaryAudio => 23,
            RemoteKey::SecondaryVideo => 22,
            RemoteKey::Subtitles => 21,
            RemoteKey::Up
            | RemoteKey::Down
            | RemoteKey::Left
            | RemoteKey::Right
            | RemoteKey::Enter
            | RemoteKey::Popup
            | RemoteKey::TopMenu
            | RemoteKey::Red
            | RemoteKey::Green
            | RemoteKey::Yellow
            | RemoteKey::Blue
            | RemoteKey::Digit(_) => return None,
        };
        Some(1 << bit)
    }
}
