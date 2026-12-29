//! The window's page: the document, what it may ask, and what it is shown.
//!
//! The page is a view and nothing more. It is sent one whole [`View`] after
//! every change and says what the person did in one [`FromPage`]. A secret
//! goes only from the page to the app, and never comes back in a view.

use scryer_transcode_link::control::SecretText;
use serde::{Deserialize, Serialize};

use crate::discovery::Found;
use crate::engine::Shown;
use crate::profile::UpdateMode;
use crate::status::Said;
use crate::words::{Locale, Words};

const PAGE: &str = include_str!("page.html");

/// The document. `nonce` is new for each start: only the page's own script
/// and style run.
pub fn document(nonce: &str, locale: Locale) -> String {
    PAGE.replace("NONCE", nonce).replace("LANG", locale.code())
}

/// What the person did in the page.
#[derive(Debug, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum FromPage {
    /// The page is loaded and shows nothing yet.
    Ready,
    /// Ask the Scryer at the address in the field to take this computer.
    Pair {
        address: String,
    },
    /// Connect though this system does not trust the certificate that just
    /// stopped it.
    ConnectAnyway,
    CancelPairing,
    /// The code Scryer shows is the one with these digits, which the page
    /// showed when the person said so.
    CodesMatch {
        digits: String,
    },
    /// Look for Scryer on this network. Nothing does before this.
    Search,
    /// Choose a folder, starting where the field points.
    Pick {
        from: String,
    },
    /// The first run's folder.
    Finish {
        scratch: String,
    },
    Save {
        settings: Box<Shown>,
    },
    Restart,
    /// Go to the first screen again, and back.
    Reconnect,
    Back,
    SaveKey {
        key: SecretText,
    },
    RemoveKey,
    UpdateMode {
        mode: UpdateMode,
    },
    /// Look for a new version, or install the one that was found.
    Update,
    /// Open the page of this app's releases in the browser.
    Releases,
    /// Open MakeMKV's own page in the browser.
    GetMakemkv,
}

/// Which part of the page is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Screen {
    Connect,
    Scratch,
    Settings,
}

/// How something went, in words where it failed.
#[derive(Debug, Default, Serialize)]
pub struct Went {
    pub busy: bool,
    pub done: bool,
    pub failed: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct View<'a> {
    /// Only in the first view after the page was loaded.
    pub words: Option<&'a Words>,
    pub screen: Screen,
    /// The first run is not over.
    pub first: bool,
    pub status: Said,
    /// Not running, and only started again when asked, or late.
    pub try_again: bool,
    /// Only the certificate of its Scryer stops the worker.
    pub connect_anyway: bool,
    pub pairing: PairingView,
    /// None until the person asks for a look.
    pub nearby: Option<NearbyView>,
    /// Scryer's own app is on this machine.
    pub scryer_here: bool,
    /// The settings as last read, and which reading it is: the fields are
    /// only filled in again for a new one.
    pub settings: Option<Shown>,
    /// The worker reads discs, for the tick while nobody chose.
    pub optical_on: bool,
    pub reading: u64,
    pub save: Went,
    pub restart_needed: bool,
    /// A folder the person chose, and which choice it is.
    pub picked: Option<String>,
    pub pick: u64,
    /// What is free, and in which folder.
    pub room: Option<RoomView>,
    pub makemkv: Option<MakemkvView>,
    pub key: Went,
    /// The worker can give MakeMKV a key here.
    pub key_taken: bool,
    pub key_held: bool,
    /// Nobody but the person can say whether MakeMKV is registered here.
    pub ask_registered: bool,
    pub update_mode: UpdateMode,
    pub update: UpdateView,
    pub detected: DetectedView,
    /// What the hardware encoders found mean for using only those.
    pub hardware_hint: Option<String>,
    pub about: Vec<Fact>,
}

/// How connecting to a Scryer stands.
#[derive(Debug, Default, Serialize)]
pub struct PairingView {
    /// What is waited for, while there is no code.
    pub busy: Option<String>,
    pub code: Option<CodeView>,
    /// It can be called off.
    pub stops: bool,
    pub failed: Option<String>,
    /// It failed at the certificate alone.
    pub connect_anyway: bool,
}

#[derive(Debug, Serialize)]
pub struct CodeView {
    pub digits: String,
    /// The Scryer that answered.
    pub address: String,
    /// Why the person has to say here too that the codes match, where they
    /// have to.
    pub note: Option<String>,
    /// They said so.
    pub confirmed: bool,
}

/// The Scryers on this network. Their names are anyone's to choose: the page
/// puts them in as text.
#[derive(Debug, Serialize)]
pub struct NearbyView {
    pub looking: bool,
    pub found: Vec<Found>,
}

/// What the worker found on this machine, or why nothing is listed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectedView {
    Found(Vec<Fact>),
    Nothing(String),
}

/// How the last look for a new version, or its update, stands.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct UpdateView {
    pub text: Option<String>,
    pub failed: bool,
    /// What its button says; none where there is nothing to press.
    pub button: Option<String>,
    /// Offer the page of the releases.
    pub releases: bool,
}

#[derive(Debug, Serialize)]
pub struct RoomView {
    pub folder: String,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct MakemkvView {
    pub found: bool,
    pub text: String,
}

/// A name and its value.
#[derive(Debug, Serialize)]
pub struct Fact {
    pub name: String,
    pub value: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_loads_nothing_and_runs_only_its_own_script() {
        let page = document("abc123", Locale::PtBr);
        assert!(page.contains("default-src 'none'; style-src 'nonce-abc123'; script-src 'nonce-abc123'"));
        assert!(page.contains("<html lang=\"pt-BR\">"));
        assert!(!page.contains("NONCE"));
        for outside in ["http://", "https://", "src=", "@import", "url(", "innerHTML", "eval("] {
            assert!(!page.contains(outside), "{outside}");
        }
    }

    #[test]
    fn every_word_the_page_names_exists() {
        let words = serde_json::to_value(Locale::En.words().unwrap()).unwrap();
        let named = PAGE.split("data-w=\"").skip(1).map(|rest| rest.split('"').next().unwrap());
        let in_script = PAGE.split("words.").skip(1).map(|rest| rest.split(|c: char| !(c.is_ascii_lowercase() || c == '_')).next().unwrap());
        for key in named.chain(in_script) {
            assert!(words.get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn what_the_page_asks_is_understood_and_nothing_else_is() {
        let ask = |text: &str| serde_json::from_str::<FromPage>(text);
        assert!(matches!(ask(r#"{"do":"ready"}"#), Ok(FromPage::Ready)));
        assert!(matches!(ask(r#"{"do":"update"}"#), Ok(FromPage::Update)));
        assert!(matches!(ask(r#"{"do":"update_mode","mode":"off"}"#), Ok(FromPage::UpdateMode { mode: UpdateMode::Off })));
        assert!(matches!(ask(r#"{"do":"pair","address":"a"}"#), Ok(FromPage::Pair { address }) if address == "a"));
        assert!(matches!(ask(r#"{"do":"cancel_pairing"}"#), Ok(FromPage::CancelPairing)));
        assert!(matches!(ask(r#"{"do":"codes_match","digits":"007 042"}"#), Ok(FromPage::CodesMatch { digits }) if digits == "007 042"));
        assert!(matches!(ask(r#"{"do":"connect_anyway"}"#), Ok(FromPage::ConnectAnyway)));
        assert!(matches!(ask(r#"{"do":"search"}"#), Ok(FromPage::Search)));
        let settings = serde_json::to_string(&Shown::default()).unwrap();
        assert!(matches!(ask(&format!(r#"{{"do":"save","settings":{settings}}}"#)), Ok(FromPage::Save { .. })));
        for strange in [r#"{"do":"run"}"#, r#"{"do":"pair"}"#, r#"{"do":"codes_match"}"#, r#"{"do":"enrol","text":"t"}"#, r#"{}"#, "ready"] {
            assert!(ask(strange).is_err(), "{strange}");
        }
    }
}
