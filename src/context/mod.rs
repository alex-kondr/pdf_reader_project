//! Пошук за змістом: невелика мовна модель перетворює уривки тексту й запит на вектори, а близькі
//! за змістом тексти мають близькі вектори. Усе рахується на цьому комп'ютері.
//!
//! У дистрибутив не входить: модель MiniLM (Apache-2.0) і ONNX Runtime (MIT) завантажуються на прохання.

mod tokens;

use crate::{
    config, download,
    ocr_lasso::pages::workers,
    pdf_engine::{DocId, page_model::Page},
};
use ort::{environment::Environment, session::Session, value::Tensor};
use std::{
    collections::VecDeque,
    env, fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock, atomic::AtomicBool},
    thread,
    time::Duration,
};
use tokens::Tokenizer;

const RUNTIME: &str = "onnxruntime.dll";
const MODEL: &str = "model.onnx";
const VOCABULARY: &str = "tokenizer.json";

// Ці рядки читає й scripts/package.ps1 для інсталятора.
const RUNTIME_URL: &str = "https://files.pythonhosted.org/packages/dd/80/76979e0b744307d488c79e41051117634b956612cc731f1028eb17ee7294/onnxruntime-1.20.1-cp312-cp312-win_amd64.whl";
const RUNTIME_SHA256: &str = "19c2d843eb074f385e8bbb753a40df780511061a63f9def1b216bf53860223fb";
const MODEL_URL: &str = "https://huggingface.co/Xenova/paraphrase-multilingual-MiniLM-L12-v2/resolve/2c4055b12046f11709e9df2c122e59ffbdc2f900/onnx/model_int8.onnx";
const MODEL_SHA256: &str = "d6ea442ff6a891daefed7c83b2f596fc5dc66bf697e4d006236f64f34bbcf4c8";
const VOCABULARY_URL: &str = "https://huggingface.co/Xenova/paraphrase-multilingual-MiniLM-L12-v2/resolve/2c4055b12046f11709e9df2c122e59ffbdc2f900/tokenizer.json";
const VOCABULARY_SHA256: &str = "b60b6b43406a48bf3638526314f3d232d97058bc93472ff2de930d43686fa441";

/// Файли модуля: назва, адреса, контрольна сума, розмір. Адреси вказують на незмінні версії.
struct Source {
    name: &'static str,
    url: &'static str,
    sha256: &'static str,
    size: u64,
}

const SOURCES: [Source; 3] = [
    // Офіційний пакунок Microsoft. Перед зміною версії перевірте таблицю імпорту бібліотеки: у новіших збірках
    // описано телеметрію через HTTPS, а ця мережевих функцій не використовує зовсім.
    Source {
        name: "runtime.zip",
        url: RUNTIME_URL,
        sha256: RUNTIME_SHA256,
        size: 11_331_482,
    },
    Source {
        name: MODEL,
        url: MODEL_URL,
        sha256: MODEL_SHA256,
        size: 118_054_609,
    },
    Source {
        name: VOCABULARY,
        url: VOCABULARY_URL,
        sha256: VOCABULARY_SHA256,
        size: 17_082_913,
    },
];
pub const SIZE_MB: u32 = 140;

/// Папка модуля для перевірок.
const TEST_DIR_ENV: &str = "PDF_WORKSTATION_CONTEXT";
/// Стільки частин слів модель бачить за раз.
const MAX_TOKENS: usize = 128;
/// Через стільки часу без роботи модель звільняє пам'ять.
const IDLE: Duration = Duration::from_secs(60);

pub type Vector = Arc<[f32]>;

fn folder() -> PathBuf {
    env::var_os(TEST_DIR_ENV).map_or_else(|| config::user_dir().join("context").join("minilm-1"), PathBuf::from)
}

pub fn is_installed() -> bool {
    [RUNTIME, MODEL, VOCABULARY].iter().all(|f| folder().join(f).is_file())
}

fn fail(e: impl std::fmt::Display) -> String {
    trf!("Не вдалося встановити модуль пошуку за змістом: {e}.", "Could not install the module for search by meaning: {e}.")
}

pub fn install(cancel: &AtomicBool, mut progress: impl FnMut(u64, u64)) -> Result<(), String> {
    forget_interrupted();
    let loaded = staging("load");
    fs::create_dir_all(&loaded).map_err(fail)?;
    let total: u64 = SOURCES.iter().map(|s| s.size).sum();
    let mut before = 0;
    let result = SOURCES.iter().try_for_each(|s| {
        download::file(s.url, &loaded.join(s.name), Some(s.sha256), cancel, |done, _| progress((before + done).min(total - 1), total))?;
        before += s.size;
        Ok(())
    });
    let result = result.and_then(|()| assemble(&loaded, &folder())).map_err(|e: String| fail(e));
    let _ = fs::remove_dir_all(loaded);
    result
}

/// Встановлює модуль із папки, куди інсталятор завантажив його файли.
pub fn install_files(dir: &Path) -> Result<(), String> {
    for s in &SOURCES {
        if !download::matches(&dir.join(s.name), s.sha256).map_err(fail)? {
            return Err(fail(trf!("контрольна сума файлу {} не збігається", "the checksum of the file {} does not match", s.name)));
        }
    }
    assemble(dir, &folder()).map_err(fail)
}

/// Програму закрили посеред завантаження: недокачане займає місце, але вже нікому не потрібне.
fn forget_interrupted() {
    const DAY: Duration = Duration::from_secs(24 * 3600);
    let entries = folder().parent().and_then(|d| fs::read_dir(d).ok()).into_iter().flatten().flatten();
    for entry in entries.filter(|e| e.path().extension().is_some_and(|e| e == "tmp")) {
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > DAY));
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn staging(name: &str) -> PathBuf {
    folder().with_file_name(format!("{name}-{}.tmp", std::process::id()))
}

/// Складає перевірені файли докупи; неповна копія ніколи не опиняється на робочому місці.
fn assemble(from: &Path, target: &Path) -> Result<(), String> {
    let ready = staging("ready");
    let text = |e: std::io::Error| e.to_string();
    let done = (|| {
        let _ = fs::remove_dir_all(&ready);
        fs::create_dir_all(&ready).map_err(text)?;
        let unpacked = ready.join("zip");
        let wanted = [RUNTIME, "LICENSE", "ThirdPartyNotices.txt"];
        download::unzip(&from.join(SOURCES[0].name), &unpacked, |p| p.file_name().is_some_and(|n| wanted.iter().any(|w| n == *w)))?;
        fs::rename(unpacked.join("onnxruntime/capi").join(RUNTIME), ready.join(RUNTIME)).map_err(text)?;
        for name in &wanted[1..] {
            let _ = fs::rename(unpacked.join("onnxruntime").join(name), ready.join(format!("onnxruntime-{name}")));
        }
        let _ = fs::remove_dir_all(unpacked);
        for name in [MODEL, VOCABULARY] {
            fs::copy(from.join(name), ready.join(name)).map_err(text)?;
        }
        let _ = fs::remove_dir_all(target);
        fs::rename(&ready, target).map_err(text)
    })();
    let _ = fs::remove_dir_all(ready);
    done
}

/// Уривок сторінки та його вектор.
#[derive(Clone, Debug, PartialEq)]
pub struct Passage {
    pub range: Range<usize>,
    pub vector: Vector,
}

pub enum Job {
    Query { doc: DocId, text: String },
    Page { doc: DocId, page: Page, token: u64, passages: Vec<(Range<usize>, String)> },
}

pub enum Outcome {
    Query { doc: DocId, text: String, vector: Vector },
    Page { doc: DocId, page: Page, token: u64, passages: Vec<Passage> },
    Failed { doc: DocId, error: String },
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    running: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

pub struct Service {
    shared: Shared,
    report: Arc<dyn Fn(Outcome) + Send + Sync>,
}

impl Service {
    /// `report` викликається в іншому потоці.
    pub fn new(report: impl Fn(Outcome) + Send + Sync + 'static) -> Self {
        Self { shared: Arc::default(), report: Arc::new(report) }
    }

    pub fn run(&self, job: Job) {
        let mut state = self.shared.0.lock().unwrap();
        if let Job::Query { doc, .. } = &job {
            // Запит дописують по літері: потрібен лише останній, і потрібен одразу.
            state.jobs.retain(|j| !matches!(j, Job::Query { doc: old, .. } if old == doc));
            state.jobs.push_front(job);
        } else {
            state.jobs.push_back(job);
        }
        if !state.running {
            state.running = true;
            let (shared, report) = (self.shared.clone(), self.report.clone());
            thread::Builder::new()
                .name("context".into())
                .spawn(move || work(&shared, &*report))
                .expect("не вдалося створити потік пошуку за змістом");
        }
        drop(state);
        self.shared.1.notify_one();
    }
}

fn work((state, ready): &(Mutex<State>, Condvar), report: &dyn Fn(Outcome)) {
    let mut model = None;
    loop {
        let job = {
            let (mut state, _) = ready.wait_timeout_while(state.lock().unwrap(), IDLE, |s| s.jobs.is_empty()).unwrap();
            let Some(job) = state.jobs.pop_front() else {
                state.running = false;
                return;
            };
            job
        };
        let doc = match &job {
            Job::Query { doc, .. } | Job::Page { doc, .. } => doc.clone(),
        };
        let loaded = model.get_or_insert_with(|| Model::load(&folder()));
        let outcome = loaded.as_mut().map_err(|e| e.clone()).and_then(|model| match job {
            Job::Query { doc, text } => model.vector(&text).map(|vector| Outcome::Query { doc, text, vector }),
            Job::Page { doc, page, token, passages } => {
                let passages = passages.into_iter().map(|(range, text)| Ok(Passage { range, vector: model.vector(&text)? }));
                passages.collect::<Result<_, String>>().map(|passages| Outcome::Page { doc, page, token, passages })
            }
        });
        if outcome.is_err() {
            // Після встановлення модуля спробуємо завантажити його ще раз.
            model = None;
        }
        report(outcome.unwrap_or_else(|error| Outcome::Failed { doc, error }));
    }
}

struct Model {
    session: Session,
    tokenizer: Tokenizer,
}

impl Model {
    fn load(dir: &Path) -> Result<Self, String> {
        let fail = |e: String| trf!("Не вдалося запустити модуль пошуку за змістом: {e}", "Could not start the module for search by meaning: {e}");
        /// Середовище одне на весь процес; моделі в ньому з'являються і зникають.
        static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();
        let environment = match ENVIRONMENT.get() {
            Some(environment) => environment,
            None => {
                let builder = ort::init_from(dir.join(RUNTIME)).map_err(|e| fail(e.to_string()))?;
                let environment = builder.with_telemetry(false).build().map_err(|e| fail(e.to_string()))?;
                ENVIRONMENT.get_or_init(|| environment)
            }
        };
        let session = (|| {
            let builder = Session::builder(environment).map_err(|e| e.to_string())?;
            let builder = builder.with_intra_threads(workers()).map_err(|e| e.to_string())?;
            // Без роботи потоки мають спати, а не чекати в циклі.
            let mut builder = builder.with_intra_op_spinning(false).map_err(|e| e.to_string())?;
            builder.commit_from_file(dir.join(MODEL)).map_err(|e| e.to_string())
        })();
        Ok(Self { session: session.map_err(fail)?, tokenizer: Tokenizer::load(&dir.join(VOCABULARY)).map_err(fail)? })
    }

    /// Вектор одиничної довжини: скалярний добуток двох таких - це схожість змісту.
    fn vector(&mut self, text: &str) -> Result<Vector, String> {
        let ids = self.tokenizer.encode(text, MAX_TOKENS);
        let count = ids.len();
        let run = || -> ort::Result<Vec<f32>> {
            let input = |values: Vec<i64>| Tensor::from_array(([1, count], values));
            let outputs = self.session.run(ort::inputs! {
                "input_ids" => input(ids)?,
                "attention_mask" => input(vec![1; count])?,
                "token_type_ids" => input(vec![0; count])?,
            })?;
            let (_, values) = outputs[0].try_extract_tensor::<f32>()?;
            // Середнє за всіма частинами слів.
            let mut sum = vec![0.0; values.len() / count];
            for part in values.chunks_exact(sum.len()) {
                sum.iter_mut().zip(part).for_each(|(s, v)| *s += v);
            }
            Ok(sum)
        };
        let mut vector = run().map_err(|e| trf!("Пошук за змістом не вдався: {e}", "Search by meaning failed: {e}"))?;
        let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(f32::MIN_POSITIVE);
        vector.iter_mut().for_each(|v| *v /= length);
        Ok(vector.into())
    }
}

pub fn likeness(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Перевірка зі справжнім модулем: `PDF_WORKSTATION_CONTEXT=папка`, поруч - еталон від офіційного токенізатора.
    #[test]
    #[ignore = "потрібен завантажений модуль"]
    fn meaning_is_close_even_without_common_words() {
        let mut model = Model::load(&folder()).unwrap();
        if let Ok(bytes) = fs::read(folder().join("tokens.json")) {
            let expected: Vec<(String, Vec<i64>)> = serde_json::from_slice(&bytes).unwrap();
            let wrong = expected.iter().filter(|(text, ids)| model.tokenizer.encode(text, MAX_TOKENS) != *ids);
            let wrong: Vec<_> = wrong.map(|(text, _)| text).collect();
            assert!(wrong.is_empty(), "{wrong:?}");
        }
        let texts = [
            "Прошу надати мені частину щорічної основної відпустки тривалістю 14 календарних днів.",
            "Орендар сплачує орендодавцю плату щомісяця не пізніше десятого числа.",
            "У приміщенні третього поверху протікає дах, потрібен терміновий ремонт покрівлі.",
        ];
        let texts: Vec<_> = texts.iter().map(|t| model.vector(t).unwrap()).collect();
        for (query, right) in [("дні відпочинку", 0), ("коли платити за оренду", 1), ("тече стеля", 2)] {
            let query = model.vector(query).unwrap();
            let best = (0..3).max_by(|a, b| likeness(&texts[*a], &query).total_cmp(&likeness(&texts[*b], &query)));
            assert_eq!(best, Some(right));
        }
        let started = std::time::Instant::now();
        (0..100).for_each(|_| drop(model.vector("Відповідальним за протипожежний стан приміщень призначити завідувача господарства.").unwrap()));
        println!("{:.1} мс на уривок", started.elapsed().as_secs_f32() * 10.0);
    }

    #[test]
    fn foreign_files_are_refused() {
        let dir = env::temp_dir().join(format!("pdfws-context-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        SOURCES.iter().for_each(|s| fs::write(dir.join(s.name), "підміна").unwrap());
        let error = install_files(&dir).unwrap_err();
        assert!(error.contains("контрольна сума"), "{error}");
        fs::remove_dir_all(dir).unwrap();
    }
}
