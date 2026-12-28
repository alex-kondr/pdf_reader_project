//! Запис документа: складання сторінок, тимчасовий файл поруч і атомарна заміна.

use super::{
    OpenDocument, OpenError, SourceSet,
    ffi::{self, FileWrite, Pdfium},
    files,
    page_model::{Page, main_pages},
    stamping::Stamps,
};
use crate::stamps::Stamping;
use std::{
    ffi::{c_int, c_ulong, c_void},
    fs::File,
    io::{BufWriter, Write},
    os::windows::fs::FileExt,
    path::{Path, PathBuf},
};


/// Однаковий шлях без урахування регістру, як у Windows.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Документ, який складається для запису.
pub(super) enum Draft {
    /// Копія файлу: зберігає зміст, поля форм і властивості.
    Copy(OpenDocument),
    New(ffi::Document),
}

impl Draft {
    pub(super) fn handle(&self) -> ffi::Document {
        match self {
            Self::Copy(doc) => doc.handle,
            Self::New(handle) => *handle,
        }
    }

    pub(super) fn close(self, api: &Pdfium) {
        match self {
            Self::Copy(doc) => doc.close(api),
            // SAFETY: створено в `compose`, більше ніде не використовується.
            Self::New(handle) => unsafe { (api.FPDF_CloseDocument)(handle) },
        }
    }
}

unsafe extern "C" fn write_block(this: *mut FileWrite, data: *const c_void, size: c_ulong) -> c_int {
    // SAFETY: PDFium передає наш FileWrite і буфер із `size` байтів.
    let (this, data) = unsafe { (&mut *this, std::slice::from_raw_parts(data.cast::<u8>(), size as usize)) };
    match this.out.write_all(data) {
        Ok(()) => 1,
        Err(e) => {
            this.error = Some(e);
            0
        }
    }
}

impl SourceSet {
    /// Записує сторінки у `target`. Без `copy` документ далі живе в цьому файлі, а додані джерела закриваються.
    /// У разі помилки і файл, і відкритий документ лишаються без змін.
    pub fn save(
        &mut self,
        api: &Pdfium,
        pages: &[Page],
        target: &Path,
        copy: bool,
        stamps: Option<(&Stamping, &mut Stamps)>,
    ) -> Result<(), String> {
        let own = self.path.as_deref().is_some_and(|p| same_path(p, target));
        if own && copy {
            return Err(tr!("Цей файл зараз відкрито. Оберіть іншу назву.", "This file is open right now. Choose another name.").into());
        }
        let temporary = files::temporary(target);
        let written = match stamps {
            // Проштампована копія зберігає все, що є в документі, а не лише сторінки.
            Some((stamping, stamps)) => self
                .write(api, pages, &temporary, false)
                .and_then(|()| self.stamp(api, pages, &temporary, stamping, stamps)),
            None => self.write(api, pages, &temporary, copy),
        };
        let result = written.and_then(|()| {
            if copy {
                return replace(&temporary, target);
            }
            self.switch(api, &temporary, target, own)
        });
        if result.is_err() {
            let _ = files::remove(&temporary);
        }
        result
    }

    pub(super) fn write(&mut self, api: &Pdfium, pages: &[Page], path: &Path, copy: bool) -> Result<(), String> {
        let main = self.sources.get(&0).ok_or(tr!("Документ закрито.", "The document is closed."))?;
        if pages.iter().map(|p| p.still()).eq(main_pages(main.sizes.len()).iter().copied()) {
            let file = files::create(path).map_err(|e| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"))?;
            // Без змін - байт у байт, щоб не зламати вбудований підпис.
            copy_bytes(main.file(), main.file_size, file).map_err(|e| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"))?;
            return self.shift_or_rewrite(api, pages, path, true);
        }
        let draft = self.compose(api, pages, copy)?;
        let locked = matches!(draft, Draft::Copy(_));
        self.write_draft(api, draft, path, pages.len(), !copy)?;
        self.shift_or_rewrite(api, pages, path, locked)
    }

    /// Записує чернетку в новий файл і перевіряє, що він відкривається. `locked` - чернетка успадкувала пароль документа.
    pub(super) fn write_draft(&self, api: &Pdfium, draft: Draft, path: &Path, pages: usize, locked: bool) -> Result<(), String> {
        let file = match files::create(path) {
            Ok(file) => file,
            Err(e) => {
                draft.close(api);
                return Err(trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"));
            }
        };
        let mut out = FileWrite { version: 1, write_block, out: BufWriter::with_capacity(1 << 20, file), error: None };
        // SAFETY: `out` живе довше за виклик.
        let saved = unsafe { (api.FPDF_SaveAsCopy)(draft.handle(), &mut out, ffi::SAVE_NO_INCREMENTAL) } != 0;
        draft.close(api);
        let flushed = out.out.flush().and_then(|()| out.out.get_ref().sync_all());
        if let Some(e) = out.error.or(flushed.err()) {
            return Err(trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"));
        }
        drop(out.out);
        if !saved {
            return Err(trf!("Не вдалося записати файл: PDFium не зміг скласти документ.", "Could not write the file: PDFium could not assemble the document."));
        }
        self.check(api, path, pages, locked)
    }

    /// Оригінал замінюємо лише файлом, який справді відкривається.
    pub(super) fn check(&self, api: &Pdfium, path: &Path, pages: usize, locked: bool) -> Result<(), String> {
        let password = self.password.as_deref().filter(|_| locked);
        let check = files::open_shared(path)
            .map_err(|e| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"))
            .and_then(|f| OpenDocument::open(api, f, password).map_err(|_| trf!("Не вдалося записати файл: перевірка не пройшла.", "Could not write the file: verification failed.")))?;
        let count = check.sizes.len();
        check.close(api);
        if count == pages { Ok(()) } else { Err(trf!("Не вдалося записати файл: перевірка не пройшла.", "Could not write the file: verification failed.")) }
    }

    /// Складає сторінки. Окрема копія починається з порожнього документа, щоб не нести зайвого.
    pub(super) fn compose(&self, api: &Pdfium, pages: &[Page], copy: bool) -> Result<Draft, String> {
        let failed = || tr!("Не вдалося скласти сторінки документа.", "Could not assemble the pages of the document.").to_owned();
        let main = self.sources.get(&0).ok_or_else(failed)?;
        let draft = if copy || pages.iter().all(|p| p.source != 0) {
            // SAFETY: новий документ закриває `Draft::close`.
            Draft::New(unsafe { (api.FPDF_CreateNewDocument)() })
        } else {
            let file = main.file().try_clone().map_err(|e| e.to_string())?;
            // Без модуля форм: він міг би перемалювати поля.
            Draft::Copy(OpenDocument::open_with(api, file, self.password.as_deref(), false).map_err(|_| failed())?)
        };
        match self.arrange(api, &draft, pages) {
            Some(()) => Ok(draft),
            None => {
                draft.close(api);
                Err(failed())
            }
        }
    }

    fn arrange(&self, api: &Pdfium, draft: &Draft, pages: &[Page]) -> Option<()> {
        let handle = draft.handle();
        // Сторінки чернетки в їхньому поточному порядку.
        let mut have: Vec<Page> = Vec::with_capacity(pages.len());
        if let Draft::Copy(doc) = draft {
            let mut keep = vec![false; doc.sizes.len()];
            pages.iter().filter(|p| p.source == 0).for_each(|p| keep[p.index as usize] = true);
            for index in (0..keep.len()).rev().filter(|i| !keep[*i]) {
                unsafe { (api.FPDFPage_Delete)(handle, index as c_int) };
            }
            have.extend((0..keep.len()).filter(|i| keep[*i]).map(Page::main));
        }
        let mut import: Vec<Page> = pages.iter().filter(|p| matches!(draft, Draft::New(_)) || p.source != 0).copied().collect();
        import.sort_by_key(|p| (p.source, p.index));
        for group in import.chunk_by(|a, b| a.source == b.source) {
            let source = self.sources.get(&group[0].source)?;
            let indices: Vec<c_int> = group.iter().map(|p| p.index as c_int).collect();
            let (count, at) = (indices.len() as c_ulong, have.len() as c_int);
            // SAFETY: обидва документи відкриті, масив живе до кінця виклику.
            if unsafe { (api.FPDF_ImportPagesByIndex)(handle, source.handle, indices.as_ptr(), count, at) } == 0 {
                return None;
            }
            have.extend_from_slice(group);
        }

        let places: std::collections::HashMap<(u32, u32), c_int> =
            have.iter().enumerate().map(|(i, p)| ((p.source, p.index), i as c_int)).collect();
        let order: Vec<c_int> = pages.iter().map(|p| places.get(&(p.source, p.index)).copied()).collect::<Option<_>>()?;
        if !order.is_sorted() && unsafe { (api.FPDF_MovePages)(handle, order.as_ptr(), order.len() as c_ulong, 0) } == 0 {
            return None;
        }
        for (i, page) in pages.iter().enumerate().filter(|(_, p)| p.turn != 0) {
            // SAFETY: сторінка закривається тут же.
            unsafe {
                let loaded = (api.FPDF_LoadPage)(handle, i as c_int);
                if loaded.is_null() {
                    return None;
                }
                let turn = ((api.FPDFPage_GetRotation)(loaded).max(0) + c_int::from(page.turn)) % 4;
                (api.FPDFPage_SetRotation)(loaded, turn);
                (api.FPDF_ClosePage)(loaded);
            }
        }
        Some(())
    }

    /// Ставить готовий файл на місце й переводить на нього документ.
    fn switch(&mut self, api: &Pdfium, temporary: &Path, target: &Path, own: bool) -> Result<(), String> {
        if own && let Some(main) = self.sources.remove(&0) {
            // Власний дескриптор не дає замінити файл.
            main.close(api);
        }
        let replaced = replace(temporary, target);
        if own || replaced.is_ok() {
            let reopened = Self::open(api, target.into(), self.password.clone());
            match reopened {
                Ok(mut new) => {
                    if replaced.is_ok() {
                        let old = std::mem::replace(self, new);
                        old.close(api);
                    } else {
                        // Файл не змінився: повертаємо лише закрите джерело, правки лишаються.
                        self.sources.extend(new.sources.remove(&0).map(|d| (0, d)));
                    }
                }
                Err(e) => {
                    let text = if let OpenError::Failed(e) = e { e } else { String::new() };
                    return Err(trf!("Не вдалося знову відкрити {}. {text}", "Could not reopen {}. {text}", target.display()));
                }
            }
        }
        replaced
    }
}

pub(super) fn replace(from: &Path, to: &Path) -> Result<(), String> {
    files::rename(from, to).map_err(|e| {
        let shown = PathBuf::from(to.file_name().unwrap_or_default());
        trf!("Не вдалося записати {}: файл відкрито в іншій програмі або захищено від запису ({e}).", "Could not write {}: the file is open in another program or is write-protected ({e}).", shown.display())
    })
}

fn copy_bytes(from: &File, len: u64, to: File) -> std::io::Result<()> {
    let mut to = BufWriter::new(to);
    let mut block = vec![0; 1 << 20];
    let mut at = 0;
    while at < len {
        match from.seek_read(&mut block, at)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                to.write_all(&block[..n])?;
                at += n as u64;
            }
        }
    }
    to.flush()?;
    to.get_ref().sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{PDFIUM_TESTS, page_model::PageModel};
    use std::fs;

    fn texts(api: &Pdfium, set: &mut SourceSet) -> Vec<String> {
        let main = set.sources.get_mut(&0).unwrap();
        (0..main.sizes.len()).map(|i| main.text(api, Page::main(i)).text(0..usize::MAX).trim().to_owned()).collect()
    }

    /// PDF, де на кожній сторінці написано її власний текст.
    fn pdf(labels: &[&str]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        let mut object = |out: &mut Vec<u8>, body: String| {
            offsets.push(out.len());
            let n = offsets.len();
            out.extend(format!("{n} 0 obj\n{body}\nendobj\n").bytes());
        };
        object(&mut out, "<</Type/Catalog/Pages 2 0 R>>".into());
        let kids: String = (0..labels.len()).map(|i| format!("{} 0 R ", 4 + i * 2)).collect();
        object(&mut out, format!("<</Type/Pages/Count {}/Kids[{kids}]/MediaBox[0 0 300 500]>>", labels.len()));
        object(&mut out, "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".into());
        for (i, label) in labels.iter().enumerate() {
            object(&mut out, format!("<</Type/Page/Parent 2 0 R/Contents {} 0 R/Resources<</Font<</F 3 0 R>>>>>>", 5 + i * 2));
            let text = format!("BT /F 20 Tf 50 400 Td ({label}) Tj ET");
            object(&mut out, format!("<</Length {}>>stream\n{text}\nendstream", text.len()));
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).bytes());
        offsets.iter().for_each(|o| out.extend(format!("{o:010} 00000 n \n").bytes()));
        out.extend(format!("trailer<</Size {}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF", offsets.len() + 1).bytes());
        out
    }

    #[test]
    fn edited_document_is_saved_over_itself() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let api = Pdfium::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("libs/pdfium.dll")).unwrap();
        let dir = std::env::temp_dir().join(format!("pdfws-save-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (main, extra) = (dir.join("Основний.pdf"), dir.join("extra.pdf"));
        fs::write(&main, pdf(&["one", "two", "three", "four"])).unwrap();
        fs::write(&extra, pdf(&["x", "y"])).unwrap();

        let mut set = SourceSet::open(&api, main.clone(), None).ok().unwrap();
        let mut model = PageModel::new(set.info().sizes);
        let sources = vec![set.attach_file(&api, 1, &extra).unwrap()];
        // Доданий файл можна видалити ще до збереження.
        fs::remove_file(&extra).unwrap();
        model.insert(1, sources); // one x y two three four
        model.delete(&[3].into()); // one x y three four
        model.move_to(&[4].into(), 0); // four one x y three
        model.rotate(&[2].into(), 1);

        // Окрема копія не чіпає документ.
        let part = dir.join("part.pdf");
        set.save(&api, &[model.pages()[2], model.pages()[0]], &part, true, None).unwrap();
        let mut copy = SourceSet::open(&api, part.clone(), None).ok().unwrap();
        assert_eq!(texts(&api, &mut copy), ["x", "four"]);
        copy.close(&api);
        assert!(set.save(&api, model.pages(), &main, true, None).is_err());

        // Поки файл тримає інша програма, документ і правки мають уціліти.
        let busy = File::open(&main).unwrap();
        let blocked = std::os::windows::fs::OpenOptionsExt::share_mode(fs::OpenOptions::new().read(true), 1).open(&main).unwrap();
        drop(busy);
        assert!(set.save(&api, model.pages(), &main, false, None).is_err());
        assert_eq!(texts(&api, &mut set), ["one", "two", "three", "four"]);
        assert_eq!(set.sources.len(), 2);
        drop(blocked);

        set.save(&api, model.pages(), &main, false, None).unwrap();
        assert_eq!(texts(&api, &mut set), ["four", "one", "x", "y", "three"]);
        let sizes = set.info().sizes;
        assert_eq!((sizes[0], sizes[2]), ([300.0, 500.0], [500.0, 300.0]));
        // Вилучена сторінка не має лишитися всередині файлу.
        let bytes = fs::read(&main).unwrap();
        let starts = (0..bytes.len()).filter(|i| bytes[*i..].starts_with(b"stream\r\n"));
        let streams: Vec<String> = starts
            .map(|i| {
                let mut text = Vec::new();
                let _ = std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&bytes[i + 8..]), &mut text);
                String::from_utf8_lossy(&text).into_owned()
            })
            .collect();
        assert!(streams.iter().any(|s| s.contains("(three)")), "{streams:?}");
        assert!(!streams.iter().any(|s| s.contains("(two)")), "вилучений текст лишився у файлі: {streams:?}");
        // Файл досі захищено від змін, а сміття поруч немає.
        assert!(fs::OpenOptions::new().write(true).open(&main).is_err());
        set.close(&api);
        let mut left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["part.pdf", "Основний.pdf"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forms_survive_and_unchanged_copy_is_identical() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let api = Pdfium::load(&root.join("libs/pdfium.dll")).unwrap();
        let source = root.join("tests/fixtures/locked_form.pdf");
        let target = std::env::temp_dir().join(format!("pdfws-form-{}.pdf", std::process::id()));
        let open = || SourceSet::open(&api, source.clone(), Some("пароль1".into())).ok().unwrap();

        let mut set = open();
        set.save(&api, &main_pages(2), &target, false, None).unwrap();
        assert_eq!(fs::read(&source).unwrap(), fs::read(&target).unwrap());
        // Далі документ живе в новому файлі: переставлена форма лишається формою, пароль - паролем.
        assert!(set.path.as_deref() == Some(&*target));
        let pages = [Page::main(1), Page::main(0)];
        set.save(&api, &pages, &target, false, None).unwrap();
        assert!(set.sources[&0].form.is_some());
        assert!(set.info().sizes[0][0] > set.info().sizes[1][0]);
        let locked = SourceSet::open(&api, target.clone(), None);
        assert!(matches!(locked, Err(OpenError::Password { wrong: false })));
        set.close(&api);
        fs::remove_file(target).unwrap();
    }
}
