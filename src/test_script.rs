//! Test support for scripts that a test writes and then runs.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes an executable script from a child process.
///
/// If the test process wrote the file, a child spawned by another test thread
/// could inherit the open descriptor, and Linux would then refuse to run the
/// script with "Text file busy".
pub fn write_script(path: &Path, contents: &str) {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "/bin/cat > \"$1\" && /bin/chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
}
