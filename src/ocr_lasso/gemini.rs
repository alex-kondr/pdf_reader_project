//! Необов'язковий OCR рукописного тексту через Gemini. Фрагмент надсилається в Google
//! лише за явною дією користувача (`Alt` + ласо або кнопка «ШІ»).

use crate::pdf_engine::Snapshot;
use jpeg_encoder::{ColorType, Encoder};
use serde_json::{Value, json};
use std::time::Duration;

const HOST: &str = "https://generativelanguage.googleapis.com";
const PROMPT: &str = "Перепиши дослівно весь текст із зображення, зокрема рукописний. Мова переважно українська. \
    Збережи поділ на рядки; комірки таблиць розділяй табуляцією. Нічого не виправляй, не перекладай і не додавай: \
    поверни лише сам текст, без пояснень і розмітки. Нерозбірливі слова познач як [?].";

pub struct Gemini {
    pub key: String,
    pub model: String,
}

impl Gemini {
    pub fn recognize(&self, image: &Snapshot) -> Result<String, String> {
        self.request(HOST, image)
    }

    fn request(&self, host: &str, image: &Snapshot) -> Result<String, String> {
        let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
        if self.model.is_empty() || !self.model.chars().all(valid) {
            return Err(trf!("Неправильна назва моделі Gemini: {}", "Invalid Gemini model name: {}", self.model));
        }
        let mut jpeg = Vec::new();
        let size = image.size.map(|v| u16::try_from(v).unwrap_or(u16::MAX));
        Encoder::new(&mut jpeg, 85)
            .encode(&image.rgba, size[0], size[1], ColorType::Rgba)
            .map_err(|e| trf!("Не вдалося стиснути фрагмент: {e}", "Could not compress the fragment: {e}"))?;
        let body = json!({"contents": [{"parts": [
            {"inline_data": {"mime_type": "image/jpeg", "data": base64(&jpeg)}},
            {"text": PROMPT},
        ]}]});

        let network = |e: ureq::Error| trf!("Немає зв'язку з Gemini: {e}", "No connection with Gemini: {e}");
        let mut response = ureq::post(format!("{host}/v1beta/models/{}:generateContent", self.model))
            .header("x-goog-api-key", &self.key)
            .header("Content-Type", "application/json")
            .config()
            .timeout_global(Some(Duration::from_secs(40)))
            .http_status_as_error(false)
            .build()
            .send(body.to_string())
            .map_err(network)?;
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().map_err(network)?;
        parse(status, &text)
    }
}

fn parse(status: u16, body: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(body).unwrap_or_default();
    if status != 200 {
        let detail = value["error"]["message"].as_str().unwrap_or(tr!("невідома помилка", "unknown error"));
        return Err(match status {
            429 => tr!("Вичерпано ліміт запитів Gemini. Спробуйте пізніше.", "The Gemini request limit has been reached. Try again later.").into(),
            _ => trf!("Gemini відхилив запит ({status}): {detail}", "Gemini rejected the request ({status}): {detail}"),
        });
    }
    let candidate = &value["candidates"][0];
    let text: String = candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["thought"] != true)
        .filter_map(|p| p["text"].as_str())
        .collect();
    if text.is_empty() {
        let reason = candidate["finishReason"].as_str().or(value["promptFeedback"]["blockReason"].as_str());
        return Err(trf!("Gemini не повернув тексту ({}).", "Gemini returned no text ({}).", reason.unwrap_or(tr!("порожня відповідь", "empty answer"))));
    }
    Ok(text)
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn base64_padding() {
        assert_eq!(["", "f", "fo", "foo", "foob"].map(|s| base64(s.as_bytes())), ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]);
    }

    /// Локальний сервер замість Google: перевіряє запит і повертає `reply`.
    fn exchange(status: &str, reply: &str) -> (Result<String, String>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
            loop {
                let n = stream.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..n]);
                if n == 0 || request.ends_with(b"}]}]}") {
                    break;
                }
            }
            stream.write_all(reply.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        let gemini = Gemini { key: "secret".into(), model: "gemini-flash-latest".into() };
        let image = Snapshot { size: [16, 8], rgba: vec![200; 16 * 8 * 4], dpi: 300, chars: Vec::new() };
        let result = gemini.request(&host, &image);
        (result, server.join().unwrap())
    }

    #[test]
    fn request_and_answers() {
        let ok = r#"{"candidates":[{"content":{"parts":[{"text":"думки","thought":true},{"text":"Привіт"}]}}]}"#;
        let (result, request) = exchange("200 OK", ok);
        assert_eq!(result.unwrap(), "Привіт");
        assert!(request.starts_with("POST /v1beta/models/gemini-flash-latest:generateContent "));
        assert!(request.contains("x-goog-api-key: secret") && request.contains(r#""data":"/9j/"#), "{request}");

        let (result, _) = exchange("400 Bad Request", r#"{"error":{"message":"API key not valid"}}"#);
        assert!(result.unwrap_err().contains("API key not valid"));
        assert!(parse(200, r#"{"candidates":[{"finishReason":"SAFETY"}]}"#).unwrap_err().contains("SAFETY"));
        let bad = Gemini { key: String::new(), model: "../x".into() };
        assert!(bad.request("http://127.0.0.1:1", &Snapshot { size: [1, 1], rgba: vec![0; 4], dpi: 300, chars: Vec::new() }).is_err());
    }
}
