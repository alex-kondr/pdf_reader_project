//! Базове очищення скопійованого й розпізнаного тексту.

/// Коротші рядки не склеюємо: це радше комірки таблиці чи реквізити, ніж абзац.
const WRAPPED_LINE: usize = 30;

pub fn clean(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace(['\r', '\u{b}', '\u{c}'], "\n");
    let mut out = String::with_capacity(text.len());
    let mut previous_len = 0;
    for line in text.split('\n') {
        let line = clean_line(line);
        let len = line.chars().count();
        if !append_wrapped(&mut out, &line, previous_len) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&line);
        }
        previous_len = len;
    }
    // Понад один порожній рядок поспіль нічого не додає.
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out.trim().replace(['\u{2}', '\u{ad}'], "-")
}

/// `З А Я В А` -> `ЗАЯВА`. Межа слів - два й більше пробілів.
fn join_spaced_letters(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < chars.len() {
        // Довжина ряду одиночних літер, розділених рівно одним пробілом.
        let mut end = i;
        if i == 0 || chars[i - 1].is_whitespace() {
            while end < chars.len()
                && chars[end].is_uppercase()
                && chars.get(end + 1).is_none_or(|c| c.is_whitespace())
            {
                end += 2;
            }
        }
        if end >= i + 6 {
            out.extend(chars[i..end.min(chars.len())].iter().step_by(2));
            i = end - 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn collapse_spaces(line: &str) -> String {
    line.split(|c: char| c.is_whitespace()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Модель `ukr` не має знака `№` і стабільно читає його одним із цих способів.
pub fn fix_number_sign(line: &str) -> String {
    const MISREAD: [&str; 12] = ["Хо", "Хе", "М»", "Ле", "Ме", "Мо", "Л»", "N9", "Nо", "No", "Ne", "Nе"];
    let words: Vec<&str> = line.split(' ').collect();
    let fixed: Vec<&str> = words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let before_number = words.get(i + 1).is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()));
            if before_number && MISREAD.contains(w) { "№" } else { w }
        })
        .collect();
    fixed.join(" ")
}

/// Приєднує рядок до попереднього, якщо це перенос усередині абзацу.
fn append_wrapped(out: &mut String, line: &str, previous_len: usize) -> bool {
    if !line.starts_with(|c: char| c.is_lowercase()) || out.ends_with('\n') {
        return false;
    }
    let Some(last) = out.chars().next_back() else { return false };
    if matches!(last, '-' | '\u{2}' | '\u{ad}') {
        return join_hyphen(out, line);
    }
    if previous_len >= WRAPPED_LINE && (last.is_alphanumeric() || matches!(last, ',' | '»' | ')' | '"')) {
        out.push(' ');
        out.push_str(line);
        return true;
    }
    false
}

/// З'єднує слово, перенесене з кінця `out` на початок `line`.
fn join_hyphen(out: &mut String, line: &str) -> bool {
    let stem = out.trim_end_matches(['-', '\u{2}', '\u{ad}']);
    if out.len() == stem.len() || !stem.ends_with(char::is_alphabetic) {
        return false;
    }
    // «Івано-» і «Франківськ» - теж одне слово, але дефіс у ньому свій.
    let keeps = keeps_hyphen(stem, line) || !line.starts_with(char::is_lowercase);
    out.truncate(stem.len());
    if keeps {
        out.push('-');
    }
    out.push_str(line);
    true
}

/// Продовжує абзац наступним рядком.
pub fn continue_paragraph(out: &mut String, line: &str) {
    if !join_hyphen(out, line) {
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        out.push_str(line);
    }
}

/// Рядок без зайвих пробілів і зі знаком `№` там, де розпізнавання його не впізнало.
pub fn clean_line(line: &str) -> String {
    fix_number_sign(&collapse_spaces(&join_spaced_letters(line)))
}

/// Дефіс у `будь-який` чи `хто-небудь` належить слову, а не переносу.
fn keeps_hyphen(stem: &str, next: &str) -> bool {
    let first = stem.rsplit(|c: char| !c.is_alphabetic()).next().unwrap_or_default().to_lowercase();
    let second = next.split(|c: char| !c.is_alphabetic()).next().unwrap_or_default();
    ["будь", "казна", "хтозна", "бозна"].contains(&first.as_str())
        || ["небудь", "таки"].contains(&second)
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn spaced_words_are_joined_but_initials_are_not() {
        assert_eq!(clean("З А Я В А"), "ЗАЯВА");
        assert_eq!(clean("Н А К А З  П Р О  відпустку"), "НАКАЗ ПРО відпустку");
        assert_eq!(clean("А Б  і  Т. Г. Шевченко"), "А Б і Т. Г. Шевченко");
    }

    #[test]
    fn wrapped_lines_and_hyphens() {
        let text = "Прошу надати мені частину щорічної\r\nвідпустки тривалістю чотирнадцять кален-\r\nдарних днів у будь-\r\nякий час.\r\nДата";
        assert_eq!(
            clean(text),
            "Прошу надати мені частину щорічної відпустки тривалістю чотирнадцять календарних днів у будь-який час.\nДата"
        );
        assert_eq!(clean("пере\u{2}\r\nвірено"), "перевірено");
        assert_eq!(clean("місто\nвулиця"), "місто\nвулиця");
    }

    #[test]
    fn number_sign_and_blank_lines() {
        assert_eq!(clean("справи М» 157/26-Вх"), "справи № 157/26-Вх");
        assert_eq!(clean("від 14.12.2026 Хо 27"), "від 14.12.2026 № 27");
        assert_eq!(clean("Ме добре"), "Ме добре");
        assert_eq!(clean("  а \n\n\n\n б\n"), "а\n\nб");
    }
}
