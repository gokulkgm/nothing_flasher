use nothing_flasher_core::flash::plan_fingerprint;
use nothing_flasher_core::lock::{LockMode, acquire_flash_lock};
use nothing_flasher_core::models::{FlashOptions, VerificationReport, VerifiedImage, pong_profile};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_nothing-flasher");

struct Harness {
    _temp: tempfile::TempDir,
    root: PathBuf,
    work_dir: PathBuf,
    original_dir: PathBuf,
    fake_path: PathBuf,
    log_path: PathBuf,
    report: VerificationReport,
}

fn setup_harness(fail_partition: Option<&str>) -> Harness {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let work_dir = root.join(".flash-work-integration-test");
    let original_dir = root.join("extracted");
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::create_dir_all(&original_dir).unwrap();

    let state_path = root.join("mode");
    let slot_path = root.join("slot");
    let log_path = root.join("fastboot.log");
    let fake_path = root.join("fastboot");
    std::fs::write(&state_path, "bootloader").unwrap();
    std::fs::write(&slot_path, "b").unwrap();

    let script = format!(
        r#"#!/bin/sh
state_file='{state}'
slot_file='{slot}'
log_file='{log}'
fail_partition='{fail_partition}'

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
  printf 'HELPER_SERIAL\tfastboot\n'
  exit 0
fi
if [ -z "$serial" ]; then
  echo 'missing -s' >&2
  exit 1
fi

case "$1" in
  getvar)
    case "$2" in
      product) echo 'product: pong' ;;
      current-slot) echo "current-slot: $(cat "$slot_file")" ;;
      unlocked) echo 'unlocked: yes' ;;
      is-userspace)
        if [ "$mode" = userspace ]; then echo 'is-userspace: yes'; else echo 'is-userspace: no'; fi
        ;;
      *) echo "getvar:$2 FAILED" >&2 ;;
    esac
    exit 0
    ;;
  reboot)
    printf '%s|%s\n' "$serial" "$*" >> "$log_file"
    if [ "$2" = fastboot ]; then echo userspace > "$state_file"; fi
    if [ "$2" = bootloader ]; then echo bootloader > "$state_file"; fi
    exit 0
    ;;
  flash|erase|set_active|wipe-super)
    printf '%s|%s\n' "$serial" "$*" >> "$log_file"
    if [ "$1" = flash ] && [ "$2" = "$fail_partition" ]; then
      echo 'injected helper flash error' >&2
      exit 1
    fi
    if [ "$1" = set_active ]; then echo "$2" > "$slot_file"; fi
    exit 0
    ;;
esac
exit 1
"#,
        state = state_path.display(),
        slot = slot_path.display(),
        log = log_path.display(),
        fail_partition = fail_partition.unwrap_or(""),
    );
    std::fs::write(&fake_path, script).unwrap();
    let mut permissions = std::fs::metadata(&fake_path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&fake_path, permissions).unwrap();

    let profile = pong_profile();
    let mut files = Vec::new();
    for image in profile.required_images() {
        let bytes = format!("helper-image-{image}");
        std::fs::write(work_dir.join(&image), &bytes).unwrap();
        std::fs::write(original_dir.join(&image), &bytes).unwrap();
        files.push(VerifiedImage {
            file_name: image,
            sha256: hex::encode(Sha256::digest(&bytes)),
            size: bytes.len() as u64,
        });
    }
    let super_bytes = include_bytes!("../../core/tests/fixtures/super_empty_pong.img");
    std::fs::write(
        work_dir.join(profile.super_empty_file_name),
        super_bytes.as_slice(),
    )
    .unwrap();
    std::fs::write(
        original_dir.join(profile.super_empty_file_name),
        super_bytes.as_slice(),
    )
    .unwrap();

    let report = VerificationReport {
        build: "Pong_HelperTest".into(),
        directory: work_dir.clone(),
        files,
    };

    Harness {
        _temp: temp,
        root,
        work_dir,
        original_dir,
        fake_path,
        log_path,
        report,
    }
}

fn write_job(harness: &Harness, options: FlashOptions) -> PathBuf {
    let plan_id = plan_fingerprint(&harness.report, &pong_profile(), options).unwrap();
    let job = serde_json::json!({
        "fastboot_path": harness.fake_path,
        "profile_codename": "pong",
        "report": harness.report,
        "original_directory": harness.original_dir,
        "lock_root": harness.root,
        "expected_serial": "HELPER_SERIAL",
        "options": options,
        "plan_fingerprint": plan_id,
    });
    let job_path = harness.work_dir.join("flash-job.json");
    std::fs::write(&job_path, serde_json::to_string_pretty(&job).unwrap()).unwrap();
    job_path
}

fn run_helper(job_path: &Path) -> Output {
    Command::new(BIN)
        .arg("--flash-worker")
        .arg(job_path)
        .output()
        .expect("failed to execute flash helper binary")
}

#[test]
fn helper_success_exits_zero_and_emits_finished_sentinel() {
    let harness = setup_harness(None);
    let job_path = write_job(&harness, FlashOptions::default());
    let output = run_helper(&job_path);

    assert!(
        output.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"Finished\""),
        "missing Finished sentinel: {stdout}"
    );
    assert!(!harness.work_dir.exists(), "workdir should be cleaned up");

    let checkpoint =
        std::fs::read_to_string(harness.original_dir.join("flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"success\""));

    let log = std::fs::read_to_string(&harness.log_path).unwrap();
    assert!(log.lines().all(|l| l.starts_with("HELPER_SERIAL|")));
    assert!(log.contains("wipe-super"));
    assert!(log.contains("flash system_a"));
}

#[test]
fn helper_flash_error_exits_nonzero_and_sends_error_without_finished() {
    let harness = setup_harness(Some("modem_a"));
    let job_path = write_job(&harness, FlashOptions::default());
    let output = run_helper(&job_path);

    assert!(
        !output.status.success(),
        "helper must exit nonzero when flash fails"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("injected helper flash error"), "{stdout}");
    assert!(stdout.contains("\"Error\""), "{stdout}");
    assert!(!stdout.contains("\"Finished\""));

    let checkpoint =
        std::fs::read_to_string(harness.original_dir.join("flash-checkpoint.json")).unwrap();
    assert!(checkpoint.contains("\"status\": \"aborted\""));
}

#[test]
fn helper_rejects_tampered_workdir_bytes_before_any_fastboot_write() {
    let harness = setup_harness(None);
    let boot_path = harness.work_dir.join("boot.img");
    let mut tampered = std::fs::read(&boot_path).unwrap();
    tampered[0] ^= 0x55;
    std::fs::write(&boot_path, tampered).unwrap();

    let job_path = write_job(&harness, FlashOptions::default());
    let output = run_helper(&job_path);

    assert!(!output.status.success());
    assert!(
        !harness.log_path.exists(),
        "no write commands should have run"
    );
}

#[test]
fn helper_refuses_to_run_while_flash_lock_is_held() {
    let harness = setup_harness(None);
    let _lock = acquire_flash_lock(&harness.root, LockMode::Exclusive).unwrap();
    let job_path = write_job(&harness, FlashOptions::default());
    let output = run_helper(&job_path);

    assert!(!output.status.success());
    assert!(!harness.log_path.exists());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(combined.contains("device lock"), "{combined}");
}
