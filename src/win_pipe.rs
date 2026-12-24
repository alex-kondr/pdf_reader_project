//! Тонка безпечна обгортка над Windows Named Pipes (overlapped I/O).
//!
//! Overlapped потрібен, щоб один дескриптор можна було одночасно читати й писати.

use std::{
    ffi::c_void,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
            GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW},
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
            WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
            },
            Threading::{CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject},
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

fn to_io(e: windows::core::Error) -> io::Error {
    // HRESULT_FROM_WIN32 -> звичайний код Win32, щоб працював raw_os_error().
    let code = e.code().0 as u32;
    io::Error::from_raw_os_error(if code >> 16 == 0x8007 { (code & 0xFFFF) as i32 } else { code as i32 })
}

fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: викликається лише для щойно створених дійсних дескрипторів.
    unsafe { OwnedHandle::from_raw_handle(handle.0 as _) }
}

pub struct Pipe {
    handle: OwnedHandle,
    closed: AtomicBool,
}

impl Pipe {
    fn new(handle: HANDLE) -> Self {
        Self { handle: owned(handle), closed: AtomicBool::new(false) }
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle() as _)
    }

    /// Запускає overlapped-операцію й чекає на неї до `timeout` або до `shutdown`.
    fn overlapped(
        &self,
        timeout: Option<Duration>,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        let deadline = timeout.map(|t| Instant::now() + t);
        // SAFETY: ov та event живуть до завершення операції: перед виходом вона
        // або завершена, або скасована з очікуванням (GetOverlappedResult(wait = true)).
        unsafe {
            let event = CreateEventW(None, true, false, PCWSTR::null()).map_err(to_io)?;
            let _event = owned(event);
            let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
            if let Err(e) = start(&mut ov) {
                if e.code() == ERROR_PIPE_CONNECTED.to_hresult() {
                    return Ok(0);
                }
                if e.code() != ERROR_IO_PENDING.to_hresult() {
                    return Err(to_io(e));
                }
                while WaitForSingleObject(event, 200) != WAIT_OBJECT_0 {
                    if self.closed.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
                        let _ = CancelIoEx(self.raw(), Some(&ov));
                        break;
                    }
                }
            }
            let mut n = 0;
            GetOverlappedResult(self.raw(), &ov, &mut n, true).map_err(to_io)?;
            Ok(n as usize)
        }
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.overlapped(None, |ov| unsafe { ReadFile(self.raw(), Some(buf), None, Some(ov)) })
    }

    pub fn write_all(&self, mut data: &[u8], timeout: Duration) -> io::Result<()> {
        while !data.is_empty() {
            let n = self.overlapped(Some(timeout), |ov| unsafe {
                WriteFile(self.raw(), Some(data), None, Some(ov))
            })?;
            data = &data[n..];
        }
        Ok(())
    }

    /// Перериває читання в іншому потоці (до 200 мс).
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    /// Чекає на підключення клієнта до щойно створеного серверного кінця.
    pub fn accept(&self) -> io::Result<()> {
        self.overlapped(None, |ov| unsafe { ConnectNamedPipe(self.raw(), Some(ov)) }).map(drop)
    }

    pub fn client_pid(&self) -> u32 {
        let mut pid = 0;
        let _ = unsafe { GetNamedPipeClientProcessId(self.raw(), &mut pid) };
        pid
    }

    pub fn server_pid(&self) -> u32 {
        let mut pid = 0;
        let _ = unsafe { GetNamedPipeServerProcessId(self.raw(), &mut pid) };
        pid
    }
}

/// Читає JSON Lines, доки з'єднання живе.
pub struct LineReader<'a> {
    pipe: &'a Pipe,
    buf: Vec<u8>,
}

const MAX_LINE: usize = 1024 * 1024;

impl<'a> LineReader<'a> {
    pub fn new(pipe: &'a Pipe) -> Self {
        Self { pipe, buf: Vec::new() }
    }

    pub fn next_line(&mut self) -> io::Result<String> {
        loop {
            if let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=end).collect();
                return Ok(String::from_utf8_lossy(&line).trim().to_owned());
            }
            if self.buf.len() > MAX_LINE {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut chunk = [0; 4096];
            match self.pipe.read(&mut chunk)? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                n => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }
}

fn full_name(name: &str) -> HSTRING {
    format!(r"\\.\pipe\{name}").into()
}

/// SID поточного користувача: канал доступний лише йому та SYSTEM.
fn current_user_sid() -> io::Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(to_io)?;
        let _token = owned(token);
        // u64 гарантує вирівнювання для TOKEN_USER.
        let mut buf = [0u64; 32];
        let mut len = 0;
        GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), size_of_val(&buf) as u32, &mut len)
            .map_err(to_io)?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(to_io)?;
        let sid = text.to_string().unwrap_or_default();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid)
    }
}

pub fn create_server(name: &str) -> io::Result<Pipe> {
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;SY)(A;;GA;;;{})", current_user_sid()?));
    unsafe {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, 1, &mut descriptor, None).map_err(to_io)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let handle = CreateNamedPipeW(
            &full_name(name),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&attributes),
        );
        let error = io::Error::last_os_error();
        LocalFree(Some(HLOCAL(descriptor.0 as *mut c_void)));
        if handle.is_invalid() { Err(error) } else { Ok(Pipe::new(handle)) }
    }
}

/// Підключення клієнтом; чекає, лише якщо всі екземпляри каналу тимчасово зайняті.
pub fn connect(name: &str, timeout: Duration) -> io::Result<Pipe> {
    let deadline = Instant::now() + timeout;
    loop {
        let result = unsafe {
            CreateFileW(
                &full_name(name),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match result {
            Ok(handle) => return Ok(Pipe::new(handle)),
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(to_io(e)),
        }
    }
}

/// Право бути брокером каналу. Зникає разом із процесом, навіть після аварії.
pub struct BrokerLock(#[allow(dead_code)] OwnedHandle);

pub fn try_broker_lock(name: &str) -> Option<BrokerLock> {
    let name = HSTRING::from(format!(r"Local\{}-broker", name.replace('\\', "_")));
    unsafe {
        let handle = CreateMutexW(None, false, &name).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(BrokerLock(owned(handle)))
    }
}
