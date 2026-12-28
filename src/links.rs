//! Посилання на сторінках: які з них можна відкривати і саме відкриття.

use crate::pdf_engine::text_layer::PtRect;
use serde::{Deserialize, Serialize};
use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{HSTRING, PCWSTR, h},
};

/// Довших адрес Windows не приймає.
const MAX_LENGTH: usize = 2048;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    /// У пунктах показаної сторінки, вісь Y згори вниз.
    pub rect: PtRect,
    pub address: String,
}

/// Адреса, яку можна віддати Windows, або `None`.
///
/// Документ може бути чужим, тому проходять лише сайти й пошта, а не файли чи програми. Знаки, якими
/// можна було б дописати щось до командного рядка браузера, кодуються.
pub fn safe(address: &str) -> Option<String> {
    let address = address.trim();
    let bare = address.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("www."));
    let (scheme, rest) = if bare { ("http", address) } else { address.split_once(':')? };
    let scheme = scheme.to_ascii_lowercase();
    let (start, rest) = match &*scheme {
        "http" | "https" => ("//", if bare { rest } else { rest.strip_prefix("//")? }),
        // Після `?` деякі поштові програми приймають і назву файлу, який треба вкласти.
        "mailto" => ("", rest.split('?').next()?),
        _ => return None,
    };
    if rest.is_empty() || rest.starts_with(['/', '?', '#']) {
        return None;
    }
    let mut out = format!("{scheme}:{start}");
    for b in rest.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&b) {
            out.push(b.into());
        } else {
            out += &format!("%{b:02X}");
        }
    }
    (out.len() <= MAX_LENGTH).then_some(out)
}

/// Відкриває адресу, перевірену `safe`, у браузері чи поштовій програмі, а власний файл - у його програмі.
/// `false` - відкрити нічим.
pub fn open(address: &str) -> bool {
    // SAFETY: звичайний виклик із рядками, що живуть до його кінця.
    let code = unsafe { ShellExecuteW(None, h!("open"), &HSTRING::from(address), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    code.0 as usize > 32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sites_and_mail_can_be_opened() {
        for (given, wanted) in [
            ("https://forms.gle/bbB?a=1&b=%20#x", "https://forms.gle/bbB?a=1&b=%20#x"),
            (" HTTP://site.ua ", "http://site.ua"),
            ("www.site.ua/a", "http://www.site.ua/a"),
            ("mailto:a@b.ua?attach=C:/key.dat", "mailto:a@b.ua"),
            ("https://site.ua/\" --run \\x\n", "https://site.ua/%22%20--run%20%5Cx"),
            ("https://site.ua/її", "https://site.ua/%D1%97%D1%97"),
        ] {
            assert_eq!(safe(given).as_deref(), Some(wanted));
        }
        for bad in ["", "site", "file:///C:/a.exe", "C:\\a.exe", "\\\\server\\a", "javascript:alert(1)", "ms-settings:x", "https:/a", "https://", "http:///a", "mailto:"] {
            assert_eq!(safe(bad), None, "{bad}");
        }
        assert_eq!(safe(&format!("https://a/{}", "a".repeat(MAX_LENGTH))), None);
    }
}
