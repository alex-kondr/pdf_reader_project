//! Опис функцій `EUSignCP.dll` за офіційною настановою ІІТ
//! «Бібліотека користувача ЦСК. Підпис (ОС Microsoft Windows). Додаток А» (ЄААД.21107-13).
//!
//! Рядки бібліотеки - у CP1251, час - київський.

use kep_helper::Moment;
use libloading::os::windows::{LOAD_WITH_ALTERED_SEARCH_PATH, Library};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::Path,
};

pub type Bool = i32;
pub type Text = *const c_char;
pub type Handle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SystemTime([u16; 8]);

impl SystemTime {
    pub fn moment(self) -> Moment {
        // Третє поле - день тижня.
        let [year, month, _, day, hour, minute, second, _] = self.0;
        [year, month, day, hour, minute, second]
    }
}

#[repr(C)]
pub struct KeyMedia {
    pub kind: u32,
    pub device: u32,
    pub password: [u8; 65],
}

/// Спільний початок `EU_CERT_INFO_EX` і `EU_SIGN_INFO`.
#[repr(C)]
pub struct Person {
    pub issuer: Text,
    pub issuer_cn: Text,
    pub serial: Text,
    pub subject: Text,
    pub cn: Text,
    pub org: Text,
    pub org_unit: Text,
    pub title: Text,
    pub state: Text,
    pub locality: Text,
    pub full_name: Text,
    pub address: Text,
    pub phone: Text,
    pub email: Text,
    pub dns: Text,
    pub edrpou: Text,
    pub drfo: Text,
}

#[repr(C)]
pub struct SignInfo {
    pub filled: Bool,
    pub person: Person,
    pub has_time: Bool,
    pub is_stamp: Bool,
    pub time: SystemTime,
}

#[repr(C)]
pub struct CertOwnerInfo {
    pub filled: Bool,
    pub person: Person,
}

#[repr(C)]
pub struct CertInfo {
    pub filled: Bool,
    pub version: u32,
    pub person: Person,
    pub nbu: Text,
    pub spfm: Text,
    pub o_code: Text,
    pub ou_code: Text,
    pub user_code: Text,
    pub begin: SystemTime,
    pub end: SystemTime,
    pub has_key_times: Bool,
    pub key_begin: SystemTime,
    pub key_end: SystemTime,
    pub key_bits: u32,
    pub key: Text,
    pub key_id: Text,
    pub issuer_key_id: Text,
    pub usage: Text,
    pub ext_usages: Text,
    pub policies: Text,
    pub crl1: Text,
    pub crl2: Text,
    /// «Посилений», тобто кваліфікований сертифікат.
    pub power: Bool,
    pub subj_type: Bool,
    pub subj_ca: Bool,
    pub chain: i32,
    pub upn: Text,
    pub key_type: u32,
    pub key_usage: u32,
    pub rsa_modulus: Text,
    pub rsa_exponent: Text,
    pub ocsp: Text,
    pub issuer_access: Text,
    pub tsp: Text,
    pub has_limit: Bool,
    pub limit: u32,
    pub limit_currency: Text,
    pub subject_type: u32,
    pub subject_sub_type: u32,
    pub unzr: Text,
    pub country: Text,
    pub fingerprint: Text,
    /// Лише якщо `version` > 6.
    pub qscd: Bool,
}

#[repr(C)]
pub struct TimeInfo {
    pub version: u32,
    pub has_time: Bool,
    pub is_stamp: Bool,
    pub time: SystemTime,
    pub has_sign_stamp: Bool,
    pub sign_stamp: SystemTime,
}

pub const KEY_USAGE_SIGNATURE: u32 = 1;
pub const SIGN_DSTU_GOST: u32 = 1;
pub const SIGN_RSA: u32 = 2;
pub const SIGN_ECDSA: u32 = 3;
pub const CADES_BES: u32 = 1;
pub const CADES_T: u32 = 4;
pub const ASIC_E: u32 = 2;
pub const ASIC_CADES: u32 = 1;
const LANG_UA: u32 = 1;

macro_rules! api {
    ($($(#[$doc:meta])* $field:ident = $name:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub struct Api {
            $($(#[$doc])* pub $field: unsafe extern "system" fn($($arg),*) $(-> $ret)?,)*
            _library: Library,
        }

        impl Api {
            pub fn load(dll: &Path) -> Result<Self, String> {
                // SAFETY: офіційна бібліотека ІІТ; типи функцій узято з її настанови.
                unsafe {
                    // Сусідні бібліотеки (CSPBase, PKIFormats, KM.*) лежать у тому ж каталозі.
                    let library = Library::load_with_flags(dll, LOAD_WITH_ALTERED_SEARCH_PATH).map_err(|e| e.to_string())?;
                    Ok(Self {
                        $($field: *library.get(concat!($name, "\0").as_bytes()).map_err(|e| e.to_string())?,)*
                        _library: library,
                    })
                }
            }
        }
    };
}

type Bytes = *const u8;
type OutBytes = *mut *mut u8;
type OutLen = *mut u32;

api! {
    set_ui_mode = "EUSetUIMode": fn(Bool);
    initialize = "EUInitialize": fn() -> u32;
    error_text = "EUGetErrorLangDesc": fn(u32, u32) -> Text;
    free = "EUFreeMemory": fn(*mut u8);
    set_parameter = "EUSetRuntimeParameter": fn(Text, *const u32, u32) -> u32;
    set_settings_key = "EUSetSettingsRegPath": fn(u32, Text) -> u32;
    set_store = "EUSetFileStoreSettings": fn(Text, Bool, Bool, Bool, Bool, Bool, Bool, u32) -> u32;
    set_proxy = "EUSetProxySettings": fn(Bool, Bool, Text, Text, Text, Text, Bool) -> u32;
    set_ocsp = "EUSetOCSPSettings": fn(Bool, Bool, Text, Text) -> u32;
    set_ocsp_access_mode = "EUSetOCSPAccessInfoModeSettings": fn(Bool) -> u32;
    set_ocsp_access = "EUSetOCSPAccessInfoSettings": fn(Text, Text, Text) -> u32;
    set_tsp = "EUSetTSPSettings": fn(Bool, Text, Text) -> u32;
    set_ldap = "EUSetLDAPSettings": fn(Bool, Text, Text, Bool, Text, Text) -> u32;
    set_cmp = "EUSetCMPSettings": fn(Bool, Text, Text, Text) -> u32;
    set_mode = "EUSetModeSettings": fn(Bool) -> u32;
    /// Сам звертається до сервера статусів, незалежно від решти параметрів.
    check_by_ocsp = "EUCheckCertificateByOCSP": fn(Bytes, u32) -> u32;
    save_certificate = "EUSaveCertificate": fn(Bytes, u32) -> u32;
    save_certificates = "EUSaveCertificates": fn(Bytes, u32) -> u32;

    signs_count = "EUGetSignsCount": fn(Text, Bytes, u32, *mut u32) -> u32;
    signer_info = "EUGetSignerInfo": fn(u32, Text, Bytes, u32, *mut *mut CertInfo, OutBytes, OutLen) -> u32;
    sign_time = "EUGetSignTimeInfo": fn(u32, Text, Bytes, u32, *mut *mut TimeInfo) -> u32;
    has_data = "EUIsDataInSignedDataAvailable": fn(Text, Bytes, u32, *mut Bool) -> u32;
    signed_data = "EUGetDataFromSignedData": fn(Text, Bytes, u32, OutBytes, OutLen) -> u32;
    verify_external = "EUVerifyDataOnTimeEx": fn(Bytes, u32, u32, Text, Bytes, u32, *const SystemTime, Bool, Bool, *mut SignInfo) -> u32;
    verify_internal = "EUVerifyDataInternalOnTimeEx": fn(u32, Text, Bytes, u32, *const SystemTime, Bool, Bool, OutBytes, OutLen, *mut SignInfo) -> u32;
    free_sign_info = "EUFreeSignInfo": fn(*mut SignInfo);
    free_cert_info = "EUFreeCertificateInfoEx": fn(*mut CertInfo);
    free_time_info = "EUFreeTimeInfo": fn(*mut TimeInfo) -> u32;

    asic_count = "EUASiCGetSignsCount": fn(Bytes, u32, *mut u32) -> u32;
    asic_signer = "EUASiCGetSignerInfo": fn(u32, Bytes, u32, *mut *mut CertInfo, OutBytes, OutLen) -> u32;
    asic_time = "EUASiCGetSignTimeInfo": fn(u32, Bytes, u32, *mut *mut TimeInfo) -> u32;
    asic_references = "EUASiCGetSignReferences": fn(u32, Bytes, u32, *mut *mut c_char) -> u32;
    asic_reference = "EUASiCGetReference": fn(Bytes, u32, Text, OutBytes, OutLen) -> u32;
    asic_covered = "EUASiCIsAllContentCovered": fn(u32, Bytes, u32, *mut Bool) -> u32;
    asic_verify = "EUASiCVerifyData": fn(u32, Bytes, u32, *mut SignInfo) -> u32;

    media_kinds = "EUEnumKeyMediaTypes": fn(u32, *mut u8) -> u32;
    media_devices = "EUEnumKeyMediaDevices": fn(u32, u32, *mut u8) -> u32;
    jks_alias = "EUEnumJKSPrivateKeys": fn(Bytes, u32, u32, *mut *mut c_char) -> u32;
    jks_key = "EUGetJKSPrivateKey": fn(Bytes, u32, Text, OutBytes, OutLen, *mut u32, *mut *mut *mut u8, *mut *mut u32) -> u32;
    free_certificates_array = "EUFreeCertificatesArray": fn(u32, *mut *mut u8, *mut u32);
    key_info_media = "EUGetKeyInfo": fn(*const KeyMedia, OutBytes, OutLen) -> u32;
    key_info_binary = "EUGetKeyInfoBinary": fn(Bytes, u32, Text, OutBytes, OutLen) -> u32;
    certificates_by_key = "EUGetCertificatesByKeyInfo": fn(Bytes, u32, Text, Text, OutBytes, OutLen) -> u32;

    ctx_create = "EUCtxCreate": fn(*mut Handle) -> u32;
    ctx_read_media = "EUCtxReadPrivateKey": fn(Handle, *const KeyMedia, *mut Handle, *mut CertOwnerInfo) -> u32;
    ctx_read_binary = "EUCtxReadPrivateKeyBinary": fn(Handle, Bytes, u32, Text, *mut Handle, *mut CertOwnerInfo) -> u32;
    ctx_free_owner = "EUCtxFreeCertOwnerInfo": fn(Handle, *mut CertOwnerInfo);
    ctx_free_key = "EUCtxFreePrivateKey": fn(Handle);
    ctx_free_cert_info = "EUCtxFreeCertificateInfoEx": fn(Handle, *mut CertInfo);
    ctx_certificate = "EUCtxEnumOwnCertificates": fn(Handle, u32, *mut *mut CertInfo, OutBytes, OutLen) -> u32;
    ctx_sign = "EUCtxSignData": fn(Handle, u32, Bytes, u32, Bool, Bool, OutBytes, OutLen) -> u32;
    ctx_asic_sign = "EUCtxASiCSignData": fn(Handle, u32, u32, u32, u32, Text, *const *const u8, *const u32, OutBytes, OutLen) -> u32;
}

impl Api {
    pub fn describe(&self, code: u32) -> String {
        // SAFETY: бібліотека повертає власний сталий рядок.
        let text = unsafe { read_text((self.error_text)(code, LANG_UA)) };
        if text.is_empty() { format!("Помилка бібліотеки підпису {code}") } else { text }
    }
}

/// Символи CP1251 з кодами 0x80-0xBF; далі - «А»-«я» поспіль.
const HIGH: &str = "ЂЃ‚ѓ„…†‡€‰Љ‹ЊЌЋЏђ‘’“”•–—\u{98}™љ›њќћџ\u{A0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{AD}®Ї°±Ііґµ¶·ё№є»јЅѕї";

pub fn decode(bytes: &[u8]) -> String {
    let high: Vec<char> = HIGH.chars().collect();
    bytes
        .iter()
        .map(|b| match b {
            0..0x80 => *b as char,
            0x80..0xC0 => high[usize::from(b - 0x80)],
            _ => char::from_u32(u32::from('А') + u32::from(b - 0xC0)).unwrap_or('?'),
        })
        .collect()
}

/// `None` - у тексті є символи, яких немає в CP1251.
pub fn encode(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|c| match c {
            '\0'..='\x7F' => Some(c as u8),
            'А'..='я' => Some((u32::from(c) - u32::from('А')) as u8 + 0xC0),
            _ => HIGH.chars().position(|h| h == c).map(|i| i as u8 + 0x80),
        })
        .collect()
}

pub fn c_text(text: &str) -> Option<CString> {
    CString::new(encode(text)?).ok()
}

/// SAFETY: `text` - нуль або рядок із нулем у кінці.
pub unsafe fn read_text(text: Text) -> String {
    if text.is_null() {
        return String::new();
    }
    decode(unsafe { CStr::from_ptr(text) }.to_bytes()).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp1251_round_trip() {
        let text = "Ґанок, їжак, Єва, Ірина – №5 «Щастя» ’яЯ";
        assert_eq!(decode(&encode(text).unwrap()), text);
        assert_eq!(encode("Єі").unwrap(), [0xAA, 0xB3]);
        assert_eq!(encode("日"), None);
        assert_eq!(HIGH.chars().count(), 64);
    }

    #[test]
    fn structures_match_the_manual() {
        assert_eq!(size_of::<SystemTime>(), 16);
        #[cfg(target_pointer_width = "32")]
        {
            // Усі поля кратні 4 байтам, тож пропусків немає.
            assert_eq!(size_of::<SignInfo>(), 4 + 17 * 4 + 8 + 16);
            assert_eq!(size_of::<CertInfo>(), 55 * 4 + 4 * 16);
            assert_eq!(size_of::<TimeInfo>(), 4 * 4 + 2 * 16);
        }
    }
}
