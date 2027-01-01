use crate::error::{CoreError, Result};
use crate::models::DeviceProfile;
use crate::progress::{CoreEvent, EventSink, emit};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Clone)]
pub struct Fastboot {
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct FastbootOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

impl Fastboot {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn run<I, S>(
        &self,
        args: I,
        timeout: Duration,
        sink: Option<EventSink>,
    ) -> Result<FastbootOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect::<Vec<_>>();
        let display_args = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(sink) = &sink {
            emit(
                sink,
                CoreEvent::FlashOutput {
                    line: format!("$ fastboot {display_args}"),
                },
            );
        }

        let mut child = Command::new(&self.path)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .env_remove("ANDROID_SERIAL")
            .env_remove("FASTBOOT_DEVICE")
            .env_remove("POSIXLY_CORRECT")
            .spawn()?;

        let stdout = Arc::new(Mutex::new(String::new()));
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut stdout_task = child.stdout.take().map(|reader| {
            let stdout = Arc::clone(&stdout);
            let sink = sink.clone();
            tokio::spawn(async move {
                let _ = stream_output(reader, stdout, sink).await;
            })
        });
        let mut stderr_task = child.stderr.take().map(|reader| {
            let stderr = Arc::clone(&stderr);
            let sink = sink.clone();
            tokio::spawn(async move {
                let _ = stream_output(reader, stderr, sink).await;
            })
        });

        let status = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                let _ = child.kill().await;
                abort_tasks(stdout_task.take(), stderr_task.take()).await;
                return Err(CoreError::Io(error));
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                abort_tasks(stdout_task.take(), stderr_task.take()).await;
                return Err(CoreError::Device(format!(
                    "fastboot timed out after {}s: {display_args}",
                    timeout.as_secs()
                )));
            }
        };

        await_tasks(stdout_task, stderr_task).await;

        let stdout = stdout.lock().map(|value| value.clone()).unwrap_or_default();
        let stderr = stderr.lock().map(|value| value.clone()).unwrap_or_default();
        Ok(FastbootOutput {
            stdout,
            stderr,
            success: status.success(),
        })
    }

    pub async fn run_strict<I, S>(
        &self,
        args: I,
        timeout: Duration,
        sink: Option<EventSink>,
    ) -> Result<FastbootOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect::<Vec<_>>();
        let display_args = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let output = self.run(args, timeout, sink).await?;
        if !output.success {
            return Err(CoreError::Fastboot {
                command: display_args,
                output: format!("{}{}", output.stdout, output.stderr),
            });
        }
        Ok(output)
    }

    pub async fn devices(&self) -> Result<Vec<String>> {
        let output = self
            .run_strict(["devices"], Duration::from_secs(10), None)
            .await?;
        Ok(parse_devices_output(&output.stdout))
    }

    pub async fn getvar(&self, name: &str, serial: Option<&str>) -> Result<Option<String>> {
        let mut args = Vec::new();
        if let Some(serial) = serial {
            args.push(OsString::from("-s"));
            args.push(OsString::from(serial));
        }
        args.push(OsString::from("getvar"));
        args.push(OsString::from(name));

        let output = self.run(args, Duration::from_secs(10), None).await?;
        let combined = format!("{}\n{}", output.stdout, output.stderr);
        if let Some(value) = parse_getvar(&combined, name)? {
            return Ok(Some(value));
        }

        let lower = combined.to_ascii_lowercase();
        if (combined.contains(&format!("getvar:{name}")) && combined.contains("FAIL"))
            || lower.contains("variable not found")
            || lower.contains("unknown variable")
        {
            return Ok(None);
        }

        Err(CoreError::Device(format!(
            "getvar {name} did not return a value (exit success={}): {}",
            output.success,
            combined.trim()
        )))
    }

    pub async fn snapshot(&self) -> Result<DeviceSnapshot> {
        let serials = self.devices().await?;
        if serials.is_empty() {
            return Err(CoreError::Device("no fastboot device connected".into()));
        }
        if serials.len() > 1 {
            return Err(CoreError::Device(format!(
                "{} fastboot devices connected; connect exactly one",
                serials.len()
            )));
        }
        let serial = serials[0].clone();
        let product = self.getvar("product", Some(&serial)).await?;
        let current_slot = self.getvar("current-slot", Some(&serial)).await?;
        let unlocked = self.getvar("unlocked", Some(&serial)).await?;
        let userspace_value = self.getvar("is-userspace", Some(&serial)).await?;
        let userspace = match userspace_value.as_deref() {
            Some(value) if value.eq_ignore_ascii_case("yes") => true,
            Some(value) if value.eq_ignore_ascii_case("no") => false,
            Some(value) => {
                return Err(CoreError::Device(format!(
                    "unexpected is-userspace value: {value}"
                )));
            }
            None => false,
        };

        let after = self.devices().await?;
        if after.len() != 1 || after[0] != serial {
            return Err(CoreError::Device(
                "fastboot device set changed while probing device".into(),
            ));
        }

        Ok(DeviceSnapshot {
            serial,
            product,
            current_slot,
            unlocked,
            userspace_fastboot: userspace,
        })
    }

    pub async fn wait_for_device(
        &self,
        userspace_fastboot: bool,
        expected_serial: Option<&str>,
        profile: &DeviceProfile,
        timeout: Duration,
        sink: EventSink,
    ) -> Result<DeviceSnapshot> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut announced = false;
        loop {
            match self.snapshot().await {
                Ok(snapshot) => {
                    if snapshot.userspace_fastboot == userspace_fastboot
                        && expected_serial
                            .map(|serial| serial == snapshot.serial)
                            .unwrap_or(true)
                    {
                        return match snapshot.validate_for_profile(profile) {
                            Ok(()) => {
                                emit(
                                    &sink,
                                    CoreEvent::DeviceConnected {
                                        serial: snapshot.serial.clone(),
                                        product: snapshot.product.clone(),
                                        userspace_fastboot: snapshot.userspace_fastboot,
                                        validation_error: None,
                                    },
                                );
                                Ok(snapshot)
                            }
                            Err(error) => {
                                emit(
                                    &sink,
                                    CoreEvent::DeviceConnected {
                                        serial: snapshot.serial.clone(),
                                        product: snapshot.product.clone(),
                                        userspace_fastboot: snapshot.userspace_fastboot,
                                        validation_error: Some(error.to_string()),
                                    },
                                );
                                Err(error)
                            }
                        };
                    }
                }
                Err(_) => {
                    if !announced {
                        emit(&sink, CoreEvent::DeviceWaiting);
                        announced = true;
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CoreError::Device(format!(
                    "timed out waiting for {} fastboot device",
                    if userspace_fastboot {
                        "userspace"
                    } else {
                        "bootloader"
                    }
                )));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

async fn await_tasks(
    stdout_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
) {
    for task in [stdout_task, stderr_task].into_iter().flatten() {
        let mut task = task;
        if tokio::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

async fn abort_tasks(
    stdout_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
) {
    if let Some(task) = stdout_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = stderr_task {
        task.abort();
        let _ = task.await;
    }
}

#[derive(Clone, Debug)]
pub struct DeviceSnapshot {
    pub serial: String,
    pub product: Option<String>,
    pub current_slot: Option<String>,
    pub unlocked: Option<String>,
    pub userspace_fastboot: bool,
}

impl DeviceSnapshot {
    pub fn validate_for_profile(&self, profile: &DeviceProfile) -> Result<()> {
        let product = self
            .product
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CoreError::Device("device did not report product".into()))?;
        if !product.eq_ignore_ascii_case(profile.codename) {
            return Err(CoreError::Device(format!(
                "selected {}, but connected device reports product '{product}'",
                profile.display_name
            )));
        }
        match self.unlocked.as_deref().map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("yes") => {}
            Some(value) => {
                return Err(CoreError::Device(format!(
                    "bootloader appears locked (unlocked: {value}); flashing is not possible"
                )));
            }
            None if self.userspace_fastboot => {}
            None => {
                return Err(CoreError::Device(
                    "device did not report bootloader unlock state".into(),
                ));
            }
        }
        Ok(())
    }
}

fn parse_devices_output(output: &str) -> Vec<String> {
    let mut serials: Vec<String> = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        let Some(state) = fields.next() else {
            continue;
        };
        if !matches!(state, "fastboot" | "fastbootd" | "bootloader") || serial == "no" {
            continue;
        }
        if !serials.iter().any(|existing| existing == serial) {
            serials.push(serial.to_string());
        }
    }
    serials
}

fn parse_getvar(output: &str, name: &str) -> Result<Option<String>> {
    let prefix = format!("{name}:");
    for raw_line in output.lines() {
        let mut line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("(bootloader)") {
            line = rest.trim();
        }
        if let Some(value) = line.strip_prefix(&prefix) {
            let value = value.trim();
            if !value.is_empty() {
                return Ok(Some(value.to_string()));
            }
        }
    }
    Ok(None)
}

async fn stream_output<R>(
    mut reader: R,
    store: Arc<Mutex<String>>,
    sink: Option<EventSink>,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = [0u8; 4096];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&buffer[..read]).to_string();
        if let Ok(mut output) = store.lock() {
            output.push_str(&text);
        }
        if let Some(sink) = &sink {
            emit(sink, CoreEvent::FlashOutput { line: text });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_devices_output, parse_getvar};

    #[test]
    fn parses_getvar_from_stderr_style_output() {
        assert_eq!(
            parse_getvar("product: pong\nFinished. Total time: 0.001s\n", "product").unwrap(),
            Some("pong".to_string())
        );
        assert_eq!(
            parse_getvar("(bootloader) product: Pong\n", "product").unwrap(),
            Some("Pong".to_string())
        );
        assert_eq!(parse_getvar("notproduct: bad\n", "product").unwrap(), None);
        assert_eq!(parse_getvar("product: \n", "product").unwrap(), None);
        assert_eq!(
            parse_getvar("getvar:unlocked FAILED (variable not found)", "unlocked").unwrap(),
            None
        );
    }

    #[test]
    fn devices_parser_handles_fastbootd_bootloader_and_permissions() {
        let output = "S1\tfastboot\nS2\tfastbootd\nS3\tbootloader\nS4\tno permissions (missing udev rules)\nS1\tfastboot\n\n";
        assert_eq!(parse_devices_output(output), vec!["S1", "S2", "S3"]);
    }
}
