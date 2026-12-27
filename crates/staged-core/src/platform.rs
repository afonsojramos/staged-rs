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

    /// Platform `id_t` passed to `waitid(2)`: 64-bit signed on FreeBSD/DragonFly, 32-bit signed
    /// on Solaris/illumos, and 32-bit unsigned elsewhere.
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    type WaitId = i64;
    #[cfg(any(target_os = "solaris", target_os = "illumos"))]
    type WaitId = i32;
    #[cfg(not(any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "solaris",
        target_os = "illumos"
    )))]
    type WaitId = u32;

    const P_PID: i32 = if cfg!(any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "solaris",
        target_os = "illumos"
    )) {
        0
    } else if cfg!(target_os = "openbsd") {
        2
    } else {
        1
    };

    const WNOHANG: i32 = if cfg!(any(target_os = "solaris", target_os = "illumos")) {
        0x40
    } else {
        1
    };

    const WEXITED: i32 = if cfg!(any(target_os = "freebsd", target_os = "dragonfly")) {
        16
    } else if cfg!(target_os = "netbsd") {
        0x0000_0020
    } else if cfg!(any(target_os = "solaris", target_os = "illumos")) {
        1
    } else {
        4
    };

    const WSTOPPED: i32 = if cfg!(target_vendor = "apple") {
        8
    } else if cfg!(any(target_os = "solaris", target_os = "illumos")) {
        4
    } else {
        2
    };

    const WNOWAIT: i32 = if cfg!(target_vendor = "apple") {
        0x0000_0020
    } else if cfg!(any(target_os = "freebsd", target_os = "dragonfly")) {
        0x0000_0008
    } else if cfg!(target_os = "openbsd") {
        0x0000_0010
    } else if cfg!(target_os = "netbsd") {
        0x0001_0000
    } else if cfg!(any(target_os = "solaris", target_os = "illumos")) {
        0x0000_0080
    } else {
        0x0100_0000
    };

    /// Storage for `siginfo_t` (256 bytes, 8-byte aligned; at least as large as `siginfo_t` on
    /// every supported Unix system, including 128-byte Linux, 136-byte 64-bit OpenBSD, and
    /// 256-byte 64-bit Solaris/illumos). `0[0]` is always `si_signo`.
    #[repr(C, align(8))]
    struct SignalInfo([i32; 64]);

    fn wait_id(child: u32) -> io::Result<WaitId> {
        WaitId::try_from(child).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "child PID exceeds platform id_t",
            )
        })
    }

    unsafe extern "C" {
        #[link_name = "kill"]
        fn unix_kill(pid: i32, sig: i32) -> i32;
        fn getpgrp() -> i32;
        fn waitid(kind: i32, id: WaitId, info: *mut SignalInfo, options: i32) -> i32;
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
        let id = wait_id(child)?;
        let mut info = SignalInfo([0; 64]);
        loop {
            // SAFETY: `info` is 256 bytes and 8-byte aligned, which is at least as large as
            // `siginfo_t` on every supported Unix system (including 256-byte 64-bit
            // Solaris/illumos and 136-byte 64-bit OpenBSD). `WNOWAIT` leaves the child unreaped
            // so `Child::wait` still collects its exit status.
            let result = unsafe { waitid(P_PID, id, &raw mut info, WEXITED | WNOHANG | WNOWAIT) };
            if result == 0 {
                return Ok(info.0[0] != 0);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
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
        // `CLD_STOPPED` in DragonFly BSD `<sys/_siginfo.h>`.
        const DRAGONFLY_CLD_STOPPED: i32 = 5;
        let Ok(id) = wait_id(child) else {
            return false;
        };
        let mut info = SignalInfo([0; 64]);
        loop {
            // SAFETY: `info` is 256 bytes and 8-byte aligned, at least as large as `siginfo_t` on
            // every supported Unix system (including 256-byte 64-bit Solaris/illumos). Without
            // `WEXITED`, the child stays unreaped so `Child::wait` still works.
            let result = unsafe { waitid(P_PID, id, &raw mut info, WSTOPPED | WNOHANG) };
            if result == 0 {
                // The first field is `si_signo`, which stays 0 when nothing has happened.
                // On DragonFly BSD, `waitid` for a stopped child leaves `si_signo` as 0 and sets
                // `si_code` (`info.0[2]`) to `CLD_STOPPED`.
                return info.0[0] != 0
                    || (cfg!(target_os = "dragonfly") && info.0[2] == DRAGONFLY_CLD_STOPPED);
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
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

    pub(crate) fn resume_process(child: &mut Child) -> io::Result<()> {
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
                            if ResumeThread(thread) != u32::MAX {
                                resumed_any = true;
                            } else {
                                last_err = Some(io::Error::last_os_error());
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
