//! Minimal zero-dependency OS FFI bindings and platform constants.
//!
//! Centralizes every `unsafe extern` declaration, signal number, `waitid(2)` flag, and Windows
//! Job Object structure in one crate-private module so platform ABI details are never duplicated
//! across `exec` and `git`.

use std::process::{Child, Command};

#[cfg(unix)]
pub(crate) mod unix {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::thread;
    use std::time::Duration;

    pub(crate) const SIGHUP: i32 = 1;
    pub(crate) const SIGINT: i32 = 2;
    pub(crate) const SIGKILL: i32 = 9;
    pub(crate) const SIGTERM: i32 = 15;

    /// Architecture- and OS-accurate `SIGCONT` signal number.
    pub(crate) const SIGCONT: i32 = {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            #[cfg(any(
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "mips32r6",
                target_arch = "mips64r6"
            ))]
            {
                25
            }
            #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
            {
                19
            }
            #[cfg(not(any(
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "mips32r6",
                target_arch = "mips64r6",
                target_arch = "sparc",
                target_arch = "sparc64"
            )))]
            {
                18
            }
        }
        #[cfg(any(target_os = "solaris", target_os = "illumos"))]
        {
            25
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "solaris",
            target_os = "illumos"
        )))]
        {
            19
        }
    };

    unsafe extern "C" {
        #[link_name = "kill"]
        fn unix_kill(pid: i32, sig: i32) -> i32;
        fn getpgrp() -> i32;
    }

    /// Verified `waitid(2)` bindings for mainstream Unix targets (Linux, Android, Apple, FreeBSD).
    /// Other Unix targets use the safe fallbacks in the `not(...)` block below instead of guessing
    /// untested `siginfo_t` layouts and flag constants.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    ))]
    mod waitid_abi {
        use std::io;

        #[cfg(target_os = "freebsd")]
        type WaitId = i64;
        #[cfg(not(target_os = "freebsd"))]
        type WaitId = u32;

        const P_PID: i32 = if cfg!(target_os = "freebsd") { 0 } else { 1 };
        const WNOHANG: i32 = 1;
        const WEXITED: i32 = if cfg!(target_os = "freebsd") { 16 } else { 4 };
        const WSTOPPED: i32 = if cfg!(target_vendor = "apple") { 8 } else { 2 };
        const WNOWAIT: i32 = if cfg!(target_vendor = "apple") {
            0x0000_0020
        } else if cfg!(target_os = "freebsd") {
            0x0000_0008
        } else {
            0x0100_0000
        };

        /// Storage for `siginfo_t` (256 bytes, 8-byte aligned; exceeds Linux 128B, Apple 104B, and
        /// FreeBSD 80B layouts). `0[0]` is `si_signo`.
        #[repr(C, align(8))]
        struct SignalInfo([i32; 64]);

        unsafe extern "C" {
            fn waitid(kind: i32, id: WaitId, info: *mut SignalInfo, options: i32) -> i32;
        }

        fn wait_id(child: u32) -> io::Result<WaitId> {
            WaitId::try_from(child).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "child PID exceeds platform id_t",
                )
            })
        }

        pub(super) fn has_exited_unreaped(child: u32) -> io::Result<bool> {
            let id = wait_id(child)?;
            let mut info = SignalInfo([0; 64]);
            loop {
                // SAFETY: `info` is 256 bytes and 8-byte aligned, which exceeds `siginfo_t` on
                // Linux, Android, Apple, and FreeBSD. `WNOWAIT` leaves the child unreaped so
                // `Child::wait` still collects its exit status.
                let result =
                    unsafe { waitid(P_PID, id, &raw mut info, WEXITED | WNOHANG | WNOWAIT) };
                if result == 0 {
                    return Ok(info.0[0] != 0);
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }

        pub(super) fn has_stopped(child: u32) -> bool {
            let Ok(id) = wait_id(child) else {
                return false;
            };
            let mut info = SignalInfo([0; 64]);
            loop {
                // SAFETY: `info` is 256 bytes and 8-byte aligned. Without `WEXITED`, the child
                // stays unreaped so `Child::wait` still works.
                let result = unsafe { waitid(P_PID, id, &raw mut info, WSTOPPED | WNOHANG) };
                if result == 0 {
                    return info.0[0] != 0;
                }
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return false;
                }
            }
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    )))]
    mod waitid_abi {
        use std::io;

        pub(super) fn has_exited_unreaped(_child: u32) -> io::Result<bool> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }

        pub(super) fn has_stopped(_child: u32) -> bool {
            false
        }
    }

    pub(crate) fn configure_process_group(cmd: &mut Command, _shielded: bool) {
        // Place child in its own process group (pgid == child pid) so cancellation kills
        // grandchildren as well as the direct child.
        cmd.process_group(0);
    }

    pub(crate) fn terminate_process_tree(child: &mut Child) {
        let raw_pid = child.id();
        if let Ok(pid) = i32::try_from(raw_pid) {
            // SAFETY: sending signals to the negative process group id created by
            // `process_group(0)`. The caller has not reaped `child` yet, so `pid` cannot be
            // recycled before `SIGKILL`.
            unsafe {
                unix_kill(-pid, SIGTERM);
            }
            // Keep the leader unreaped for the full 200 ms grace period so grandchildren that trap
            // SIGTERM (such as `git add` removing `.git/index.lock`) can finish cleanup even if
            // the shell leader exits immediately, while preventing PID reuse before `SIGKILL`.
            thread::sleep(Duration::from_millis(200));
            unsafe {
                unix_kill(-pid, SIGKILL);
            }
        } else {
            let _ = child.kill();
        }
    }

    /// Whether `child` has exited and is waiting to be reaped (`WNOWAIT`), leaving its PID
    /// reserved.
    pub(crate) fn has_exited_unreaped(child: u32) -> io::Result<bool> {
        waitid_abi::has_exited_unreaped(child)
    }

    /// Send a signal to a process group. Its leader must still exist or remain unreaped.
    pub(crate) fn signal_group(group: u32, signal: i32) {
        if let Ok(group) = i32::try_from(group) {
            // SAFETY: `kill` only takes numeric PID/PGID and signal values.
            unsafe {
                unix_kill(-group, signal);
            }
        }
    }

    /// The process group of this process.
    pub(crate) fn own_group() -> i32 {
        // SAFETY: `getpgrp` takes no arguments and cannot fail.
        unsafe { getpgrp() }
    }

    /// Whether a child of this process has stopped since the last call. The system stops a process
    /// that reads from the terminal and is not in its foreground group.
    pub(crate) fn has_stopped(child: u32) -> bool {
        waitid_abi::has_stopped(child)
    }

    #[cfg(test)]
    pub(crate) fn process_exists(pid: i32) -> bool {
        // SAFETY: signal 0 only probes PID existence.
        unsafe { unix_kill(pid, 0) == 0 }
    }
}

#[cfg(windows)]
pub(crate) mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *const core::ffi::c_void, name: *const u16) -> isize;
        fn SetInformationJobObject(
            job: isize,
            class: u32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
        fn GetModuleHandleW(module_name: *const u16) -> isize;
        fn GetProcAddress(module: isize, proc_name: *const u8) -> *const core::ffi::c_void;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
        fn Thread32First(snapshot: isize, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry32) -> i32;
        fn OpenThread(access: u32, inherit_handle: i32, thread_id: u32) -> isize;
        fn ResumeThread(thread: isize) -> u32;
        fn CloseHandle(handle: isize) -> i32;
    }

    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    pub(crate) struct JobGuard(isize);

    impl Drop for JobGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` is an owned Job Object handle created by `CreateJobObjectW`.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(crate) fn configure_process_group(cmd: &mut Command, shielded: bool) {
        // Start the child with its primary thread suspended so `attach_job` can place it in the
        // Job Object BEFORE the process can execute a single instruction or spawn grandchildren.
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        // Place shielded children in a new console process group so console Ctrl+C does not kill
        // them mid-rollback or mid-settle.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let flags = if shielded {
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP
        } else {
            CREATE_SUSPENDED
        };
        cmd.creation_flags(flags);
    }

    pub(crate) fn attach_job(child: &Child) -> io::Result<JobGuard> {
        attach_job_to_handle(child.as_raw_handle() as isize)
    }

    pub(crate) fn attach_job_to_handle(proc_handle: isize) -> io::Result<JobGuard> {
        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

        #[repr(C)]
        struct IoCounters {
            read_op: u64,
            write_op: u64,
            other_op: u64,
            read_bytes: u64,
            write_bytes: u64,
            other_bytes: u64,
        }

        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic: JobObjectBasicLimitInformation,
            io: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        // SAFETY: Win32 Job Object creation, configuration, and assignment using valid C-layout
        // structs; the handle is closed immediately on every error path.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
            info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let info_len = u32::try_from(std::mem::size_of::<JobObjectExtendedLimitInformation>())
                .expect("JobObjectExtendedLimitInformation fits in u32");
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast(),
                info_len,
            );
            if ok == 0 {
                let err = io::Error::last_os_error();
                CloseHandle(job);
                return Err(err);
            }
            if AssignProcessToJobObject(job, proc_handle) == 0 {
                let err = io::Error::last_os_error();
                CloseHandle(job);
                return Err(err);
            }
            Ok(JobGuard(job))
        }
    }

    type NtResumeProcessFn = unsafe extern "system" fn(isize) -> i32;

    fn nt_resume_process() -> Option<NtResumeProcessFn> {
        use std::sync::OnceLock;
        static FN: OnceLock<Option<NtResumeProcessFn>> = OnceLock::new();
        *FN.get_or_init(|| {
            const NTDLL_W: [u16; 10] = [
                b'n' as u16,
                b't' as u16,
                b'd' as u16,
                b'l' as u16,
                b'l' as u16,
                b'.' as u16,
                b'd' as u16,
                b'l' as u16,
                b'l' as u16,
                0,
            ];
            // SAFETY: `ntdll.dll` stays loaded for the lifetime of every Windows user-mode
            // process, and `NtResumeProcess` has the `extern "system" fn(HANDLE) -> NTSTATUS`
            // signature. If absent, callers fall back to `CreateToolhelp32Snapshot`.
            unsafe {
                let module = GetModuleHandleW(NTDLL_W.as_ptr());
                if module == 0 {
                    return None;
                }
                let addr = GetProcAddress(module, c"NtResumeProcess".as_ptr().cast::<u8>());
                if addr.is_null() {
                    return None;
                }
                Some(std::mem::transmute::<
                    *const core::ffi::c_void,
                    NtResumeProcessFn,
                >(addr))
            }
        })
    }

    pub(crate) fn resume_process(child: &mut Child) -> io::Result<()> {
        resume_process_with(child, nt_resume_process())
    }

    pub(super) fn resume_process_with(
        child: &mut Child,
        nt_resume: Option<NtResumeProcessFn>,
    ) -> io::Result<()> {
        // Fast O(1) resume via `NtResumeProcess` instead of snapshotting every thread on the
        // system with `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)` on every child spawn.
        if let Some(nt_resume) = nt_resume {
            // SAFETY: `child.as_raw_handle()` is an owned process handle created by
            // `CreateProcessW` with `PROCESS_ALL_ACCESS` (including `PROCESS_SUSPEND_RESUME`).
            let status = unsafe { nt_resume(child.as_raw_handle() as isize) };
            if status >= 0 {
                return Ok(());
            }
        }
        resume_process_toolhelp(child)
    }

    fn resume_process_toolhelp(child: &mut Child) -> io::Result<()> {
        const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
        const THREAD_SUSPEND_RESUME: u32 = 0x0002;
        const INVALID_HANDLE_VALUE: isize = -1;

        let pid = child.id();
        // SAFETY: Win32 thread snapshot enumeration scoped to threads owned by `pid`; every
        // opened handle is closed before returning.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == 0 || snap == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: ThreadEntry32 = std::mem::zeroed();
            entry.dw_size = u32::try_from(std::mem::size_of::<ThreadEntry32>())
                .expect("ThreadEntry32 fits in u32");
            let mut resumed_any = false;
            let mut last_err = None;
            if Thread32First(snap, &raw mut entry) != 0 {
                loop {
                    if entry.th32_owner_process_id == pid {
                        let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id);
                        if thread != 0 {
                            if ResumeThread(thread) == u32::MAX {
                                last_err = Some(io::Error::last_os_error());
                            } else {
                                resumed_any = true;
                            }
                            CloseHandle(thread);
                        } else {
                            last_err = Some(io::Error::last_os_error());
                        }
                    }
                    if Thread32Next(snap, &raw mut entry) == 0 {
                        break;
                    }
                }
            } else {
                last_err = Some(io::Error::last_os_error());
            }
            CloseHandle(snap);
            if resumed_any {
                Ok(())
            } else {
                Err(last_err.unwrap_or_else(|| {
                    io::Error::other(format!("failed to resume suspended process {pid}"))
                }))
            }
        }
    }
}

#[cfg(windows)]
pub(crate) type Job = windows::JobGuard;
#[cfg(not(windows))]
pub(crate) type Job = ();

pub(crate) fn configure_process_group(cmd: &mut Command, shielded: bool) {
    #[cfg(unix)]
    unix::configure_process_group(cmd, shielded);
    #[cfg(windows)]
    windows::configure_process_group(cmd, shielded);
    #[cfg(not(any(unix, windows)))]
    let _ = (cmd, shielded);
}

// Windows can fail while creating, attaching, or resuming the job object.
#[cfg_attr(not(windows), allow(clippy::unnecessary_wraps))]
pub(crate) fn attach_and_resume_job(child: &mut Child) -> std::io::Result<Job> {
    #[cfg(windows)]
    {
        let job = windows::attach_job(child)?;
        windows::resume_process(child)?;
        Ok(job)
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        Ok(())
    }
}

pub(crate) fn terminate_process_tree(child: &mut Child) {
    #[cfg(unix)]
    unix::terminate_process_tree(child);
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

#[cfg(all(test, windows))]
mod windows_resume_tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::windows;

    unsafe extern "system" fn failing_nt_resume(_handle: isize) -> i32 {
        // STATUS_ACCESS_DENIED (0xC0000022 as signed i32)
        -1_073_741_790
    }

    fn spawn_suspended_cmd() -> std::process::Child {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "exit", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        windows::configure_process_group(&mut cmd, false);
        cmd.spawn().expect("spawn suspended cmd")
    }

    fn wait_with_timeout(child: &mut std::process::Child, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                assert!(status.success(), "child failed: {status}");
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child remained suspended beyond {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn resume_process_falls_back_to_toolhelp_when_symbol_absent_or_negative_status() {
        // 1. Missing symbol path (`None`) falls back to `CreateToolhelp32Snapshot`.
        let mut child_none = spawn_suspended_cmd();
        let _job_none = windows::attach_job(&child_none).expect("attach job");
        windows::resume_process_with(&mut child_none, None).expect("toolhelp fallback on None");
        wait_with_timeout(&mut child_none, Duration::from_secs(10));

        // 2. Negative NTSTATUS path falls back to `CreateToolhelp32Snapshot`.
        let mut child_err = spawn_suspended_cmd();
        let _job_err = windows::attach_job(&child_err).expect("attach job");
        windows::resume_process_with(&mut child_err, Some(failing_nt_resume))
            .expect("toolhelp fallback on negative NTSTATUS");
        wait_with_timeout(&mut child_err, Duration::from_secs(10));
    }
}
