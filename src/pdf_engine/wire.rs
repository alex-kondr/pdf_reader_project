//! Мова, якою застосунок розмовляє з процесом рушія: кадри `довжина + postcard` у двох каналах.
//!
//! Процес рушія читає ворожі файли, тому все, що він надсилає, застосунок перевіряє.

use super::{
    DocId, EngineEvent, Mode, Part, RenderRequest, ScanPage, Snapshot, Source,
    files::{Answer, Ask},
    page_model::{Page, Pages},
    print::{Drawing, Print},
    shrink,
    stamping::{Badge, StampReply, StampRequest},
};
use crate::{lang::Language, stamps::Stamping};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, RawHandle},
    path::PathBuf,
};
use windows::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE},
    System::Threading::GetCurrentProcess,
};

/// Більшого кадру не буває: сторінка для OCR займає до 100 МБ.
const MAX_FRAME: usize = 1 << 30;

/// Відкритий файл, уже переданий іншому процесу.
#[derive(Debug, Serialize, Deserialize)]
pub struct Handed(u64);

impl Handed {
    /// Дублює дескриптор у процес `target`.
    pub fn new(file: &File, target: HANDLE) -> io::Result<Self> {
        let mut out = HANDLE::default();
        // SAFETY: обидва процеси й файл відкриті.
        unsafe {
            let from = HANDLE(file.as_raw_handle());
            DuplicateHandle(GetCurrentProcess(), from, target, &mut out, 0, false, DUPLICATE_SAME_ACCESS).map_err(io::Error::from)?;
        }
        Ok(Self(out.0 as u64))
    }

    /// Викликає лише отримувач, і лише раз: далі дескриптором володіє `File`.
    pub fn take(self) -> File {
        // SAFETY: дескриптор створено для цього процесу й більше ніким не використовується.
        unsafe { File::from_raw_handle(self.0 as RawHandle) }
    }
}

/// Доданий файл: номер джерела, назва для повідомлень і він сам.
pub type Extra = (u32, String, Result<Handed, String>);

/// Застосунок → рушій.
#[derive(Serialize, Deserialize)]
pub enum Order {
    /// Завжди перше. `rendered` - скільки зображень застосунок уже отримав, `owner` - його номер процесу.
    Start { dll: PathBuf, stamps: PathBuf, owner: u32, rendered: u64, language: Language },
    /// `extra` не порожнє, лише коли документ відновлюють після збою.
    Open { id: DocId, path: Option<PathBuf>, password: Option<String>, main: Result<Handed, String>, extra: Vec<Extra>, check: bool },
    Attach { id: DocId, token: u64, files: Vec<Extra> },
    Save { id: DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping> },
    Export { id: DocId, pages: Pages, target: PathBuf, badge: Option<Badge> },
    Clean { from: Handed, to: Handed },
    Stamp(StampRequest),
    Close { id: DocId },
    LookUp { id: DocId, page: Page, token: u64, picture: Option<ScanPage>, thorough: bool },
    Extract { id: DocId, pages: Pages, source: Source, token: u64, mode: Mode },
    Shrink { id: DocId, token: u64, request: shrink::Request },
    Draw(Drawing),
    /// Завдання не вдалося підготувати: рушій лише повертає відмову, коли до нього дійде черга.
    Refuse(String),
    Stop,
    /// Далі - поза чергою.
    Wanted { seen: u64, wanted: Vec<RenderRequest> },
    Cancel { token: u64 },
    Speak(Language),
    Answer(Answer),
}

/// Над чим рушій працює: якщо він аварійно завершиться, винне саме це.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Doing {
    Order(u64),
    Render(RenderRequest),
    Check(DocId),
}

/// Рушій → застосунок. Числа - номери завдань.
#[derive(Serialize, Deserialize)]
pub enum Report {
    Ready(Result<(), String>),
    Doing(Doing),
    Event(EngineEvent),
    Exported(u64, Result<(), String>),
    Cleaned(u64, Result<(), String>),
    Drawn(u64, Option<Print>),
    Refused(u64, String),
    /// Активний вміст документа вже перевірено.
    Checked(DocId),
    /// Завдання виконано, відповідей на нього більше не буде.
    Done(u64),
    Ask(Ask),
}

pub fn frame(message: &impl Serialize) -> io::Result<Vec<u8>> {
    let length = postcard::experimental::serialized_size(message).map_err(io::Error::other)?;
    if length > MAX_FRAME {
        return Err(io::Error::other("завелике повідомлення"));
    }
    let mut data = Vec::with_capacity(4 + length);
    data.extend([0; 4]);
    let mut data = postcard::to_extend(message, data).map_err(io::Error::other)?;
    data[..4].copy_from_slice(&(length as u32).to_le_bytes());
    Ok(data)
}

pub fn write(out: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    out.write_all(&frame(message)?)?;
    out.flush()
}

pub fn read<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<T> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::other("завелике повідомлення"));
    }
    // Обіцяній довжині віримо лише до межі, далі пам'ять росте разом із даними.
    let mut data = Vec::with_capacity(length.min(64 << 20));
    if input.take(length as u64).read_to_end(&mut data)? < length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    postcard::from_bytes(&data).map_err(io::Error::other)
}

fn fits(size: [u32; 2], rgba: &[u8]) -> bool {
    size[0] as usize * size[1] as usize * 4 == rgba.len()
}

fn sane(sizes: &[[f32; 2]]) -> bool {
    sizes.iter().flatten().all(|v| (1.0..1e6).contains(v))
}

fn whole(image: &Snapshot) -> bool {
    fits(image.size, &image.rgba)
}

/// Чи не зламають дані події сам застосунок: розміри зображень, довжини масивів, числа.
pub fn is_valid(event: &EngineEvent) -> bool {
    match event {
        EngineEvent::Opened { info, .. } | EngineEvent::Saved { info: Some(info), .. } => sane(&info.sizes),
        EngineEvent::Attached { sources, .. } => sources.iter().all(|(_, sizes)| sane(sizes)),
        EngineEvent::Rendered(image) => {
            image.rgba.is_empty() || fits([image.request.crop[2], image.request.crop[3]], &image.rgba)
        }
        EngineEvent::Searchable { text, links, .. } => text.is_valid() && links.iter().flat_map(|l| l.rect).all(f32::is_finite),
        EngineEvent::Extracted(e) => e.parts.iter().all(|p| match p {
            Part::Text(_) => true,
            Part::Image(image) => whole(image),
        }),
        EngineEvent::Pictured { image, size, .. } => image.as_ref().is_none_or(whole) && sane(&[*size]),
        EngineEvent::Stamp(StampReply::Look { picture: Ok(Some(p)), .. } | StampReply::Badge(Ok(p))) => {
            fits(p.size, &p.rgba) && p.rect.iter().all(|v| v.is_finite()) && p.empty.is_finite()
        }
        EngineEvent::Stamp(StampReply::Standing { stamps, turn, .. }) => {
            *turn < 4 && stamps.iter().all(|s| s.number > 0 && fits(s.size, &s.rgba) && s.rect.iter().all(|v| v.is_finite()))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::RenderedImage;

    #[test]
    fn frames_are_checked() {
        let request = RenderRequest { doc: "d".into(), page: Page::main(3), full: [40, 30], crop: [0, 0, 2, 1], thumb: true };
        let image = |bytes| EngineEvent::Rendered(RenderedImage { request: request.clone(), rgba: vec![7; bytes] });
        let data = frame(&Report::Event(image(8))).unwrap();
        let Report::Event(back) = read(&mut &data[..]).unwrap() else { panic!() };
        let EngineEvent::Rendered(got) = &back else { panic!() };
        assert!(got.request == request && got.rgba == [7; 8] && is_valid(&back));
        // Зображення іншого розміру зламало б застосунок.
        assert!(!is_valid(&image(7)));
        // Обірваний кадр і велетенська довжина - помилка, а не паніка.
        assert!(read::<Report>(&mut &data[..data.len() - 1]).is_err());
        assert!(read::<Report>(&mut &[0xff; 64][..]).is_err());
    }
}
