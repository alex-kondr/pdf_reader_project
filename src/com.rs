//! Мінімальна обгортка `IDispatch` для програм і служб Windows із COM-автоматизацією.

use std::{
    fmt,
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::DISP_E_EXCEPTION,
        System::{
            Com::{
                CLSCTX, CLSIDFromProgID, CoCreateInstance, DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET,
                DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO, IDispatch,
            },
            Ole::DISPID_PROPERTYPUT,
            Variant::VARIANT,
        },
    },
    core::{BSTR, Error, GUID, HRESULT, HSTRING, PCWSTR},
};

/// Програма зайнята (ще запускається): виклик треба повторити.
const BUSY: [HRESULT; 2] = [HRESULT(0x8001_0001_u32 as i32), HRESULT(0x8001_010A_u32 as i32)];
const BUSY_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct ComError {
    pub code: HRESULT,
    text: String,
}

impl fmt::Display for ComError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.text.trim())
    }
}

impl From<Error> for ComError {
    fn from(e: Error) -> Self {
        Self { code: e.code(), text: e.message() }
    }
}

pub struct Object(IDispatch);

impl Object {
    /// COM потоку має бути вже ініціалізовано.
    pub fn create(program: &str, context: CLSCTX) -> Result<Self, ComError> {
        // SAFETY: звичайне створення COM-об'єкта за назвою.
        let object = unsafe { CLSIDFromProgID(&HSTRING::from(program)).and_then(|id| CoCreateInstance(&id, None, context))? };
        Ok(Self(object))
    }

    fn invoke(&self, name: &str, flags: DISPATCH_FLAGS, args: Vec<VARIANT>) -> Result<VARIANT, ComError> {
        let started = Instant::now();
        loop {
            match self.try_invoke(name, flags, &args) {
                Err(e) if BUSY.contains(&e.code) && started.elapsed() < BUSY_LIMIT => {
                    thread::sleep(Duration::from_millis(100));
                }
                result => return result,
            }
        }
    }

    fn try_invoke(&self, name: &str, flags: DISPATCH_FLAGS, args: &[VARIANT]) -> Result<VARIANT, ComError> {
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
        let done = unsafe {
            self.0.GetIDsOfNames(&GUID::zeroed(), &PCWSTR(wide.as_ptr()), 1, 0, &mut id).and_then(|()| {
                let (result, info) = (Some(&raw mut result), Some(&raw mut info));
                self.0.Invoke(id, &GUID::zeroed(), 0, flags, &params, result, info, None)
            })
        };
        match done {
            Ok(()) => Ok(result),
            Err(e) => {
                let own = String::from_utf16_lossy(&std::mem::ManuallyDrop::into_inner(info.bstrDescription));
                // Справжню причину сервер кладе у `scode`.
                let code = if e.code() == DISP_E_EXCEPTION && info.scode != 0 { HRESULT(info.scode) } else { e.code() };
                let text = if own.trim().is_empty() { code.message() } else { own };
                Err(ComError { code, text })
            }
        }
    }

    pub fn value(&self, name: &str) -> Result<VARIANT, ComError> {
        self.invoke(name, DISPATCH_PROPERTYGET, vec![])
    }

    pub fn get(&self, name: &str) -> Result<Object, ComError> {
        object(&self.value(name)?)
    }

    /// Елемент колекції: `Item(index)`.
    pub fn item(&self, index: impl Into<VARIANT>) -> Result<Object, ComError> {
        object(&self.invoke("Item", DISPATCH_PROPERTYGET | DISPATCH_METHOD, vec![index.into()])?)
    }

    pub fn set(&self, name: &str, value: impl Into<VARIANT>) -> Result<(), ComError> {
        self.invoke(name, DISPATCH_PROPERTYPUT, vec![value.into()]).map(drop)
    }

    pub fn call(&self, name: &str, args: Vec<VARIANT>) -> Result<VARIANT, ComError> {
        self.invoke(name, DISPATCH_METHOD, args)
    }
}

pub fn object(value: &VARIANT) -> Result<Object, ComError> {
    Ok(Object(IDispatch::try_from(value)?))
}

pub fn text(value: &str) -> VARIANT {
    BSTR::from(value).into()
}
