use std::process::Child;

#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

pub struct WakeLock {
    child: Option<Child>,
}

impl WakeLock {
    pub fn new() -> Self {
        Self {
            child: spawn_wake_lock(),
        }
    }
}

impl Default for WakeLock {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WakeLock {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_wake_lock() -> Option<Child> {
    Command::new("caffeinate")
        .args(["-dimsu", "-w", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

#[cfg(not(target_os = "macos"))]
fn spawn_wake_lock() -> Option<Child> {
    None
}
