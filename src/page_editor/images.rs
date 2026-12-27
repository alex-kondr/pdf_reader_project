//! Зображення -> PDF: кожен кадр вписано в аркуш А4. JPEG вкладається без перекодування.

use flate2::{Compression, write::ZlibEncoder};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat1bppIndexed,
            GUID_WICPixelFormat8bppGray, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormatBlackWhite,
            IWICBitmapFrameDecode, IWICImagingFactory, WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, StructuredStorage::PROPVARIANT},
    },
    core::{HSTRING, w},
};

const A4: [f32; 2] = [595.28, 841.89];
const JPEG_QUALITY: u8 = 92;

/// Зображення, готове для потоку PDF.
struct Picture {
    width: u32,
    height: u32,
    /// Тег EXIF: 1 - без змін, 2..8 - повороти й віддзеркалення.
    orientation: u16,
    color_space: &'static str,
    bits: u8,
    filter: &'static str,
    data: Vec<u8>,
}

pub fn to_pdf(source: &Path, output: &Path) -> Result<(), String> {
    let decode = |e: windows::core::Error| trf!("не вдалося прочитати зображення ({}).", "could not read the image ({}).", e.message().trim());
    // SAFETY: COM потоку ініціалізовано, усі об'єкти живуть у межах функції.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(decode)?;
        let name = HSTRING::from(source.as_os_str());
        let decoder = factory
            .CreateDecoderFromFilename(&name, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .map_err(decode)?;
        let count = decoder.GetFrameCount().map_err(decode)?;
        let jpeg = decoder.GetContainerFormat().map_err(decode)? == GUID_ContainerFormatJpeg;
        let mut pdf = File::create_new(output).and_then(Writer::new).map_err(|e| e.to_string())?;
        for i in 0..count {
            let frame = decoder.GetFrame(i).map_err(decode)?;
            let original = if jpeg { std::fs::read(source).ok() } else { None };
            let mut picture = match original.and_then(embedded) {
                Some(p) => p,
                None => pixels(&frame).map_err(decode)?,
            };
            picture.orientation = orientation(&frame, jpeg);
            pdf.page(&picture, place(picture.width, picture.height, picture.orientation)).map_err(|e| e.to_string())?;
        }
        pdf.finish().map_err(|e| e.to_string())
    }
}

/// JPEG, який можна вкласти без перекодування.
fn embedded(data: Vec<u8>) -> Option<Picture> {
    let (width, height, color_space) = jpeg_info(&data)?;
    Some(Picture { width, height, orientation: 1, color_space, bits: 8, filter: "DCTDecode", data })
}

/// Складає скани в один PDF. Розмір аркуша - справжній, за роздільністю скану.
/// `look` отримує номер сторінки, її сірі точки, ширину рядка й роздільність.
pub fn scans_to_pdf(
    files: &[PathBuf],
    output: &Path,
    dpi: f32,
    mut look: impl FnMut(usize, &[u8], usize, f32),
) -> Result<(), String> {
    let decode = |e: windows::core::Error| e.message().trim().to_owned();
    let mut pdf = File::create_new(output).and_then(Writer::new).map_err(|e| e.to_string())?;
    // SAFETY: COM потоку ініціалізовано, усі об'єкти живуть у межах функції.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(decode)?;
        for (i, file) in files.iter().enumerate() {
            let name = HSTRING::from(file.as_os_str());
            let decoder = factory
                .CreateDecoderFromFilename(&name, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .map_err(decode)?;
            let frame = decoder.GetFrame(0).map_err(decode)?;
            let jpeg = decoder.GetContainerFormat().map_err(decode)? == GUID_ContainerFormatJpeg;
            let picture = match if jpeg { std::fs::read(file).ok() } else { None }.and_then(embedded) {
                Some(p) => p,
                None => pixels(&frame).map_err(decode)?,
            };
            let (mut dx, mut dy) = (0.0, 0.0);
            let _ = frame.GetResolution(&mut dx, &mut dy);
            let real = scan_dpi(picture.width, dx as f32, dpi);
            let mut gray = vec![0; picture.width as usize * picture.height as usize];
            WICConvertBitmapSource(&GUID_WICPixelFormat8bppGray, &frame)
                .and_then(|g| g.CopyPixels(std::ptr::null(), picture.width, &mut gray))
                .map_err(decode)?;
            look(i, &gray, picture.width as usize, real);
            let page = [picture.width, picture.height].map(|v| v as f32 * 72.0 / real);
            pdf.page(&picture, (page, [page[0], 0.0, 0.0, page[1], 0.0, 0.0])).map_err(|e| e.to_string())?;
        }
    }
    pdf.finish().map_err(|e| e.to_string())
}

/// Роздільність із файлу, якщо з нею аркуш має правдоподібну ширину; інакше та, яку замовляли.
fn scan_dpi(width: u32, stated: f32, asked: f32) -> f32 {
    let inches = width as f32 / stated;
    if (1.0..13.0).contains(&inches) { stated } else { asked }
}

/// SAFETY: `frame` має бути дійсним об'єктом WIC.
unsafe fn orientation(frame: &IWICBitmapFrameDecode, jpeg: bool) -> u16 {
    let query = if jpeg { w!("/app1/ifd/{ushort=274}") } else { w!("/ifd/{ushort=274}") };
    let mut value = PROPVARIANT::default();
    unsafe { frame.GetMetadataQueryReader().and_then(|r| r.GetMetadataByName(query, &mut value)) }
        .ok()
        .and_then(|()| u16::try_from(&value).ok())
        .filter(|v| (1..=8).contains(v))
        .unwrap_or(1)
}

/// SAFETY: `frame` має бути дійсним об'єктом WIC.
unsafe fn pixels(frame: &IWICBitmapFrameDecode) -> windows::core::Result<Picture> {
    let (mut width, mut height) = (0, 0);
    // SAFETY: буфер має рівно stride * height байтів.
    let read = |format, stride: usize, height: u32| unsafe {
        let mut data = vec![0; stride * height as usize];
        WICConvertBitmapSource(format, frame)?.CopyPixels(std::ptr::null(), stride as u32, &mut data)?;
        windows::core::Result::Ok(data)
    };
    let format = unsafe {
        frame.GetSize(&mut width, &mut height)?;
        frame.GetPixelFormat()?
    };
    let w = width as usize;
    let picture = |color_space, bits, filter, data| Picture { width, height, orientation: 1, color_space, bits, filter, data };
    if format == GUID_WICPixelFormatBlackWhite || format == GUID_WICPixelFormat1bppIndexed {
        let data = read(&GUID_WICPixelFormatBlackWhite, w.div_ceil(8), height)?;
        return Ok(picture("DeviceGray", 1, "FlateDecode", deflate(&data)));
    }
    let gray = format == GUID_WICPixelFormat8bppGray;
    let data = if gray {
        read(&GUID_WICPixelFormat8bppGray, w, height)?
    } else {
        // Прозоре стає білим, як папір.
        let bgra = read(&GUID_WICPixelFormat32bppBGRA, w * 4, height)?;
        let over_white = |v: u8, a: u8| ((u32::from(v) * u32::from(a) + 255 * (255 - u32::from(a))) / 255) as u8;
        bgra.as_chunks::<4>().0.iter().flat_map(|[b, g, r, a]| [*r, *g, *b].map(|v| over_white(v, *a))).collect()
    };
    let color_space = if gray { "DeviceGray" } else { "DeviceRGB" };
    let packed = deflate(&data);
    // Скріншоти стискаються без втрат, а фотографії - ні: для них JPEG у кілька разів менший.
    if packed.len() * 3 > data.len()
        && let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height))
    {
        let mut jpeg = Vec::new();
        let color = if gray { jpeg_encoder::ColorType::Luma } else { jpeg_encoder::ColorType::Rgb };
        if jpeg_encoder::Encoder::new(&mut jpeg, JPEG_QUALITY).encode(&data, w, h, color).is_ok() {
            return Ok(picture(color_space, 8, "DCTDecode", jpeg));
        }
    }
    Ok(picture(color_space, 8, "FlateDecode", packed))
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut out = ZlibEncoder::new(Vec::new(), Compression::default());
    // Запис у Vec не може не вдатися.
    let _ = out.write_all(data);
    out.finish().unwrap_or_default()
}

/// Розмір і колір JPEG, який PDF може показати як є. CMYK і рідкісні різновиди декодуються.
fn jpeg_info(data: &[u8]) -> Option<(u32, u32, &'static str)> {
    let mut at = 2;
    loop {
        let [0xFF, marker, a, b] = *data.get(at..at + 4)?.as_array()? else { return None };
        match marker {
            0xFF => at += 1,
            0xC0..=0xC2 => {
                let [8, h1, h2, w1, w2, components] = *data.get(at + 4..at + 10)?.as_array()? else { return None };
                let color = match components {
                    1 => "DeviceGray",
                    3 => "DeviceRGB",
                    _ => return None,
                };
                let size = |a, b| Some(u32::from(u16::from_be_bytes([a, b]))).filter(|v| *v > 0);
                return Some((size(w1, w2)?, size(h1, h2)?, color));
            }
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xD9 | 0xDA => return None,
            _ => at += 2 + usize::from(u16::from_be_bytes([a, b])),
        }
    }
}

/// Аркуш і матриця `cm`, що вписує зображення по центру без спотворення.
/// Дрібне зображення не розтягується понад 1 пункт на піксель.
fn place(width: u32, height: u32, orientation: u16) -> ([f32; 2], [f32; 6]) {
    let turned = orientation >= 5;
    let (iw, ih) = if turned { (height as f32, width as f32) } else { (width as f32, height as f32) };
    let page = if iw > ih { [A4[1], A4[0]] } else { A4 };
    let scale = (page[0] / iw).min(page[1] / ih).min(1.0);
    let (w, h) = (iw * scale, ih * scale);
    let (x, y) = ((page[0] - w) / 2.0, (page[1] - h) / 2.0);
    let matrix = match orientation {
        2 => [-w, 0.0, 0.0, h, x + w, y],
        3 => [-w, 0.0, 0.0, -h, x + w, y + h],
        4 => [w, 0.0, 0.0, -h, x, y + h],
        5 => [0.0, -h, -w, 0.0, x + w, y + h],
        6 => [0.0, -h, w, 0.0, x, y + h],
        7 => [0.0, h, w, 0.0, x, y],
        8 => [0.0, h, -w, 0.0, x + w, y],
        _ => [w, 0.0, 0.0, h, x, y],
    };
    (page, matrix)
}

/// Мінімальний PDF: сторінки з одним зображенням. Пише одразу у файл, щоб довгий TIFF не лежав у пам'яті.
struct Writer {
    out: BufWriter<File>,
    position: usize,
    offsets: Vec<usize>,
}

/// Об'єкти 1 і 2 - каталог і дерево сторінок; далі по три на сторінку.
const FIRST_PAGE: usize = 3;

impl Writer {
    fn new(file: File) -> io::Result<Self> {
        let mut this = Self { out: BufWriter::new(file), position: 0, offsets: vec![0; FIRST_PAGE] };
        this.write(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n")?;
        Ok(this)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.position += bytes.len();
        self.out.write_all(bytes)
    }

    fn object(&mut self, number: usize, head: &str, stream: Option<&[u8]>) -> io::Result<()> {
        if number == self.offsets.len() {
            self.offsets.push(0);
        }
        self.offsets[number] = self.position;
        self.write(format!("{number} 0 obj\n{head}\n").as_bytes())?;
        if let Some(data) = stream {
            self.write(b"stream\n")?;
            self.write(data)?;
            self.write(b"\nendstream\n")?;
        }
        self.write(b"endobj\n")
    }

    fn page(&mut self, p: &Picture, ([w, h], matrix): ([f32; 2], [f32; 6])) -> io::Result<()> {
        let page = self.offsets.len();
        self.object(
            page,
            &format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w} {h}]/Contents {} 0 R/Resources<</XObject<</I {} 0 R>>>>>>",
                page + 1,
                page + 2
            ),
            None,
        )?;
        let content = format!("q {} cm /I Do Q", matrix.map(|v| format!("{v:.3}")).join(" "));
        self.object(page + 1, &format!("<</Length {}>>", content.len()), Some(content.as_bytes()))?;
        let head = format!(
            "<</Type/XObject/Subtype/Image/Width {}/Height {}/ColorSpace/{}/BitsPerComponent {}/Filter/{}/Length {}>>",
            p.width,
            p.height,
            p.color_space,
            p.bits,
            p.filter,
            p.data.len()
        );
        self.object(page + 2, &head, Some(&p.data))
    }

    fn finish(mut self) -> io::Result<()> {
        let count = (self.offsets.len() - FIRST_PAGE) / 3;
        let kids: String = (0..count).map(|i| format!("{} 0 R ", FIRST_PAGE + i * 3)).collect();
        self.object(1, "<</Type/Catalog/Pages 2 0 R>>", None)?;
        self.object(2, &format!("<</Type/Pages/Count {count}/Kids[{kids}]>>"), None)?;
        let xref = self.position;
        let size = self.offsets.len();
        let entries: String = self.offsets[1..].iter().map(|o| format!("{o:010} 00000 n \n")).collect();
        let tail = format!(
            "xref\n0 {size}\n0000000000 65535 f \n{entries}trailer\n<</Size {size}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n"
        );
        self.write(tail.as_bytes())?;
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_keeps_proportions() {
        // Кути одиничного квадрата після матриці лишаються в аркуші, пропорції збережено.
        for orientation in 1..=8 {
            for (w, h) in [(3000, 2000), (2000, 3000), (100, 50)] {
                let (page, m) = place(w, h, orientation);
                let shown = if orientation >= 5 { (h, w) } else { (w, h) };
                assert_eq!(page[0] > page[1], shown.0 > shown.1);
                let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
                    .map(|(x, y)| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]));
                assert!(corners.iter().all(|(x, y)| (-0.1..page[0] + 0.1).contains(x) && (-0.1..page[1] + 0.1).contains(y)));
                let (width, height) = (m[0].abs() + m[2].abs(), m[1].abs() + m[3].abs());
                assert!((width / height - shown.0 as f32 / shown.1 as f32).abs() < 0.01);
            }
        }
        // Дрібне зображення не роздувається на весь аркуш.
        assert_eq!(place(100, 50, 1).1[0], 100.0);
    }
}
