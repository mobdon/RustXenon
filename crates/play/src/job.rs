//! A Windows job object that kills every process in it when its last handle
//! closes. The launcher keeps one for its whole life and puts each game in it,
//! so a launcher that crashes, is killed or is closed never leaves an orphan
//! game holding the save folder and the GPU. Windows only: the tests run only
//! on Windows.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

/// An unnamed job with kill-on-close set; dropping it kills what is in it.
#[derive(Debug)]
pub struct Job(HANDLE);

impl Job {
    /// A new empty job.
    pub fn new() -> io::Result<Job> {
        // SAFETY: null attributes and name are allowed: a private job.
        let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Owned from here, so an error below still closes it.
        let job = Job(h);
        // SAFETY: a plain C struct; all zero means no limits.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the pointer and size describe `info`, which outlives the call.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Puts a started process in the job.
    ///
    /// shortcut: anything the child starts before this call stays outside the
    /// job; starting it suspended would close that gap if a game ever spawns
    /// helpers at once.
    pub fn add(&self, child: &Child) -> io::Result<()> {
        // SAFETY: both handles are open: the job is ours, the child's is held by `child`.
        if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateJobObjectW and is closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// A harmless child that would idle for about 30 s if nothing killed it.
    fn idle_child() -> Child {
        Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start ping")
    }

    /// Waits up to `limit` for the child to end.
    fn ended_within(child: &mut Child, limit: Duration) -> bool {
        let t = Instant::now();
        while t.elapsed() < limit {
            if child.try_wait().expect("try_wait").is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn closing_the_job_kills_the_child() {
        let job = Job::new().expect("job");
        let mut child = idle_child();
        job.add(&child).expect("assign");
        assert!(child.try_wait().unwrap().is_none(), "child ended too early");
        drop(job);
        let ended = ended_within(&mut child, Duration::from_secs(5));
        if !ended {
            let _ = child.kill();
        }
        assert!(ended, "child still running after the job closed");
    }

    #[test]
    fn a_child_outside_the_job_lives_on() {
        let job = Job::new().expect("job");
        let mut child = idle_child();
        drop(job);
        let ended = ended_within(&mut child, Duration::from_millis(500));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!ended, "a child never added was killed");
    }
}
