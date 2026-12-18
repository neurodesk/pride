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

    // 4. `validate-manifest --json` emits single-line valid JSON exposing assets and archive_layout.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let ts_manifest = repo_root
        .join("apps")
        .join("totalsegmentator")
        .join("app.toml");
    let vm_out = Command::new(runner)
        .args([
            "validate-manifest",
            "--manifest",
            ts_manifest.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        vm_out.status.success(),
        "validate-manifest --json failed: {}",
        String::from_utf8_lossy(&vm_out.stderr)
    );
    let stdout_str = String::from_utf8(vm_out.stdout).unwrap();
    assert_eq!(stdout_str.lines().count(), 1, "expected single-line JSON");
    let parsed: serde_json::Value = serde_json::from_str(stdout_str.trim()).unwrap();
    assert_eq!(parsed["id"], "totalsegmentator");
    assert_eq!(
        parsed["pride"]["install_dir"],
        "inlineTotalSegmentatorPride"
    );
    assert_eq!(parsed["webapp"]["archive_layout"], "single-top-dir");
    assert_eq!(parsed["assets"][0]["id"], "totalsegmentator-cli");
    assert!(parsed["assets"][0]["source_url"].is_string());
    assert!(parsed["assets"][0]["archive_sha256"].is_string());
}

#[cfg(unix)]
#[test]
fn replay_e2e_verifies_preflight_flames_override_and_brainchop_option_suffix() {
    use std::os::unix::fs::PermissionsExt;

    use dicom::object::open_file;
    use pride_core::manifest::AppManifest;

    fn write_slice_with_desc(
        path: &Path,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        z_mm: f64,
        series_desc: &str,
    ) {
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
        put(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.99991");
        put(&mut obj, tags::MODALITY, VR::CS, "MR");
        put(&mut obj, tags::PATIENT_ID, VR::LO, "REPLAY_PAT");
        put(&mut obj, tags::PATIENT_NAME, VR::PN, "REPLAY^TEST");
        put(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
        );
        put(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, series_desc);
        put(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1");
        put(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &format!("0\\0\\{z_mm}"),
        );
        put(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put(&mut obj, tags::PIXEL_SPACING, VR::DS, "2.0\\2.0");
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

    fn write_test_nifti(path: &Path, fill: f32) {
        let mut hdr = nifti::NiftiHeader {
            dim: [3, 2, 2, 2, 1, 1, 1, 1],
            datatype: 16,
            bitpix: 32,
            pixdim: [1.0, 2.0, 2.0, 2.0, 0.0, 0.0, 0.0, 0.0],
            sform_code: 1,
            srow_x: [-2.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -2.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..nifti::NiftiHeader::default()
        };
        hdr.scl_slope = 1.0;
        let arr = ndarray::Array3::<f32>::from_elem((2, 2, 2), fill);
        nifti::writer::WriterOptions::new(path)
            .reference_header(&hdr)
            .write_nifti(&arr)
            .unwrap();
    }

    fn write_package_manifest(bundle_dir: &Path, rel_files: &[&str]) -> String {
        let mut lines = vec![
            "Neurodesk PRIDE package: test".to_string(),
            String::new(),
            "SHA-256  path".to_string(),
        ];
        for rel in rel_files {
            let hash = sha256_file(&bundle_dir.join(rel)).unwrap();
            lines.push(format!("{hash}  {rel}"));
        }
        let body = format!("{}\n", lines.join("\n"));
        fs::write(bundle_dir.join("PACKAGE-MANIFEST.txt"), &body).unwrap();
        body
    }

    let runner = env!("CARGO_BIN_EXE_pride-runner");
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    // --- 1. FLAMeS binary replay E2E: preflight corruption rejection, role override (both fail &
    //        succeed summaries), and 0-lesion ImageComments ---
    let temp = tempfile::tempdir().unwrap();
    let src_nii = temp.path().join("src.nii.gz");
    let zero_nii = temp.path().join("zero.nii");
    let nonzero_nii = temp.path().join("nonzero.nii");
    write_test_nifti(&src_nii, 250.0);
    write_test_nifti(&zero_nii, 0.0);
    write_test_nifti(&nonzero_nii, 5.0);

    let flames_bundle = temp.path().join("flames-bundle");
    fs::create_dir_all(flames_bundle.join("flames")).unwrap();
    let dcm2niix_exe = flames_bundle.join("dcm2niix.exe");
    fs::write(
        &dcm2niix_exe,
        format!(
            "#!/bin/sh\nset -eu\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then OUT=\"$2\"; shift 2; continue; fi\n  shift\ndone\ncp \"{}\" \"$OUT/input.nii.gz\"\n",
            src_nii.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&dcm2niix_exe, fs::Permissions::from_mode(0o755)).unwrap();

    let flames_exe = flames_bundle.join("flames").join("flames.exe");
    let fail_sentinel = temp.path().join("force-flames-fail");
    fs::write(
        &flames_exe,
        format!(
            "#!/bin/sh\nset -eu\nif [ \"$1\" = \"self-check\" ]; then exit 0; fi\nif [ -f \"{}\" ]; then echo forced-failure >&2; exit 2; fi\ncp \"{}\" \"$2/input_lesions.nii\"\n",
            fail_sentinel.display(),
            zero_nii.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&flames_exe, fs::Permissions::from_mode(0o755)).unwrap();

    fn write_patched_manifest(src_toml: &Path, bundle_dir: &Path, dst_toml: &Path) {
        let loaded = AppManifest::load(src_toml).unwrap();
        let mut raw = fs::read_to_string(src_toml).unwrap();
        for asset in &loaded.assets {
            if let Some(ref old_sha) = asset.file_sha256 {
                let new_sha = sha256_file(&bundle_dir.join(&asset.relative_path)).unwrap();
                raw = raw.replace(old_sha, &new_sha);
            }
        }
        fs::write(dst_toml, raw).unwrap();
        // Confirm patched manifest loads and validates cleanly.
        AppManifest::load(dst_toml).unwrap();
    }

    let flames_toml_path = flames_bundle.join("app.toml");
    write_patched_manifest(
        &repo_root.join("apps").join("flames").join("app.toml"),
        &flames_bundle,
        &flames_toml_path,
    );
    let valid_flames_pkg = write_package_manifest(
        &flames_bundle,
        &["app.toml", "dcm2niix.exe", "flames/flames.exe"],
    );

    let input_dir = temp.path().join("non-flair-input");
    fs::create_dir_all(&input_dir).unwrap();
    write_slice_with_desc(
        &input_dir.join("s0.dcm"),
        "2.25.9100",
        "2.25.9101",
        "2.25.9110",
        0.0,
        "AX_3D_BRAIN",
    );
    write_slice_with_desc(
        &input_dir.join("s1.dcm"),
        "2.25.9100",
        "2.25.9101",
        "2.25.9111",
        2.0,
        "AX_3D_BRAIN",
    );

    // 1a. Corrupting PACKAGE-MANIFEST.txt must fail preflight BEFORE creating output or .work.
    let bad_out = temp.path().join("flames-corrupt-out");
    let bad_work = temp.path().join("flames-corrupt-out.work");
    fs::write(
        flames_bundle.join("PACKAGE-MANIFEST.txt"),
        valid_flames_pkg.replace("app.toml", "app.toml\n0000000000000000000000000000000000000000000000000000000000000000  missing.bin"),
    )
    .unwrap();
    let corrupt_res = Command::new(runner)
        .args([
            "replay",
            "--manifest",
            flames_toml_path.to_str().unwrap(),
            "--input-dir",
            input_dir.to_str().unwrap(),
            "--output-dir",
            bad_out.to_str().unwrap(),
            "--skip-ram-check",
        ])
        .output()
        .unwrap();
    assert!(!corrupt_res.status.success());
    assert!(
        !bad_out.exists(),
        "corrupt preflight must not create output_dir"
    );
    assert!(
        !bad_work.exists(),
        "corrupt preflight must not create .work"
    );

    // Restore valid PACKAGE-MANIFEST.txt.
    fs::write(
        flames_bundle.join("PACKAGE-MANIFEST.txt"),
        &valid_flames_pkg,
    )
    .unwrap();

    // 1a-bis. Pre-role probe failure (empty input dir) with allow_any_series=true must record
    //         role_override_requested=true and role_check_overridden=false (never overstate).
    let empty_input = temp.path().join("empty-input");
    fs::create_dir_all(&empty_input).unwrap();
    let probe_fail_out = temp.path().join("flames-probe-fail-out");
    let probe_fail_res = Command::new(runner)
        .args([
            "replay",
            "--manifest",
            flames_toml_path.to_str().unwrap(),
            "--input-dir",
            empty_input.to_str().unwrap(),
            "--output-dir",
            probe_fail_out.to_str().unwrap(),
            "--skip-ram-check",
            "allow_any_series=true",
        ])
        .output()
        .unwrap();
    assert!(!probe_fail_res.status.success());
    let probe_fail_summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            temp.path()
                .join("flames-probe-fail-out.work")
                .join("job-summary.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(probe_fail_summary["status"], "failed");
    assert_eq!(
        probe_fail_summary["metrics"]["role_override_requested"],
        true
    );
    assert_eq!(
        probe_fail_summary["metrics"]["role_check_overridden"],
        false
    );

    // 1b. With allow_any_series=true and a post-override CLI failure, job-summary.json must STILL
    //     record metrics.role_override_requested == true and metrics.role_check_overridden == true!
    fs::write(&fail_sentinel, "1").unwrap();
    let fail_out = temp.path().join("flames-fail-out");
    let fail_res = Command::new(runner)
        .args([
            "replay",
            "--manifest",
            flames_toml_path.to_str().unwrap(),
            "--input-dir",
            input_dir.to_str().unwrap(),
            "--output-dir",
            fail_out.to_str().unwrap(),
            "--skip-ram-check",
            "allow_any_series=true",
        ])
        .output()
        .unwrap();
    assert!(!fail_res.status.success());
    let fail_summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            temp.path()
                .join("flames-fail-out.work")
                .join("job-summary.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fail_summary["status"], "failed");
    assert_eq!(fail_summary["metrics"]["role_override_requested"], true);
    assert_eq!(fail_summary["metrics"]["role_check_overridden"], true);
    assert_eq!(fail_summary["metrics"]["option_allow_any_series"], "true");
    fs::remove_file(&fail_sentinel).unwrap();

    // 1c. With allow_any_series=true and 0-lesion output: replay succeeds, records override in both
    //     job-summary.json and DICOM DerivationDescription, and writes series-wide ImageComments.
    let ok_out = temp.path().join("flames-ok-out");
    let ok_res = Command::new(runner)
        .args([
            "replay",
            "--manifest",
            flames_toml_path.to_str().unwrap(),
            "--input-dir",
            input_dir.to_str().unwrap(),
            "--output-dir",
            ok_out.to_str().unwrap(),
            "--skip-ram-check",
            "allow_any_series=true",
        ])
        .output()
        .unwrap();
    assert!(
        ok_res.status.success(),
        "expected FLAMeS replay to succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok_res.stdout),
        String::from_utf8_lossy(&ok_res.stderr)
    );
    let ok_summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            temp.path()
                .join("flames-ok-out.work")
                .join("job-summary.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ok_summary["status"], "succeeded");
    assert_eq!(ok_summary["published_file_count"], 2);
    assert_eq!(ok_summary["metrics"]["nonzero_voxels"], 0);
    assert_eq!(ok_summary["metrics"]["role_check_overridden"], true);
    assert_eq!(ok_summary["metrics"]["in_bounds_fraction"], 1.0);
    let published_dcm = ok_out.join("S01_IM_0001.dcm");
    assert!(published_dcm.is_file());
    let obj = open_file(&published_dcm).unwrap();
    assert_eq!(
        obj.element(tags::IMAGE_COMMENTS)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "Series-wide: 0 nonzero label voxels in derived mask (all-zero mask)"
    );
    assert!(obj
        .element(tags::DERIVATION_DESCRIPTION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("[role check overridden: allow_any_series=true]"));

    // --- 2. Brainchop binary replay E2E: trailing option `model=mindmap-fast`, option-suffix
    //        output resolution, model provenance in DerivationDescription, and job-summary.json ---
    let bc_bundle = temp.path().join("brainchop-bundle");
    fs::create_dir_all(bc_bundle.join("brainchop")).unwrap();
    let bc_dcm2niix = bc_bundle.join("dcm2niix.exe");
    fs::copy(&dcm2niix_exe, &bc_dcm2niix).unwrap();
    fs::set_permissions(&bc_dcm2niix, fs::Permissions::from_mode(0o755)).unwrap();

    let bc_exe = bc_bundle.join("brainchop").join("brainchop.exe");
    fs::write(
        &bc_exe,
        format!(
            "#!/bin/sh\nset -eu\nif [ \"$1\" = \"self-check\" ]; then exit 0; fi\n[ \"$3\" = \"--model\" ]\nMODEL=\"$4\"\n[ \"$5\" = \"--offline\" ]\ncp \"{}\" \"$2/input_${{MODEL}}.nii\"\n",
            nonzero_nii.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&bc_exe, fs::Permissions::from_mode(0o755)).unwrap();

    let bc_toml_path = bc_bundle.join("app.toml");
    write_patched_manifest(
        &repo_root.join("apps").join("brainchop").join("app.toml"),
        &bc_bundle,
        &bc_toml_path,
    );
    write_package_manifest(
        &bc_bundle,
        &["app.toml", "dcm2niix.exe", "brainchop/brainchop.exe"],
    );

    let bc_out = temp.path().join("brainchop-out");
    let bc_res = Command::new(runner)
        .args([
            "replay",
            "--manifest",
            bc_toml_path.to_str().unwrap(),
            "--input-dir",
            input_dir.to_str().unwrap(),
            "--output-dir",
            bc_out.to_str().unwrap(),
            "--skip-ram-check",
            "model=mindmap-fast",
        ])
        .output()
        .unwrap();
    assert!(
        bc_res.status.success(),
        "expected Brainchop replay to succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&bc_res.stdout),
        String::from_utf8_lossy(&bc_res.stderr)
    );
    let bc_summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            temp.path()
                .join("brainchop-out.work")
                .join("job-summary.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(bc_summary["status"], "succeeded");
    assert_eq!(bc_summary["published_file_count"], 2);
    assert_eq!(bc_summary["metrics"]["in_bounds_fraction"], 1.0);
    assert_eq!(bc_summary["metrics"]["option_model"], "mindmap-fast");
    let bc_dcm = open_file(bc_out.join("S01_IM_0001.dcm")).unwrap();
    assert!(bc_dcm
        .element(tags::DERIVATION_DESCRIPTION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("(model=mindmap-fast)"));
}

#[test]
fn qiba_msk_cli_self_check_replay_and_parity_verification_e2e() {
    use dicom::core::Tag;
    use dicom::object::open_file;
    use pride_core::manifest::AppManifest;
    use pride_dicom::philips::{
        private_tag, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001, PHILIPS_MR_SCALE_INTERCEPT,
        PHILIPS_MR_SCALE_SLOPE,
    };

    #[allow(clippy::too_many_arguments)]
    fn write_philips_slice(
        path: &Path,
        study_uid: &str,
        series_uid: &str,
        series_desc: &str,
        for_uid: &str,
        sop_uid: &str,
        rows: u16,
        cols: u16,
        pixel_mm: f64,
        slice_z: f64,
        thickness_mm: f64,
        trigger_ms: Option<f64>,
        echo_ms: f64,
        philips_scale_slope: f64,
        pixels: Vec<u16>,
    ) {
        let mut obj = InMemDicomObject::new_empty();
        let put = |o: &mut InMemDicomObject, tag, vr, val: String| {
            o.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
        };
        put(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE.to_string(),
        );
        put(
            &mut obj,
            tags::SOP_INSTANCE_UID,
            VR::UI,
            sop_uid.to_string(),
        );
        put(
            &mut obj,
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            study_uid.to_string(),
        );
        put(
            &mut obj,
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            series_uid.to_string(),
        );
        put(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            for_uid.to_string(),
        );
        put(&mut obj, tags::MODALITY, VR::CS, "MR".to_string());
        put(
            &mut obj,
            tags::PATIENT_ID,
            VR::LO,
            "QIBA_E2E_01".to_string(),
        );
        put(
            &mut obj,
            tags::PATIENT_NAME,
            VR::PN,
            "QIBA^PHANTOM".to_string(),
        );
        put(&mut obj, tags::IMAGE_LATERALITY, VR::CS, "R".to_string());
        put(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE".to_string(),
        );
        put(
            &mut obj,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            series_desc.to_string(),
        );
        put(
            &mut obj,
            tags::PROTOCOL_NAME,
            VR::LO,
            series_desc.to_string(),
        );
        put(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR".to_string());
        put(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SS".to_string());
        put(&mut obj, tags::SCAN_OPTIONS, VR::CS, String::new());
        put(
            &mut obj,
            tags::MR_ACQUISITION_TYPE,
            VR::CS,
            "3D".to_string(),
        );
        put(&mut obj, tags::REPETITION_TIME, VR::DS, "20".to_string());
        put(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1".to_string());
        put(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1".to_string());
        put(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            format!("0\\0\\{slice_z}"),
        );
        put(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0".to_string(),
        );
        put(
            &mut obj,
            tags::PIXEL_SPACING,
            VR::DS,
            format!("{pixel_mm}\\{pixel_mm}"),
        );
        put(
            &mut obj,
            tags::SLICE_THICKNESS,
            VR::DS,
            thickness_mm.to_string(),
        );
        put(&mut obj, tags::ECHO_TIME, VR::DS, echo_ms.to_string());
        if let Some(tsl) = trigger_ms {
            put(&mut obj, tags::TRIGGER_TIME, VR::DS, tsl.to_string());
        }
        put(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1".to_string());
        put(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0".to_string());
        put(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2".to_string(),
        );
        // Philips private ScaleSlope (2005,100E) + ScaleIntercept (2005,100D)
        put(
            &mut obj,
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001.to_string(),
        );
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(0.0_f32),
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(philips_scale_slope as f32),
        ));

        obj.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(rows),
        ));
        obj.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(cols),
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
            PrimitiveValue::U16(pixels.into()),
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

    let temp = tempfile::tempdir().unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let bundle_dir = temp.path().join("qiba-bundle");
    let models_dir = bundle_dir.join("models");
    fs::create_dir_all(&models_dir).unwrap();

    // Stage synthetic multi-class ONNX model + DOSMA license + pinned app.toml + PACKAGE-MANIFEST.txt.
    let onnx_path = models_dir.join("goyal_sagittal.onnx");
    fs::write(
        &onnx_path,
        pride_qiba::onnx::build_synthetic_test_onnx_model(),
    )
    .unwrap();
    let onnx_sha = sha256_file(&onnx_path).unwrap();
    fs::write(
        models_dir.join("DOSMA.LICENSE"),
        "GNU GENERAL PUBLIC LICENSE Version 3 (test fixture)\n",
    )
    .unwrap();

    let src_manifest = repo_root.join("apps").join("qiba-msk").join("app.toml");
    let raw_src = fs::read_to_string(&src_manifest).unwrap();
    let mut replaced = false;
    let mut raw_toml: String = raw_src
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("file_sha256") {
                replaced = true;
                format!("file_sha256 = \"{onnx_sha}\"")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    raw_toml.push('\n');
    if !replaced {
        raw_toml.push_str(&format!("file_sha256 = \"{onnx_sha}\"\n"));
    }
    let staged_manifest = bundle_dir.join("app.toml");
    fs::write(&staged_manifest, &raw_toml).unwrap();
    AppManifest::load(&staged_manifest).unwrap();

    let mut pkg_lines = vec![
        "Neurodesk PRIDE package: qiba-msk".to_string(),
        "Commit: test".to_string(),
        String::new(),
        "SHA-256  path".to_string(),
    ];
    for rel in [
        "app.toml",
        "models/DOSMA.LICENSE",
        "models/goyal_sagittal.onnx",
    ] {
        let h = sha256_file(&bundle_dir.join(rel))
            .unwrap()
            .to_ascii_uppercase();
        pkg_lines.push(format!("{h}  {rel}"));
    }
    fs::write(
        bundle_dir.join("PACKAGE-MANIFEST.txt"),
        pkg_lines.join("\n") + "\n",
    )
    .unwrap();

    // Build synthetic Philips DESS (2 echoes) + MAPSS T1rho (4 TSLs) + MAPSS T2 (4 TEs) study.
    let study_dir = temp.path().join("qiba-study");
    fs::create_dir_all(&study_dir).unwrap();
    let study_uid = "2.25.9800";
    let for_uid = "2.25.9801";

    for (ei, (te, ss, fp)) in [(5.0, 2.0, 300.0_f64), (25.0, 1.5, 400.0_f64)]
        .iter()
        .enumerate()
    {
        for k in 0..6 {
            let sv = (fp * ss).round() as u16;
            let mut px = vec![sv; 64];
            if k < 3 {
                for r in 1..4 {
                    for c in 1..4 {
                        px[r * 8 + c] = sv.saturating_mul(6);
                    }
                }
            }
            write_philips_slice(
                &study_dir.join(format!("dess_e{ei}_s{k}.dcm")),
                study_uid,
                "2.25.9810",
                "3D_qDESS_sag",
                for_uid,
                &format!("2.25.9810.{ei}.{k}"),
                8,
                8,
                0.5,
                k as f64,
                1.0,
                None,
                *te,
                *ss,
                px,
            );
        }
    }

    for (ti, &(tsl, ss)) in [(0.0_f64, 2.0_f64), (10.0, 4.5), (40.0, 1.25), (80.0, 3.0)]
        .iter()
        .enumerate()
    {
        for (k, &z) in [1.0_f64, 4.0].iter().enumerate() {
            let mut px = vec![(50.0 * ss).round() as u16; 16];
            if k == 0 {
                let s = 900.0 * (-tsl / 42.5_f64).exp();
                for r in 0..3 {
                    for c in 0..3 {
                        px[r * 4 + c] = (s * ss).round() as u16;
                    }
                }
            }
            write_philips_slice(
                &study_dir.join(format!("t1rho_c{ti}_s{k}.dcm")),
                study_uid,
                "2.25.9820",
                "MAPSS_T1rho_sag",
                for_uid,
                &format!("2.25.9820.{ti}.{k}"),
                4,
                4,
                1.0,
                z,
                3.0,
                Some(tsl),
                6.0,
                ss,
                px,
            );
        }
    }

    for (ti, &(te, ss)) in [(0.0_f64, 1.5_f64), (12.0, 2.5), (24.0, 3.0), (48.0, 1.75)]
        .iter()
        .enumerate()
    {
        for (k, &z) in [1.0_f64, 4.0].iter().enumerate() {
            let mut px = vec![(50.0 * ss).round() as u16; 16];
            if k == 0 {
                let s = 850.0 * (-te / 32.0_f64).exp();
                for r in 0..3 {
                    for c in 0..3 {
                        px[r * 4 + c] = (s * ss).round() as u16;
                    }
                }
            }
            write_philips_slice(
                &study_dir.join(format!("t2_c{ti}_s{k}.dcm")),
                study_uid,
                "2.25.9830",
                "MAPSS_T2_sag",
                for_uid,
                &format!("2.25.9830.{ti}.{k}"),
                4,
                4,
                1.0,
                z,
                3.0,
                None,
                te,
                ss,
                px,
            );
        }
    }

    let runner = env!("CARGO_BIN_EXE_pride-runner");

    // 1. CLI `self-check` verifies SHA-256 + PACKAGE-MANIFEST.txt + tract-onnx smoke forward pass.
    let sc = Command::new(runner)
        .args([
            "self-check",
            "--manifest",
            staged_manifest.to_str().unwrap(),
            "--skip-ram-check",
        ])
        .output()
        .unwrap();
    assert!(
        sc.status.success(),
        "qiba-msk self-check failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&sc.stdout),
        String::from_utf8_lossy(&sc.stderr)
    );

    // 2. CLI `replay` runs full DESS -> tract-onnx -> projection -> T1rho/T2 fitting -> S01..S04.
    let replay_out = temp.path().join("qiba-out");
    let rp = Command::new(runner)
        .args([
            "replay",
            "--manifest",
            staged_manifest.to_str().unwrap(),
            "--input-dir",
            study_dir.to_str().unwrap(),
            "--output-dir",
            replay_out.to_str().unwrap(),
            "--skip-ram-check",
        ])
        .output()
        .unwrap();
    assert!(
        rp.status.success(),
        "qiba-msk replay failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&rp.stdout),
        String::from_utf8_lossy(&rp.stderr)
    );

    for expected in [
        "S01_IM_0001.dcm",
        "S02_IM_0001.dcm",
        "S03_IM_0001.dcm",
        "S04_IM_0001.dcm",
    ] {
        assert!(
            replay_out.join(expected).is_file(),
            "missing expected QIBA MSK derived DICOM {expected}"
        );
    }
    let qc = open_file(replay_out.join("S04_IM_0001.dcm")).unwrap();
    assert_eq!(
        qc.element(tags::BURNED_IN_ANNOTATION)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "YES"
    );
    assert_eq!(
        qc.element(tags::QUALITY_CONTROL_IMAGE)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "YES"
    );
    let metrics_path = temp
        .path()
        .join("qiba-out.work")
        .join("qiba-msk-metrics.json");
    assert!(metrics_path.is_file(), "missing qiba-msk-metrics.json");
    let metrics_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&metrics_path).unwrap()).unwrap();
    assert_eq!(metrics_doc["dess_echo_count"], 2);
    assert!(metrics_doc["t2_times_ms"].is_array());

    // 3. Verify `scripts/verify-qiba-parity.py` generates & validates PARITY-FIXTURE.json live
    //    against the real `pride-runner` binary using an axis-permuted/flipped NIfTI reference
    //    (and rejects a 100 mm shifted NIfTI reference fail-closed) when python3 is available.
    #[cfg(unix)]
    if Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        // Read S01 label pixels from replay_out (4x4x2, LPS origin=(0,0,1), step=(1,1,3)) and
        // serialize an axis-permuted/flipped NIfTI reference (shape 2x4x4: x=SI flipped, y=AP, z=RL).
        let mut s01_slices: Vec<Vec<u16>> = Vec::new();
        for idx in 1..=2 {
            let dcm = open_file(replay_out.join(format!("S01_IM_{idx:04}.dcm"))).unwrap();
            let bytes = dcm.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
            let px: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            s01_slices.push(px);
        }
        // MAPSS LPS pixel (c, r, s) -> LPS (c, r, 1 + 3*s) -> RAS (-c, -r, 1 + 3*s).
        // Permuted NIfTI (nx=2, ny=4, nz=4): x = 1 - s (RAS Z = 4 - 3*x), y = r (RAS Y = -y), z = c (RAS X = -z).
        let mut perm_arr = ndarray::Array3::<u16>::zeros((2, 4, 4));
        let mut native_arr = ndarray::Array3::<u16>::zeros((4, 4, 2));
        for s in 0..2 {
            for r in 0..4 {
                for c in 0..4 {
                    let val = s01_slices[s][r * 4 + c];
                    perm_arr[[1 - s, r, c]] = val;
                    native_arr[[c, r, s]] = val;
                }
            }
        }
        let perm_nii = temp.path().join("dosma_ref_permuted.nii.gz");
        let perm_hdr = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [0.0, 0.0, -1.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [-3.0, 0.0, 0.0, 4.0],
            xyzt_units: 2,
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(&perm_nii)
            .reference_header(&perm_hdr)
            .write_nifti(&perm_arr)
            .unwrap();

        let parity_script = repo_root.join("scripts").join("verify-qiba-parity.py");
        let parity_out = temp.path().join("PARITY-FIXTURE.json");
        let py = Command::new("python3")
            .args([
                parity_script.to_str().unwrap(),
                "--model",
                onnx_path.to_str().unwrap(),
                "--reference-labels",
                perm_nii.to_str().unwrap(),
                "--runner",
                runner,
                "--manifest",
                src_manifest.to_str().unwrap(),
                "--input-dir",
                study_dir.to_str().unwrap(),
                "--output",
                parity_out.to_str().unwrap(),
                "--skip-ram-check",
            ])
            .output()
            .unwrap();
        assert!(
            py.status.success(),
            "verify-qiba-parity.py failed on axis-permuted NIfTI:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&py.stdout),
            String::from_utf8_lossy(&py.stderr)
        );
        let parity_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&parity_out).unwrap()).unwrap();
        assert_eq!(parity_doc["status"], "passed");
        assert_eq!(parity_doc["rust_tract_onnx_verified"], true);
        assert_eq!(parity_doc["replay_metrics_present"], true);
        assert_eq!(parity_doc["spatial_alignment_verified"], true);
        assert_eq!(parity_doc["model_sha256"], onnx_sha);
        assert_eq!(parity_doc["min_cartilage_dice"], 1.0);

        // 100 mm shifted NIfTI reference must fail closed!
        let shifted_nii = temp.path().join("dosma_ref_shifted.nii.gz");
        let shifted_hdr = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 100.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 3.0, 1.0],
            xyzt_units: 2,
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(&shifted_nii)
            .reference_header(&shifted_hdr)
            .write_nifti(&native_arr)
            .unwrap();
        let bad_parity_out = temp.path().join("BAD-PARITY.json");
        let py_bad = Command::new("python3")
            .args([
                parity_script.to_str().unwrap(),
                "--model",
                onnx_path.to_str().unwrap(),
                "--reference-labels",
                shifted_nii.to_str().unwrap(),
                "--runner",
                runner,
                "--manifest",
                src_manifest.to_str().unwrap(),
                "--input-dir",
                study_dir.to_str().unwrap(),
                "--output",
                bad_parity_out.to_str().unwrap(),
                "--skip-ram-check",
            ])
            .output()
            .unwrap();
        assert!(
            !py_bad.status.success(),
            "expected 100 mm shifted reference NIfTI to fail parity verification"
        );
        assert!(
            String::from_utf8_lossy(&py_bad.stderr).contains("Physical LPS misalignment"),
            "expected Physical LPS misalignment error, got stderr={}",
            String::from_utf8_lossy(&py_bad.stderr)
        );
        assert!(!bad_parity_out.exists());
    }
}

#[test]
fn run_e2e_legacy_r12_roid_mode_supports_env_exporter_and_multi_dir_export() {
    let temp = tempfile::tempdir().unwrap();
    let bundle_dir = temp.path().join("bundle");
    let input_root = temp.path().join("pride-in");
    let output_root = temp.path().join("pride-out");
    let fixture1 = temp.path().join("series1.dcm");
    let fixture2 = temp.path().join("series2.dcm");
    let calls_log = temp.path().join("exporter-calls.txt");
    fs::create_dir_all(&bundle_dir).unwrap();
    fs::create_dir_all(&input_root).unwrap();
    fs::create_dir_all(&output_root).unwrap();

    let study_uid = "1.3.46.670589.54.2.1000";
    let series1_uid = "1.3.46.670589.11.23033.5.0.1001";
    let series2_uid = "1.3.46.670589.11.23033.5.0.1002";
    let roid1 = format!("{series1_uid}:{study_uid}");
    let roid2 = format!("{series2_uid}:{study_uid}");
    write_minimal_classic_mr(&fixture1, study_uid, series1_uid, "2.25.81001");
    write_minimal_classic_mr(&fixture2, study_uid, series2_uid, "2.25.81002");

    let probe_manifest_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("apps")
        .join("probe")
        .join("app.toml");
    let bundle_manifest = bundle_dir.join("app.toml");
    fs::copy(&probe_manifest_src, &bundle_manifest).unwrap();
    let manifest_sha = sha256_file(&bundle_manifest).unwrap().to_ascii_uppercase();
    fs::write(
        bundle_dir.join("PACKAGE-MANIFEST.txt"),
        format!(
            "Neurodesk PRIDE package: probe\nCommit: test\n\nSHA-256  path\n{manifest_sha}  app.toml\n"
        ),
    )
    .unwrap();

    // Stub standalone PrideImportExport creating one DICOM_<id> folder per exported series and
    // recording exact argv tokens (one per line, separated by ---CALL---) to verify argument vector
    // splitting.
    #[cfg(unix)]
    let exporter_path = {
        use std::os::unix::fs::PermissionsExt;
        let p = temp.path().join("legacy-exporter.sh");
        fs::write(
            &p,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' '---CALL---' >> \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nmkdir -p \"$2/DICOM_1001/DICOM/00001\" \"$2/DICOM_1002/DICOM/00001\"\ncp \"{}\" \"$2/DICOM_1001/DICOM/00001/IM_0001.dcm\"\ncp \"{}\" \"$2/DICOM_1002/DICOM/00001/IM_0001.dcm\"\n",
                calls_log.display(),
                calls_log.display(),
                fixture1.display(),
                fixture2.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let exporter_path = {
        let p = temp.path().join("legacy-exporter.cmd");
        fs::write(
            &p,
            format!(
                "@echo off\r\necho ---CALL--->>\"{}\"\r\nfor %%A in (%*) do echo %%~A>>\"{}\"\r\nmkdir \"%~2\\DICOM_1001\\DICOM\\00001\"\r\nmkdir \"%~2\\DICOM_1002\\DICOM\\00001\"\r\ncopy /Y \"{}\" \"%~2\\DICOM_1001\\DICOM\\00001\\IM_0001.dcm\" > NUL\r\ncopy /Y \"{}\" \"%~2\\DICOM_1002\\DICOM\\00001\\IM_0001.dcm\" > NUL\r\n",
                calls_log.display(),
                calls_log.display(),
                fixture1.display(),
                fixture2.display()
            ),
        )
        .unwrap();
        p
    };

    let runner = env!("CARGO_BIN_EXE_pride-runner");
    let out = Command::new(runner)
        .env("PRIDE_EXPORTER", &exporter_path)
        .args([
            "run",
            "--manifest",
            bundle_manifest.to_str().unwrap(),
            "--input-root",
            input_root.to_str().unwrap(),
            "--output-root",
            output_root.to_str().unwrap(),
            "--",
            &roid1,
            &roid2,
            " ",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected legacy R12 multi-series probe run to succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Exporter must be called exactly once (-t DICOM with two distinct ROID argv tokens; NO -t IMPDicom for probe).
    let calls_raw = fs::read_to_string(&calls_log).unwrap();
    let call_argvs: Vec<Vec<&str>> = calls_raw
        .split("---CALL---")
        .filter(|chunk| !chunk.trim().is_empty())
        .map(|chunk| {
            chunk
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect()
        })
        .collect();
    assert_eq!(
        call_argvs.len(),
        1,
        "expected only export call, got: {call_argvs:?}"
    );
    assert_eq!(
        call_argvs[0].len(),
        6,
        "unexpected export argv: {:?}",
        call_argvs[0]
    );
    assert_eq!(call_argvs[0][0], "-p");
    assert_eq!(call_argvs[0][2], "-t");
    assert_eq!(call_argvs[0][3], "DICOM");
    assert_eq!(call_argvs[0][4], roid1);
    assert_eq!(call_argvs[0][5], roid2);

    // Discover the synthesized legacy-* GUID workspace under input_root.
    let guid_dirs: Vec<_> = fs::read_dir(&input_root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(guid_dirs.len(), 1);
    let guid_name = guid_dirs[0].file_name().unwrap().to_string_lossy();
    assert!(
        guid_name.starts_with("legacy-"),
        "expected legacy-* workspace, got {guid_name}"
    );
    let work_dir = guid_dirs[0].join("probe-work");
    assert!(work_dir.join("merged-export").is_dir());
    assert!(work_dir.join("dicom-probe.json").is_file());
    assert!(!work_dir.join("pride-import.log").exists());

    let summary: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(work_dir.join("job-summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["status"], "succeeded");
    assert_eq!(summary["invocation_mode"], "legacy_roid");
    assert_eq!(summary["exporter_source"], "env");
    assert_eq!(summary["input_series_count"], 2);
    // Stdout must trace the resolved exporter and synthesized legacy-* GUID and work directory.
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout_text.contains("source=env"),
        "expected stdout to report exporter source, got: {stdout_text}"
    );
    assert!(
        stdout_text.contains(&format!("guid={guid_name}")),
        "expected stdout to report legacy workspace guid, got: {stdout_text}"
    );
    // Empty synthetic output directory must be cleaned up after completion.
    assert!(!output_root.join(guid_name.as_ref()).exists());
}

#[test]
fn run_e2e_legacy_r12_roid_mode_stamps_protocol_name_and_invokes_impdicom() {
    use dicom::core::Tag;
    use dicom::object::open_file;
    use pride_core::manifest::AppManifest;

    let temp = tempfile::tempdir().unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let bundle_dir = temp.path().join("qiba-bundle");
    let models_dir = bundle_dir.join("models");
    let input_root = temp.path().join("pride-in");
    let output_root = temp.path().join("pride-out");
    let captured_import_dir = temp.path().join("imported-snapshot");
    let calls_log = temp.path().join("exporter-calls.txt");
    let silent_fail_sentinel = temp.path().join("force-silent-import-fail");
    let dess_src_dir = temp.path().join("dess-src");
    let mapss_src_dir = temp.path().join("mapss-src");
    fs::create_dir_all(&models_dir).unwrap();
    fs::create_dir_all(&input_root).unwrap();
    fs::create_dir_all(&output_root).unwrap();
    fs::create_dir_all(&captured_import_dir).unwrap();
    fs::create_dir_all(&dess_src_dir).unwrap();
    fs::create_dir_all(&mapss_src_dir).unwrap();

    // Stage pure-Rust qiba-msk bundle (runs natively on both Linux and Windows with zero external CLIs).
    let onnx_path = models_dir.join("goyal_sagittal.onnx");
    fs::write(
        &onnx_path,
        pride_qiba::onnx::build_synthetic_test_onnx_model(),
    )
    .unwrap();
    let onnx_sha = sha256_file(&onnx_path).unwrap();
    fs::write(
        models_dir.join("DOSMA.LICENSE"),
        "GNU GENERAL PUBLIC LICENSE Version 3 (test fixture)\n",
    )
    .unwrap();
    let src_manifest = repo_root.join("apps").join("qiba-msk").join("app.toml");
    let mut raw_toml: String = fs::read_to_string(&src_manifest)
        .unwrap()
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("file_sha256") {
                format!("file_sha256 = \"{onnx_sha}\"")
            } else if line.trim_start().starts_with("min_free_ram_mib") {
                "min_free_ram_mib = 1".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    raw_toml.push('\n');
    let bundle_toml = bundle_dir.join("app.toml");
    fs::write(&bundle_toml, raw_toml).unwrap();
    AppManifest::load(&bundle_toml).unwrap();

    let mut pkg_lines = vec![
        "Neurodesk PRIDE package: qiba-msk".to_string(),
        "Commit: test".to_string(),
        String::new(),
        "SHA-256  path".to_string(),
    ];
    for rel in [
        "app.toml",
        "models/DOSMA.LICENSE",
        "models/goyal_sagittal.onnx",
    ] {
        let sha = sha256_file(&bundle_dir.join(rel))
            .unwrap()
            .to_ascii_uppercase();
        pkg_lines.push(format!("{sha}  {rel}"));
    }
    fs::write(
        bundle_dir.join("PACKAGE-MANIFEST.txt"),
        pkg_lines.join("\n") + "\n",
    )
    .unwrap();

    // Build minimal synthetic Philips DESS + MAPSS T1rho series (distinct original ProtocolNames).
    #[allow(clippy::too_many_arguments)]
    fn write_qiba_slice(
        path: &Path,
        study_uid: &str,
        series_uid: &str,
        series_desc: &str,
        proto_name: &str,
        for_uid: &str,
        sop_uid: &str,
        rows: u16,
        cols: u16,
        pixel_mm: f64,
        slice_z: f64,
        thickness_mm: f64,
        tsl_ms: Option<f64>,
        te_ms: f64,
        scale_slope: f64,
        pixels: Vec<u16>,
    ) {
        let mut obj = InMemDicomObject::new_empty();
        let put = |o: &mut InMemDicomObject, tag, vr, val: String| {
            o.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
        };
        put(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE.to_string(),
        );
        put(
            &mut obj,
            tags::SOP_INSTANCE_UID,
            VR::UI,
            sop_uid.to_string(),
        );
        put(
            &mut obj,
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            study_uid.to_string(),
        );
        put(
            &mut obj,
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            series_uid.to_string(),
        );
        put(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            for_uid.to_string(),
        );
        put(&mut obj, tags::MODALITY, VR::CS, "MR".to_string());
        put(&mut obj, tags::PATIENT_ID, VR::LO, "R12_QIBA".to_string());
        put(
            &mut obj,
            tags::PATIENT_NAME,
            VR::PN,
            "R12^LEGACY".to_string(),
        );
        put(&mut obj, tags::IMAGE_LATERALITY, VR::CS, "R".to_string());
        put(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE".to_string(),
        );
        put(
            &mut obj,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            series_desc.to_string(),
        );
        put(
            &mut obj,
            tags::PROTOCOL_NAME,
            VR::LO,
            proto_name.to_string(),
        );
        put(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR".to_string());
        put(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SS".to_string());
        put(&mut obj, tags::SCAN_OPTIONS, VR::CS, String::new());
        put(
            &mut obj,
            tags::MR_ACQUISITION_TYPE,
            VR::CS,
            "3D".to_string(),
        );
        put(&mut obj, tags::REPETITION_TIME, VR::DS, "20".to_string());
        put(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1".to_string());
        put(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1".to_string());
        put(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            format!("0\\0\\{slice_z}"),
        );
        put(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0".to_string(),
        );
        put(
            &mut obj,
            tags::PIXEL_SPACING,
            VR::DS,
            format!("{pixel_mm}\\{pixel_mm}"),
        );
        put(
            &mut obj,
            tags::SLICE_THICKNESS,
            VR::DS,
            format!("{thickness_mm}"),
        );
        put(&mut obj, tags::ECHO_TIME, VR::DS, format!("{te_ms}"));
        if let Some(tsl) = tsl_ms {
            put(&mut obj, tags::TRIGGER_TIME, VR::DS, format!("{tsl}"));
        }
        put(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0".to_string());
        put(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1".to_string());
        put(
            &mut obj,
            Tag(0x2005, 0x0010),
            VR::LO,
            "Philips MR Imaging DD 001".to_string(),
        );
        put(&mut obj, Tag(0x2005, 0x100D), VR::DS, "0".to_string());
        put(
            &mut obj,
            Tag(0x2005, 0x100E),
            VR::DS,
            format!("{scale_slope}"),
        );
        put(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2".to_string(),
        );
        for (tag, val) in [
            (tags::ROWS, rows),
            (tags::COLUMNS, cols),
            (tags::SAMPLES_PER_PIXEL, 1_u16),
            (tags::BITS_ALLOCATED, 16_u16),
            (tags::BITS_STORED, 16_u16),
            (tags::HIGH_BIT, 15_u16),
            (tags::PIXEL_REPRESENTATION, 0_u16),
        ] {
            obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
        }
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(pixels.into()),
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

    let study_uid = "1.3.46.670589.54.2.9800";
    let for_uid = "2.25.9801";
    let dess_uid = "1.3.46.670589.11.23033.5.0.9810";
    let mapss_uid = "1.3.46.670589.11.23033.5.0.9820";
    let roid_dess = format!("{dess_uid}:{study_uid}");
    let roid_mapss = format!("{mapss_uid}:{study_uid}");

    for (ei, (te, ss, fp)) in [(5.0, 2.0, 300.0_f64), (25.0, 1.5, 400.0_f64)]
        .iter()
        .enumerate()
    {
        for k in 0..6 {
            let sv = (fp * ss).round() as u16;
            let mut px = vec![sv; 64];
            if k < 3 {
                for r in 1..4 {
                    for c in 1..4 {
                        px[r * 8 + c] = sv.saturating_mul(6);
                    }
                }
            }
            write_qiba_slice(
                &dess_src_dir.join(format!("dess_e{ei}_s{k}.dcm")),
                study_uid,
                dess_uid,
                "3D_qDESS_sag",
                "WIP_ORIG_DESS_PROTO",
                for_uid,
                &format!("2.25.9810.{ei}.{k}"),
                8,
                8,
                0.5,
                k as f64,
                1.0,
                None,
                *te,
                *ss,
                px,
            );
        }
    }

    for (ti, &(tsl, ss)) in [(0.0_f64, 2.0_f64), (10.0, 4.5), (40.0, 1.25), (80.0, 3.0)]
        .iter()
        .enumerate()
    {
        for (k, &z) in [1.0_f64, 4.0].iter().enumerate() {
            let mut px = vec![(50.0 * ss).round() as u16; 16];
            if k == 0 {
                let s = 900.0 * (-tsl / 42.5_f64).exp();
                for r in 0..3 {
                    for c in 0..3 {
                        px[r * 4 + c] = (s * ss).round() as u16;
                    }
                }
            }
            write_qiba_slice(
                &mapss_src_dir.join(format!("t1rho_c{ti}_s{k}.dcm")),
                study_uid,
                mapss_uid,
                "MAPSS_T1rho_sag",
                "WIP_ORIG_MAPSS_PROTO",
                for_uid,
                &format!("2.25.9820.{ti}.{k}"),
                4,
                4,
                1.0,
                z,
                3.0,
                Some(tsl),
                6.0,
                ss,
                px,
            );
        }
    }

    // Cross-platform stub PrideImportExport supporting `-t DICOM` (2 DICOM_<id> dirs) and `-t IMPDicom`,
    // recording exact argv vectors per invocation.
    #[cfg(unix)]
    let exporter = {
        use std::os::unix::fs::PermissionsExt;
        let p = temp.path().join("r12-pride-import-export.sh");
        fs::write(
            &p,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' '---CALL---' >> \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nDIR=\"$2\"\nMODE=\"$4\"\nif [ \"$MODE\" = \"DICOM\" ]; then\n  mkdir -p \"$DIR/DICOM_4201\" \"$DIR/DICOM_4202\"\n  cp \"{}\"/*.dcm \"$DIR/DICOM_4201/\"\n  cp \"{}\"/*.dcm \"$DIR/DICOM_4202/\"\n  exit 0\nfi\nif [ \"$MODE\" = \"IMPDicom\" ]; then\n  if [ -f \"{}\" ]; then\n    echo 'Simulated silent ImportDicom=false (files left in output_dir)'\n    exit 0\n  fi\n  cp \"$DIR\"/*.dcm \"{}/\"\n  rm -f \"$DIR\"/*.dcm\n  echo 'Pride Import-Store Completed'\n  exit 0\nfi\necho \"unexpected mode $MODE\" >&2\nexit 2\n",
                calls_log.display(),
                calls_log.display(),
                dess_src_dir.display(),
                mapss_src_dir.display(),
                silent_fail_sentinel.display(),
                captured_import_dir.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let exporter = {
        let p = temp.path().join("r12-pride-import-export.cmd");
        fs::write(
            &p,
            format!(
                "@echo off\r\necho ---CALL--->>\"{}\"\r\nfor %%A in (%*) do echo %%~A>>\"{}\"\r\nif /I \"%~4\"==\"DICOM\" (\r\n  mkdir \"%~2\\DICOM_4201\"\r\n  mkdir \"%~2\\DICOM_4202\"\r\n  copy /Y \"{}\\*.dcm\" \"%~2\\DICOM_4201\\\" > NUL\r\n  copy /Y \"{}\\*.dcm\" \"%~2\\DICOM_4202\\\" > NUL\r\n  exit /b 0\r\n)\r\nif /I \"%~4\"==\"IMPDicom\" (\r\n  if exist \"{}\" (\r\n    echo Simulated silent ImportDicom=false\r\n    exit /b 0\r\n  )\r\n  copy /Y \"%~2\\*.dcm\" \"{}\" > NUL\r\n  del /Q \"%~2\\*.dcm\" > NUL\r\n  echo Pride Import-Store Completed\r\n  exit /b 0\r\n)\r\necho unexpected mode %~4 1>&2\r\nexit /b 2\r\n",
                calls_log.display(),
                calls_log.display(),
                dess_src_dir.display(),
                mapss_src_dir.display(),
                silent_fail_sentinel.display(),
                captured_import_dir.display(),
            ),
        )
        .unwrap();
        p
    };

    let runner = env!("CARGO_BIN_EXE_pride-runner");
    let ok = Command::new(runner)
        .env("PRIDE_EXPORTER", &exporter)
        .args([
            "run",
            "--manifest",
            bundle_toml.to_str().unwrap(),
            "--input-root",
            input_root.to_str().unwrap(),
            "--output-root",
            output_root.to_str().unwrap(),
            "--",
            &roid_dess,
            &roid_mapss,
            " ",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "expected legacy R12 qiba-msk run with IMPDicom to succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    let calls_raw = fs::read_to_string(&calls_log).unwrap();
    let call_argvs: Vec<Vec<&str>> = calls_raw
        .split("---CALL---")
        .filter(|chunk| !chunk.trim().is_empty())
        .map(|chunk| {
            chunk
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect()
        })
        .collect();
    assert_eq!(
        call_argvs.len(),
        2,
        "expected DICOM export + IMPDicom import, got: {call_argvs:?}"
    );
    assert_eq!(call_argvs[0].len(), 6);
    assert_eq!(call_argvs[0][0], "-p");
    assert_eq!(call_argvs[0][2], "-t");
    assert_eq!(call_argvs[0][3], "DICOM");
    assert_eq!(call_argvs[0][4], roid_dess);
    assert_eq!(call_argvs[0][5], roid_mapss);
    assert_eq!(call_argvs[1].len(), 6);
    assert_eq!(call_argvs[1][0], "-p");
    assert_eq!(call_argvs[1][2], "-t");
    assert_eq!(call_argvs[1][3], "IMPDicom");
    assert_eq!(call_argvs[1][4], roid_dess);
    assert_eq!(call_argvs[1][5], roid_mapss);

    // Verify stamped ProtocolName on imported S01 and S02 matches each series' SeriesDescription.
    for fname in ["S01_IM_0001.dcm", "S02_IM_0001.dcm", "S04_IM_0001.dcm"] {
        let imported_dcm = open_file(captured_import_dir.join(fname)).unwrap();
        let imported_proto = imported_dcm
            .element(tags::PROTOCOL_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        let imported_desc = imported_dcm
            .element(tags::SERIES_DESCRIPTION)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(imported_proto, imported_desc, "mismatch on {fname}");
        assert_ne!(imported_proto, "WIP_ORIG_MAPSS_PROTO");
        assert_ne!(imported_proto, "WIP_ORIG_DESS_PROTO");
    }

    // Retained derived-dicom copy under work_dir remains intact with original ProtocolName,
    // and the empty synthetic output_dir was removed after verified import.
    let guid_dirs: Vec<_> = fs::read_dir(&input_root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(guid_dirs.len(), 1);
    let guid_name = guid_dirs[0].file_name().unwrap().to_string_lossy();
    assert!(!output_root.join(guid_name.as_ref()).exists());
    let work_dir = guid_dirs[0].join("qiba-msk-work");
    assert!(work_dir.join("pride-import.log").is_file());
    let retained_dcm = open_file(work_dir.join("derived-dicom").join("S01_IM_0001.dcm")).unwrap();
    assert_eq!(
        retained_dcm
            .element(tags::PROTOCOL_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "WIP_ORIG_MAPSS_PROTO"
    );
    let summary: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(work_dir.join("job-summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["status"], "succeeded");
    assert_eq!(summary["invocation_mode"], "legacy_roid");
    assert!(summary["stage_timings_ms"].get("import").is_some());

    // Negative control: silent exit-0 IMPDicom failure that leaves files in output_dir must fail closed.
    fs::write(&silent_fail_sentinel, b"1").unwrap();
    let bad = Command::new(runner)
        .env("PRIDE_EXPORTER", &exporter)
        .args([
            "run",
            "--manifest",
            bundle_toml.to_str().unwrap(),
            "--input-root",
            input_root.to_str().unwrap(),
            "--output-root",
            output_root.to_str().unwrap(),
            "--",
            &roid_dess,
            &roid_mapss,
        ])
        .output()
        .unwrap();
    assert!(
        !bad.status.success(),
        "expected silent exit-0 IMPDicom leaving files unimported to fail closed"
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unimported"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    // Verify failed-import recovery evidence: output files preserved, and job-summary.json retains
    // published_file_count, published_series_uids, import_status="failed", failure_code="import_failed",
    // and stage_timings_ms["import"].
    let bad_guid_dir = fs::read_dir(&input_root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir() && p.file_name().unwrap().to_string_lossy() != guid_name)
        .expect("expected second legacy workspace for failed import");
    let bad_guid_name = bad_guid_dir.file_name().unwrap().to_string_lossy();
    let bad_out_dir = output_root.join(bad_guid_name.as_ref());
    assert!(
        bad_out_dir.join("S01_IM_0001.dcm").is_file(),
        "expected unimported files to be preserved in {}",
        bad_out_dir.display()
    );
    let bad_summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(bad_guid_dir.join("qiba-msk-work").join("job-summary.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(bad_summary["status"], "failed");
    assert_eq!(bad_summary["failure_code"], "import_failed");
    assert_eq!(bad_summary["import_status"], "failed");
    assert_eq!(
        bad_summary["published_file_count"],
        summary["published_file_count"]
    );
    assert!(bad_summary["published_file_count"].as_u64().unwrap() > 0);
    assert_eq!(
        bad_summary["metrics"]["seg_model"],
        summary["metrics"]["seg_model"]
    );
    assert!(bad_summary["stage_timings_ms"].get("import").is_some());
}
