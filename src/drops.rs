//! Файли, які кидають у вікно з Провідника, архівів і листів.
//!
//! Бібліотека вікна приймає лише файли, що вже лежать на диску. Відкритий архів віддає не файл, а його вміст,
//! тому приймач тут власний: вміст записується в тимчасову папку, звідки його й відкривають.

use crate::{branding, config::real_path};
use eframe::egui;
use std::{
    fs::{self, File},
    io::{self, Write},
    mem::{ManuallyDrop, offset_of},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{E_ABORT, E_POINTER, ERROR_CANCELLED, HWND, POINTL},
        Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY,
        System::{
            Com::{DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM},
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, OleInitialize,
                RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, DragQueryFileW, FD_ATTRIBUTES, FD_FILESIZE, FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, HDROP,
        },
    },
    core::{Error, HRESULT, Ref, Result, implement},
};

/// Більшого з архіву не беремо: крихітний архів може розгорнутися на весь диск.
const MAX_TOTAL: u64 = 2 << 30;
/// Покинуті файли (програма аварійно завершилася) прибираються через стільки часу.
const STALE: Duration = Duration::from_secs(3 * 24 * 3600);

/// Тут лежать файли, взяті з архівів.
fn folder() -> PathBuf {
    std::env::temp_dir().join(branding::APP_DATA_DIR).join("dropped")
}

pub fn is_borrowed(path: &Path) -> bool {
    path.starts_with(folder())
}

/// Файл, власного місця на диску в якого немає: зникає разом із документом.
pub struct Borrowed(PathBuf);

impl Borrowed {
    pub fn new(path: &Path) -> Option<Self> {
        is_borrowed(path).then(|| Self(path.into()))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Borrowed {
    fn drop(&mut self) {
        discard(&self.0);
    }
}

/// Прибирає файл, якщо його взято з архіву; інших не чіпає.
pub fn discard(path: &Path) {
    if is_borrowed(path) && fs::remove_file(path).is_ok() {
        // Папку прибере той, хто забере з неї останній файл.
        path.ancestors().skip(1).take_while(|p| *p != folder()).all(|p| fs::remove_dir(p).is_ok());
    }
}

/// Прибирає те, що лишилося після аварійного завершення.
fn clean_up() {
    let Ok(dirs) = fs::read_dir(folder()) else { return };
    for dir in dirs.flatten() {
        let age = dir.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > STALE) {
            let _ = fs::remove_dir_all(dir.path());
        }
    }
}

/// Назва без шляху й знаків, яких не може бути в назві файлу. Архів може бути чужим, тож `..\` у ньому - не рідкість.
fn safe_name(name: &str) -> Option<String> {
    let name = name.rsplit(['\\', '/']).next()?;
    let name: String = name.chars().map(|c| if c.is_control() || r#"<>:"|?*"#.contains(c) { '_' } else { c }).collect();
    let name = name.trim_end_matches(['.', ' ']).trim_start();
    (!name.is_empty()).then(|| name.into())
}

/// Папка для файлів, кинутих за один раз. Вони лежать поруч, щоб підпис знайшов свій документ.
struct Batch {
    dir: PathBuf,
    left: u64,
}

impl Batch {
    fn new() -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let name = format!("{}-{}-{}", std::process::id(), crate::ipc_server::now_ms(), NUMBER.fetch_add(1, Ordering::Relaxed));
        Self { dir: folder().join(name), left: MAX_TOTAL }
    }

    fn save(&mut self, name: &str, write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> io::Result<PathBuf> {
        let mut dir = self.dir.clone();
        // У різних папках архіву бувають однакові назви.
        for i in 2.. {
            if !dir.join(name).exists() {
                break;
            }
            dir = self.dir.join(i.to_string());
        }
        fs::create_dir_all(&dir)?;
        let path = dir.join(name);
        let mut out = Limited { file: File::create_new(&path)?, left: &mut self.left };
        let result = write(&mut out);
        drop(out);
        if result.is_err() {
            discard(&path);
        }
        result.map(|()| path)
    }
}

struct Limited<'a> {
    file: File,
    left: &'a mut u64,
}

impl Write for Limited<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        *self.left = self
            .left
            .checked_sub(data.len() as u64)
            .ok_or_else(|| io::Error::other(tr!("файли завеликі.", "the files are too large.")))?;
        self.file.write_all(data)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct Medium(STGMEDIUM);

impl Drop for Medium {
    fn drop(&mut self) {
        // SAFETY: дані отримано від `GetData`, звільняються один раз.
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

fn format(id: u16, index: i32, tymed: i32) -> FORMATETC {
    FORMATETC { cfFormat: id, ptd: ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: index, tymed: tymed as u32 }
}

fn get(data: &IDataObject, format: &FORMATETC) -> Result<Medium> {
    // SAFETY: формат живе до кінця виклику.
    unsafe { data.GetData(format) }.map(Medium)
}

fn descriptors() -> u16 {
    // SAFETY: назва формату - стала Windows.
    unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16 }
}

/// Чи є серед того, що тягнуть, файли. Самого вмісту архіватор до кидання може й не мати.
fn has_files(data: &IDataObject) -> bool {
    let wanted = [CF_HDROP.0, descriptors()];
    // SAFETY: звичайні запити до об'єкта, який живе до кінця виклику.
    unsafe {
        if wanted.iter().any(|id| data.QueryGetData(&format(*id, -1, TYMED_HGLOBAL.0)).is_ok()) {
            return true;
        }
        let Ok(all) = data.EnumFormatEtc(DATADIR_GET.0 as u32) else { return false };
        let mut next = [FORMATETC::default()];
        let mut count = 0;
        while all.Next(&mut next, Some(&mut count)).is_ok() && count == 1 {
            if wanted.contains(&next[0].cfFormat) {
                return true;
            }
        }
        false
    }
}

/// Файли, які вже лежать на диску.
fn on_disk(data: &IDataObject) -> Vec<PathBuf> {
    let Ok(medium) = get(data, &format(CF_HDROP.0, -1, TYMED_HGLOBAL.0)) else { return Vec::new() };
    // SAFETY: для цього формату дані - завжди HDROP; живуть до кінця функції.
    unsafe {
        let list = HDROP(medium.0.u.hGlobal.0);
        (0..DragQueryFileW(list, u32::MAX, None))
            .map(|i| {
                let mut name = vec![0; DragQueryFileW(list, i, None) as usize + 1];
                let length = DragQueryFileW(list, i, Some(&mut name)) as usize;
                PathBuf::from(<std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&name[..length]))
            })
            .collect()
    }
}

/// Блок пам'яті Windows від `GetData`.
fn global(medium: &Medium) -> Option<Vec<u8>> {
    if medium.0.tymed != TYMED_HGLOBAL.0 as u32 {
        return None;
    }
    // SAFETY: тип даних перевірено, а блок замкнено на час копіювання.
    unsafe {
        let block = medium.0.u.hGlobal;
        let start = GlobalLock(block);
        if start.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(start.cast::<u8>(), GlobalSize(block)).to_vec();
        let _ = GlobalUnlock(block);
        Some(bytes)
    }
}

/// Файли, від яких є лише назви та вміст: номер, назва, розмір.
fn listed(data: &IDataObject) -> Vec<(i32, String, Option<u64>)> {
    let Some(bytes) = get(data, &format(descriptors(), -1, TYMED_HGLOBAL.0)).ok().as_ref().and_then(global) else { return Vec::new() };
    let Some((count, _)) = bytes.split_first_chunk() else { return Vec::new() };
    // Обіцяній кількості віримо лише в межах того, що справді прислали.
    let items = bytes[offset_of!(FILEGROUPDESCRIPTORW, fgd)..].chunks_exact(size_of::<FILEDESCRIPTORW>());
    items
        .take(u32::from_le_bytes(*count) as usize)
        .enumerate()
        .filter_map(|(i, item)| {
            // SAFETY: шматок має рівно розмір структури, а в ній самі числа.
            let item: FILEDESCRIPTORW = unsafe { ptr::read_unaligned(item.as_ptr().cast()) };
            let has = |flag: i32| item.dwFlags & flag as u32 != 0;
            if has(FD_ATTRIBUTES.0) && item.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                return None;
            }
            let name = item.cFileName;
            let length = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            let size = has(FD_FILESIZE.0).then(|| u64::from(item.nFileSizeHigh) << 32 | u64::from(item.nFileSizeLow));
            Some((i as i32, safe_name(&String::from_utf16_lossy(&name[..length]))?, size))
        })
        .collect()
}

fn copy_contents(data: &IDataObject, index: i32, size: Option<u64>, out: &mut dyn Write) -> io::Result<()> {
    // SAFETY: назва формату - стала Windows.
    let id = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16 };
    let medium = get(data, &format(id, index, TYMED_ISTREAM.0 | TYMED_HGLOBAL.0))?;
    if let Some(mut bytes) = global(&medium) {
        // Windows округлює блок пам'яті догори.
        bytes.truncate(size.map_or(usize::MAX, |s| s as usize));
        return out.write_all(&bytes);
    }
    if medium.0.tymed != TYMED_ISTREAM.0 as u32 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    // SAFETY: тип даних перевірено; потік звільнить `Medium`.
    let stream = unsafe { ManuallyDrop::into_inner(ptr::read(&medium.0.u.pstm)) }.map(ManuallyDrop::new).ok_or(io::ErrorKind::InvalidData)?;
    let mut part = vec![0u8; 1 << 20];
    // SAFETY: буфер живе довше за читання. Не кожен потік можна перемотати, та вони й так стоять на початку.
    unsafe {
        let _ = stream.Seek(0, STREAM_SEEK_SET, None);
        loop {
            let mut read = 0;
            stream.Read(part.as_mut_ptr().cast(), part.len() as u32, Some(&mut read)).ok()?;
            if read == 0 {
                return Ok(());
            }
            out.write_all(&part[..(read as usize).min(part.len())])?;
        }
    }
}

/// Користувач сам передумав, наприклад не ввів пароля архіву.
fn is_cancelled(e: &io::Error) -> bool {
    let code = e.raw_os_error().map(HRESULT);
    code == Some(E_ABORT) || code == Some(ERROR_CANCELLED.to_hresult())
}

/// Усе, що кинули, як файли на диску, і повідомлення про те, чого взяти не вдалося.
fn receive(data: &IDataObject) -> (Vec<PathBuf>, Vec<String>) {
    let mut batch = Batch::new();
    let (mut files, mut errors) = (Vec::new(), Vec::new());
    let mut add = |name: &str, result: io::Result<PathBuf>| match result {
        Ok(path) => files.push(path),
        Err(e) if is_cancelled(&e) => {}
        Err(e) => errors.push(format!("{name}: {e}")),
    };
    let ready = on_disk(data);
    let temp = real_path(&std::env::temp_dir());
    for path in &ready {
        // 7-Zip видаляє свої тимчасові файли, щойно їх кинули: беремо копію.
        let name = path.file_name().and_then(|n| safe_name(&n.to_string_lossy()));
        match name.filter(|_| path.is_file() && real_path(path).starts_with(&temp)) {
            Some(name) => add(&name, File::open(path).and_then(|mut f| batch.save(&name, |out| io::copy(&mut f, out).map(drop)))),
            None => add("", Ok(path.clone())),
        }
    }
    if ready.is_empty() {
        for (index, name, size) in listed(data) {
            add(&name, batch.save(&name, |out| copy_contents(data, index, size, out)));
        }
    }
    (files, errors)
}

#[derive(Default)]
struct State {
    hovering: bool,
    files: Vec<PathBuf>,
    errors: Vec<String>,
}

#[implement(IDropTarget)]
struct Target {
    state: Arc<Mutex<State>>,
    ctx: egui::Context,
}

impl Target {
    fn hover(&self, on: bool) {
        self.state.lock().unwrap().hovering = on;
        self.ctx.request_repaint();
    }
}

fn answer(effect: *mut DROPEFFECT, accepted: bool) {
    if !effect.is_null() {
        // SAFETY: Windows дає вказівник на власну змінну.
        unsafe { *effect = if accepted { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = data.as_ref().is_some_and(has_files);
        self.hover(files);
        answer(effect, files);
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        answer(effect, self.state.lock().unwrap().hovering);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.hover(false);
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // Поки файли читаються, Windows може повернутися в наш код, тож замок не тримаємо.
        let received = data.as_ref().ok_or(Error::from(E_POINTER)).map(receive);
        let accepted = received.as_ref().is_ok_and(|(files, _)| !files.is_empty());
        if let Ok((files, errors)) = received {
            let mut state = self.state.lock().unwrap();
            state.files.extend(files);
            state.errors.extend(errors);
        }
        self.hover(false);
        answer(effect, accepted);
        Ok(())
    }
}

/// Приймає файли для одного вікна.
#[derive(Default)]
pub struct Drops(Arc<Mutex<State>>);

impl Drops {
    /// Викликає потік вікна.
    pub fn watch(ctx: &egui::Context, hwnd: isize) -> Self {
        std::thread::spawn(clean_up);
        let drops = Self::default();
        let target: IDropTarget = Target { state: drops.0.clone(), ctx: ctx.clone() }.into();
        let hwnd = HWND(hwnd as *mut _);
        // SAFETY: вікно належить цьому потоку й живе, доки працює програма.
        unsafe {
            let _ = OleInitialize(None);
            let _ = RevokeDragDrop(hwnd);
            let _ = RegisterDragDrop(hwnd, &target);
        }
        drops
    }

    /// Чи тримають файли над вікном.
    pub fn hovering(&self) -> bool {
        self.0.lock().unwrap().hovering
    }

    /// Кинуті файли й повідомлення про невдачі.
    pub fn take(&self) -> (Vec<PathBuf>, Vec<String>) {
        let mut state = self.0.lock().unwrap();
        (std::mem::take(&mut state.files), std::mem::take(&mut state.errors))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName},
        core::HSTRING,
    };
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn names_cannot_leave_the_folder() {
        for (given, wanted) in [("лист.pdf", "лист.pdf"), ("..\\..\\a.pdf", "a.pdf"), ("C:/x/a.pdf", "a.pdf"), ("a.pdf:b?.exe. ", "a.pdf_b_.exe")] {
            assert_eq!(safe_name(given).as_deref(), Some(wanted));
        }
        for bad in ["", "..", "a\\", ". ."] {
            assert_eq!(safe_name(bad), None, "{bad}");
        }
        assert!(Borrowed::new(Path::new("C:/Users/a.pdf")).is_none());
    }

    /// Кидає у приймач те саме, що дає Провідник, коли тягнуть `path`.
    fn throw(path: &Path) -> (DROPEFFECT, Vec<PathBuf>, Vec<String>) {
        let drops = Drops::default();
        let target: IDropTarget = Target { state: drops.0.clone(), ctx: egui::Context::default() }.into();
        let mut effect = DROPEFFECT_COPY;
        // SAFETY: виклики йдуть у тому порядку, у якому їх робить Windows.
        unsafe {
            let _ = OleInitialize(None);
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None).unwrap();
            let data: IDataObject = item.BindToHandler(None, &BHID_DataObject).unwrap();
            let (keys, at) = (MODIFIERKEYS_FLAGS(0), POINTL::default());
            target.DragEnter(&data, keys, at, &mut effect).unwrap();
            assert!(drops.hovering() && effect == DROPEFFECT_COPY);
            target.DragOver(keys, at, &mut effect).unwrap();
            target.Drop(&data, keys, at, &mut effect).unwrap();
        }
        assert!(!drops.hovering());
        let (files, errors) = drops.take();
        (effect, files, errors)
    }

    #[test]
    fn files_are_taken_out_of_a_zip() {
        let dir = std::env::temp_dir().join(format!("pdfws-drop-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("архів.zip");
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        for (name, data) in [("лист.pdf", &big[..]), ("папка/лист.pdf", b"1"), ("папка/ще/лист.pdf", b"2")] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();

        let (effect, files, errors) = throw(&archive.join("лист.pdf"));
        assert!(effect == DROPEFFECT_COPY && errors.is_empty() && files.len() == 1, "{files:?} {errors:?}");
        assert!(files[0].ends_with("лист.pdf") && fs::read(&files[0]).unwrap() == big);
        // Файл живе рівно стільки, скільки документ, і папки після себе не лишає.
        let borrowed = Borrowed::new(&files[0]).unwrap();
        assert_eq!(borrowed.path(), files[0]);
        drop(borrowed);
        assert!(!files[0].parent().unwrap().exists());

        // Папка з архіву: усі файли, навіть з однаковими назвами.
        let (_, files, errors) = throw(&archive.join("папка"));
        let mut inside: Vec<_> = files.iter().map(|f| fs::read(f).unwrap()).collect();
        inside.sort();
        assert!(inside == [b"1", b"2"] && errors.is_empty(), "{files:?} {errors:?}");
        files.iter().for_each(|f| discard(f));
        assert!(files.iter().all(|f| !f.exists()));

        // Тимчасовий файл архіватора зникне, тому береться копія; решта файлів лишається на своїх місцях.
        let (_, files, _) = throw(&archive);
        assert!(files.len() == 1 && files[0] != archive && Borrowed::new(&files[0]).is_some());
        let own = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"tests\fixtures\text_and_scan.pdf");
        assert_eq!(throw(&own).1, [own]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn huge_contents_are_refused() {
        let mut batch = Batch { left: 10, ..Batch::new() };
        assert!(batch.save("a", |out| out.write_all(&[0; 8])).is_ok_and(|p| fs::read(&p).unwrap().len() == 8));
        assert!(batch.save("b", |out| out.write_all(&[0; 8])).is_err());
        assert!(!batch.dir.join("b").exists());
        discard(&batch.dir.join("a"));
        assert!(!batch.dir.exists());
    }
}
