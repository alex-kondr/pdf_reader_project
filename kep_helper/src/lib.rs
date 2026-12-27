//! Протокол між застосунком і процесом, що тримає `EUSignCP.dll`.
//!
//! Бібліотека підпису ІІТ для Windows офіційно поширюється лише 32-бітною, а застосунок
//! 64-бітний. Тому вона живе в окремому процесі: повідомлення йдуть через stdin/stdout,
//! її збій не зачіпає відкритих документів. Пароль ключа теж іде лише цим каналом.
//!
//! Кадр: довжина JSON (u32), JSON, кількість вкладень (u32), далі кожне вкладення з довжиною (u32).

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
};
use zeroize::Zeroizing;

/// Власний розділ `HKEY_CURRENT_USER` для параметрів бібліотеки підпису.
pub const SETTINGS_KEY: &str = "Software\\PdfWorkstation.Kep";

/// Рік, місяць, день, година, хвилина, секунда за київським часом.
pub type Moment = [u16; 6];

pub type Blobs = Vec<Zeroizing<Vec<u8>>>;

/// Надавач довірчих послуг із `CAs.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Authority {
    #[serde(rename = "issuerCNs")]
    pub issuer_cns: Vec<String>,
    pub ocsp_access_point_address: String,
    pub ocsp_access_point_port: String,
    pub cmp_address: String,
    pub tsp_address: String,
    pub tsp_address_port: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Перша команда. `store` - власний каталог сертифікатів і параметрів.
    Start { library: PathBuf, store: PathBuf, authorities: Vec<Authority> },
    /// Вкладення: підпис або контейнер і, для зовнішнього підпису, оригінал.
    Verify { asic: bool, online: bool },
    /// Типи носіїв ключів і підключені пристрої.
    Media,
    /// Назви ключів у контейнері JKS; вкладення - контейнер.
    Aliases,
    /// Вкладення для файлового ключа: сам ключ, далі сертифікати, що лежать поруч.
    /// `authority` - номер надавача, у якого шукати сертифікат; `None` - у всіх.
    OpenKey { key: Key, password: Zeroizing<String>, authority: Option<usize> },
    /// Вкладення - документ. Ключ уже відкрито.
    Sign { format: Format, name: String, timestamp: bool },
    CloseKey,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Key {
    File { alias: Option<String> },
    /// Назви, а не номери: порядок типів залежить від установлених бібліотек.
    Media { kind: String, device: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    /// `Документ.pdf.p7s` із документом усередині.
    #[default]
    Enveloped,
    /// `Документ.pdf.p7s` поруч із документом.
    Detached,
    /// `Документ.asice`.
    Asic,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Done,
    /// Вкладення - файли з контейнера в порядку `names`. Порожньо, якщо підпис зовнішній.
    Verified { signers: Vec<Signer>, names: Vec<String> },
    /// У підписі немає даних: потрібен файл-оригінал.
    OriginalNeeded,
    Media(Vec<(String, Vec<String>)>),
    Aliases(Vec<String>),
    /// Власник відкритого ключа.
    Owner(Box<Signer>),
    /// Вкладення - підписаний файл.
    Signed,
    Failed(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Trouble {
    /// Невірний пароль або пошкоджений ключ.
    Password,
    /// Сертифікат ключа не знайдено.
    Certificate,
    /// Сервер позначок часу не відповів.
    Timestamp,
    /// Файл не є підписом або пошкоджений.
    Format,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub trouble: Trouble,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Valid,
    /// Підпис прочитано, але перевірити його до кінця не вдалося.
    #[default]
    Unconfirmed,
    Invalid,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeSource {
    #[default]
    None,
    /// Годинник комп'ютера, на якому підписували.
    Local,
    /// Позначка часу від TSP-сервера.
    Tsp,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Signer {
    pub status: Status,
    /// Пояснення, якщо статус не `Valid`.
    pub note: String,
    pub name: String,
    pub organization: String,
    pub unit: String,
    pub title: String,
    /// РНОКПП.
    pub drfo: String,
    pub edrpou: String,
    pub issuer: String,
    pub serial: String,
    pub valid_from: Moment,
    pub valid_to: Moment,
    pub time: Option<Moment>,
    pub time_source: TimeSource,
    /// Сертифікат кваліфікований.
    pub qualified: bool,
    /// Ключ зберігається в захищеному носії.
    pub protected_key: bool,
    /// Підпис охоплює не всі файли контейнера.
    pub partial: bool,
}

/// Більше 32-бітному процесу однаково не обробити.
const LIMIT: u32 = 700 << 20;

pub fn send(out: &mut impl Write, message: &impl Serialize, blobs: &[&[u8]]) -> io::Result<()> {
    let json = Zeroizing::new(serde_json::to_vec(message)?);
    let len = |n: usize| {
        u32::try_from(n).ok().filter(|n| *n <= LIMIT).map(u32::to_le_bytes).ok_or(io::ErrorKind::FileTooLarge)
    };
    let sizes: Vec<[u8; 4]> = blobs.iter().map(|b| len(b.len())).collect::<Result<_, _>>()?;
    out.write_all(&len(json.len())?)?;
    out.write_all(&json)?;
    out.write_all(&len(blobs.len())?)?;
    for (size, blob) in sizes.iter().zip(blobs) {
        out.write_all(size)?;
        out.write_all(blob)?;
    }
    out.flush()
}

pub fn receive<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<(T, Blobs)> {
    fn len(input: &mut impl Read) -> io::Result<usize> {
        let mut bytes = [0; 4];
        input.read_exact(&mut bytes)?;
        let n = u32::from_le_bytes(bytes);
        if n > LIMIT { Err(io::ErrorKind::InvalidData.into()) } else { Ok(n as usize) }
    }
    fn block(input: &mut impl Read) -> io::Result<Zeroizing<Vec<u8>>> {
        let mut bytes = Zeroizing::new(vec![0; len(input)?]);
        input.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    let json = block(input)?;
    let count = len(input)?;
    let blobs = (0..count).map(|_| block(input)).collect::<io::Result<_>>()?;
    Ok((serde_json::from_slice(&json)?, blobs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut wire = Vec::new();
        send(&mut wire, &Request::Verify { asic: true, online: false }, &[b"abc", b""]).unwrap();
        send(&mut wire, &Response::Aliases(vec!["ключ".into()]), &[]).unwrap();
        let mut input = &wire[..];
        let (request, blobs) = receive::<Request>(&mut input).unwrap();
        assert!(matches!(request, Request::Verify { asic: true, online: false }));
        assert_eq!(blobs.iter().map(|b| b.len()).collect::<Vec<_>>(), [3, 0]);
        let (response, _) = receive::<Response>(&mut input).unwrap();
        assert!(matches!(response, Response::Aliases(names) if names == ["ключ"]));
        assert!(receive::<Response>(&mut input).is_err());
        // Зіпсована довжина не призводить до величезного виділення пам'яті.
        assert!(receive::<Response>(&mut &[0xFF; 16][..]).is_err());
    }
}
