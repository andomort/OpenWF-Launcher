//! Small Win32 helper for launching a console child with a hidden console.
//!
//! SpaceNinjaServer needs a real console control event for a graceful
//! shutdown, but it must never flash a console window during normal launches.
//! This module creates a new console with `SW_HIDE` and explicit redirected
//! stdio pipes, then also provides the bounded console attach/signal helper
//! process used to request a graceful stop without attaching the GUI process
//! to any console.

use std::ffi::OsStr;

const CTRL_C_HELPER_ARG: &str = "--internal-ctrl-c";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CtrlCStatus {
    Sent,
    /// Retained for the non-Windows stub and existing launch-service handling.
    #[allow(dead_code)]
    SkippedLauncherHasConsole,
}

/// Parse the internal Ctrl+C helper command line.
///
/// Returns `None` for normal launcher invocations when the helper flag is not
/// present. When the flag is present, returns `Some(Ok(pid))` for the exact
/// valid `[exe, "--internal-ctrl-c", "<pid>"]` invocation and `Some(Err(()))`
/// for missing, extra, or invalid arguments.
fn parse_ctrl_c_helper_pid<I, S>(args: I) -> Option<Result<u32, ()>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut args = args.into_iter();
    let _executable = args.next()?;
    let flag = args.next()?;
    if flag.as_ref() != OsStr::new(CTRL_C_HELPER_ARG) {
        return None;
    }
    let Some(pid_arg) = args.next() else {
        return Some(Err(()));
    };
    if args.next().is_some() {
        return Some(Err(()));
    }
    let Some(text) = pid_arg.as_ref().to_str() else {
        return Some(Err(()));
    };
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Err(()));
    }
    match text.parse::<u32>() {
        Ok(process_id) if process_id > 0 => Some(Ok(process_id)),
        _ => Some(Err(())),
    }
}

/// Handle the throwaway `--internal-ctrl-c <pid>` helper mode.
///
/// Returns `None` for normal launcher startup, `Some(2)` for a malformed
/// helper invocation, and `Some(0)` or `Some(1)` from the helper process.
pub fn run_ctrl_c_helper_if_requested() -> Option<i32> {
    let process_id = match parse_ctrl_c_helper_pid(std::env::args_os()) {
        None => return None,
        Some(Ok(process_id)) => process_id,
        Some(Err(())) => return Some(2),
    };
    Some(run_ctrl_c_helper(process_id))
}

#[cfg(windows)]
fn run_ctrl_c_helper(process_id: u32) -> i32 {
    windows::send_ctrl_c_helper(process_id)
}

#[cfg(not(windows))]
fn run_ctrl_c_helper(_process_id: u32) -> i32 {
    1
}

#[cfg(windows)]
mod windows {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::mem::{size_of, size_of_val};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::ptr::{null, null_mut};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    use super::CtrlCStatus;

    /// Run only inside the throwaway `--internal-ctrl-c` helper process.
    /// Attaching to the target console here can never terminate the GUI
    /// launcher because this process exits immediately after signalling.
    pub(super) fn send_ctrl_c_helper(process_id: u32) -> i32 {
        // SAFETY: best-effort detach; the helper process has no console state
        // worth preserving and exits right after delivering the event.
        unsafe {
            FreeConsole();
        }
        // SAFETY: passing NULL with add=TRUE makes this throwaway helper
        // ignore the CTRL_C_EVENT it is about to generate.
        if unsafe { SetConsoleCtrlHandler(None, 1) } == 0 {
            return 1;
        }
        // SAFETY: attach to the target server's hidden console.
        if unsafe { AttachConsole(process_id) } == 0 {
            return 1;
        }
        // SAFETY: group 0 targets every process in the attached server
        // console, including SpaceNinjaServer.
        if unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) } == 0 {
            return 1;
        }
        0
    }

    #[derive(Debug)]
    struct OwnedHandle(HANDLE);

    impl OwnedHandle {
        fn raw(&self) -> HANDLE {
            self.0
        }

        fn into_raw(self) -> HANDLE {
            let handle = self.0;
            std::mem::forget(self);
            handle
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: this wrapper owns the valid handle exactly once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    #[derive(Debug)]
    pub(crate) struct ConsoleProcess {
        handle: OwnedHandle,
        process_id: u32,
        stdout: Option<File>,
        stderr: Option<File>,
        exit_code: Option<i32>,
    }

    // SAFETY: the process handle is exclusively owned and only passed to
    // thread-safe Win32 process calls. File handles are standard owned handles.
    unsafe impl Send for ConsoleProcess {}
    unsafe impl Sync for ConsoleProcess {}

    impl ConsoleProcess {
        pub(crate) fn id(&self) -> u32 {
            self.process_id
        }

        pub(crate) fn raw_handle(&self) -> RawHandle {
            self.handle.raw()
        }

        pub(crate) fn take_stdout(&mut self) -> Option<File> {
            self.stdout.take()
        }

        pub(crate) fn take_stderr(&mut self) -> Option<File> {
            self.stderr.take()
        }

        /// Return the final exit code once the process has exited, or `None`
        /// while it is still running.
        pub(crate) fn try_wait(&mut self) -> io::Result<Option<i32>> {
            if let Some(code) = self.exit_code {
                return Ok(Some(code));
            }
            // SAFETY: the owned process handle remains valid for this call.
            let wait = unsafe { WaitForSingleObject(self.handle.raw(), 0) };
            if wait == WAIT_OBJECT_0 {
                let mut code: u32 = 0;
                // SAFETY: the process has exited and the code pointer is valid.
                if unsafe { GetExitCodeProcess(self.handle.raw(), &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                let code = code as i32;
                self.exit_code = Some(code);
                Ok(Some(code))
            } else if wait == WAIT_TIMEOUT {
                Ok(None)
            } else if wait == WAIT_FAILED {
                Err(io::Error::last_os_error())
            } else {
                Err(io::Error::other(format!(
                    "unexpected process wait result: {wait}"
                )))
            }
        }

        pub(crate) fn terminate(&mut self) -> io::Result<()> {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            // SAFETY: the owned process handle is valid and refers to our child.
            let terminated = unsafe { TerminateProcess(self.handle.raw(), 1) };
            if terminated != 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if self.try_wait()?.is_some() {
                Ok(())
            } else {
                Err(error)
            }
        }
    }

    fn wide_nul(value: &OsStr) -> io::Result<Vec<u16>> {
        let mut units: Vec<u16> = value.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL character",
            ));
        }
        units.push(0);
        Ok(units)
    }

    pub(super) fn push_quoted_argument(buffer: &mut Vec<u16>, argument: &OsStr) -> io::Result<()> {
        let units: Vec<u16> = argument.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "argument contains a NUL character",
            ));
        }
        buffer.push(b'"' as u16);
        let mut backslashes = 0_usize;
        for &unit in &units {
            if unit == b'\\' as u16 {
                backslashes += 1;
            } else if unit == b'"' as u16 {
                for _ in 0..(backslashes * 2 + 1) {
                    buffer.push(b'\\' as u16);
                }
                buffer.push(b'"' as u16);
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    buffer.push(b'\\' as u16);
                }
                backslashes = 0;
                buffer.push(unit);
            }
        }
        for _ in 0..(backslashes * 2) {
            buffer.push(b'\\' as u16);
        }
        buffer.push(b'"' as u16);
        Ok(())
    }

    fn build_command_line(executable: &Path, arguments: &[OsString]) -> io::Result<Vec<u16>> {
        let mut command_line = Vec::new();
        push_quoted_argument(&mut command_line, executable.as_os_str())?;
        for argument in arguments {
            command_line.push(b' ' as u16);
            push_quoted_argument(&mut command_line, argument)?;
        }
        command_line.push(0);
        Ok(command_line)
    }

    fn inheritable_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut read: HANDLE = null_mut();
        let mut write: HANDLE = null_mut();
        // SAFETY: the output pointers are valid and a null security descriptor
        // requests a non-inheritable pipe initially.
        if unsafe { CreatePipe(&mut read, &mut write, null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if read.is_null() || write.is_null() {
            if !read.is_null() {
                // SAFETY: the pipe was created successfully; close its read end.
                unsafe {
                    CloseHandle(read);
                }
            }
            if !write.is_null() {
                // SAFETY: the pipe was created successfully; close its write end.
                unsafe {
                    CloseHandle(write);
                }
            }
            return Err(io::Error::other("CreatePipe returned a null handle"));
        }
        let read = OwnedHandle(read);
        let write = OwnedHandle(write);
        // SAFETY: the write end is a valid handle that we want the child to
        // inherit; the read end stays private to the launcher.
        if unsafe { SetHandleInformation(write.raw(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok((read, write))
    }

    fn inheritable_nul() -> io::Result<OwnedHandle> {
        let path: Vec<u16> = "NUL\0".encode_utf16().collect();
        // SAFETY: path is null-terminated and the other pointers are optional.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                windows_sys::Win32::Foundation::GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle(handle);
        // SAFETY: NUL is opened solely to provide an inheritable stdin handle.
        if unsafe { SetHandleInformation(handle.raw(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(handle)
    }

    struct AttributeListGuard(*mut std::ffi::c_void);

    impl Drop for AttributeListGuard {
        fn drop(&mut self) {
            // SAFETY: the list was initialized successfully and is deleted once.
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }

    pub(crate) fn spawn_hidden_console<I, S>(
        executable: &Path,
        arguments: I,
        current_directory: &Path,
    ) -> io::Result<ConsoleProcess>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let arguments: Vec<OsString> = arguments
            .into_iter()
            .map(|argument| argument.as_ref().to_os_string())
            .collect();
        let executable_wide = wide_nul(executable.as_os_str())?;
        let current_directory_wide = wide_nul(current_directory.as_os_str())?;
        let mut command_line = build_command_line(executable, &arguments)?;

        let (stdout_read, stdout_write) = inheritable_pipe()?;
        let (stderr_read, stderr_write) = inheritable_pipe()?;
        let stdin_nul = inheritable_nul()?;

        let mut required_size = 0_usize;
        // SAFETY: null list with size query is the documented first call.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut required_size);
        }
        if required_size == 0 {
            return Err(io::Error::last_os_error());
        }
        let word_size = size_of::<usize>();
        let mut storage = vec![0_usize; required_size.div_ceil(word_size)];
        let attribute_list = storage.as_mut_ptr().cast::<std::ffi::c_void>();
        // SAFETY: storage is large enough and aligned for the attribute list.
        if unsafe { InitializeProcThreadAttributeList(attribute_list, 1, 0, &mut required_size) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attribute_guard = AttributeListGuard(attribute_list);
        let inherited_handles = [stdin_nul.raw(), stdout_write.raw(), stderr_write.raw()];
        // SAFETY: the handle list pointer and byte count cover the array for
        // this call; the attribute list is initialized and owned locally.
        if unsafe {
            UpdateProcThreadAttribute(
                attribute_list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherited_handles.as_ptr().cast::<std::ffi::c_void>(),
                size_of_val(&inherited_handles),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
        startup.StartupInfo.wShowWindow = SW_HIDE as u16;
        startup.StartupInfo.hStdInput = stdin_nul.raw();
        startup.StartupInfo.hStdOutput = stdout_write.raw();
        startup.StartupInfo.hStdError = stderr_write.raw();
        startup.lpAttributeList = attribute_list;

        let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: all pointers refer to valid buffers for the duration of the
        // call, handles are explicitly listed, and the child is created in a
        // new hidden console with inherited redirected stdio.
        let created = unsafe {
            CreateProcessW(
                executable_wide.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                current_directory_wide.as_ptr(),
                &startup as *const STARTUPINFOEXW as *const STARTUPINFOW,
                &mut process_info,
            )
        };
        let creation_error = if created == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        // Close parent copies of the child's write ends immediately so pipe
        // readers observe EOF when the child exits.
        drop(stdout_write);
        drop(stderr_write);
        drop(stdin_nul);
        drop(attribute_guard);
        if let Some(error) = creation_error {
            return Err(error);
        }

        drop(OwnedHandle(process_info.hThread));
        let handle = OwnedHandle(process_info.hProcess);
        // SAFETY: the read ends are valid owned pipe handles transferred into
        // File ownership exactly once.
        let stdout = Some(unsafe { File::from_raw_handle(stdout_read.into_raw()) });
        let stderr = Some(unsafe { File::from_raw_handle(stderr_read.into_raw()) });
        Ok(ConsoleProcess {
            handle,
            process_id: process_info.dwProcessId,
            stdout,
            stderr,
            exit_code: None,
        })
    }

    pub(crate) fn request_ctrl_c(process_id: u32) -> io::Result<CtrlCStatus> {
        const HELPER_TIMEOUT: Duration = Duration::from_secs(2);
        const HELPER_POLL_INTERVAL: Duration = Duration::from_millis(10);

        let executable = std::env::current_exe()?;
        let mut helper = Command::new(executable)
            .arg(super::CTRL_C_HELPER_ARG)
            .arg(process_id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW)
            .spawn()?;
        let deadline = std::time::Instant::now() + HELPER_TIMEOUT;
        loop {
            match helper.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Ok(CtrlCStatus::Sent);
                    }
                    return Err(io::Error::other(format!(
                        "console Ctrl+C helper exited with {status}"
                    )));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = helper.kill();
                    let _ = helper.wait();
                    return Err(error);
                }
            }
            if std::time::Instant::now() >= deadline {
                let _ = helper.kill();
                let _ = helper.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "console Ctrl+C helper did not finish within 2 seconds",
                ));
            }
            std::thread::sleep(HELPER_POLL_INTERVAL);
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::{ConsoleProcess, request_ctrl_c, spawn_hidden_console};

#[cfg(not(windows))]
pub(crate) fn request_ctrl_c(_process_id: u32) -> std::io::Result<CtrlCStatus> {
    Ok(CtrlCStatus::SkippedLauncherHasConsole)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::ffi::OsStr;

    #[cfg(windows)]
    #[test]
    fn command_line_quoting_preserves_spaces_quotes_and_trailing_backslashes() {
        let mut buffer = Vec::new();
        super::windows::push_quoted_argument(&mut buffer, OsStr::new("C:\\A B\\")).unwrap();
        super::windows::push_quoted_argument(&mut buffer, OsStr::new("say \"hi\"")).unwrap();
        let rendered = String::from_utf16_lossy(&buffer);
        assert_eq!(rendered, "\"C:\\A B\\\\\"\"say \\\"hi\\\"\"");
    }

    #[test]
    fn parse_ctrl_c_helper_pid_accepts_valid_invocation_only() {
        assert_eq!(
            super::parse_ctrl_c_helper_pid(["exe", "--internal-ctrl-c", "1234"]),
            Some(Ok(1234))
        );
        assert_eq!(super::parse_ctrl_c_helper_pid(["exe"]), None);
        assert_eq!(
            super::parse_ctrl_c_helper_pid(["exe", "--other", "1234"]),
            None
        );
        for args in [
            vec!["exe", "--internal-ctrl-c", "0"],
            vec!["exe", "--internal-ctrl-c", "abc"],
            vec!["exe", "--internal-ctrl-c", "-1"],
            vec!["exe", "--internal-ctrl-c", "+1234"],
            vec!["exe", "--internal-ctrl-c", "4294967296"],
            vec!["exe", "--internal-ctrl-c", "1234", "extra"],
            vec!["exe", "--internal-ctrl-c"],
        ] {
            assert_eq!(
                super::parse_ctrl_c_helper_pid(args),
                Some(Err(())),
                "invalid helper arguments must be rejected"
            );
        }
    }
}
