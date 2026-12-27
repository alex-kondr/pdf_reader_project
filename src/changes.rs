//! Вікно «Що нового»: зміни кожної версії. Перед випуском допишіть нову групу в обидва файли `assets/changes.*.md`.

use crate::{branding, look};
use eframe::egui::{self, Align2, RichText, ScrollArea};

struct Group<'a> {
    version: &'a str,
    date: &'a str,
    items: Vec<&'a str>,
}

/// `## версія (дата)`, далі рядки `- зміна`; найновіша версія перша.
fn parse(text: &str) -> Vec<Group<'_>> {
    let mut groups: Vec<Group> = Vec::new();
    for line in text.lines() {
        if let Some((version, date)) = line.strip_prefix("## ").and_then(|l| l.split_once(' ')) {
            groups.push(Group { version, date: date.trim_matches(['(', ')']), items: Vec::new() });
        } else if let (Some(item), Some(group)) = (line.strip_prefix("- "), groups.last_mut()) {
            group.items.push(item);
        }
    }
    groups
}

fn text() -> &'static str {
    tr!(include_str!("../assets/changes.uk.md"), include_str!("../assets/changes.en.md"))
}

pub fn window(ctx: &egui::Context, open: &mut bool) {
    let mut shown = *open;
    let id = egui::Id::unique("changes");
    // Дотик, що відкрив вікно, може тривати один кадр: він його не закриває.
    let fresh = !ctx.memory(|m| m.areas().visible_last_frame(&egui::LayerId::new(egui::Order::Middle, id)));
    let screen = ctx.content_rect();
    let window = egui::Window::new(tr!("Що нового", "What's new")).id(id).open(&mut shown).collapsible(false).resizable(false).anchor(Align2::CENTER_CENTER, [0.0, 0.0]);
    let window = window.show(ctx, |ui| {
        let height = (screen.height() - 110.0).min(620.0);
        ScrollArea::vertical().max_height(height).min_scrolled_height(height).show(ui, |ui| {
            ui.set_width((screen.width() - 60.0).min(520.0));
            for (i, group) in parse(text()).iter().enumerate() {
                if i > 0 {
                    ui.separator();
                }
                ui.horizontal(|ui| {
                    ui.label(look::bold(group.version, 17.0));
                    ui.label(RichText::new(group.date).weak());
                    if group.version == branding::VERSION {
                        ui.label(RichText::new(tr!("ця версія", "this version")).color(look::colors(ui).accent_text));
                    }
                });
                for item in &group.items {
                    ui.horizontal_top(|ui| {
                        ui.label("•");
                        ui.add(egui::Label::new(*item).wrap());
                    });
                }
                ui.add_space(4.0);
            }
        });
    });
    // Як і «Налаштування»: клацання повз вікно або Esc закриває його.
    let pressed = ctx.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten());
    let outside = !fresh && window.zip(pressed).is_some_and(|(w, at)| !w.response.rect.contains(at));
    *open = shown && !outside && !ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Обидві мови описують ті самі версії, і про цю версію є що прочитати.
    #[test]
    fn every_version_is_described_in_both_languages() {
        let read = |text| parse(text).iter().map(|g| (g.version.to_owned(), g.date.to_owned(), g.items.len())).collect::<Vec<_>>();
        let (uk, en) = (read(include_str!("../assets/changes.uk.md")), read(include_str!("../assets/changes.en.md")));
        assert_eq!(uk, en);
        assert_eq!(uk[0].0, branding::VERSION);
        assert!(uk.iter().all(|(_, _, items)| *items > 0));
    }
}
