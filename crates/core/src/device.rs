use crate::error::{CoreError, Result};
use crate::models::DeviceProfile;
use crate::progress::{CoreEvent, EventSink, emit};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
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
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;

        let stdout = Arc::new(Mutex::new(String::new()));
        let stderr = Arc::new(Mutex::new(String::new()));
        let stdout_task = child
            .stdout
            .take()
            .map(|reader| tokio::spawn(stream_output(reader, Arc::clone(&stdout), sink.clone())));
        let stderr_task = child
            .stderr
            .take()
            .map(|reader| tokio::spawn(stream_output(reader, Arc::clone(&stderr), sink.clone())));

        let wait_result = tokio::time::timeout(timeout, child.wait()).await;
        let status = match wait_result {
            Ok(status) => status?,
            Err(_) => {
                let _ = child.kill().await;
                return Err(CoreError::Device(format!(
                    "fastboot timed out after {}s: {display_args}",
                    timeout.as_secs()
                )));
            }
        };
        if let Some(task) = stdout_task {
            let _ = task.await;
        }
        if let Some(task) = stderr_task {
            let _ = task.await;
        }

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
        Ok(output
            .stdout
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                match (fields.next(), fields.next()) {
                    (Some(serial), Some("fastboot")) => Some(serial.to_string()),
                    _ => None,
                }
            })
            .collect())
    }

    pub async fn getvar(&self, name: &str) -> Result<Option<String>> {
        let output = self
            .run(
                [OsString::from("getvar"), OsString::from(name)],
                Duration::from_secs(10),
                None,
            )
            .await?;
        parse_getvar(&format!("{}{}", output.stdout, output.stderr), name)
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
        let product = self.getvar("product").await?;
        let current_slot = self.getvar("current-slot").await?;
        let unlocked = self.getvar("unlocked").await?;
        let userspace = self
            .getvar("is-userspace")
            .await?
            .map(|value| value.eq_ignore_ascii_case("yes"))
            .unwrap_or(false);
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
                        emit(
                            &sink,
                            CoreEvent::DeviceConnected {
                                serial: snapshot.serial.clone(),
                                product: snapshot.product.clone(),
                                userspace_fastboot: snapshot.userspace_fastboot,
                                validation_error: None,
                            },
                        );
                        return Ok(snapshot);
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
            .ok_or_else(|| CoreError::Device("device did not report product".into()))?;
        if !product.eq_ignore_ascii_case(profile.codename) {
            return Err(CoreError::Device(format!(
                "selected {}, but connected device reports product '{product}'",
                profile.display_name
            )));
        }
        match self.unlocked.as_deref() {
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

fn parse_getvar(output: &str, name: &str) -> Result<Option<String>> {
    let prefix = format!("{name}:");
    for line in output.lines() {
        if let Some((_, value)) = line.trim().split_once(&prefix) {
            return Ok(Some(value.trim().to_string()));
        }
    }
    if output.contains(&format!("unknown variable {name}"))
        || output.contains(&format!("getvar:{name}")) && output.contains("FAIL")
    {
        return Ok(None);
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
    let mut buffer = [0u8; 2048];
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
    use super::parse_getvar;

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
    }
}
