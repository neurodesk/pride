//! Tier 1 native CLI engine for `apps/qsmxt` (QSMxT v9.22.0 + `dcm2niix` + `pride-dicom`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use pride_core::paths::strip_windows_verbatim;
use pride_core::process::{run_captured_status_with_timeout, DEFAULT_ENGINE_TIMEOUT};
use pride_core::publish::publish_derived_dicoms_with_validator;
use pride_dicom::catalog::{FrameRecord, MrStorageKind};
use pride_dicom::grid::NiftiVolume;
use pride_dicom::provenance::{
    diagnose_dicom_convert_log, find_primary_chimaps, is_magnitude_image_type,
    verify_bids_provenance,
};
use pride_dicom::writer::{
    validate_derived_classic_mr_files, write_nifti_grid_classic_series, DerivedOutputMode,
};

use super::{prepare_staged_dicoms, resolve_bundled_asset, EngineContext, EngineOutcome};

const QSM_IMAGE_TYPE: &str = "DERIVED\\PRIMARY\\OTHER\\QUANTITATIVE";
const QSM_DERIVATION_DESCRIPTION: &str =
    "Derived from QSMxT susceptibility map; rescaled unsigned 16-bit pixel values";
const QSM_RESCALE_TYPE: &str = "PPM";
const QSM_LUT_LABEL: &str = "QSM_PPM";
const QSM_LUT_EXPLANATION: &str = "Magnetic susceptibility in parts per million";
const QSM_UCUM_CODE: &str = "10*-6";
const QSM_UCUM_MEANING: &str = "parts per million";
const QSMXT_PIPELINE_CONFIG_NAME: &str = "pipeline-default.toml";

/// Execute the QSMxT PRIDE workflow:
/// 1. Run `qsmxt dicom-convert` with `QSMXT_DCM2NIIX` pinned to the bundled `dcm2niix`, rejecting
///    overwritten BIDS filenames and waiving status 1 only for no-image `[Extra]` groups.
/// 2. Run `qsmxt validate` and `qsmxt run` (forwarding `pipeline-default.toml` when bundled).
/// 3. Select the unique primary `*_Chimap.nii(.gz)` (ignoring `desc-*_Chimap`), verify BIDS
///    magnitude/phase provenance and patient binding, convert directly to Classic MR DICOM with
///    unsigned 16-bit ppm RWVM + Philips private scaling, and publish atomically to `output_dir`.
pub fn run(ctx: &EngineContext<'_>) -> Result<EngineOutcome> {
    let qsmxt_exe = strip_windows_verbatim(
        &resolve_bundled_asset(ctx.manifest, ctx.bundle_dir, "qsmbly")
            .or_else(|_| resolve_bundled_asset(ctx.manifest, ctx.bundle_dir, "qsmxt"))?,
    );
    let dcm2niix_exe = strip_windows_verbatim(&resolve_bundled_asset(
        ctx.manifest,
        ctx.bundle_dir,
        "dcm2niix",
    )?);

    let bids_dir = ctx.workspace.work_dir.join("bids");
    let processed_dir = ctx.workspace.work_dir.join("processed");
    let bids_dir_cli = strip_windows_verbatim(&bids_dir);
    let processed_dir_cli = strip_windows_verbatim(&processed_dir);
    let export_dir_cli = strip_windows_verbatim(ctx.export_dir);
    let convert_log = ctx.workspace.work_dir.join("dicom-convert.log");
    let validate_log = ctx.workspace.work_dir.join("qsmxt-validate.log");
    let run_log = ctx.workspace.work_dir.join("qsmxt-run.log");

    let envs = [
        (OsStr::new("QSMXT_DCM2NIIX"), dcm2niix_exe.as_os_str()),
        (OsStr::new("QSMBLY_OFFLINE"), OsStr::new("1")),
        (OsStr::new("QSMBLY_CLASSICAL_ONLY"), OsStr::new("1")),
    ];

    let convert_status = run_captured_status_with_timeout(
        &qsmxt_exe,
        [
            OsStr::new("dicom-convert"),
            export_dir_cli.as_os_str(),
            bids_dir_cli.as_os_str(),
        ],
        &envs,
        &convert_log,
        Some(DEFAULT_ENGINE_TIMEOUT),
    )
    .context("running qsmxt dicom-convert")?;

    let log_status = diagnose_dicom_convert_log(&convert_log)
        .with_context(|| format!("inspecting {}", convert_log.display()))?;
    if !log_status.overwritten_outputs.is_empty() {
        bail!(
            "qsmxt dicom-convert overwrote duplicate BIDS output(s) {:?}; inspect {}",
            log_status.overwritten_outputs,
            convert_log.display()
        );
    }
    let mut waived_extra_blocks = 0usize;
    if !convert_status.success() {
        if convert_status.code() != Some(1) || !log_status.is_only_nonimage_extra_failure {
            bail!(
                "qsmxt dicom-convert failed with {convert_status}; inspect {}",
                convert_log.display()
            );
        }
        waived_extra_blocks = log_status.failed_blocks;
        eprintln!(
            "Waiving {} non-image [Extra] dicom-convert failure(s); review {}",
            log_status.failed_blocks,
            convert_log.display()
        );
    }

    let validate_status = run_captured_status_with_timeout(
        &qsmxt_exe,
        [OsStr::new("validate"), bids_dir_cli.as_os_str()],
        &envs,
        &validate_log,
        Some(DEFAULT_ENGINE_TIMEOUT),
    )
    .context("running qsmxt validate")?;
    if !validate_status.success() {
        bail!(
            "qsmxt validate failed with {validate_status}; inspect {}",
            validate_log.display()
        );
    }

    let config_path = optional_bundled_config(ctx.bundle_dir)?.map(|p| strip_windows_verbatim(&p));
    let mut run_args: Vec<&OsStr> = vec![
        OsStr::new("run"),
        bids_dir_cli.as_os_str(),
        processed_dir_cli.as_os_str(),
    ];
    if let Some(ref cfg) = config_path {
        run_args.push(OsStr::new("--config"));
        run_args.push(cfg.as_os_str());
    }
    let run_status = run_captured_status_with_timeout(
        &qsmxt_exe,
        run_args,
        &envs,
        &run_log,
        Some(DEFAULT_ENGINE_TIMEOUT),
    )
    .context("running qsmxt run")?;
    if !run_status.success() {
        bail!(
            "qsmxt run failed with {run_status}; inspect {}",
            run_log.display()
        );
    }

    let derivatives_dir = processed_dir.join("derivatives").join("qsmxt");
    let primary_maps = find_primary_chimaps(&derivatives_dir).with_context(|| {
        format!(
            "searching for primary Chimap under {}",
            derivatives_dir.display()
        )
    })?;
    if primary_maps.len() != 1 {
        bail!(
            "expected exactly one primary *_Chimap.nii(.gz) under {}; found {}",
            derivatives_dir.display(),
            primary_maps.len()
        );
    }
    let chimap_path = &primary_maps[0];

    let verified = verify_bids_provenance(
        chimap_path,
        &bids_dir,
        ctx.export_dir,
        &ctx.invocation.series_uids,
    )
    .with_context(|| format!("verifying BIDS provenance for {}", chimap_path.display()))?;

    let reference_slices =
        select_verified_magnitude_stack(ctx.catalog, &verified.matched_magnitude_series_uids)?;

    let volume = NiftiVolume::read(chimap_path)
        .with_context(|| format!("reading QSMxT Chimap {}", chimap_path.display()))?;

    let output_spec = ctx.manifest.outputs.first();
    let series_description = output_spec
        .map(|o| o.series_description.clone())
        .unwrap_or_else(|| "QSM susceptibility map".to_string());
    let ucum_code = output_spec
        .and_then(|o| o.ucum_unit.clone())
        .unwrap_or_else(|| QSM_UCUM_CODE.to_string());

    let mode = DerivedOutputMode::QuantitativeMap {
        series_description,
        image_type: QSM_IMAGE_TYPE.to_string(),
        derivation_description: QSM_DERIVATION_DESCRIPTION.to_string(),
        rescale_type: QSM_RESCALE_TYPE.to_string(),
        lut_label: QSM_LUT_LABEL.to_string(),
        lut_explanation: QSM_LUT_EXPLANATION.to_string(),
        ucum_code,
        ucum_meaning: QSM_UCUM_MEANING.to_string(),
        fixed_rescale: None,
        window: None,
    };

    write_nifti_grid_classic_series(
        &volume,
        &reference_slices,
        &ctx.workspace.derived_dir,
        1,
        &mode,
    )
    .with_context(|| {
        format!(
            "converting QSMxT Chimap {} to Classic MR DICOM",
            chimap_path.display()
        )
    })?;

    let expected_study_uid = ctx
        .catalog
        .series
        .values()
        .flatten()
        .next()
        .map(|f| f.study_instance_uid.clone())
        .ok_or_else(|| anyhow::anyhow!("QSMxT input catalog has no frames"))?;

    let published = publish_derived_dicoms_with_validator(
        &ctx.workspace.derived_dir,
        &ctx.workspace.output_dir,
        &ctx.workspace.work_dir,
        |staged| {
            prepare_staged_dicoms(staged, ctx.invocation.mode)?;
            validate_derived_classic_mr_files(staged, &expected_study_uid)
                .map_err(|err| err.to_string())
        },
    )
    .context("publishing QSMxT derived DICOM series to PRIDE output")?;
    println!(
        "Published {} QSMxT derived DICOM image(s) to {}; originals retained in {}",
        published.len(),
        ctx.workspace.output_dir.display(),
        ctx.workspace.derived_dir.display()
    );
    let mut metrics = BTreeMap::new();
    metrics.insert(
        "waived_nonimage_extra_blocks".to_string(),
        serde_json::json!(waived_extra_blocks),
    );
    Ok(EngineOutcome {
        published,
        published_series_uids: Vec::new(),
        metrics,
    })
}

fn optional_bundled_config(bundle_dir: &Path) -> Result<Option<PathBuf>> {
    let candidate = bundle_dir.join(QSMXT_PIPELINE_CONFIG_NAME);
    match fs::symlink_metadata(&candidate) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing symbolic link for QSMxT pipeline config: {}",
                    candidate.display()
                );
            }
            if !meta.file_type().is_file() {
                bail!(
                    "QSMxT pipeline config is not a regular file: {}",
                    candidate.display()
                );
            }
            Ok(Some(candidate))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| {
            format!(
                "inspecting optional QSMxT pipeline config {}",
                candidate.display()
            )
        }),
    }
}

/// Pick the lowest-EchoTime complete Classic MR magnitude slice stack belonging to the BIDS-verified
/// magnitude series UIDs.
fn select_verified_magnitude_stack(
    catalog: &pride_dicom::catalog::DicomCatalog,
    verified_series_uids: &BTreeSet<String>,
) -> Result<Vec<PathBuf>> {
    // Group Classic MR magnitude frames by (series_uid, quantized_echo_ms).
    let mut groups: BTreeMap<(String, i64), Vec<&FrameRecord>> = BTreeMap::new();
    for uid in verified_series_uids {
        let Some(frames) = catalog.series.get(uid) else {
            continue;
        };
        for frame in frames {
            if frame.storage_kind != MrStorageKind::ClassicMr {
                continue;
            }
            let normalized_it = frame.image_type.as_deref().map(|s| s.to_ascii_uppercase());
            if !is_magnitude_image_type(normalized_it.as_deref()) {
                continue;
            }
            let te_key = frame
                .echo_time_ms
                .map(|te| (te * 1000.0).round() as i64)
                .unwrap_or(i64::MAX);
            groups.entry((uid.clone(), te_key)).or_default().push(frame);
        }
    }

    let best = groups.into_iter().max_by(|((_, te_a), a), ((_, te_b), b)| {
        a.len().cmp(&b.len()).then_with(|| te_b.cmp(te_a))
    });

    let Some((_, mut stack)) = best else {
        bail!(
            "no Classic MR magnitude slice stack found in catalog for verified series {:?}",
            verified_series_uids
        );
    };
    stack.sort_by(|a, b| a.path.cmp(&b.path));
    let mut unique_paths = Vec::with_capacity(stack.len());
    let mut seen = BTreeSet::new();
    for frame in stack {
        if seen.insert(frame.path.clone()) {
            unique_paths.push(frame.path.clone());
        }
    }
    if unique_paths.is_empty() {
        bail!("selected Classic MR magnitude stack is empty");
    }
    Ok(unique_paths)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use std::os::unix::fs::PermissionsExt;

    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
    use pride_core::args::JobInvocation;
    use pride_core::manifest::{AppManifest, OutputEncodingKind, OutputSeriesSpec, PinnedAsset};
    use pride_core::paths::PrideEnvironment;
    use pride_dicom::probe::probe_directory;
    use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }

    struct SliceFixture<'a> {
        study: &'a str,
        series: &'a str,
        frame_uid: &'a str,
        sop: &'a str,
        image_type: &'a str,
        series_num: &'a str,
        desc: &'a str,
        z: f64,
    }

    fn write_classic_slice(path: &Path, spec: &SliceFixture<'_>) {
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, spec.sop);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, spec.study);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, spec.series);
        put_str(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            spec.frame_uid,
        );
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PAT-QSM");
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "QSM^TEST");
        put_str(&mut obj, tags::IMAGE_TYPE, VR::CS, spec.image_type);
        put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, spec.series_num);
        put_str(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, spec.desc);
        put_str(&mut obj, tags::ECHO_TIME, VR::DS, "5.0");
        put_str(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put_str(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &format!("0\\0\\{}", spec.z),
        );
        put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
        put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2");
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
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        put_str(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![10, 20, 30, 40].into()),
        ));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(spec.sop),
        )
        .unwrap()
        .write_to_file(path)
        .unwrap();
    }

    fn write_test_nifti(path: &Path) {
        let header = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(path)
            .reference_header(&header)
            .write_nifti(&ndarray::Array3::from_elem((2, 2, 2), 0.05_f32))
            .unwrap();
    }

    #[test]
    fn qsmxt_engine_runs_end_to_end_with_extra_waiver_provenance_and_atomic_publish() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        let input_root = temp.path().join("input");
        let output_root = temp.path().join("output");
        fs::create_dir_all(&bundle).unwrap();
        fs::create_dir_all(&input_root).unwrap();
        fs::create_dir_all(&output_root).unwrap();

        // Pre-bake a valid 3D NIfTI template that the fake qsmxt script copies into BIDS & Chimap.
        let template_nii = bundle.join("template.nii");
        write_test_nifti(&template_nii);

        // Create fake dcm2niix and fake qsmxt executables inside bundle.
        let dcm2niix = bundle.join("dcm2niix");
        fs::write(&dcm2niix, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&dcm2niix, fs::Permissions::from_mode(0o755)).unwrap();

        let qsmxt = bundle.join("qsmxt");
        let script = format!(
            r#"#!/bin/sh
set -eu
cmd="$1"
case "$cmd" in
  dicom-convert)
    bids="$3"
    mkdir -p "$bids/sub-PATQSM/anat"
    cp "{tpl}" "$bids/sub-PATQSM/anat/sub-PATQSM_acq-gre_echo-1_part-mag_MEGRE.nii"
    cp "{tpl}" "$bids/sub-PATQSM/anat/sub-PATQSM_acq-gre_echo-1_part-phase_MEGRE.nii"
    printf '{{"SeriesNumber": 501, "SeriesDescription": "cs_mffe", "EchoTime": 0.005}}\n' > "$bids/sub-PATQSM/anat/sub-PATQSM_acq-gre_echo-1_part-mag_MEGRE.json"
    printf '{{"SeriesNumber": 501, "SeriesDescription": "cs_mffe", "EchoTime": 0.005, "MagneticFieldStrength": 3.0}}\n' > "$bids/sub-PATQSM/anat/sub-PATQSM_acq-gre_echo-1_part-phase_MEGRE.json"
    echo "  acq-unknown [Extra]"
    echo "  acq-gre cs_mffe [Magnitude]"
    echo "Converting: cs_mffe (4 files)"
    echo "  -> sub-PATQSM_acq-gre_echo-1_part-mag_MEGRE.nii"
    echo "Converting:  (2 files)"
    echo "  dcm2niix: No valid DICOM images were found"
    echo "ERROR: dcm2niix failed for : exit code Some(2)"
    exit 1
    ;;
  validate)
    exit 0
    ;;
  run)
    out="$3"
    mkdir -p "$out/derivatives/qsmxt/sub-PATQSM/anat"
    cp "{tpl}" "$out/derivatives/qsmxt/sub-PATQSM/anat/sub-PATQSM_acq-gre_Chimap.nii"
    cp "{tpl}" "$out/derivatives/qsmxt/sub-PATQSM/anat/sub-PATQSM_acq-gre_desc-singlepass_Chimap.nii"
    exit 0
    ;;
esac
exit 2
"#,
            tpl = template_nii.display()
        );
        fs::write(&qsmxt, script).unwrap();
        fs::set_permissions(&qsmxt, fs::Permissions::from_mode(0o755)).unwrap();

        let env = PrideEnvironment {
            input_root: input_root.clone(),
            output_root: output_root.clone(),
            exporter: dcm2niix.clone(),
        };
        let workspace =
            pride_core::paths::JobWorkspace::prepare(&env, "job-qsm-1", "qsmxt-work").unwrap();
        let export_dir = workspace.input_dir.join("DICOM_0001");
        fs::create_dir_all(&export_dir).unwrap();

        let study = "2.25.9001";
        let series = "2.25.9002";
        let frame_uid = "2.25.9003";
        write_classic_slice(
            &export_dir.join("mag0.dcm"),
            &SliceFixture {
                study,
                series,
                frame_uid,
                sop: "2.25.9010",
                image_type: "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
                series_num: "501",
                desc: "cs_mffe",
                z: 0.0,
            },
        );
        write_classic_slice(
            &export_dir.join("mag1.dcm"),
            &SliceFixture {
                study,
                series,
                frame_uid,
                sop: "2.25.9011",
                image_type: "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
                series_num: "501",
                desc: "cs_mffe",
                z: 2.0,
            },
        );
        write_classic_slice(
            &export_dir.join("ph0.dcm"),
            &SliceFixture {
                study,
                series,
                frame_uid,
                sop: "2.25.9012",
                image_type: "ORIGINAL\\PRIMARY\\PHASE MAP\\P\\FFE",
                series_num: "501",
                desc: "cs_mffe",
                z: 0.0,
            },
        );
        write_classic_slice(
            &export_dir.join("ph1.dcm"),
            &SliceFixture {
                study,
                series,
                frame_uid,
                sop: "2.25.9013",
                image_type: "ORIGINAL\\PRIMARY\\PHASE MAP\\P\\FFE",
                series_num: "501",
                desc: "cs_mffe",
                z: 2.0,
            },
        );

        let (catalog, probe_report) = probe_directory(&export_dir, false).unwrap();
        let invocation = JobInvocation::parse("job-qsm-1", series, &[]).unwrap();
        let mut manifest: AppManifest = toml_minimal_qsmxt_manifest();
        manifest.assets = vec![
            PinnedAsset {
                id: "qsmxt".to_string(),
                relative_path: "qsmxt.exe".to_string(),
                file_sha256: None,
                archive_sha256: None,
                source_url: None,
                license: None,
            },
            PinnedAsset {
                id: "dcm2niix".to_string(),
                relative_path: "dcm2niix.exe".to_string(),
                file_sha256: None,
                archive_sha256: None,
                source_url: None,
                license: None,
            },
        ];

        let opts = BTreeMap::new();
        let role_override_applied = std::sync::atomic::AtomicBool::new(false);
        let ctx = EngineContext {
            manifest: &manifest,
            bundle_dir: &bundle,
            workspace: &workspace,
            export_dir: &export_dir,
            catalog: &catalog,
            probe_report: &probe_report,
            invocation: &invocation,
            resolved_options: &opts,
            role_override_applied: &role_override_applied,
        };

        let published = run(&ctx).unwrap().published;
        assert_eq!(published.len(), 2);
        assert!(workspace.derived_dir.join("S01_IM_0001.dcm").is_file());
        assert!(workspace.output_dir.join("S01_IM_0001.dcm").is_file());
        assert!(workspace.output_dir.join("S01_IM_0002.dcm").is_file());

        let out0 = open_file(&published[0]).unwrap();
        assert_eq!(
            out0.element(tags::SERIES_DESCRIPTION)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "QSM susceptibility map"
        );
        assert_eq!(
            out0.element(tags::RESCALE_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "PPM"
        );
    }

    fn toml_minimal_qsmxt_manifest() -> AppManifest {
        let mut m = AppManifest::load(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/qsmxt/app.toml"
        )))
        .unwrap();
        m.outputs = vec![OutputSeriesSpec {
            id: "chimap".to_string(),
            series_description: "QSM susceptibility map".to_string(),
            encoding: OutputEncodingKind::QuantitativeMap,
            ucum_unit: Some("10*-6".to_string()),
            fixed_slope: None,
            required: true,
            expect_4d: false,
        }];
        m
    }
}
