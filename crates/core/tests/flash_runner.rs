use nothing_flasher_core::Fastboot;
use nothing_flasher_core::flash::execute_flash_plan;
use nothing_flasher_core::models::{
    DeviceProfile, FlashOptions, VerificationReport, VerifiedImage, pong_profile,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

fn write_fake_fastboot(root: &Path, fail_partition: Option<&str>) -> (PathBuf, PathBuf, PathBuf) {
    let state_path = root.join("mode");
    let log_path = root.join("fastboot.log");
    let fake_path = root.join("fastboot");
    std::fs::write(&state_path, "bootloader").unwrap();
    let fail_partition = fail_partition.unwrap_or("");

    let script = format!(
        r#"#!/bin/sh
state_file='{}'
log_file='{}'
fail_partition='{}'
serial=""
if [ "$1" = "-s" ]; then
  serial="$2"
  shift 2
fi
mode=$(cat "$state_file")
case "$1" in
  devices)
    printf 'FAKE_SERIAL\tfastboot\n'
    exit 0
    ;;
  getvar)
    case "$2" in
      product) echo 'product: pong' ;;
      current-slot) echo 'current-slot: a' ;;
      unlocked) echo 'unlocked: yes' ;;
      is-userspace)
        if [ "$mode" = userspace ]; then echo 'is-userspace: yes'; else echo 'is-userspace: no'; fi
        ;;
      *) echo "unknown variable $2" ;;
    esac
    exit 0
    ;;
  reboot)
    printf '%s|%s\n' "$serial" "$*" >> "$log_file"
    if [ "$2" = fastboot ]; then echo userspace > "$state_file"; fi
    if [ "$2" = bootloader ]; then echo bootloader > "$state_file"; fi
    echo 'OKAY'
    exit 0
    ;;
  flash|erase|set_active|wipe-super)
    printf '%s|%s\n' "$serial" "$*" >> "$log_file"
    if [ "$1" = flash ] && [ "$2" = "$fail_partition" ]; then
      echo 'simulated flash failure' >&2
      exit 1
    fi
    echo 'OKAY'
    exit 0
    ;;
esac
echo "unexpected command $*" >&2
exit 1
"#,
        state_path.display(),
        log_path.display(),
        fail_partition
    );
    std::fs::write(&fake_path, script).unwrap();
    let mut permissions = std::fs::metadata(&fake_path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&fake_path, permissions).unwrap();
    (fake_path, state_path, log_path)
}

fn prepare_report(root: &Path, profile: &DeviceProfile) -> VerificationReport {
    for image in profile.required_images() {
        std::fs::write(root.join(&image), b"image").unwrap();
    }
    std::fs::write(root.join(profile.super_empty_file_name), b"super").unwrap();
    VerificationReport {
        build: "Pong_Test".into(),
        directory: root.to_path_buf(),
        files: profile
            .required_images()
            .into_iter()
            .map(|file_name| VerifiedImage {
                file_name,
                sha256: "unused".into(),
                size: 1,
            })
            .collect(),
    }
}

#[tokio::test]
async fn strict_plan_executes_in_order_against_fake_fastboot() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let profile = pong_profile();
    let (fake_path, state_path, log_path) = write_fake_fastboot(root, None);
    let report = prepare_report(root, &profile);

    let (tx, _rx) = mpsc::unbounded_channel();
    execute_flash_plan(
        Fastboot::new(fake_path),
        profile.clone(),
        report,
        "FAKE_SERIAL",
        FlashOptions::default(),
        tx,
    )
    .await
    .unwrap();

    let log = std::fs::read_to_string(&log_path).unwrap();
    let lines = log.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 41);
    assert!(lines.iter().all(|line| line.starts_with("FAKE_SERIAL|")));
    assert_eq!(lines[0], "FAKE_SERIAL|set_active a");
    assert_eq!(lines[1], "FAKE_SERIAL|erase userdata");
    assert_eq!(lines[2], "FAKE_SERIAL|erase metadata");
    assert!(log.contains(&format!("flash boot_a {}", root.join("boot.img").display())));
    assert!(log.contains("reboot fastboot"));
    assert!(log.contains(&format!(
        "flash system_a {}",
        root.join("system.img").display()
    )));
    assert!(!log.contains("flash system_b"));
    assert!(log.contains(&format!(
        "wipe-super {}",
        root.join(profile.super_empty_file_name).display()
    )));
    assert_eq!(
        lines.last().unwrap(),
        &format!(
            "FAKE_SERIAL|flash vbmeta_vendor_a {}",
            root.join("vbmeta_vendor.img").display()
        )
    );
    assert_eq!(
        std::fs::read_to_string(&state_path).unwrap().trim(),
        "userspace"
    );
    let checkpoint = std::fs::read_to_string(root.join("flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"success\""));
}

#[tokio::test]
async fn replacement_serial_is_refused_before_any_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let profile = pong_profile();
    let (fake_path, _state_path, log_path) = write_fake_fastboot(root, None);
    let report = prepare_report(root, &profile);

    let (tx, _rx) = mpsc::unbounded_channel();
    let result = execute_flash_plan(
        Fastboot::new(fake_path),
        profile,
        report,
        "CONFIRMED_SERIAL",
        FlashOptions::default(),
        tx,
    )
    .await;

    let error = result.unwrap_err().to_string();
    assert!(error.contains("refusing to flash a replacement device"));
    assert!(!log_path.exists());
}

#[tokio::test]
async fn fastboot_failure_aborts_without_continuing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let profile = pong_profile();
    let (fake_path, _state_path, log_path) = write_fake_fastboot(root, Some("modem_a"));
    let report = prepare_report(root, &profile);

    let (tx, _rx) = mpsc::unbounded_channel();
    let result = execute_flash_plan(
        Fastboot::new(fake_path),
        profile,
        report,
        "FAKE_SERIAL",
        FlashOptions::default(),
        tx,
    )
    .await;
    assert!(result.is_err());

    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("flash modem_a"));
    assert!(!log.contains("flash system_a"));
    assert!(!log.contains("wipe-super"));
    let checkpoint = std::fs::read_to_string(root.join("flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"aborted\""));
    assert!(checkpoint.contains("simulated flash failure"));
}
