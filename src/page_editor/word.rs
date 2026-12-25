//! Прихований Microsoft Word через COM (`IDispatch`): точне перетворення `.docx`/`.doc`/`.rtf` на PDF.

use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::System::{
        Com::{
            CLSCTX_LOCAL_SERVER, CLSIDFromProgID, CoCreateInstance, DISPATCH_FLAGS, DISPATCH_METHOD,
            DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO, IDispatch,
        },
        Ole::DISPID_PROPERTYPUT,
        Variant::VARIANT,
    },
    core::{BSTR, Error, GUID, HRESULT, HSTRING, PCWSTR},
};

/// Word зайнятий (ще запускається): виклик треба повторити.
const BUSY: [HRESULT; 2] = [HRESULT(0x8001_0001_u32 as i32), HRESULT(0x8001_010A_u32 as i32)];
const BUSY_LIMIT: Duration = Duration::from_secs(30);
const EXPORT_PDF: i32 = 17;
/// msoAutomationSecurityForceDisable: макроси чужих документів не виконуються.
const DISABLE_MACROS: i32 = 3;

struct Object(IDispatch);

impl Object {
    fn invoke(&self, name: &str, flags: DISPATCH_FLAGS, args: Vec<VARIANT>) -> Result<VARIANT, String> {
        let started = Instant::now();
        loop {
            match self.try_invoke(name, flags, &args) {
                Err((e, _)) if BUSY.contains(&e.code()) && started.elapsed() < BUSY_LIMIT => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err((e, text)) => {
                    let text = if text.is_empty() { e.message() } else { text };
                    return Err(format!("Word: {}", text.trim()));
                }
                Ok(value) => return Ok(value),
            }
        }
    }

    fn try_invoke(&self, name: &str, flags: DISPATCH_FLAGS, args: &[VARIANT]) -> Result<VARIANT, (Error, String)> {
        let wide = HSTRING::from(name);
        let mut id = 0;
        // COM передає аргументи у зворотному порядку.
        let mut args: Vec<VARIANT> = args.iter().rev().cloned().collect();
        let mut put = DISPID_PROPERTYPUT;
        let mut params = DISPPARAMS { rgvarg: args.as_mut_ptr(), cArgs: args.len() as u32, ..Default::default() };
        if flags == DISPATCH_PROPERTYPUT {
            (params.rgdispidNamedArgs, params.cNamedArgs) = (&raw mut put, 1);
        }
        let (mut result, mut info) = (VARIANT::default(), EXCEPINFO::default());
        // SAFETY: усі вказівники ведуть на локальні змінні, що живуть до кінця виклику.
        unsafe {
            self.0
                .GetIDsOfNames(&GUID::zeroed(), &PCWSTR(wide.as_ptr()), 1, 0, &mut id)
                .and_then(|()| {
                    let (result, info) = (Some(&raw mut result), Some(&raw mut info));
                    self.0.Invoke(id, &GUID::zeroed(), 0, flags, &params, result, info, None)
                })
                .map_err(|e| (e, String::from_utf16_lossy(&std::mem::ManuallyDrop::into_inner(info.bstrDescription))))?;
        }
        Ok(result)
    }

    fn get(&self, name: &str) -> Result<Object, String> {
        object(&self.invoke(name, DISPATCH_PROPERTYGET, vec![])?)
    }

    fn set(&self, name: &str, value: impl Into<VARIANT>) -> Result<(), String> {
        self.invoke(name, DISPATCH_PROPERTYPUT, vec![value.into()]).map(drop)
    }

    fn call(&self, name: &str, args: Vec<VARIANT>) -> Result<VARIANT, String> {
        self.invoke(name, DISPATCH_METHOD, args)
    }
}

fn object(value: &VARIANT) -> Result<Object, String> {
    IDispatch::try_from(value).map(Object).map_err(|e| format!("Word: {}", e.message()))
}

fn text(path: &Path) -> VARIANT {
    BSTR::from(path.to_string_lossy().as_ref()).into()
}

pub struct Word(Object);

impl Word {
    /// Окремий прихований екземпляр: вікна Word, відкриті користувачем, не зачіпаються.
    pub fn start() -> Result<Self, String> {
        // SAFETY: COM потоку вже ініціалізовано (`converters::Service`).
        let app: IDispatch = unsafe {
            CLSIDFromProgID(&HSTRING::from("Word.Application"))
                .and_then(|id| CoCreateInstance(&id, None, CLSCTX_LOCAL_SERVER))
                .map_err(|e| e.message())?
        };
        let word = Self(Object(app));
        word.0.set("Visible", false)?;
        word.0.set("DisplayAlerts", 0i32)?;
        word.0.set("AutomationSecurity", DISABLE_MACROS)?;
        Ok(word)
    }

    pub fn export_pdf(&self, source: &Path, output: &Path) -> Result<(), String> {
        let (no, yes) = (|| VARIANT::from(false), || VARIANT::from(true));
        // FileName, ConfirmConversions, ReadOnly, AddToRecentFiles, PasswordDocument.
        // Завідомо хибний пароль: захищений файл дасть помилку, а не невидиме вікно з питанням.
        let args = vec![text(source), no(), yes(), no(), BSTR::from("\u{1}").into()];
        let document = object(&self.0.get("Documents")?.call("Open", args)?)?;
        let exported = document.call("ExportAsFixedFormat", vec![text(output), EXPORT_PDF.into()]);
        let _ = document.call("Close", vec![no()]);
        exported.map(drop)
    }
}

impl Drop for Word {
    fn drop(&mut self) {
        let _ = self.0.call("Quit", vec![VARIANT::from(false)]);
    }
}
