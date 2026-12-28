//! Запис документа Word (Office Open XML) без самого Word.

use super::layout::{Block, Cell, Grid, Leaf, Paragraph};
use crate::ocr_lasso::sheet::Align;
use std::{
    fmt::Write as _,
    io::{self, Seek, Write},
};
use zip::{ZipWriter, write::SimpleFileOptions};

const MAIN: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
/// Поле ліворуч і праворуч у комірці, пункти.
const CELL: f32 = 4.0;

/// Пункти -> двадцяті частки пункту.
fn twips(points: f32) -> i32 {
    (points * 20.0).round() as i32
}

/// Текст для XML: символів, яких у ньому не буває, немає.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out += "&amp;",
            '<' => out += "&lt;",
            '>' => out += "&gt;",
            '\u{fffe}' | '\u{ffff}' => {}
            c if c.is_control() && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// Межі, від яких рахуються відступи.
struct Frame {
    left: f32,
}

fn paragraph(out: &mut String, p: &Paragraph, frame: &Frame, extra: &str) {
    *out += "<w:p><w:pPr>";
    *out += extra;
    if !p.tabs.is_empty() {
        *out += "<w:tabs>";
        for (at, right) in &p.tabs {
            let _ = write!(out, r#"<w:tab w:val="{}" w:pos="{}"/>"#, if *right { "right" } else { "left" }, twips(at - frame.left).max(0));
        }
        *out += "</w:tabs>";
    }
    let _ = write!(out, r#"<w:spacing w:before="{}" w:after="0" w:line="{}" w:lineRule="auto"/>"#, twips(p.before), (p.spacing * 240.0).round() as i32);
    let (left, first) = (twips(p.left - frame.left).max(0), twips(p.first - p.left));
    let first = if first < 0 { format!(r#"w:hanging="{}""#, (-first).min(left)) } else { format!(r#"w:firstLine="{first}""#) };
    let _ = write!(out, r#"<w:ind w:left="{left}" w:right="{}" {first}/>"#, twips(p.right).max(0));
    let align = match p.align {
        Align::Left => "left",
        Align::Center => "center",
        Align::Right => "right",
        Align::Both => "both",
    };
    let size = (p.size * 2.0).round() as i32;
    let font = format!(r#"<w:rPr><w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr>"#);
    let _ = write!(out, r#"<w:jc w:val="{align}"/>{font}</w:pPr>"#);
    if !p.text.is_empty() {
        let _ = write!(out, "<w:r>{font}");
        for (i, part) in p.text.split('\t').enumerate() {
            if i > 0 {
                *out += "<w:tab/>";
            }
            let _ = write!(out, r#"<w:t xml:space="preserve">{}</w:t>"#, escape(part));
        }
        *out += "</w:r>";
    }
    *out += "</w:p>";
}

/// Порожній рядок точної висоти: відстань над таблицею, межа між таблицями, кінець розділу.
fn spacer(out: &mut String, height: f32, extra: &str, section: &str) {
    let _ = write!(
        out,
        r#"<w:p><w:pPr>{extra}<w:spacing w:before="0" w:after="0" w:line="{}" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/></w:rPr>{section}</w:pPr></w:p>"#,
        twips(height).max(20)
    );
}

fn table(out: &mut String, grid: &Grid, frame: &Frame) {
    let widths: Vec<i32> = grid.x.windows(2).map(|x| twips(x[1] - x[0]).max(20)).collect();
    let (rows, cols) = (grid.heights.len(), widths.len());
    let margin = if grid.ruled { CELL } else { 0.0 };
    let _ = write!(
        out,
        r#"<w:tbl><w:tblPr><w:tblW w:w="{}" w:type="dxa"/><w:tblInd w:w="{}" w:type="dxa"/>"#,
        widths.iter().sum::<i32>(),
        twips(grid.x[0] - frame.left)
    );
    if grid.ruled {
        *out += "<w:tblBorders>";
        for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
            let _ = write!(out, r#"<w:{side} w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#);
        }
        *out += "</w:tblBorders>";
    }
    let _ = write!(
        out,
        r#"<w:tblLayout w:type="fixed"/><w:tblCellMar><w:left w:w="{0}" w:type="dxa"/><w:right w:w="{0}" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid>"#,
        twips(margin)
    );
    widths.iter().for_each(|w| { let _ = write!(out, r#"<w:gridCol w:w="{w}"/>"#); });
    *out += "</w:tblGrid>";

    let mut owners: Vec<Option<&Cell>> = vec![None; rows * cols];
    for cell in &grid.cells {
        for row in cell.row..(cell.row + cell.rows).min(rows) {
            for col in cell.col..(cell.col + cell.cols).min(cols) {
                owners[row * cols + col] = Some(cell);
            }
        }
    }
    for row in 0..rows {
        *out += "<w:tr>";
        if grid.heights[row] > 0.0 {
            let _ = write!(out, r#"<w:trPr><w:trHeight w:val="{}" w:hRule="atLeast"/></w:trPr>"#, twips(grid.heights[row]));
        }
        let mut col = 0;
        while col < cols {
            let owner = owners[row * cols + col].filter(|c| c.col == col);
            let span = owner.map_or(1, |c| c.cols).clamp(1, cols - col);
            let width: i32 = widths[col..col + span].iter().sum();
            let _ = write!(out, r#"<w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/>"#);
            if span > 1 {
                let _ = write!(out, r#"<w:gridSpan w:val="{span}"/>"#);
            }
            let starts = owner.is_none_or(|c| c.row == row);
            if owner.is_some_and(|c| c.rows > 1) {
                *out += if starts { r#"<w:vMerge w:val="restart"/>"# } else { "<w:vMerge/>" };
            }
            *out += "</w:tcPr>";
            // Комірка без жодного абзацу - пошкоджений файл.
            match owner.filter(|c| starts && !c.content.is_empty()) {
                Some(cell) => {
                    let inside = Frame { left: grid.x[col] + if grid.ruled { 0.0 } else { margin } };
                    cell.content.iter().for_each(|p| paragraph(out, p, &inside, ""));
                }
                None => *out += "<w:p/>",
            }
            *out += "</w:tc>";
            col += span;
        }
        *out += "</w:tr>";
    }
    *out += "</w:tbl>";
}

/// Поля сторінок одного розміру, `[ліве, верхнє, праве, нижнє]`.
fn margins(leaves: &[Leaf]) -> [f32; 4] {
    let least = |side: fn(&Leaf) -> f32| leaves.iter().map(side).fold(f32::MAX, f32::min);
    [
        least(|l| l.area[0]).max(10.0),
        least(|l| l.area[1]).max(10.0),
        least(|l| l.size[0] - l.area[2]).max(10.0),
        // Шрифт Word може бути трохи вищим, тому внизу лишаємо запас.
        (least(|l| l.size[1] - l.area[3]) - 12.0).clamp(14.0, 40.0),
    ]
}

fn section(leaf: &Leaf, [left, top, right, bottom]: [f32; 4]) -> String {
    let [w, h] = leaf.size;
    let turned = if w > h { r#" w:orient="landscape""# } else { "" };
    format!(
        r#"<w:sectPr><w:pgSz w:w="{}" w:h="{}"{turned}/><w:pgMar w:top="{}" w:right="{}" w:bottom="{}" w:left="{}" w:header="284" w:footer="284" w:gutter="0"/></w:sectPr>"#,
        twips(w),
        twips(h),
        twips(top),
        twips(right),
        twips(bottom),
        twips(left)
    )
}

fn body(leaves: &[Leaf]) -> String {
    const BREAK: &str = "<w:pageBreakBefore/>";
    let same = |a: &Leaf, b: &Leaf| (a.size[0] - b.size[0]).abs() < 3.0 && (a.size[1] - b.size[1]).abs() < 3.0;
    let mut out = String::new();
    let sections: Vec<&[Leaf]> = leaves.chunk_by(same).collect();
    for (i, group) in sections.iter().enumerate() {
        let edges = margins(group);
        let frame = Frame { left: edges[0] };
        for (n, leaf) in group.iter().enumerate() {
            // Порожньо над першим абзацом сторінки: поля спільні для всіх.
            let mut lift = (leaf.area[1] - edges[1]).max(0.0);
            // Сторінка, з якої продовжено попередній абзац, нового аркуша не починає.
            let mut fresh = n > 0 && !leaf.joined;
            let mut after_table = false;
            for block in &leaf.blocks {
                let extra = if std::mem::take(&mut fresh) { BREAK } else { "" };
                let lift = std::mem::take(&mut lift);
                match block {
                    Block::Text(p) => {
                        paragraph(&mut out, &Paragraph { before: p.before + lift, ..p.clone() }, &frame, extra);
                        after_table = false;
                    }
                    Block::Grid(grid) => {
                        let gap = grid.before + lift;
                        if gap >= 1.0 || after_table || !extra.is_empty() {
                            spacer(&mut out, gap, extra, "");
                        }
                        table(&mut out, grid, &frame);
                        after_table = true;
                    }
                }
            }
            // Дві таблиці поспіль Word злив би в одну.
            if after_table && n + 1 < group.len() && matches!(group[n + 1].blocks.first(), Some(Block::Grid(_))) && group[n + 1].joined {
                spacer(&mut out, 1.0, "", "");
            }
        }
        let end = section(&group[0], edges);
        if i + 1 < sections.len() {
            spacer(&mut out, 1.0, "", &end);
        } else {
            // Після таблиці має бути хоч один абзац.
            spacer(&mut out, 1.0, "", "");
            out += &end;
        }
    }
    out
}

pub fn write(file: impl Write + Seek, leaves: &[Leaf]) -> io::Result<()> {
    const TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml";
    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    const PACKAGE: &str = "http://schemas.openxmlformats.org/package/2006";
    let mut zip = ZipWriter::new(file);
    let mut part = |name: &str, text: String| -> io::Result<()> {
        zip.start_file(name, SimpleFileOptions::default())?;
        zip.write_all(HEAD.as_bytes())?;
        zip.write_all(text.as_bytes())
    };
    part(
        "[Content_Types].xml",
        format!(
            r#"<Types xmlns="{PACKAGE}/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="{TYPE}.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="{TYPE}.styles+xml"/><Override PartName="/word/settings.xml" ContentType="{TYPE}.settings+xml"/></Types>"#
        ),
    )?;
    part("_rels/.rels", format!(r#"<Relationships xmlns="{PACKAGE}/relationships"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="word/document.xml"/></Relationships>"#))?;
    part(
        "word/_rels/document.xml.rels",
        format!(r#"<Relationships xmlns="{PACKAGE}/relationships"><Relationship Id="rId1" Type="{REL}/styles" Target="styles.xml"/><Relationship Id="rId2" Type="{REL}/settings" Target="settings.xml"/></Relationships>"#),
    )?;
    part(
        "word/styles.xml",
        format!(
            r#"<w:styles xmlns:w="{MAIN}"><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Times New Roman" w:hAnsi="Times New Roman" w:eastAsia="Times New Roman" w:cs="Times New Roman"/><w:sz w:val="24"/><w:szCs w:val="24"/><w:lang w:val="uk-UA" w:eastAsia="uk-UA" w:bidi="ar-SA"/></w:rPr></w:rPrDefault><w:pPrDefault/></w:docDefaults><w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/><w:pPr><w:widowControl w:val="0"/></w:pPr></w:style><w:style w:type="table" w:default="1" w:styleId="TableNormal"><w:name w:val="Normal Table"/><w:tblPr><w:tblInd w:w="0" w:type="dxa"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="0" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="0" w:type="dxa"/></w:tblCellMar></w:tblPr></w:style></w:styles>"#
        ),
    )?;
    // Без цього Word відкриває файл у режимі сумісності зі старими версіями.
    part(
        "word/settings.xml",
        format!(
            r#"<w:settings xmlns:w="{MAIN}"><w:defaultTabStop w:val="708"/><w:compat><w:compatSetting w:name="compatibilityMode" w:uri="http://schemas.microsoft.com/office/word" w:val="15"/></w:compat></w:settings>"#
        ),
    )?;
    part("word/document.xml", format!(r#"<w:document xmlns:w="{MAIN}"><w:body>{}</w:body></w:document>"#, body(leaves)))?;
    zip.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn text(text: &str) -> Paragraph {
        Paragraph {
            text: text.into(),
            size: 12.0,
            align: Align::Left,
            left: 57.0,
            first: 57.0,
            right: 0.0,
            tabs: Vec::new(),
            before: 0.0,
            spacing: 1.0,
            open: false,
        }
    }

    fn leaf(size: [f32; 2], blocks: Vec<Block>) -> Leaf {
        Leaf { size, area: [57.0, 57.0, size[0] - 40.0, size[1] - 60.0], blocks, joined: false }
    }

    #[test]
    fn text_is_safe_for_xml() {
        assert_eq!(escape("a<b & c>\u{1}\u{ffff}й"), "a&lt;b &amp; c&gt;й");
        let mut out = String::new();
        let p = Paragraph { tabs: vec![(200.0, false)], first: 90.0, ..text("ліворуч\tправоруч") };
        paragraph(&mut out, &p, &Frame { left: 57.0 }, "");
        assert!(out.contains(r#"<w:tab w:val="left" w:pos="2860"/>"#) && out.contains(r#"w:firstLine="660""#) && out.contains("</w:t><w:tab/><w:t"), "{out}");
    }

    #[test]
    fn merged_cells_and_page_sizes() {
        let cell = |row, col, rows, cols, t| Cell { row, col, rows, cols, content: vec![text(t)] };
        let grid = Grid {
            x: vec![57.0, 157.0, 257.0],
            heights: vec![20.0, 20.0],
            cells: vec![cell(0, 0, 2, 1, "а"), cell(0, 1, 1, 1, "б"), cell(1, 1, 1, 1, "в")],
            ruled: true,
            before: 0.0,
        };
        let leaves = [
            leaf([595.0, 842.0], vec![Block::Text(text("перша"))]),
            leaf([595.0, 842.0], vec![Block::Grid(grid)]),
            leaf([842.0, 595.0], vec![Block::Text(text("лежача"))]),
        ];
        let out = body(&leaves);
        assert_eq!(out.matches("<w:vMerge").count(), 2);
        assert_eq!(out.matches("<w:tc>").count(), 4);
        // Друга сторінка починається з нового аркуша, третя - з нового розділу.
        assert_eq!((out.matches("pageBreakBefore").count(), out.matches("<w:sectPr>").count()), (1, 2));
        assert_eq!(out.matches("landscape").count(), 1);
    }
}
