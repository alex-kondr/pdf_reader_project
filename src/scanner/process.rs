//! Дочірній процес сканування: рядки виводу надходять одразу, а зупинка вбиває й усіх його нащадків.
//! Завислий драйвер так не може ані заморозити застосунок, ані лишитися працювати.

use std::{
    io::{BufRead, BufReader},
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Globalization::{CP_OEMCP, CP_UTF8, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar},
    System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    },
};

/// Група процесів, яка зникає разом із цим об'єктом.
struct Job(HANDLE);

impl Job {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: структура локальна, її розмір передано правильно.
        unsafe {
            let job = Self(CreateJobObjectW(None, None)?);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = size_of_val(&info) as u32;
            SetInformationJobObject(job.0, JobObjectExtendedLimitInformation, (&raw const info).cast(), size)?;
            Ok(job)
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: дескриптор належить лише нам.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// Кодова сторінка консолі Windows.
    Oem,
    Utf8,
}

fn decode(bytes: &[u8], encoding: Encoding) -> String {
    let page = if encoding == Encoding::Oem { CP_OEMCP } else { CP_UTF8 };
    // Один байт дає щонайбільше одну одиницю UTF-16.
    let mut wide = vec![0u16; bytes.len()];
    // SAFETY: обидва буфери - звичайні зрізи.
    let n = unsafe { MultiByteToWideChar(page, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide)) };
    String::from_utf16_lossy(&wide[..n.max(0) as usize]).trim().to_owned()
}

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Exited,
    Cancelled,
    TimedOut,
}

/// Виконує команду. `limit` - скільки ще можна працювати від запуску; `None` - скільки завгодно.
pub fn run(
    command: &mut Command,
    encoding: Encoding,
    cancel: &AtomicBool,
    mut limit: impl FnMut() -> Option<Duration>,
    mut line: impl FnMut(String),
) -> Result<End, String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let failed = |e: String| trf!("Не вдалося запустити модуль сканування: {e}", "Could not start the scanning module: {e}");
    let job = Job::new().map_err(|e| failed(e.message()))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| failed(e.to_string()))?;
    // SAFETY: дескриптор процесу дійсний, доки живе `child`.
    if let Err(e) = unsafe { AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle())) } {
        let _ = child.kill();
        return Err(failed(e.message()));
    }
    let output = child.stdout.take().ok_or(tr!("немає зв'язку з модулем сканування", "no connection with the scanning module"))?;
    let (tx, rx) = channel();
    thread::spawn(move || {
        let mut output = BufReader::new(output);
        let mut bytes = Vec::new();
        while output.read_until(b'\n', &mut bytes).is_ok_and(|n| n > 0) {
            if tx.send(decode(&bytes, encoding)).is_err() {
                break;
            }
            bytes.clear();
        }
    });
    let started = Instant::now();
    let end = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(text) if text.is_empty() => {}
            Ok(text) => line(text),
            // Вивід закрито: процес завершується.
            Err(RecvTimeoutError::Disconnected) => break End::Exited,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if cancel.load(Ordering::Relaxed) {
            break End::Cancelled;
        }
        if limit().is_some_and(|l| started.elapsed() > l) {
            break End::TimedOut;
        }
    };
    if end == End::Exited {
        // Файли вже записано, а помічники можуть ще закриватися.
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
    drop(job);
    let _ = child.wait();
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(script: &str) -> Command {
        let mut c = Command::new("cmd.exe");
        c.raw_arg(format!("/d /c {script}"));
        c
    }

    #[test]
    fn output_is_streamed_and_decoded() {
        let mut lines = Vec::new();
        let end = run(&mut cmd("echo Сканер 1& echo.& echo two"), Encoding::Oem, &AtomicBool::new(false), || None, |l| lines.push(l));
        assert_eq!(end, Ok(End::Exited));
        // Кодова сторінка OEM без кирилиці показує `?`; рядків усе одно два.
        assert_eq!((lines.len(), lines[1].as_str()), (2, "two"));
        assert_eq!(decode("Сканер\r\n".as_bytes(), Encoding::Utf8), "Сканер");
    }

    #[test]
    fn stuck_process_is_stopped_with_its_children() {
        let started = Instant::now();
        // Онук тримає канал виводу: якби він вижив, зупинка чекала б на нього.
        let stuck = || cmd("cmd /d /c ping -n 30 127.0.0.1");
        let end = run(&mut stuck(), Encoding::Oem, &AtomicBool::new(false), || Some(Duration::from_millis(300)), |_| {});
        assert_eq!(end, Ok(End::TimedOut));
        let cancel = AtomicBool::new(false);
        let end = run(&mut stuck(), Encoding::Oem, &cancel, || None, |_| cancel.store(true, Ordering::Relaxed));
        assert_eq!(end, Ok(End::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
