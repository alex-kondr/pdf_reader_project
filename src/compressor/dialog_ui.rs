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
            ui.heading(tr!("Зберегти зі зменшеним розміром", "Save with a smaller size"));
            ui.label(RichText::new(trf!("Зараз: {}, сторінок: {}", "Now: {}, pages: {}", size_text(self.size), self.pages.len())).weak());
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
            None => (1, tr!("Підготовка...", "Preparing...").into(), 0.0),
            Some(p) => match p.stage {
                Stage::Search => (1, trf!("Пошук зображень: сторінка {} з {}", "Looking for images: page {} of {}", p.done, p.total), part(p) * 0.08),
                Stage::Encode => (2, trf!("Стиснення зображень: {} з {}", "Compressing images: {} of {}", p.done, p.total), 0.08 + part(p) * 0.82),
                Stage::Write if p.total > 0 => (3, trf!("Запис частини {}, усього приблизно {}", "Writing part {}, about {} in total", p.done + 1, p.total), 0.9 + part(p) * 0.1),
                Stage::Write => (3, tr!("Запис і перевірка файлу...", "Writing and checking the file...").into(), 0.95),
            },
        };
        ui.label(RichText::new(trf!("Крок {step} з 3. {text}", "Step {step} of 3. {text}")).strong());
        ui.add(egui::ProgressBar::new(share).show_percentage().animate(true));
        if let Some(p) = task.progress.filter(|p| p.before > 0) {
            ui.label(trf!("Уже оброблено: {} стало {}", "Processed so far: {} became {}", size_text(p.before), size_text(p.after)));
        }
        let spent = task.started.elapsed();
        let mut time = trf!("Минуло {}", "Elapsed: {}", time_text(spent));
        if share > 0.15 && spent > Duration::from_secs(2) {
            time += &trf!(", залишилося приблизно {}", ", about {} left", time_text(spent.mul_f32((1.0 - share) / share)));
        }
        ui.label(RichText::new(time).weak());
        ui.ctx().request_repaint_after(Duration::from_millis(200));
        ui.add_space(12.0);
        ui.button(tr!("Скасувати", "Cancel")).clicked().then_some(Answer::Close)
    }

    fn split_view(&mut self, ui: &mut Ui, parts: usize) -> Option<Answer> {
        ui.label(trf!(
            "Документ містить {} стор. Втиснути його в один файл {:.2} МБ так, щоб текст лишився читабельним, неможливо.", "The document has {} pages. It cannot be squeezed into one {:.2} MB file with the text still readable.",
            self.pages.len(),
            self.limit_mb
        ));
        ui.add_space(6.0);
        ui.label(trf!("Можна зберегти його кількома файлами по ≤ {:.2} МБ (приблизно {parts}).", "It can be saved as several files of ≤ {:.2} MB (about {parts}).", self.limit_mb));
        ui.add_space(12.0);
        let mut answer = None;
        ui.horizontal(|ui| {
            if { let main = look::primary(ui, tr!("Зберегти частинами...", "Save in parts...")); ui.add(main) }.clicked() {
                answer = Some(Answer::Save { goal: Goal::Parts(self.limit()), whiten: self.whiten });
            }
            if ui.button(tr!("Назад", "Back")).clicked() {
                self.split = None;
            }
        });
        answer
    }

    fn choice_view(&mut self, ui: &mut Ui) -> Option<Answer> {
        let forecast = self.forecast.filter(|(_, whiten)| *whiten == self.whiten).map(|(f, _)| f);
        let expected = |size: fn(&Forecast) -> u64| match &forecast {
            Some(f) if size(f) >= self.size => tr!("без зменшення", "no reduction").to_owned(),
            Some(f) => format!("≈ {}", size_text(size(f))),
            None => tr!("оцінка...", "estimating...").to_owned(),
        };
        let texts = [expected(|f| f.high), expected(|f| f.medium), expected(|f| f.small)];
        let limit = self.limit();
        let mail = match &forecast {
            _ if self.size <= limit => tr!("уже вміщається", "already fits").into(),
            None => tr!("оцінка...", "estimating...").into(),
            Some(f) if f.smallest <= limit => tr!("вміститься", "will fit").to_owned(),
            Some(f) => trf!("частинами, ≈ {}", "in parts, ≈ {}", (f.parts / limit.max(1) + 1).max(2)),
        };
        egui::Grid::new("presets").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.preset, Preset::Mail, tr!("Для пошти, не більше", "For email, at most"));
                let field = egui::DragValue::new(&mut self.limit_mb).range(0.2..=100.0).speed(0.05).max_decimals(2).suffix(tr!(" МБ", " MB"));
                if ui.add(field).changed() {
                    self.preset = Preset::Mail;
                }
            });
            ui.label(RichText::new(mail).weak());
            ui.end_row();
            let rows = [
                (Preset::High, tr!("Висока якість (200 DPI)", "High quality (200 DPI)")),
                (Preset::Medium, tr!("Середня якість (150 DPI)", "Medium quality (150 DPI)")),
                (Preset::Small, tr!("Найменший розмір", "Smallest size")),
            ];
            for ((preset, name), size) in rows.into_iter().zip(texts) {
                ui.radio_value(&mut self.preset, preset, name);
                ui.label(RichText::new(size).weak());
                ui.end_row();
            }
        });
        if let Some(task) = &self.forecasting {
            let (text, share) = match &task.progress {
                Some(p) if p.stage == Stage::Search => (trf!("Оцінюю розмір: переглядаю сторінки, {} з {}", "Estimating the size: looking through pages, {} of {}", p.done, p.total), 0.4 * p.done as f32 / p.total.max(1) as f32),
                Some(p) => (trf!("Оцінюю розмір: пробне стиснення, {} з {}", "Estimating the size: trial compression, {} of {}", p.done, p.total), 0.4 + 0.6 * p.done as f32 / p.total.max(1) as f32),
                None => (tr!("Оцінюю розмір...", "Estimating the size...").into(), 0.0),
            };
            ui.add(egui::ProgressBar::new(share).text(text));
        }
        ui.add_space(6.0);
        let hint = tr!("Сірий чи жовтуватий папір стає білим: файл менший, текст чіткіший. Фотографії не змінюються.", "Grey or yellowish paper becomes white: the file is smaller and the text is clearer. Photos are not changed.");
        ui.checkbox(&mut self.whiten, tr!("Відбілювати фон скану", "Whiten the scan background")).on_hover_text(hint);
        if self.signed {
            ui.colored_label(ui.visuals().warn_fg_color, tr!("У зменшеній копії цифровий підпис не збережеться.", "The digital signature will not be kept in the smaller copy."));
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.label(RichText::new(tr!("Відкритий документ не зміниться: зменшена копія - окремий файл.", "The open document will not change: the smaller copy is a separate file.")).weak());
        ui.add_space(12.0);
        let mut answer = None;
        ui.horizontal(|ui| {
            if { let main = look::primary(ui, tr!("Зберегти...", "Save...")); ui.add(main) }.clicked() {
                let goal = match self.preset {
                    Preset::Mail => Goal::Limit(limit),
                    Preset::High => Goal::Level(HIGH),
                    Preset::Medium => Goal::Level(MEDIUM),
                    Preset::Small => Goal::Level(SMALL),
                };
                answer = Some(Answer::Save { goal, whiten: self.whiten });
            }
            if ui.button(tr!("Скасувати", "Cancel")).clicked() {
                answer = Some(Answer::Close);
            }
        });
        answer
    }
}

fn time_text(time: Duration) -> String {
    match time.as_secs() {
        s @ 0..60 => trf!("{} с", "{} s", s.max(1)),
        s => trf!("{} хв {} с", "{} min {} s", s / 60, s % 60),
    }
}
