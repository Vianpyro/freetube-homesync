//! tinyfiledialogs, one dialog at a time, with text it shows as given.
use std::sync::{Mutex, MutexGuard, PoisonError};

use tinyfiledialogs::{MessageBoxIcon, YesNo};

const TITLE: &str = "FreeTube HomeSync";

/// tinyfiledialogs answers from static buffers; the Windows address box stays one at a time too.
static DIALOG: Mutex<()> = Mutex::new(());

/// `s` made safe for tinyfiledialogs: it shows « INVALID MESSAGE WITH QUOTES » for any quote,
/// and on Linux pastes the text into `zenity --text="…"` run by a shell, where `$`, backticks
/// and backslashes would be interpreted. Windows keeps backslashes (paths; no shell there).
pub fn dialog_text(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '"' => Some('“'),
            '\'' => Some('’'),
            '`' | '$' => None,
            '\\' if !cfg!(windows) => None,
            c => Some(c),
        })
        .collect()
}

fn lock() -> MutexGuard<'static, ()> {
    DIALOG.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn message(text: &str, icon: MessageBoxIcon) {
    let _one = lock();
    tinyfiledialogs::message_box_ok(&dialog_text(TITLE), &dialog_text(text), icon);
}

/// True when the user answered yes; no is the default.
pub fn ask(question: &str) -> bool {
    let _one = lock();
    let answer = tinyfiledialogs::message_box_yes_no(
        &dialog_text(TITLE),
        &dialog_text(question),
        MessageBoxIcon::Question,
        YesNo::No,
    );
    answer == YesNo::Yes
}

/// `None` on Cancel.
pub fn input(prompt: &str, default: &str) -> Option<String> {
    let _one = lock();
    input_box(TITLE, prompt, default)
}

/// Windows has its own box: tinyfiledialogs' one runs a VBScript, which Windows is removing.
#[cfg(windows)]
use crate::dialog_win::input as input_box;

#[cfg(not(windows))]
fn input_box(title: &str, prompt: &str, default: &str) -> Option<String> {
    tinyfiledialogs::input_box(
        &dialog_text(title),
        &dialog_text(prompt),
        &dialog_text(default),
    )
}

#[cfg(test)]
mod tests {
    use super::dialog_text;
    use ftsync_client::app::check_url;

    #[test]
    fn quotes_become_typographic() {
        assert_eq!(dialog_text(r#"say "hi", it's"#), "say “hi“, it’s");
    }

    #[test]
    fn shell_expansions_are_neutralised() {
        assert_eq!(dialog_text("a $(touch x) b"), "a (touch x) b");
        assert_eq!(dialog_text("`id` $HOME"), "id HOME");
    }

    #[test]
    fn backslashes_stay_only_on_windows() {
        let expected = if cfg!(windows) { r"C:\x" } else { "C:x" };
        assert_eq!(dialog_text(r"C:\x"), expected);
    }

    #[test]
    fn plain_french_text_is_unchanged() {
        for s in [
            "Adresse du serveur de synchronisation :",
            "FreeTube HomeSync est déjà lancé.",
            "« Se connecter… » — 2 changements écartés",
        ] {
            assert_eq!(dialog_text(s), s);
        }
    }

    #[test]
    fn the_url_error_stays_readable() {
        let e = check_url("http://exemple.fr").unwrap_err().to_string();
        let shown = dialog_text(&e);
        assert!(!shown.contains(['"', '\'']), "{shown}");
        assert!(shown.contains("“http://exemple.fr“"), "{shown}");
        assert!(shown.contains("must be https://host"), "{shown}");
    }
}
