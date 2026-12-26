//! Вікно «Зберегти зі зменшеним розміром»: рівень якості, прогноз, хід роботи.

use super::{HIGH, MEDIUM, SMALL};
use crate::{
    app::size_text,
    look,
    pdf_engine::{
        DocId,
        page_model::Pages,
        shrink::{Forecast, Goal, Progress, Stage},
    },
};
use eframe::egui::{self, Key, Modifiers, RichText, Ui};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq)]
enum Preset {
    Mail,
    High,
    Medium,
    Small,
}

/// Завдання, яке зараз виконує рушій.
struct Task {
    token: u64,
    cancel: Arc<AtomicBool>,
    started: Instant,
    progress: Option<Progress>,
}

pub struct Dialog {
    pub doc: DocId,
    pub pages: Pages,
    size: u64,
    signed: bool,
    preset: Preset,
    pub limit_mb: f32,
    whiten: bool,
    /// Прогноз і чи враховано в ньому відбілювання.
    forecast: Option<(Forecast, bool)>,
    forecasting: Option<Task>,
    saving: Option<Task>,
    /// Одним файлом у ліміт не вийшло: приблизна кількість частин.
    split: Option<usize>,
    error: Option<String>,
}

pub enum Answer {
    /// Порахувати прогноз.
    Forecast { whiten: bool },
    /// Спитати, куди зберегти, і почати.
    Save { goal: Goal, whiten: bool },
    Close,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        for task in [&self.forecasting, &self.saving].into_iter().flatten() {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }
}

const MB: f32 = 1024.0 * 1024.0;

impl Dialog {
    pub fn new(doc: DocId, pages: Pages, size: u64, signed: bool, limit_mb: f32) -> Self {
        Self {
            doc,
            pages,
            size,
            signed,
            preset: Preset::Mail,
            limit_mb,
            whiten: true,
            forecast: None,
            forecasting: None,
            saving: None,
            split: None,
            error: None,
        }
    }

    /// У документ додано протокол підпису: прогноз рахується заново. Розпочатого збереження це не змінює.
    pub fn set_pages(&mut self, pages: Pages) {
        if self.saving.is_none() {
            if let Some(old) = self.forecasting.take() {
                old.cancel.store(true, Ordering::Relaxed);
            }
            (self.pages, self.forecast) = (pages, None);
        }
    }

    fn limit(&self) -> u64 {
        (self.limit_mb * MB) as u64
    }

    /// Рушій узяв завдання з цим номером; повертає прапорець скасування для запиту.
    pub fn started(&mut self, token: u64, goal: Goal) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        let task = Some(Task { token, cancel: cancel.clone(), started: Instant::now(), progress: None });
        if let Some(old) = self.forecasting.take() {
            old.cancel.store(true, Ordering::Relaxed);
        }
        if goal == Goal::Forecast {
            self.forecasting = task;
        } else {
            (self.saving, self.split, self.error) = (task, None, None);
        }
        cancel
    }

    pub fn progress(&mut self, token: u64, progress: Progress) {
        for task in [&mut self.saving, &mut self.forecasting].into_iter().flatten().filter(|t| t.token == token) {
            task.progress = Some(progress);
        }
    }

    pub fn is_saving(&self, token: u64) -> bool {
        self.saving.as_ref().is_some_and(|t| t.token == token)
    }

    pub fn set_forecast(&mut self, token: u64, forecast: Forecast) {
        if self.forecasting.take_if(|t| t.token == token).is_some() {
            self.forecast = Some((forecast, self.whiten));
        }
    }

    pub fn too_large(&mut self, parts: usize) {
        (self.saving, self.split) = (None, Some(parts));
    }

    pub fn failed(&mut self, error: Option<String>) {
        (self.saving, self.error) = (None, error);
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Answer> {
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("shrink")).frame(look::modal(ctx)).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading("Зберегти зі зменшеним розміром");
            ui.label(RichText::new(format!("Зараз: {}, сторінок: {}", size_text(self.size), self.pages.len())).weak());
            ui.add_space(8.0);
            answer = if self.saving.is_some() {
                self.progress_view(ui)
            } else if let Some(parts) = self.split {
                self.split_view(ui, parts)
            } else {
                self.choice_view(ui)
            };
        });
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            answer = Some(Answer::Close);
        }
        let stale = self.forecast.is_none_or(|(_, whiten)| whiten != self.whiten);
        if answer.is_none() && self.saving.is_none() && self.forecasting.is_none() && stale {
            answer = Some(Answer::Forecast { whiten: self.whiten });
        }
        answer
    }

    fn progress_view(&mut self, ui: &mut Ui) -> Option<Answer> {
        let task = self.saving.as_ref()?;
        // Частки взято із замірів: майже весь час займає саме стиснення.
        let part = |p: &Progress| p.done as f32 / p.total.max(1) as f32;
        let (step, text, share) = match &task.progress {
            None => (1, "Підготовка...".into(), 0.0),
            Some(p) => match p.stage {
                Stage::Search => (1, format!("Пошук зображень: сторінка {} з {}", p.done, p.total), part(p) * 0.08),
                Stage::Encode => (2, format!("Стиснення зображень: {} з {}", p.done, p.total), 0.08 + part(p) * 0.82),
                Stage::Write if p.total > 0 => (3, format!("Запис частини {}, усього приблизно {}", p.done + 1, p.total), 0.9 + part(p) * 0.1),
                Stage::Write => (3, "Запис і перевірка файлу...".into(), 0.95),
            },
        };
        ui.label(RichText::new(format!("Крок {step} з 3. {text}")).strong());
        ui.add(egui::ProgressBar::new(share).show_percentage().animate(true));
        if let Some(p) = task.progress.filter(|p| p.before > 0) {
            ui.label(format!("Уже оброблено: {} стало {}", size_text(p.before), size_text(p.after)));
        }
        let spent = task.started.elapsed();
        let mut time = format!("Минуло {}", time_text(spent));
        if share > 0.15 && spent > Duration::from_secs(2) {
            time += &format!(", залишилося приблизно {}", time_text(spent.mul_f32((1.0 - share) / share)));
        }
        ui.label(RichText::new(time).weak());
        ui.ctx().request_repaint_after(Duration::from_millis(200));
        ui.add_space(12.0);
        ui.button("Скасувати").clicked().then_some(Answer::Close)
    }

    fn split_view(&mut self, ui: &mut Ui, parts: usize) -> Option<Answer> {
        ui.label(format!(
            "Документ містить {} стор. Втиснути його в один файл {:.2} МБ так, щоб текст лишився читабельним, неможливо.",
            self.pages.len(),
            self.limit_mb
        ));
        ui.add_space(6.0);
        ui.label(format!("Можна зберегти його кількома файлами по ≤ {:.2} МБ (приблизно {parts}).", self.limit_mb));
        ui.add_space(12.0);
        let mut answer = None;
        ui.horizontal(|ui| {
            if { let main = look::primary(ui, "Зберегти частинами..."); ui.add(main) }.clicked() {
                answer = Some(Answer::Save { goal: Goal::Parts(self.limit()), whiten: self.whiten });
            }
            if ui.button("Назад").clicked() {
                self.split = None;
            }
        });
        answer
    }

    fn choice_view(&mut self, ui: &mut Ui) -> Option<Answer> {
        let forecast = self.forecast.filter(|(_, whiten)| *whiten == self.whiten).map(|(f, _)| f);
        let expected = |size: fn(&Forecast) -> u64| match &forecast {
            Some(f) if size(f) >= self.size => "без зменшення".to_owned(),
            Some(f) => format!("≈ {}", size_text(size(f))),
            None => "оцінка...".to_owned(),
        };
        let texts = [expected(|f| f.high), expected(|f| f.medium), expected(|f| f.small)];
        let limit = self.limit();
        let mail = match &forecast {
            _ if self.size <= limit => "уже вміщається".into(),
            None => "оцінка...".into(),
            Some(f) if f.smallest <= limit => "вміститься".to_owned(),
            Some(f) => format!("частинами, ≈ {}", (f.parts / limit.max(1) + 1).max(2)),
        };
        egui::Grid::new("presets").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.preset, Preset::Mail, "Для пошти, не більше");
                let field = egui::DragValue::new(&mut self.limit_mb).range(0.2..=100.0).speed(0.05).max_decimals(2).suffix(" МБ");
                if ui.add(field).changed() {
                    self.preset = Preset::Mail;
                }
            });
            ui.label(RichText::new(mail).weak());
            ui.end_row();
            let rows = [
                (Preset::High, "Висока якість (200 DPI)"),
                (Preset::Medium, "Середня якість (150 DPI)"),
                (Preset::Small, "Найменший розмір"),
            ];
            for ((preset, name), size) in rows.into_iter().zip(texts) {
                ui.radio_value(&mut self.preset, preset, name);
                ui.label(RichText::new(size).weak());
                ui.end_row();
            }
        });
        if let Some(task) = &self.forecasting {
            let (text, share) = match &task.progress {
                Some(p) if p.stage == Stage::Search => (format!("Оцінюю розмір: переглядаю сторінки, {} з {}", p.done, p.total), 0.4 * p.done as f32 / p.total.max(1) as f32),
                Some(p) => (format!("Оцінюю розмір: пробне стиснення, {} з {}", p.done, p.total), 0.4 + 0.6 * p.done as f32 / p.total.max(1) as f32),
                None => ("Оцінюю розмір...".into(), 0.0),
            };
            ui.add(egui::ProgressBar::new(share).text(text));
        }
        ui.add_space(6.0);
        let hint = "Сірий чи жовтуватий папір стає білим: файл менший, текст чіткіший. Фотографії не змінюються.";
        ui.checkbox(&mut self.whiten, "Відбілювати фон скану").on_hover_text(hint);
        if self.signed {
            ui.colored_label(ui.visuals().warn_fg_color, "У зменшеній копії цифровий підпис не збережеться.");
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.label(RichText::new("Відкритий документ не зміниться: зменшена копія - окремий файл.").weak());
        ui.add_space(12.0);
        let mut answer = None;
        ui.horizontal(|ui| {
            if { let main = look::primary(ui, "Зберегти..."); ui.add(main) }.clicked() {
                let goal = match self.preset {
                    Preset::Mail => Goal::Limit(limit),
                    Preset::High => Goal::Level(HIGH),
                    Preset::Medium => Goal::Level(MEDIUM),
                    Preset::Small => Goal::Level(SMALL),
                };
                answer = Some(Answer::Save { goal, whiten: self.whiten });
            }
            if ui.button("Скасувати").clicked() {
                answer = Some(Answer::Close);
            }
        });
        answer
    }
}

fn time_text(time: Duration) -> String {
    match time.as_secs() {
        s @ 0..60 => format!("{} с", s.max(1)),
        s => format!("{} хв {} с", s / 60, s % 60),
    }
}
