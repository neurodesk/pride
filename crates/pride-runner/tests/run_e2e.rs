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
