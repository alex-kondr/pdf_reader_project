//! Видима відмітка «Документ підписано КЕП» для сторінки PDF.

use super::report_page::moment_text;
use crate::{
    pdf_writer::{A4, BLACK, Canvas, Color, Fonts, Style},
    stamps::Rect,
};
use kep_helper::{Moment, Signer};

const WIDTH: f32 = 230.0;
const PADDING: f32 = 7.0;
const BLUE: Color = [0.07, 0.25, 0.6];
/// Відступ від країв аркуша.
const MARGIN: f32 = 28.0;

/// Сторінка А4 з плашкою та її місце на сітці штампів (вісь Y знизу вгору).
pub fn render(fonts: &Fonts, owner: &Signer, time: &Moment) -> Result<(Vec<u8>, Rect), String> {
    let mut canvas = Canvas::new(fonts, A4)?;
    let mut rows = vec![(Style::Bold, 9.5, owner.name.clone())];
    // Для фізичної особи надавачі пишуть в організації її ж ім'я або «ФІЗИЧНА ОСОБА».
    if !owner.organization.is_empty() && owner.organization != owner.name {
        rows.push((Style::Regular, 8.0, owner.organization.clone()));
    }
    let codes: Vec<String> = [("РНОКПП", &owner.drfo), ("ЄДРПОУ", &owner.edrpou)]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k} {v}"))
        .collect();
    rows.extend([
        (Style::Regular, 8.0, codes.join(", ")),
        (Style::Regular, 8.0, format!("Сертифікат {}", owner.serial)),
        (Style::Regular, 8.0, moment_text(time)),
    ]);
    let lines: Vec<(Style, f32, String)> = rows
        .into_iter()
        .filter(|(.., text)| !text.is_empty())
        .flat_map(|(style, size, text)| {
            canvas.wrap(&text, style, size, WIDTH - 2.0 * PADDING).into_iter().map(move |l| (style, size, l))
        })
        .collect();
    let height = 19.0 + lines.iter().map(|l| l.1 + 2.5).sum::<f32>() + PADDING;
    let [x, y] = [A4[0] - MARGIN - WIDTH, A4[1] - MARGIN - height];
    let area = [x, y, x + WIDTH, y + height];
    canvas.fill(area, [1.0; 3]);
    canvas.fill([x, y, x + WIDTH, y + 16.0], BLUE);
    canvas.text([x + PADDING, y + 11.5], "ДОКУМЕНТ ПІДПИСАНО КЕП", Style::Bold, 9.5, [1.0; 3]);
    let mut base = y + 19.0;
    for (style, size, line) in lines {
        base += size + 2.5;
        canvas.text([x + PADDING, base], &line, style, size, BLACK);
    }
    canvas.frame([area[0] + 0.5, area[1] + 0.5, area[2] - 0.5, area[3] - 0.5], 1.0, BLUE);
    Ok((canvas.finish()?, [area[0], A4[1] - area[3], area[2], A4[1] - area[1]]))
}
