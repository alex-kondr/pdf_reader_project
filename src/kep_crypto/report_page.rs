//! Сторінка протоколу перевірки КЕП: вектор, А4. Поля, їхній порядок і формулювання - як у звичному протоколі
//! онлайн-сервісу. Його назви тут немає: перевіряла ця програма, а не він.

use super::Checked;
use crate::pdf_writer::{A4, BLACK, Canvas, Fonts, Style};
use kep_helper::{Moment, Signer, Status, TimeSource};

const LEFT: f32 = 20.0;
const WIDTH: f32 = A4[0] - 2.0 * LEFT;
const TOP: f32 = 34.0;
const BOTTOM: f32 = A4[1] - 30.0;
const SIZE: f32 = 10.5;
const STEP: f32 = 12.5;

pub fn moment_text(m: &Moment) -> String {
    let [year, month, day, hour, minute, second] = m;
    format!("{day:02}.{month:02}.{year:04} {hour:02}:{minute:02}:{second:02}")
}

pub fn date_text(m: &Moment) -> String {
    moment_text(m)[..10].to_owned()
}

/// `11:08:19 28.12.2026`
fn time_first(m: &Moment) -> String {
    let text = moment_text(m);
    format!("{} {}", &text[11..], &text[..10])
}

fn size(bytes: usize) -> String {
    let kb = bytes as f64 / 1024.0;
    match bytes {
        0..1024 => format!("{bytes} Б"),
        _ if kb < 1024.0 => format!("{kb:.1} КБ"),
        _ => format!("{:.1} МБ", kb / 1024.0),
    }
}

fn result(s: &Signer) -> String {
    let text = match s.status {
        Status::Valid => return "Підпис створено та перевірено успішно. Цілісність даних підтверджено".into(),
        Status::Unconfirmed => "Підпис не підтверджено.",
        Status::Invalid => "Підпис невірний.",
    };
    format!("{text} {}", s.note).trim_end().into()
}

/// Кваліфікований підпис - це кваліфікований сертифікат і ключ у захищеному носії.
fn rows(s: &Signer) -> Vec<(&'static str, String)> {
    let time = match s.time_source {
        TimeSource::Tsp => "Час підпису (підтверджено кваліфікованою позначкою часу для підпису від Надавача)",
        TimeSource::Data => "Час підпису (підтверджено кваліфікованою позначкою часу для даних від Надавача)",
        TimeSource::Local | TimeSource::None => "Час підпису (не підтверджено кваліфікованою позначкою часу)",
    };
    let country = if s.country.eq_ignore_ascii_case("UA") { "Україна" } else { &s.country };
    let known = !s.serial.is_empty();
    let of_known = |text: &str| if known { text.to_owned() } else { String::new() };
    let mut rows = vec![
        ("Підписувач", if s.common_name.is_empty() { s.name.clone() } else { s.common_name.clone() }),
        ("П.І.Б.", s.name.clone()),
        ("Країна", country.into()),
        ("РНОКПП", s.drfo.clone()),
        ("Організація (установа)", s.organization.clone()),
        ("Підрозділ", s.unit.clone()),
        ("Посада", s.title.clone()),
        ("Код ЄДРПОУ", s.edrpou.clone()),
        (time, s.time.as_ref().map_or("Не визначено".into(), time_first)),
        ("Сертифікат виданий", s.issuer.clone()),
        ("Серійний номер", s.serial.clone()),
        ("Тип носія особистого ключа", of_known(if s.protected_key { "Захищений (ЗНКІ)" } else { "Незахищений" })),
        ("Серійний номер носія особистого ключа", of_known("Не визначено")),
        ("Алгоритм підпису", s.algorithm.clone()),
        ("Тип підпису", of_known(if s.qualified && s.protected_key { "Кваліфікований" } else { "Удосконалений" })),
        ("Тип контейнера", s.container.clone()),
        ("Формат підпису", s.format.clone()),
        ("Сертифікат", of_known(if s.qualified { "Кваліфікований" } else { "Некваліфікований" })),
        ("Обсяг", if s.partial { "Підпис охоплює не всі файли контейнера".into() } else { String::new() }),
    ];
    rows.retain(|(_, value)| !value.is_empty());
    rows
}

struct Sheet<'a> {
    canvas: Canvas<'a>,
    y: f32,
}

impl Sheet<'_> {
    fn lines(&self, text: &str) -> Vec<String> {
        self.canvas.wrap(text, Style::Regular, SIZE, WIDTH)
    }

    /// Довгі назви й примітки переносяться, а за потреби переходять на нову сторінку.
    fn line(&mut self, text: &str) {
        for line in self.lines(text) {
            self.need(STEP);
            self.canvas.text([LEFT, self.y], &line, Style::Regular, SIZE, BLACK);
            self.y += STEP;
        }
    }

    fn row(&mut self, name: &str, value: &str) {
        self.line(&format!("{name}: {value}"));
    }

    fn centered(&mut self, text: &str) {
        let width = self.canvas.width(text, Style::Regular, SIZE);
        self.canvas.text([LEFT + (WIDTH - width) / 2.0, self.y], text, Style::Regular, SIZE, BLACK);
        self.y += STEP;
    }

    fn need(&mut self, height: f32) {
        if self.y + height > BOTTOM {
            self.canvas.new_page();
            self.y = TOP;
        }
    }
}

pub fn render(fonts: &Fonts, checked: &Checked) -> Result<Vec<u8>, String> {
    let mut sheet = Sheet { canvas: Canvas::new(fonts, A4)?, y: TOP };
    sheet.centered("ПРОТОКОЛ");
    sheet.centered("створення та перевірки кваліфікованого та удосконаленого електронного підпису");
    sheet.y += STEP;
    sheet.row("Дата та час", &time_first(&checked.time));
    sheet.y += STEP;
    sheet.row("Назва файлу з підписом", &checked.name);
    sheet.row("Розмір файлу з підписом", &size(checked.size));
    for file in &checked.files {
        sheet.y += STEP;
        sheet.row("Назва файлу без підпису", &file.name);
        sheet.row("Розмір файлу без підпису", &size(file.size));
        if !file.shown {
            sheet.line("Файл такого типу не вдалося показати на сторінках документа.");
        }
    }
    for (i, signer) in checked.signers.iter().enumerate() {
        let rows = rows(signer);
        let height = rows.iter().map(|(name, v)| sheet.lines(&format!("{name}: {v}")).len()).sum::<usize>() as f32 * STEP;
        sheet.y += 2.0 * STEP;
        sheet.need((height + 5.0 * STEP).min(BOTTOM - TOP));
        if checked.signers.len() > 1 {
            sheet.line(&format!("Підпис {} з {}", i + 1, checked.signers.len()));
        }
        sheet.row("Результат перевірки підпису", &result(signer));
        sheet.y += STEP;
        for (name, value) in rows {
            sheet.row(name, &value);
        }
    }
    sheet.canvas.finish()
}
