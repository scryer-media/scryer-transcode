//! The words the person reads, in 25 languages. Every other module names a
//! word by its field; nothing decides on one.

use serde::{Deserialize, Serialize};

macro_rules! words {
    ($($key:ident,)*) => {
        /// One language. `{{name}}` is filled in by [`fill`].
        #[derive(Debug, Clone, Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        pub struct Words { $(pub $key: String,)* }

        #[cfg(test)]
        impl Words {
            fn all(&self) -> Vec<(&'static str, &str)> {
                vec![$((stringify!($key), self.$key.as_str()),)*]
            }
        }
    };
}

words! {
    // The menu, and on macOS the menu of the app in front.
    pause, resume, settings, open_logs, check_updates, quit, open,
    window, close, edit, undo, redo, cut, copy, paste, select_all,
    // What the worker does.
    starting, probing, not_connected, connecting, connecting_to, ready, working, paused, draining, drained, attention, refused, stopping, stopped,
    crashed, unknown,
    // What needs a person.
    scratch_not_writable, scratch_low, scratch_group, ffmpeg_missing, ffmpeg_old, no_encoder, no_hardware, clock, source_guard, drive_trouble, drive_not_allowed,
    drive_no_rights, problem,
    settings_broken, data_folder, scratch_unusable, scratch_in_use, worker_missing, worker_blocked, incompatible, ended_with,
    // Why Scryer was not reached, or said no.
    approval_lapsed, removed, not_expected, app_too_old, scryer_too_old, unreachable, scryer_busy, link_failed, untrusted,
    // Why something asked here was not done.
    not_an_address, not_scryer, pair_disabled, pair_busy, pair_limited, pair_denied, pair_mismatch, pair_failed, pair_unconfirmed, worker_too_old,
    enrolling_already, job_running, not_accepted, not_saved, key_malformed, key_not_taken, key_elsewhere, failed, no_worker,
    // First run.
    step, connect_title, connect_text, scryer_url, points_to, connect, connect_anyway, asking, pair_title, pair_where, pair_plain,
    pair_match,
    search, search_hint, found_here, looking, look_again, none_here, scryer_here, scratch_title, scratch_text, free, choose_folder, finish,
    // Settings.
    general, name, name_hint, scratch, floor, hardware_only, discs, optical, drives, drives_hint, makemkv, makemkv_hint, registered, found,
    found_version, not_found, get_makemkv, makemkv_unregistered, makemkv_key, save_key, remove_key, key_held, key_unused, about, starts, at_sign_in,
    as_service, by_hand, connected_to, worker, bundled, reconnect, save, cancel, restart_text, restart, try_again,
    // What the worker found on this machine.
    detected, hardware_encoders, refused_encoders, software_encoders, hardware_decoders, refused_decoders, tone_mapping, text_recognition, disc_menus,
    can, cannot, not_checked, none_found, bits, hardware_here, no_hardware_here, not_told, discs_off,
    probe_no_device, probe_not_started, probe_failed, probe_slow, probe_empty, probe_unknown,
    // Questions.
    quit_question, restart_question, webview_question,
    // Updates.
    updates, update_off, update_notify, update_automatic, up_to_date, checking, update_to, available, held, downloading, waiting, installing,
    update_failed, check_failed, after_job, only_installed, move_app, update_elsewhere, no_installer, releases,
    check_unreachable, check_unsigned, check_strange,
    update_no_space, update_download, update_mismatch, update_folder, update_swap, update_broken, update_installer, update_not_installed,
    update_reopen, update_reboot, update_no_worker,
}

macro_rules! locales {
    ($($locale:ident $code:literal $file:literal,)*) => {
        /// A language there are words in.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Locale { $($locale,)* }

        impl Locale {
            pub const ALL: &[Self] = &[$(Self::$locale,)*];

            /// Its language tag.
            pub fn code(self) -> &'static str {
                match self { $(Self::$locale => $code,)* }
            }

            fn text(self) -> &'static str {
                match self { $(Self::$locale => include_str!(concat!("../locales/", $file, ".json")),)* }
            }
        }
    };
}

locales! {
    En "en" "en",
    Cs "cs" "cs",
    Da "da" "da",
    De "de" "de",
    El "el" "el",
    Es "es" "es",
    Fi "fi" "fi",
    Fr "fr" "fr",
    Hu "hu" "hu",
    It "it" "it",
    Ja "ja" "ja",
    Ko "ko" "ko",
    Nb "nb" "nb",
    Nl "nl" "nl",
    Pl "pl" "pl",
    PtBr "pt-BR" "pt_BR",
    Ro "ro" "ro",
    Ru "ru" "ru",
    Sr "sr" "sr",
    Sv "sv" "sv",
    Tr "tr" "tr",
    Uk "uk" "uk",
    ZhCn "zh-CN" "zh_CN",
    ZhHk "zh-HK" "zh_HK",
    ZhTw "zh-TW" "zh_TW",
}

impl Locale {
    /// The first language of `preferred`, best first, that there are words
    /// in; English when there is none.
    pub fn choose(preferred: &[String]) -> Self {
        preferred.iter().find_map(|tag| Self::of(tag)).unwrap_or(Self::En)
    }

    fn of(tag: &str) -> Option<Self> {
        let mut parts = tag.split(['-', '_', '.', '@']);
        let language = parts.next()?.to_ascii_lowercase();
        let rest: Vec<String> = parts.map(str::to_ascii_lowercase).collect();
        let has = |p: &str| rest.iter().any(|r| r == p);
        match language.as_str() {
            "zh" if has("hk") || has("mo") => Some(Self::ZhHk),
            "zh" if has("tw") || has("hant") => Some(Self::ZhTw),
            "zh" => Some(Self::ZhCn),
            "pt" => Some(Self::PtBr),
            "no" | "nn" => Some(Self::Nb),
            code => Self::ALL.iter().copied().find(|l| l.code() == code),
        }
    }

    pub fn words(self) -> Result<Words, serde_json::Error> {
        serde_json::from_str(self.text())
    }
}

/// `text` with its one placeholder `{{name}}` replaced.
pub fn fill(text: &str, name: &str, value: &str) -> String {
    text.replace(&format!("{{{{{name}}}}}"), value)
}

/// A size as people say it.
pub fn size(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    let tenths = bytes / (GIB / 10);
    if tenths >= 100 { format!("{} GiB", bytes / GIB) } else { format!("{}.{} GiB", tenths / 10, tenths % 10) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placeholders(text: &str) -> Vec<&str> {
        let mut found: Vec<&str> = text.split("{{").skip(1).map(|rest| rest.split("}}").next().unwrap()).collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn every_language_has_every_word_with_the_same_placeholders() {
        let english = Locale::En.words().unwrap();
        for locale in Locale::ALL {
            let words = locale.words().unwrap_or_else(|e| panic!("{}: {e}", locale.code()));
            let mut same = 0;
            for ((key, en), (_, text)) in english.all().into_iter().zip(words.all()) {
                assert!(!text.trim().is_empty(), "{} {key}", locale.code());
                assert_eq!(placeholders(en), placeholders(text), "{} {key}", locale.code());
                same += usize::from(en == text);
            }
            // Product names, and a word two languages share.
            assert!(*locale == Locale::En || same < 12, "{}: {same} words are the English ones", locale.code());
        }
    }

    #[test]
    fn the_first_language_there_are_words_in_is_taken() {
        let choose = |tags: &[&str]| Locale::choose(&tags.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        assert_eq!(choose(&["fr-CA", "en-US"]), Locale::Fr);
        assert_eq!(choose(&["is-IS", "sv-SE"]), Locale::Sv);
        assert_eq!(choose(&["zh-Hant-HK"]), Locale::ZhHk);
        assert_eq!(choose(&["zh-Hant-TW"]), Locale::ZhTw);
        assert_eq!(choose(&["zh-Hans-CN"]), Locale::ZhCn);
        assert_eq!(choose(&["pt-PT"]), Locale::PtBr);
        assert_eq!(choose(&["nn-NO"]), Locale::Nb);
        assert_eq!(choose(&["en_US.UTF-8"]), Locale::En);
        assert_eq!(choose(&["is"]), Locale::En);
        assert_eq!(choose(&[]), Locale::En);
    }

    #[test]
    fn a_size_has_a_tenth_only_while_it_is_small() {
        assert_eq!(size(0), "0.0 GiB");
        assert_eq!(size(3 << 29), "1.5 GiB");
        assert_eq!(size(250 << 30), "250 GiB");
        assert_eq!(size(u64::MAX), "17179869183 GiB");
    }

    #[test]
    fn a_placeholder_is_replaced() {
        assert_eq!(fill("To {{address}}.", "address", "a:1"), "To a:1.");
    }
}
