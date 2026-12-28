#![windows_subsystem = "windows"]

#[macro_use]
mod lang;

mod a6_interceptor;
mod app;
mod branding;
mod changes;
mod com;
mod compressor;
mod config;
mod context;
mod documents;
mod download;
mod drops;
mod file_types;
mod ipc_server;
mod kep_crypto;
mod links;
mod look;
mod modules;
mod ocr_lasso;
mod page_editor;
mod page_reader;
mod pdf_engine;
mod pdf_writer;
mod printing;
mod recent;
mod scanner;
mod search;
mod selection;
mod shortcuts;
mod stamps;
mod start;
mod text_clean;
mod text_store;
mod threats;
mod updater;
mod viewer;
mod win_pipe;
mod word_export;

use config::{Settings, WindowMode};
use documents::Documents;
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use win_pipe::BrokerLock;
use windows::Win32::{
    Foundation::RECT,
    System::LibraryLoader::SetDllDirectoryW,
    UI::{
        HiDpi::GetDpiForSystem,
        WindowsAndMessaging::{
            AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW, SPI_GETWORKAREA, SystemParametersInfoW,
        },
    },
};

enum Startup {
    /// Файли передано вже запущеному екземпляру.
    Forwarded,
    Run(Option<BrokerLock>),
}

/// Режим вкладок: або стаємо головним екземпляром, або віддаємо файли наявному.
fn single_instance(pipe_name: &str, paths: &[PathBuf]) -> Startup {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(lock) = win_pipe::try_broker_lock(pipe_name) {
            return Startup::Run(Some(lock));
        }
        if let Ok(pipe) = win_pipe::connect(pipe_name, Duration::from_millis(500)) {
            // Дозволяємо наявному вікну вийти на передній план.
            let _ = unsafe { AllowSetForegroundWindow(pipe.server_pid()) };
            let commands: Vec<_> = if paths.is_empty() {
                vec![json!({"cmd": "ACTIVATE"})]
            } else {
                paths.iter().map(|p| json!({"cmd": "OPEN_FILE", "path": p.to_string_lossy()})).collect()
            };
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let retry = commands.iter().any(|c| {
                    ipc_server::request(&pipe, c).is_none_or(|r| r["error"] == "shutting_down")
                });
                let _ = tx.send(!retry);
            });
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(true) => return Startup::Forwarded,
                Ok(false) => {} // екземпляр саме завершується
                Err(_) => break, // завис: відкриваємо власне вікно
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    Startup::Run(None)
}

/// Позиція й розмір вмісту вікна в логічних точках, цілком у робочій області екрана.
/// Без цього Windows каскадом зсуває високе вікно нижче краю екрана.
fn place_window(area: [f32; 4], wanted: [f32; 2], cascade: f32) -> ([f32; 2], [f32; 2]) {
    const FRAME: [f32; 2] = [16.0, 39.0];
    let axis = |i: usize| {
        let available = area[i + 2] - area[i] - FRAME[i];
        let size = wanted[i].min(available);
        (area[i] + ((available - size) / 2.0 + cascade).min(available - size), size)
    };
    let ((x, w), (y, h)) = (axis(0), axis(1));
    ([x, y], [w, h])
}

fn work_area() -> Option<[f32; 4]> {
    let mut r = RECT::default();
    let scale = unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&raw mut r).cast()), Default::default()).ok()?;
        GetDpiForSystem() as f32 / 96.0
    };
    let area = [r.left, r.top, r.right, r.bottom].map(|v| v as f32 / scale);
    (area[2] - area[0] > 500.0 && area[3] - area[1] > 400.0).then_some(area)
}

/// Без консолі паніку інакше не видно.
fn install_panic_log() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let dir = config::user_dir().join("logs");
        let _ = std::fs::create_dir_all(&dir);
        let text = format!("{} {}\n{info}\n", branding::VERSION, ipc_server::now_ms());
        let _ = std::fs::write(dir.join("panic.log"), text);
        default(info);
    }));
}

fn main() {
    install_panic_log();
    // Поточна папка - це часто «Завантаження»: підкладених там DLL програма не шукатиме.
    let _ = unsafe { SetDllDirectoryW(windows::core::w!("")) };
    let own: Vec<_> = std::env::args_os().skip(1).collect();
    if own.first().is_some_and(|a| a == pdf_engine::sandbox::FLAG) {
        return pdf_engine::work();
    }
    lang::set(Settings::load().language);
    if own.first().is_some_and(|a| a == scanner::wia::FLAG) {
        return scanner::wia::work(&own[1..]);
    }
    if let Some(code) = modules::command(&own) {
        std::process::exit(code);
    }
    let presence = updater::Presence::announce();
    let settings = Settings::load();
    let mut args = own;
    let restored = args.extract_if(.., |a| a.to_string_lossy().starts_with(updater::RESTORED_FLAG)).last();
    let internal = args.extract_if(.., |a| a == documents::OPEN_FLAG).count() > 0;
    let mut paths: Vec<PathBuf> =
        args.into_iter().map(|p| std::path::absolute(&p).unwrap_or_else(|_| p.into())).collect();
    if let [path] = &paths[..]
        && settings.auto_intercept_a6
        && !internal
        && a6_interceptor::intercept(path, &settings) == a6_interceptor::Decision::Done
    {
        return;
    }

    let mut lock = None;
    if let Some(flag) = &restored {
        let tabs = settings.window_mode == WindowMode::Tabs;
        lock = updater::wait_for_previous(&flag.to_string_lossy(), || if tabs { win_pipe::try_broker_lock(&settings.pipe_name).map(Some) } else { Some(None) }).flatten();
    }
    let session = if restored.is_some() { updater::Session::take() } else { Default::default() };
    let lock = match settings.window_mode {
        WindowMode::Tabs if restored.is_some() => lock,
        WindowMode::Tabs => match single_instance(&settings.pipe_name, &paths) {
            Startup::Forwarded => return,
            Startup::Run(lock) => lock,
        },
        WindowMode::SeparateWindows => {
            for path in paths.drain(1.min(paths.len())..) {
                let _ = documents::spawn_window(&path);
            }
            None
        }
    };

    shortcuts::refresh_icons_in_background();
    let (docs, messages) = Documents::start(&settings, lock);
    // Документ починає відкриватися ще до створення вікна.
    for path in &paths {
        docs.open(path);
    }
    // Окремі вікна не мають точно перекривати одне одного, тож місце лише для вкладок.
    let own = settings.window.place.filter(|_| settings.window_mode == WindowMode::Tabs && !settings.window.maximized);
    let place = session.window.or(own);
    let restored = app::Restored::open(&docs, session, restored.is_some());

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(branding::app_name())
        .with_min_inner_size([480.0, 320.0])
        // Файли приймає `drops`.
        .with_drag_and_drop(false)
        .with_maximized(settings.window.maximized);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(branding::ICON) {
        viewport = viewport.with_icon(icon);
    }
    let mut size = [settings.window.width, settings.window.height];
    if let Some(area) = work_area() {
        // Окремі вікна не мають точно перекривати одне одного.
        let cascade = match settings.window_mode {
            WindowMode::Tabs => 0.0,
            WindowMode::SeparateWindows => (std::process::id() / 4 % 6) as f32 * 28.0,
        };
        let (position, fitted) = place_window(area, size, cascade);
        size = fitted;
        viewport = viewport.with_position(position);
    }
    let options = eframe::NativeOptions { viewport: viewport.with_inner_size(size), ..Default::default() };
    let result = eframe::run_native(
        branding::app_name(),
        options,
        Box::new(move |cc| {
            let mut dropped = drops::Drops::default();
            if let Ok(handle) = cc.window_handle()
                && let RawWindowHandle::Win32(h) = handle.as_raw()
            {
                docs.attach_window(cc.egui_ctx.clone(), h.hwnd.get());
                dropped = drops::Drops::watch(&cc.egui_ctx, h.hwnd.get());
                if let Some(place) = place {
                    docs.place_window(place);
                }
            }
            Ok(Box::new(app::App::new(&cc.egui_ctx, docs, messages, settings, presence, restored, dropped)))
        }),
    );
    if let Err(e) = result {
        let text = windows::core::HSTRING::from(trf!("Не вдалося створити вікно (потрібен OpenGL 2.0+).\n\n{e}", "Could not create the window (OpenGL 2.0+ is required).\n\n{e}"));
        unsafe { MessageBoxW(None, &text, &windows::core::HSTRING::from(branding::app_name()), MB_OK | MB_ICONERROR) };
    }
}

#[cfg(test)]
mod tests {
    use super::place_window;

    #[test]
    fn window_stays_inside_work_area() {
        let area = [0.0, 0.0, 1920.0, 1040.0];
        for (size, cascade) in [([1200.0, 860.0], 0.0), ([1200.0, 860.0], 140.0), ([5000.0, 5000.0], 28.0)] {
            let ([x, y], [w, h]) = place_window(area, size, cascade);
            assert!(x >= 0.0 && y >= 0.0 && x + w + 16.0 <= 1920.0 && y + h + 39.0 <= 1040.0, "{x} {y} {w} {h}");
        }
    }
}
