//! Прихований Microsoft Word через COM (`IDispatch`): точне перетворення `.docx`/`.doc`/`.rtf` на PDF.

use crate::com::{ComError, Object, object, text};
use std::path::Path;
use windows::Win32::System::{Com::CLSCTX_LOCAL_SERVER, Variant::VARIANT};

const EXPORT_PDF: i32 = 17;
/// msoAutomationSecurityForceDisable: макроси чужих документів не виконуються.
const DISABLE_MACROS: i32 = 3;

pub struct Word(Object);

impl Word {
    /// Окремий прихований екземпляр: вікна Word, відкриті користувачем, не зачіпаються.
    pub fn start() -> Result<Self, String> {
        let app = Object::create("Word.Application", CLSCTX_LOCAL_SERVER).map_err(|e| e.to_string())?;
        let word = Self(app);
        let set = || {
            word.0.set("Visible", false)?;
            word.0.set("DisplayAlerts", 0i32)?;
            word.0.set("AutomationSecurity", DISABLE_MACROS)
        };
        set().map_err(named)?;
        Ok(word)
    }

    pub fn export_pdf(&self, source: &Path, output: &Path) -> Result<(), String> {
        self.export(&source.to_string_lossy(), &output.to_string_lossy()).map_err(named)
    }

    fn export(&self, source: &str, output: &str) -> Result<(), ComError> {
        let (no, yes) = (|| VARIANT::from(false), || VARIANT::from(true));
        // FileName, ConfirmConversions, ReadOnly, AddToRecentFiles, PasswordDocument.
        // Завідомо хибний пароль: захищений файл дасть помилку, а не невидиме вікно з питанням.
        let args = vec![text(source), no(), yes(), no(), text("\u{1}")];
        let document = object(&self.0.get("Documents")?.call("Open", args)?)?;
        let exported = document.call("ExportAsFixedFormat", vec![text(output), EXPORT_PDF.into()]);
        let _ = document.call("Close", vec![no()]);
        exported.map(drop)
    }
}

fn named(e: ComError) -> String {
    format!("Word: {e}")
}

impl Drop for Word {
    fn drop(&mut self) {
        let _ = self.0.call("Quit", vec![VARIANT::from(false)]);
    }
}
