//! The Windows address box, a plain Win32 dialog: tinyfiledialogs' one runs a VBScript, which
//! Windows is removing, and then never returns.
use std::cell::Cell;
use std::ptr;

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BS_DEFPUSHBUTTON, BS_PUSHBUTTON, DLGTEMPLATE, DS_CENTER, DS_MODALFRAME, DS_SETFONT,
    DS_SETFOREGROUND, DialogBoxIndirectParamW, ES_AUTOHSCROLL, EndDialog, GetDlgItem,
    GetDlgItemTextW, GetWindowTextLengthW, IDCANCEL, IDOK, SendDlgItemMessageW,
    SetForegroundWindow, WM_COMMAND, WM_INITDIALOG, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_TOPMOST,
    WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const ID_EDIT: i32 = 100;
// Spelled out rather than two more windows-sys features (Win32_UI_Controls, SystemServices).
const EM_SETSEL: u32 = 0x00B1;
const SS_NOPREFIX: u32 = 0x0080;

thread_local! {
    /// What OK read from the box: the modal loop runs the dialog on the thread that opened it.
    static ANSWER: Cell<Option<String>> = const { Cell::new(None) };
}

/// `None` on Cancel, Esc or the close button.
pub fn input(title: &str, message: &str, default: &str) -> Option<String> {
    let t = template(title, message, default);
    // The template must sit on a DWORD boundary, which a Vec<u16> does not promise.
    let aligned: Vec<u32> = t
        .chunks(2)
        .map(|c| u32::from(c[0]) | u32::from(c.get(1).copied().unwrap_or(0)) << 16)
        .collect();
    ANSWER.set(None);
    // SAFETY: a null name asks for the handle of this process's own exe; nothing is borrowed.
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    // SAFETY: `aligned` is a complete DLGTEMPLATE (see `template`, which keeps NUL and U+FFFF
    // out of the texts whatever the caller passes), DWORD-aligned and alive until this modal
    // call returns; `dialog_proc` has the DLGPROC signature.
    let shown = unsafe {
        DialogBoxIndirectParamW(
            module,
            aligned.as_ptr().cast::<DLGTEMPLATE>(),
            ptr::null_mut(),
            Some(dialog_proc),
            0,
        )
    };
    if shown == -1 {
        tracing::warn!("the address box could not open");
    }
    ANSWER.take()
}

extern "system" fn dialog_proc(dlg: HWND, msg: u32, wparam: WPARAM, _: LPARAM) -> isize {
    match msg {
        WM_INITDIALOG => {
            // SAFETY: Windows calls this procedure with `dlg`, the live dialog; ID_EDIT is in it.
            unsafe {
                SetForegroundWindow(dlg);
                SendDlgItemMessageW(dlg, ID_EDIT, EM_SETSEL, 0, -1);
            }
            1 // focus on the first tab stop, the edit box
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as i32;
            if id != IDOK && id != IDCANCEL {
                return 0;
            }
            if id == IDOK {
                ANSWER.set(Some(edit_text(dlg)));
            }
            // SAFETY: `dlg` is the live dialog this procedure was called for.
            unsafe { EndDialog(dlg, id as isize) };
            1
        }
        _ => 0,
    }
}

fn edit_text(dlg: HWND) -> String {
    // SAFETY: `dlg` is the live dialog and ID_EDIT its edit box.
    let len = unsafe { GetWindowTextLengthW(GetDlgItem(dlg, ID_EDIT)) }.max(0);
    let mut buf = vec![0u16; len as usize + 1];
    // SAFETY: `buf` holds `len + 1` u16s, room for the text and its NUL.
    let n = unsafe { GetDlgItemTextW(dlg, ID_EDIT, buf.as_mut_ptr(), len + 1) };
    String::from_utf16_lossy(&buf[..n as usize])
}

/// The dialog in memory, as `DialogBoxIndirectParamW` reads it: a DLGTEMPLATE with DS_SETFONT
/// (no menu, default class, title, point size, typeface), then a DWORD-aligned DLGITEMTEMPLATE
/// per control (class as 0xFFFF + atom, text, no creation data). Sizes in dialog units.
fn template(title: &str, message: &str, default: &str) -> Vec<u16> {
    const WIDTH: i16 = 300; // room for a long URL; the box scrolls past it anyway
    const MARGIN: i16 = 7;
    const BUTTON: (i16, i16) = (50, 14);
    let lines = message.lines().count().clamp(1, 20) as i16;
    let edit_y = MARGIN + 8 * lines + 4;
    let buttons_y = edit_y + 14 + MARGIN;
    let height = buttons_y + BUTTON.1 + MARGIN;
    let (ok_x, cancel_x) = (WIDTH - MARGIN - 2 * BUTTON.0 - 4, WIDTH - MARGIN - BUTTON.0);

    let mut t = Vec::new();
    let dword = |t: &mut Vec<u16>, v: u32| t.extend([v as u16, (v >> 16) as u16]);
    // Without NUL (it would end the string early) nor U+FFFF (it would read as an ordinal).
    let text = |t: &mut Vec<u16>, s: &str| {
        t.extend(
            s.encode_utf16()
                .filter(|&w| w != 0 && w != 0xFFFF)
                .chain([0]),
        )
    };
    let style = WS_POPUP
        | WS_CAPTION
        | WS_SYSMENU
        | (DS_MODALFRAME | DS_CENTER | DS_SETFONT | DS_SETFOREGROUND) as u32;
    dword(&mut t, style);
    dword(&mut t, WS_EX_TOPMOST);
    t.extend([4, 0, 0, WIDTH as u16, height as u16, 0, 0]);
    text(&mut t, title);
    t.push(9);
    text(&mut t, "Segoe UI");

    let width = WIDTH - 2 * MARGIN;
    let items = [
        (
            0x0082,
            SS_NOPREFIX,
            (MARGIN, MARGIN, width, 8 * lines),
            -1,
            message,
        ),
        (
            0x0081,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            (MARGIN, edit_y, width, 14),
            ID_EDIT,
            default,
        ),
        (
            0x0080,
            WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            (ok_x, buttons_y, BUTTON.0, BUTTON.1),
            IDOK,
            "OK",
        ),
        (
            0x0080,
            WS_TABSTOP | BS_PUSHBUTTON as u32,
            (cancel_x, buttons_y, BUTTON.0, BUTTON.1),
            IDCANCEL,
            "Annuler",
        ),
    ];
    for (atom, style, (x, y, cx, cy), id, s) in items {
        if t.len() % 2 == 1 {
            t.push(0);
        }
        dword(&mut t, WS_CHILD | WS_VISIBLE | style);
        dword(&mut t, 0);
        t.extend([
            x as u16, y as u16, cx as u16, cy as u16, id as u16, 0xFFFF, atom,
        ]);
        text(&mut t, s);
        t.push(0);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// The NUL-terminated string at `t[*at..]`, `at` moved past it.
    fn string(t: &[u16], at: &mut usize) -> String {
        let end = *at + t[*at..].iter().position(|&w| w == 0).unwrap();
        let s = String::from_utf16(&t[*at..end]).unwrap();
        *at = end + 1;
        s
    }

    #[test]
    fn template_lays_out_the_four_controls() {
        let msg = "Adresse du serveur de synchronisation :";
        let t = template("FreeTube HomeSync", msg, "https://exemple.fr");
        walk(&t, "FreeTube HomeSync", msg, "https://exemple.fr");
    }

    /// A NUL would end a string early and U+FFFF read as an ordinal: the walk would derail.
    #[test]
    fn template_drops_nul_and_ffff_from_the_texts() {
        let t = template("Free\0Tube", "\u{FFFF}Adresse\0 :", "https://a\0b");
        walk(&t, "FreeTube", "Adresse :", "https://ab");
    }

    /// Asserts `t` is the dialog with these texts, walking it field by field to its end.
    fn walk(t: &[u16], title: &str, msg: &str, default: &str) {
        assert!(t.len() > 9, "{t:?}");
        assert_eq!(t[4], 4, "cdit"); // after style and exstyle, 2 DWORDs
        let mut at = 9;
        assert_eq!(&t[at..at + 2], [0, 0], "no menu, default class");
        at += 2;
        assert_eq!(string(t, &mut at), title);
        assert_eq!(t[at], 9, "point size");
        at += 1;
        assert_eq!(string(t, &mut at), "Segoe UI");
        let items = [
            (0x0082, -1i16 as u16, msg),
            (0x0081, ID_EDIT as u16, default),
            (0x0080, IDOK as u16, "OK"),
            (0x0080, IDCANCEL as u16, "Annuler"),
        ];
        for (atom, id, text) in items {
            at += at % 2; // each item on a DWORD
            assert_eq!(t[at + 8], id, "{text}");
            at += 9;
            assert_eq!(&t[at..at + 2], [0xFFFF, atom], "{text}");
            at += 2;
            assert_eq!(string(t, &mut at), text);
            assert_eq!(t[at], 0, "no creation data after {text}");
            at += 1;
        }
        assert_eq!(at, t.len());
    }

    #[test]
    fn template_strings_are_utf16() {
        let msg = "Adresse du serveur de synchronisation (déjà connu) :";
        let t = template("Titre é", msg, "https://ü.example");
        for s in ["Titre é", msg, "https://ü.example"] {
            assert!(t.windows(utf16(s).len()).any(|w| w == utf16(s)), "{s}");
        }
    }
}
