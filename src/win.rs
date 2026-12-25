//! Small shared Win32 helpers: UTF-16 strings, RAII kernel handles, device I/O, events, and hidden child
//! processes.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, REG_ROUTINE_FLAGS};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, SetEvent, WaitForSingleObject, CREATE_NO_WINDOW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

/// NUL-terminated UTF-16 copy of `s` for `*W` APIs.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Decodes a UTF-16 buffer up to its first NUL (or its end).
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// `%LOCALAPPDATA%\DSX-FOSS`, created if needed.
pub fn data_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("DSX-FOSS");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

/// Share mode that lets other apps open the device too.
pub const SHARED: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

/// Owned kernel handle, closed on drop.
pub struct Handle(HANDLE);

// SAFETY: kernel object handles are process-wide and valid on any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    /// Takes ownership of `h`, or `None` for the null / `INVALID_HANDLE_VALUE` failure sentinels.
    pub fn new(h: HANDLE) -> Option<Self> {
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(Self(h))
    }

    /// Opens a device for reading and writing. Fails with a Win32 error code.
    pub fn open_device(path: &str, share_mode: u32, flags: u32) -> Result<Self, u32> {
        let path = wide(path);
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                share_mode,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        Self::new(h).ok_or_else(|| unsafe { GetLastError() })
    }

    /// Synchronous `DeviceIoControl`; pass `&()` / `&mut ()` for no input / output. Returns the size the
    /// driver reports, or a Win32 error code.
    ///
    /// # Safety
    /// The handle must not be overlapped, and any bytes that the driver writes must be a valid `O`.
    pub unsafe fn ioctl<I: ?Sized, O: ?Sized>(&self, code: u32, input: &I, output: &mut O) -> Result<u32, u32> {
        let mut returned = 0;
        let ok = DeviceIoControl(
            self.0,
            code,
            (input as *const I).cast(),
            mem::size_of_val(input) as u32,
            (output as *mut O).cast(),
            mem::size_of_val(output) as u32,
            &mut returned,
            ptr::null_mut(),
        );
        if ok != 0 { Ok(returned) } else { Err(GetLastError()) }
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Unnamed Win32 event (manual- or auto-reset), initially non-signaled.
pub struct Event(Handle);

impl Event {
    pub fn new(manual_reset: bool) -> Option<Self> {
        let h = unsafe { CreateEventW(std::ptr::null(), manual_reset as i32, 0, std::ptr::null()) };
        Handle::new(h).map(Self)
    }

    pub fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    pub fn set(&self) {
        unsafe {
            SetEvent(self.raw());
        }
    }

    /// Blocks until the event is signaled or `timeout` passes. Returns `true` if signaled.
    pub fn wait(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
        unsafe { WaitForSingleObject(self.raw(), ms) == 0 }
    }
}

/// Whether this process runs with an elevated (administrator) token.
pub fn is_elevated() -> bool {
    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let Some(token) = Handle::new(token) else { return false };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// Path of something in `System32`. By its name alone, Windows would look for a program next to this one
/// first, and Setup usually runs from the Downloads folder.
pub fn system32(path: &str) -> PathBuf {
    let mut dir = [0u16; 260];
    unsafe { GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) };
    PathBuf::from(from_wide(&dir)).join(path)
}

/// Runs a console tool from `System32` without flashing a window and returns its exit code.
pub fn run_hidden(program: &str, args: &[&str]) -> Option<i32> {
    Command::new(system32(program))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .ok()?
        .code()
}

pub fn run_powershell(script: &str) -> Option<i32> {
    let args = ["-NoProfile", "-NonInteractive", "-Command", script];
    run_hidden(r"WindowsPowerShell\v1.0\powershell.exe", &args)
}

/// Reads `HKCU\<subkey>\<value>` into `buf` (`flags`: allowed types, e.g. `RRF_RT_REG_SZ`).
/// Returns the byte count, or `None` if it is missing, of another type, or larger than `buf`.
pub fn reg_read_user(subkey: &str, value: &str, flags: REG_ROUTINE_FLAGS, buf: &mut [u8]) -> Option<usize> {
    let mut len = buf.len() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(subkey).as_ptr(),
            wide(value).as_ptr(),
            flags,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(len as usize)
}
