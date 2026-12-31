//! Takes rights away from the driver that it does not need.
//!
//! It handles whatever anyone nearby sends over the air, so if something
//! there could ever take it over, it should find nothing to use: no files of
//! the users, no programs to start, no network of its own.

use std::ffi::{CStr, c_char, c_int};
use std::net::TcpListener;
use std::process::{Command, ExitCode, Stdio};
use std::ptr;
use std::{fs, io};

/// The adapter itself needs services of the system that are hard to list, so
/// this names what is forbidden. Open files and streams stay usable.
const PROFILE: &CStr = c"(version 1)
(allow default)
(deny network*)
(deny process-fork)
(deny process-exec*)
(deny signal)
(allow signal (target self))
(deny file-write*)
(deny file-read* (subpath \"/Users\") (subpath \"/Volumes\")
    (subpath \"/private/tmp\") (subpath \"/private/var/folders\"))
";

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
}

/// Cannot be undone, not even by this process.
pub fn confine() -> io::Result<()> {
    let mut error = ptr::null_mut();
    // SAFETY: the profile ends with a null byte, and `error` can be written.
    if unsafe { sandbox_init(PROFILE.as_ptr(), 0, &raw mut error) } == 0 {
        return Ok(());
    }
    let mut why = String::from("sandbox");
    if !error.is_null() {
        // SAFETY: on failure this is a string, to be freed like this.
        unsafe {
            why = CStr::from_ptr(error).to_string_lossy().into_owned();
            sandbox_free_error(error);
        }
    }
    Err(io::Error::other(why))
}

/// For the tests: what is still possible afterwards.
pub fn check() -> ExitCode {
    let file = "/private/tmp/ar9271-confined";
    // Ends by itself when its input closes.
    let other = Command::new("/bin/cat").stdin(Stdio::piped()).spawn();
    let Ok(other) = other else {
        return ExitCode::FAILURE;
    };
    let attempts = || {
        [
            ("users", fs::read_dir("/Users").is_ok()),
            ("write", fs::write(file, "x").is_ok()),
            ("network", TcpListener::bind("127.0.0.1:0").is_ok()),
            (
                "signal",
                // SAFETY: means nothing to a process that runs.
                unsafe { libc::kill(other.id() as libc::pid_t, libc::SIGCONT) } == 0,
            ),
            ("program", Command::new("/usr/bin/true").status().is_ok()),
        ]
    };
    println!("before: {:?}", attempts());
    let _ = fs::remove_file(file);
    if let Err(e) = confine() {
        println!("{e}");
        return ExitCode::FAILURE;
    }
    println!("after: {:?}", attempts());
    ExitCode::SUCCESS
}
