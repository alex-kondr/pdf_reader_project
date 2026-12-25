//! Сторінка протоколу перевірки КЕП: вектор, А4.

use super::Checked;
use crate::{
    branding,
    pdf_writer::{A4, BLACK, Canvas, Color, Fonts, Style},
};
use kep_helper::{Moment, Signer, Status, TimeSource};

const LEFT: f32 = 50.0;
const RIGHT: f32 = A4[0] - 40.0;
const VALUES: f32 = 205.0;
const BOTTOM: f32 = A4[1] - 50.0;
const SIZE: f32 = 10.0;
const STEP: f32 = 13.0;
const GRAY: Color = [0.4; 3];

pub fn moment_text(m: &Moment) -> String {
    let [year, month, day, hour, minute, second] = m;
    format!("{day:02}.{month:02}.{year:04} {hour:02}:{minute:02}:{second:02}")
}

pub fn date_text(m: &Moment) -> String {
    moment_text(m)[..10].to_owned()
}

fn status(s: Status) -> (&'static str, Color) {
    match s {
        Status::Valid => ("ПІДПИС ВІРНИЙ", [0.0, 0.45, 0.15]),
        Status::Unconfirmed => ("ПОПЕРЕДЖЕННЯ", [0.75, 0.4, 0.0]),
        Status::Invalid => ("ПІДПИС НЕВІРНИЙ", [0.75, 0.05, 0.05]),
    }
}

/// Кваліфікований підпис - це кваліфікований сертифікат і ключ у захищеному носії.
fn kind(s: &Signer) -> &'static str {
    match (s.qualified, s.protected_key) {
        (true, true) => "Кваліфікований електронний підпис (КЕП)",
        (true, false) => "Удосконалений електронний підпис на кваліфікованому сертифікаті (УЕП)",
        _ => "Удосконалений електронний підпис (УЕП)",
    }
}

fn rows(s: &Signer) -> Vec<(&'static str, String)> {
    let time = match (&s.time, s.time_source) {
        (Some(t), TimeSource::Tsp) => format!("{} (позначка часу)", moment_text(t)),
        (Some(t), _) => format!("{} (за годинником підписувача)", moment_text(t)),
        (None, _) => "не вказано".into(),
    };
    let term = |m: &Moment| if m[0] == 0 { "-".into() } else { moment_text(m) };
    let known = !s.serial.is_empty();
    let mut rows = vec![("Тип підпису:", if known { kind(s).into() } else { String::new() }), ("Підписувач:", s.name.clone())];
    rows.extend([
        ("Організація:", s.organization.clone()),
        ("Підрозділ:", s.unit.clone()),
        ("Посада:", s.title.clone()),
        ("РНОКПП:", s.drfo.clone()),
        ("ЄДРПОУ:", s.edrpou.clone()),
        ("Надавач (КНЕДП/АЦСК):", s.issuer.clone()),
        ("Серійний номер сертифіката:", s.serial.clone()),
    ]);
    if known {
        rows.push(("Сертифікат чинний:", format!("від {} до {}", term(&s.valid_from), term(&s.valid_to))));
    }
    rows.push(("Час підпису:", time));
    if known {
        rows.push(("Носій ключа:", if s.protected_key { "захищений носій" } else { "файловий або незахищений носій" }.into()));
    }
    if s.partial {
        rows.push(("Обсяг:", "підпис охоплює не всі файли контейнера".into()));
    }
    rows.push(("Примітка:", s.note.clone()));
    rows.retain(|(_, value)| !value.is_empty());
    rows
}

struct Sheet<'a> {
    canvas: Canvas<'a>,
    y: f32,
}

impl Sheet<'_> {
    /// Рядки пари «назва - значення».
    fn lines(&self, value: &str) -> Vec<String> {
        self.canvas.wrap(value, Style::Regular, SIZE, RIGHT - VALUES)
    }

    fn row(&mut self, name: &str, value: &str) {
        let lines = self.lines(value);
        // Дуже довгі значення (примітки, назви файлів) можуть перейти на нову сторінку.
        for (i, line) in lines.iter().enumerate() {
            self.need(STEP);
            if i == 0 {
                self.canvas.text([LEFT, self.y], name, Style::Regular, SIZE, GRAY);
            }
            self.canvas.text([VALUES, self.y], line, Style::Regular, SIZE, BLACK);
            self.y += STEP;
        }
    }

    fn need(&mut self, height: f32) {
        if self.y + height > BOTTOM {
            self.canvas.new_page();
            self.y = 60.0;
        }
    }
}

pub fn render(fonts: &Fonts, checked: &Checked) -> Result<Vec<u8>, String> {
    let mut sheet = Sheet { canvas: Canvas::new(fonts, A4)?, y: 60.0 };
    for line in [
        "ПРОТОКОЛ СТВОРЕННЯ ТА ПЕРЕВІРКИ",
        "КВАЛІФІКОВАНОГО ТА УДОСКОНАЛЕНОГО",
        "ЕЛЕКТРОННОГО ПІДПИСУ",
    ] {
        let width = sheet.canvas.width(line, Style::Bold, 13.0);
        sheet.canvas.text([(LEFT + RIGHT - width) / 2.0, sheet.y], line, Style::Bold, 13.0, BLACK);
        sheet.y += 17.0;
    }
    sheet.y += 8.0;
    sheet.row("Дата і час перевірки:", &moment_text(&checked.time));
    sheet.row("Перевірений файл:", &checked.name);
    for file in &checked.files {
        if checked.files.len() > 1 || file.name != checked.name {
            sheet.row("Підписаний документ:", &file.name);
        }
        sheet.row("Контрольна сума SHA-256:", &file.sha256);
        if !file.shown {
            sheet.row("", "Файл такого типу не вдалося показати на сторінках документа.");
        }
    }
    sheet.row("Кількість підписів:", &checked.signers.len().to_string());

    for (i, signer) in checked.signers.iter().enumerate() {
        let rows = rows(signer);
        let height: f32 = rows.iter().map(|(_, v)| sheet.lines(v).len() as f32 * STEP).sum();
        sheet.y += 8.0;
        sheet.need((height + 26.0).min(BOTTOM - 80.0));
        let (text, color) = status(signer.status);
        let title = format!("Підпис {}", i + 1);
        let band = [LEFT - 6.0, sheet.y - 4.0, RIGHT + 6.0, sheet.y + 14.0];
        sheet.canvas.fill(band, [0.94; 3]);
        sheet.canvas.text([LEFT, sheet.y + 9.0], &title, Style::Bold, 11.0, BLACK);
        let width = sheet.canvas.width(text, Style::Bold, 11.0);
        sheet.canvas.text([RIGHT - width, sheet.y + 9.0], text, Style::Bold, 11.0, color);
        sheet.y += 28.0;
        for (name, value) in rows {
            sheet.row(name, &value);
        }
    }
    sheet.y += 8.0;
    sheet.need(STEP);
    let footer = format!("Сформовано програмою {} {}, бібліотека підпису АТ «ІІТ». Час київський.", branding::APP_NAME, branding::VERSION);
    sheet.canvas.text([LEFT, sheet.y], &footer, Style::Regular, 8.0, GRAY);
    sheet.canvas.finish()
}
