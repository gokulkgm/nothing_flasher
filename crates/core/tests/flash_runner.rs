use nothing_flasher_core::Fastboot;
use nothing_flasher_core::flash::execute_flash_plan;
use nothing_flasher_core::lock::{LockMode, acquire_flash_lock};
use nothing_flasher_core::models::{
    DeviceProfile, FlashOptions, PipelineStage, VerificationReport, VerifiedImage, pong_profile,
};
use nothing_flasher_core::progress::CoreEvent;
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

struct FakeDevice {
    fake_path: PathBuf,
    state_path: PathBuf,
    log_path: PathBuf,
    all_log_path: PathBuf,
}

fn write_fake_fastboot(root: &Path, fail_partition: Option<&str>) -> FakeDevice {
    let state_path = root.join("mode");
    let slot_path = root.join("slot");
    let product_path = root.join("product");
    let unlocked_path = root.join("unlocked");
    let ignore_slot_path = root.join("ignore_set_active");
    let log_path = root.join("fastboot.log");
    let all_log_path = root.join("all.log");
    let fake_path = root.join("fastboot");

    std::fs::write(&state_path, "bootloader").unwrap();
    std::fs::write(&slot_path, "b").unwrap();
    std::fs::write(&product_path, "pong").unwrap();
    std::fs::write(&unlocked_path, "yes").unwrap();
    let fail_partition = fail_partition.unwrap_or("");

    let script = format!(
        r#"#!/bin/sh
state_file='{state}'
slot_file='{slot}'
product_file='{product}'
unlocked_file='{unlocked}'
ignore_slot_file='{ignore_slot}'
log_file='{log}'
all_log_file='{all_log}'
fail_partition='{fail_partition}'
root_dir='{root}'

raw="$*"
serial=""
while [ $# -gt 0 ]; do
  case "$1" in
    -s) serial="$2"; shift 2 ;;
    --disable-verity|--disable-verification) shift ;;
    *) break ;;
  esac
done
mode=$(cat "$state_file")

if [ "$1" = "devices" ]; then
  if [ "$mode" = "userspace" ]; then
    printf 'FAKE_SERIAL\tfastbootd\n'
  else
    printf 'FAKE_SERIAL\tfastboot\n'
  fi
  exit 0
fi

printf '%s\n' "$raw" >> "$all_log_file"
if [ -z "$serial" ]; then
  echo "missing -s serial on: $raw" >&2
  exit 1
fi

case "$1" in
  getvar)
    case "$2" in
      product) echo "product: $(cat "$product_file")" ;;
      current-slot)
        if [ -f "$ignore_slot_file" ]; then
          echo 'current-slot: b'
        else
          echo "current-slot: $(cat "$slot_file")"
        fi
        ;;
      unlocked) echo "unlocked: $(cat "$unlocked_file")" ;;
      is-userspace)
        if [ "$mode" = userspace ]; then echo 'is-userspace: yes'; else echo 'is-userspace: no'; fi
        ;;
      *) echo "getvar:$2 FAILED (variable not found)" >&2 ;;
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
    if [ "$1" = flash ] && [ "$2" = modem_a ] && [ -f "$root_dir/drop_mode_on_modem" ]; then
      echo bootloader > "$state_file"
    fi
    if [ "$1" = set_active ] && [ ! -f "$ignore_slot_file" ]; then
      echo "$2" > "$slot_file"
    fi
    echo 'OKAY'
    exit 0
    ;;
esac
echo "unexpected command $*" >&2
exit 1
"#,
        state = state_path.display(),
        slot = slot_path.display(),
        product = product_path.display(),
        unlocked = unlocked_path.display(),
        ignore_slot = ignore_slot_path.display(),
        log = log_path.display(),
        all_log = all_log_path.display(),
        fail_partition = fail_partition,
        root = root.display(),
    );
    std::fs::write(&fake_path, script).unwrap();
    let mut permissions = std::fs::metadata(&fake_path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&fake_path, permissions).unwrap();

    FakeDevice {
        fake_path,
        state_path,
        log_path,
        all_log_path,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn prepare_report(root: &Path, profile: &DeviceProfile) -> VerificationReport {
    std::fs::create_dir_all(root).unwrap();
    let mut files = Vec::new();
    for image in profile.required_images() {
        let bytes = format!("image-bytes-for-{image}");
        std::fs::write(root.join(&image), &bytes).unwrap();
        files.push(VerifiedImage {
            sha256: sha256_hex(bytes.as_bytes()),
            size: bytes.len() as u64,
            file_name: image,
        });
    }
    let super_bytes = include_bytes!("fixtures/super_empty_pong.img");
    std::fs::write(
        root.join(profile.super_empty_file_name),
        super_bytes.as_slice(),
    )
    .unwrap();
    VerificationReport {
        build: "Pong_Test".into(),
        directory: root.to_path_buf(),
        files,
    }
}

async fn run_plan(
    fake: &FakeDevice,
    report: VerificationReport,
    serial: &str,
    options: FlashOptions,
) -> (nothing_flasher_core::Result<()>, Vec<CoreEvent>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let result = execute_flash_plan(
        Fastboot::new(fake.fake_path.clone()),
        pong_profile(),
        report,
        serial,
        options,
        tx,
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (result, events)
}

#[tokio::test]
async fn strict_plan_executes_in_order_against_fake_fastboot() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), None);
    let report = prepare_report(&temp.path().join("extracted"), &profile);

    let (result, events) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    result.unwrap();

    let log = std::fs::read_to_string(&fake.log_path).unwrap();
    let lines = log.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 41);
    assert!(lines.iter().all(|line| line.starts_with("FAKE_SERIAL|")));
    assert_eq!(lines[0], "FAKE_SERIAL|set_active a");
    assert_eq!(lines[1], "FAKE_SERIAL|erase userdata");
    assert_eq!(lines[2], "FAKE_SERIAL|erase metadata");
    assert!(log.contains(&format!(
        "flash boot_a {}",
        temp.path().join("extracted/boot.img").display()
    )));
    assert!(log.contains("reboot fastboot"));
    assert!(log.contains("flash system_a "));
    assert!(!log.contains("flash system_b"));
    assert!(log.contains("wipe-super "));
    assert_eq!(
        lines.last().unwrap(),
        &format!(
            "FAKE_SERIAL|flash vbmeta_vendor_a {}",
            temp.path().join("extracted/vbmeta_vendor.img").display()
        )
    );
    assert_eq!(
        std::fs::read_to_string(&fake.state_path).unwrap().trim(),
        "userspace"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("slot"))
            .unwrap()
            .trim(),
        "a"
    );

    let all_log = std::fs::read_to_string(&fake.all_log_path).unwrap();
    assert!(
        all_log
            .lines()
            .all(|line| line.starts_with("-s FAKE_SERIAL "))
    );

    let stages = events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Stage(stage) => Some(*stage),
            _ => None,
        })
        .collect::<Vec<_>>();
    let pos = |target: PipelineStage| stages.iter().position(|s| *s == target).unwrap();
    assert!(pos(PipelineStage::WaitingForFastbootd) < pos(PipelineStage::FlashingFirmware));
    assert!(pos(PipelineStage::FlashingFirmware) < pos(PipelineStage::FlashingLogical));
    assert!(pos(PipelineStage::FlashingLogical) < pos(PipelineStage::Success));

    let checkpoint =
        std::fs::read_to_string(temp.path().join("extracted/flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"success\""));
    assert!(checkpoint.contains("\"serial\": \"FAKE_SERIAL\""));
}

#[tokio::test]
async fn replacement_serial_is_refused_before_any_write() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), None);
    let report = prepare_report(&temp.path().join("extracted"), &profile);

    let (result, _events) =
        run_plan(&fake, report, "CONFIRMED_SERIAL", FlashOptions::default()).await;

    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("refusing to flash a replacement device"),
        "{error}"
    );
    assert!(!fake.log_path.exists());
}

#[tokio::test]
async fn fastboot_failure_aborts_without_continuing() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), Some("modem_a"));
    let report = prepare_report(&temp.path().join("extracted"), &profile);

    let (result, events) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    let error = result.unwrap_err();
    assert!(error.to_string().contains("simulated flash failure"));

    let log = std::fs::read_to_string(&fake.log_path).unwrap();
    assert!(log.contains("flash modem_a"));
    assert!(!log.contains("flash system_a"));
    assert!(!log.contains("wipe-super"));
    let checkpoint =
        std::fs::read_to_string(temp.path().join("extracted/flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"aborted\""));
    assert!(checkpoint.contains("simulated flash failure"));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CoreEvent::Stage(PipelineStage::Aborted)))
    );
}

#[tokio::test]
async fn unwritable_checkpoint_never_aborts_success_or_masks_failure() {
    let profile = pong_profile();

    // Success case: checkpoint path is a directory so atomic rename always fails.
    let temp = tempfile::tempdir().unwrap();
    let fake = write_fake_fastboot(temp.path(), None);
    let report = prepare_report(&temp.path().join("extracted"), &profile);
    std::fs::create_dir(temp.path().join("extracted/flash-checkpoint.json")).unwrap();

    let (result, events) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    result.unwrap();
    assert_eq!(
        std::fs::read_to_string(&fake.log_path)
            .unwrap()
            .lines()
            .count(),
        41
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CoreEvent::Stage(PipelineStage::Success)))
    );

    // Failure case: original fastboot error must not be masked by checkpoint error.
    let temp2 = tempfile::tempdir().unwrap();
    let fake2 = write_fake_fastboot(temp2.path(), Some("modem_a"));
    let report2 = prepare_report(&temp2.path().join("extracted"), &profile);
    std::fs::create_dir(temp2.path().join("extracted/flash-checkpoint.json")).unwrap();

    let (result2, _) = run_plan(&fake2, report2, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(
        result2
            .unwrap_err()
            .to_string()
            .contains("simulated flash failure")
    );
}

#[tokio::test]
async fn tampered_image_or_super_empty_is_rejected_before_any_write() {
    let profile = pong_profile();

    let temp = tempfile::tempdir().unwrap();
    let fake = write_fake_fastboot(temp.path(), None);
    let report = prepare_report(&temp.path().join("extracted"), &profile);
    let boot_path = temp.path().join("extracted/boot.img");
    let mut original = std::fs::read(&boot_path).unwrap();
    original[0] ^= 0xff;
    std::fs::write(&boot_path, &original).unwrap();

    let (result, _) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(matches!(
        result.unwrap_err(),
        nothing_flasher_core::CoreError::ChecksumMismatch { .. }
    ));
    assert!(!fake.log_path.exists());
    let checkpoint =
        std::fs::read_to_string(temp.path().join("extracted/flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"aborted\""));

    let temp2 = tempfile::tempdir().unwrap();
    let fake2 = write_fake_fastboot(temp2.path(), None);
    let report2 = prepare_report(&temp2.path().join("extracted"), &profile);
    let super_path = temp2
        .path()
        .join("extracted")
        .join(profile.super_empty_file_name);
    let mut super_bytes = std::fs::read(&super_path).unwrap();
    super_bytes[0] ^= 0xff;
    std::fs::write(&super_path, &super_bytes).unwrap();

    let (result2, _) = run_plan(&fake2, report2, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(matches!(
        result2.unwrap_err(),
        nothing_flasher_core::CoreError::ChecksumMismatch { .. }
    ));
    assert!(!fake2.log_path.exists());
}

#[tokio::test]
async fn wrong_product_and_locked_bootloader_are_refused_before_writes() {
    let profile = pong_profile();

    let temp = tempfile::tempdir().unwrap();
    let fake = write_fake_fastboot(temp.path(), None);
    std::fs::write(temp.path().join("product"), "spacewar").unwrap();
    let report = prepare_report(&temp.path().join("extracted"), &profile);
    let (result, _) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(result.unwrap_err().to_string().contains("spacewar"));
    assert!(!fake.log_path.exists());

    let temp2 = tempfile::tempdir().unwrap();
    let fake2 = write_fake_fastboot(temp2.path(), None);
    std::fs::write(temp2.path().join("unlocked"), "no").unwrap();
    let report2 = prepare_report(&temp2.path().join("extracted"), &profile);
    let (result2, _) = run_plan(&fake2, report2, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(result2.unwrap_err().to_string().contains("locked"));
    assert!(!fake2.log_path.exists());
}

#[tokio::test]
async fn device_starting_in_fastbootd_reboots_to_bootloader_before_plan() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), None);
    std::fs::write(&fake.state_path, "userspace").unwrap();
    let report = prepare_report(&temp.path().join("extracted"), &profile);

    let (result, _) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    result.unwrap();

    let log = std::fs::read_to_string(&fake.log_path).unwrap();
    let lines = log.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], "FAKE_SERIAL|reboot bootloader");
    assert_eq!(lines[1], "FAKE_SERIAL|set_active a");
}

#[tokio::test]
async fn set_active_mismatch_aborts_before_erase_or_flash() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), None);
    std::fs::write(temp.path().join("ignore_set_active"), b"1").unwrap();
    let report = prepare_report(&temp.path().join("extracted"), &profile);

    let (result, _) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("set_active a did not take effect")
    );

    let log = std::fs::read_to_string(&fake.log_path).unwrap();
    assert!(log.contains("set_active a"));
    assert!(!log.contains("erase userdata"));
    assert!(!log.contains("flash boot_a"));
}

#[tokio::test]
async fn exclusive_flash_lock_blocks_execution_before_any_write() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), None);
    let report = prepare_report(&temp.path().join("extracted"), &profile);

    let _held = acquire_flash_lock(temp.path(), LockMode::Exclusive).unwrap();
    let (result, _) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(matches!(
        result.unwrap_err(),
        nothing_flasher_core::CoreError::Busy(_)
    ));
    assert!(!fake.log_path.exists());
}

#[tokio::test]
async fn phase_revalidation_stops_if_device_leaves_fastbootd_before_wipe_super() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pong_profile();
    let fake = write_fake_fastboot(temp.path(), None);
    let extract_dir = temp.path().join("extracted");
    let report = prepare_report(&extract_dir, &profile);
    std::fs::write(temp.path().join("drop_mode_on_modem"), b"1").unwrap();

    let (result, _) = run_plan(&fake, report, "FAKE_SERIAL", FlashOptions::default()).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("unexpected fastboot mode")
    );
    let log = std::fs::read_to_string(&fake.log_path).unwrap();
    assert!(!log.contains("wipe-super"));
    assert!(!log.contains("flash system_a"));
}
