use nothing_flasher_core::archive::extract_release_archives;
use nothing_flasher_core::models::{FirmwareRelease, ReleaseAsset, pong_profile};
use nothing_flasher_core::verify::verify_firmware_images;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use tokio::sync::mpsc;

fn asset(name: &str) -> ReleaseAsset {
    ReleaseAsset {
        name: name.to_string(),
        size: 1,
        download_url: format!("https://example.invalid/{name}"),
    }
}

fn make_tar_zst(entries: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("./{name}"), data.as_slice())
                .unwrap();
        }
        builder.finish().unwrap();
    }
    let mut encoder = zstd::Encoder::new(Vec::new(), 0).unwrap();
    encoder.write_all(&tar_bytes).unwrap();
    encoder.finish().unwrap()
}

fn write_archive(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn extracts_multipart_zst_and_verifies_complete_pong_image_set() {
    let temp = tempfile::tempdir().unwrap();
    let download = temp.path().join("download");
    let extract = temp.path().join("extract");
    std::fs::create_dir_all(&download).unwrap();

    let profile = pong_profile();
    let mut contents = BTreeMap::new();
    for image in profile.required_images() {
        contents.insert(image.clone(), format!("contents-{image}").into_bytes());
    }

    let boot_names = [
        "boot.img",
        "vendor_boot.img",
        "dtbo.img",
        "recovery.img",
        "vbmeta.img",
        "vbmeta_system.img",
        "vbmeta_vendor.img",
    ];
    let boot_entries: BTreeMap<String, Vec<u8>> = boot_names
        .iter()
        .map(|name| (name.to_string(), contents.remove(*name).unwrap()))
        .collect();
    let logical_names = [
        "system.img",
        "system_ext.img",
        "product.img",
        "vendor.img",
        "vendor_dlkm.img",
        "odm.img",
    ];
    let logical_entries = logical_names
        .iter()
        .map(|name| (name.to_string(), contents.remove(*name).unwrap()))
        .collect();
    let firmware_entries = contents;

    let mut boot_archive_entries = boot_entries.clone();
    boot_archive_entries.insert(
        "spike0en_nothing_archive.txt".to_string(),
        b"archive provenance".to_vec(),
    );
    let boot_bytes = make_tar_zst(&boot_archive_entries);
    let firmware_bytes = make_tar_zst(&firmware_entries);
    let logical_bytes = make_tar_zst(&logical_entries);
    write_archive(&download.join("Pong_Test-image-boot.tar.zst"), &boot_bytes);
    write_archive(
        &download.join("Pong_Test-image-firmware.tar.zst"),
        &firmware_bytes,
    );
    let split = logical_bytes.len() / 2;
    write_archive(
        &download.join("Pong_Test-image-logical.tar.zst.001"),
        &logical_bytes[..split],
    );
    write_archive(
        &download.join("Pong_Test-image-logical.tar.zst.002"),
        &logical_bytes[split..],
    );

    let mut manifest = String::new();
    for (name, data) in boot_entries
        .iter()
        .chain(firmware_entries.iter())
        .chain(logical_entries.iter())
    {
        manifest.push_str(&format!(
            "{} *./{}\n",
            hex::encode(Sha256::digest(data)),
            name
        ));
    }
    let manifest_path = download.join("Pong_Test-hash.sha256");
    std::fs::write(&manifest_path, manifest).unwrap();

    let release = FirmwareRelease {
        tag: "Pong_Test".into(),
        version: "Test".into(),
        published_at: "".into(),
        assets: vec![
            asset("Pong_Test-hash.sha256"),
            asset("Pong_Test-image-boot.tar.zst"),
            asset("Pong_Test-image-firmware.tar.zst"),
            asset("Pong_Test-image-logical.tar.zst.001"),
            asset("Pong_Test-image-logical.tar.zst.002"),
        ],
        complete: true,
        unavailable_reason: None,
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let extracted = extract_release_archives(&release, &download, &extract, tx.clone())
        .await
        .unwrap();
    assert_eq!(extracted.images.len(), profile.required_images().len());
    std::fs::write(extract.join(profile.super_empty_file_name), b"super").unwrap();
    while rx.try_recv().is_ok() {}

    let report = verify_firmware_images(
        "Pong_Test",
        &manifest_path,
        &extracted.directory,
        &profile,
        tx,
    )
    .await
    .unwrap();
    assert_eq!(report.files.len(), 36);
    assert!(extract.join("verification-report.json").exists());
}
