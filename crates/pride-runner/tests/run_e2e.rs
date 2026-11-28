use std::fs;
use std::path::Path;
use std::process::Command;

use dicom::core::{DataElement, PrimitiveValue, VR};
use dicom::dictionary_std::{tags, uids};
use dicom::object::{FileMetaTableBuilder, InMemDicomObject};
use pride_core::manifest::sha256_file;
use pride_core::paths::ACTIVE_JOB_MARKER_NAME;
use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

fn write_minimal_classic_mr(path: &Path, study_uid: &str, series_uid: &str, sop_uid: &str) {
    let mut obj = InMemDicomObject::new_empty();
    let put = |o: &mut InMemDicomObject, tag, vr, val: &str| {
        o.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
    };
    put(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        CLASSIC_MR_IMAGE_STORAGE,
    );
    put(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    put(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    put(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    put(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.9999");
    put(&mut obj, tags::MODALITY, VR::CS, "MR");
    put(&mut obj, tags::PATIENT_ID, VR::LO, "E2E_PAT");
    put(&mut obj, tags::PATIENT_NAME, VR::PN, "E2E^TEST");
    put(
        &mut obj,
        tags::IMAGE_TYPE,
        VR::CS,
        "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
    );
    put(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, "T1W_E2E");
    put(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1");
    put(&mut obj, tags::IMAGE_POSITION_PATIENT, VR::DS, "0\\0\\0");
    put(
        &mut obj,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        "1\\0\\0\\0\\1\\0",
    );
    put(&mut obj, tags::PIXEL_SPACING, VR::DS, "1.0\\1.0");
    put(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2.0");
    put(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    obj.put_element(DataElement::new(
        tags::ROWS,
        VR::US,
        PrimitiveValue::from(2_u16),
    ));
    obj.put_element(DataElement::new(
        tags::COLUMNS,
        VR::US,
        PrimitiveValue::from(2_u16),
    ));
    obj.put_element(DataElement::new(
        tags::SAMPLES_PER_PIXEL,
        VR::US,
        PrimitiveValue::from(1_u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(16_u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(16_u16),
    ));
    obj.put_element(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(15_u16),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(0_u16),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::U16(vec![100, 120, 140, 160].into()),
    ));
    obj.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
            .media_storage_sop_instance_uid(sop_uid),
    )
    .unwrap()
    .write_to_file(path)
    .unwrap();
}

#[test]
fn run_e2e_preflights_before_workspace_strips_verbatim_path_writes_summary_and_gc_protects_active()
{
    let temp = tempfile::tempdir().unwrap();
    let bundle_dir = temp.path().join("bundle");
    let input_root = temp.path().join("pride-in");
    let output_root = temp.path().join("pride-out");
    let fixture_dcm = temp.path().join("fixture.dcm");
    let exporter_args_log = temp.path().join("exporter-args.txt");
    fs::create_dir_all(&bundle_dir).unwrap();
    fs::create_dir_all(&input_root).unwrap();
    fs::create_dir_all(&output_root).unwrap();

    let series_uid = "2.25.7001001";
    write_minimal_classic_mr(&fixture_dcm, "2.25.7001000", series_uid, "2.25.7001002");

    // Copy the real probe app.toml into bundle_dir and build a valid PACKAGE-MANIFEST.txt.
    let probe_manifest_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("apps")
        .join("probe")
        .join("app.toml");
    let bundle_manifest = bundle_dir.join("app.toml");
    fs::copy(&probe_manifest_src, &bundle_manifest).unwrap();
    let manifest_sha = sha256_file(&bundle_manifest).unwrap().to_ascii_uppercase();
    let pkg_manifest_path = bundle_dir.join("PACKAGE-MANIFEST.txt");
    let valid_pkg_manifest = format!(
        "Neurodesk PRIDE package: probe\nCommit: test\n\nSHA-256  path\n{manifest_sha}  app.toml\n"
    );

    // Create a cross-platform stub PrideImportExport script that records its exact argv and copies
    // the synthetic Classic MR slice into `<export-dir>/DICOM_0001/IM_0001.dcm`.
    #[cfg(unix)]
    let exporter_path = {
        use std::os::unix::fs::PermissionsExt;
        let p = temp.path().join("fake-exporter.sh");
        fs::write(
            &p,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"{}\"\nmkdir -p \"$2/DICOM_0001\"\ncp \"{}\" \"$2/DICOM_0001/IM_0001.dcm\"\n",
                exporter_args_log.display(),
                fixture_dcm.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let exporter_path = {
        let p = temp.path().join("fake-exporter.cmd");
        fs::write(
            &p,
            format!(
                "@echo off\r\n(\r\n  echo %~1\r\n  echo %~2\r\n  echo %~3\r\n  echo %~4\r\n  echo %~5\r\n) > \"{}\"\r\nmkdir \"%~2\\DICOM_0001\"\r\ncopy /Y \"{}\" \"%~2\\DICOM_0001\\IM_0001.dcm\" > NUL\r\n",
                exporter_args_log.display(),
                fixture_dcm.display()
            ),
        )
        .unwrap();
        p
    };

    let runner = env!("CARGO_BIN_EXE_pride-runner");
    let guid = "e2e_job_01";

    // 1. Deliberately corrupt PACKAGE-MANIFEST.txt: `run` MUST fail during preflight BEFORE
    // creating `<guid>/probe-work` or `.pride-job.lock` and WITHOUT calling the exporter.
    fs::write(
        &pkg_manifest_path,
        "Neurodesk PRIDE package: probe\n\nSHA-256  path\n0000000000000000000000000000000000000000000000000000000000000000  app.toml\n",
    )
    .unwrap();
    let bad_out = Command::new(runner)
        .args([
            "run",
            "--manifest",
            bundle_manifest.to_str().unwrap(),
            "--input-root",
            input_root.to_str().unwrap(),
            "--output-root",
            output_root.to_str().unwrap(),
            "--exporter",
            exporter_path.to_str().unwrap(),
            "--",
            guid,
            series_uid,
        ])
        .output()
        .unwrap();
    assert!(
        !bad_out.status.success(),
        "expected corrupted PACKAGE-MANIFEST.txt to fail self-check"
    );
    assert!(
        !exporter_args_log.exists(),
        "exporter must never be invoked when preflight self-check fails"
    );
    assert!(
        !input_root.join(guid).exists(),
        "failed preflight must not create GUID workspace or lock dir"
    );

    // 2. Restore valid PACKAGE-MANIFEST.txt and retry the EXACT SAME GUID: must now succeed.
    fs::write(&pkg_manifest_path, &valid_pkg_manifest).unwrap();
    let ok_out = Command::new(runner)
        .args([
            "run",
            "--manifest",
            bundle_manifest.to_str().unwrap(),
            "--input-root",
            input_root.to_str().unwrap(),
            "--output-root",
            output_root.to_str().unwrap(),
            "--exporter",
            exporter_path.to_str().unwrap(),
            "--",
            guid,
            series_uid,
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "expected probe run to succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );

    // Exporter must receive `-p <non-verbatim-dir> -t DICOM <series_uid>`.
    let captured_raw = fs::read_to_string(&exporter_args_log).unwrap();
    let captured: Vec<&str> = captured_raw.lines().map(str::trim).collect();
    assert_eq!(captured.len(), 5, "unexpected exporter argv: {captured:?}");
    assert_eq!(captured[0], "-p");
    assert!(
        !captured[1].starts_with(r"\\?\"),
        "exporter must not receive Windows verbatim prefix: {}",
        captured[1]
    );
    assert_eq!(captured[2], "-t");
    assert_eq!(captured[3], "DICOM");
    assert_eq!(captured[4], series_uid);

    // Verify work artifacts: dicom-probe.json, job-summary.json, and cleaned-up active marker.
    let work_dir = input_root.join(guid).join("probe-work");
    assert!(work_dir.join("dicom-probe.json").is_file());
    assert!(!work_dir.join(ACTIVE_JOB_MARKER_NAME).exists());
    let summary: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(work_dir.join("job-summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["mode"], "run");
    assert_eq!(summary["app_id"], "probe");
    assert_eq!(summary["status"], "succeeded");
    assert_eq!(summary["input_series_count"], 1);
    assert!(summary["package_manifest_sha256"].is_string());
    assert!(summary["stage_timings_ms"]["total"].is_u64());

    // Output root must contain ONLY the GUID directory (no stray publish staging dirs).
    let out_root_names: Vec<String> = fs::read_dir(&output_root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(out_root_names, vec![guid.to_string()]);

    // 3. `pride-runner gc` rejects --older-than-days 0 and preserves recent/active jobs.
    let gc_zero = Command::new(runner)
        .args([
            "gc",
            "--input-root",
            input_root.to_str().unwrap(),
            "--older-than-days",
            "0",
        ])
        .output()
        .unwrap();
    assert!(!gc_zero.status.success());

    let gc_dry = Command::new(runner)
        .args([
            "gc",
            "--input-root",
            input_root.to_str().unwrap(),
            "--older-than-days",
            "1",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(gc_dry.status.success());
    assert!(work_dir.is_dir(), "recent work_dir must not be pruned");
}
