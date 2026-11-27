//! Tier 2 portable ONNX CLI engine for `apps/synthseg` (`dcm2niix` + `synthseg` + `pride-dicom`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use pride_core::process::run_captured;
use pride_core::publish::publish_derived_dicoms_with_validator;
use pride_dicom::catalog::MrStorageKind;
use pride_dicom::grid::NiftiVolume;
use pride_dicom::writer::{
    validate_derived_classic_mr_files, write_derived_classic_series, DerivedOutputMode,
};

use super::{resolve_bundled_asset, EngineContext};

const SYNTHSEG_IMAGE_TYPE: &str = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION";
const SYNTHSEG_DERIVATION_DESCRIPTION: &str =
    "Derived from SynthSeg 2.0 brain parcellation; unsigned 16-bit label map";

/// Execute the SynthSeg PRIDE workflow:
/// 1. Collect the single requested Classic MR T1w slice stack from the validated export catalog.
/// 2. Convert the exported DICOM series to NIfTI with bundled `dcm2niix`.
/// 3. Run bundled `synthseg` CLI with `--input`, `--output`, and `--mode <fast|default>`.
/// 4. Resample the predicted label volume onto each source T1w slice in physical LPS coordinates
///    (nearest-neighbor), write Classic MR label DICOMs, and publish atomically to `output_dir`.
pub fn run(ctx: &EngineContext<'_>) -> Result<Vec<PathBuf>> {
    let synthseg_exe = resolve_bundled_asset(ctx.manifest, ctx.bundle_dir, "synthseg-cli")?;
    let dcm2niix_exe = resolve_bundled_asset(ctx.manifest, ctx.bundle_dir, "dcm2niix")?;

    if ctx.catalog.series.len() != 1 {
        bail!(
            "SynthSeg expects exactly 1 exported Classic MR series; found {}",
            ctx.catalog.series.len()
        );
    }
    let Some((_, frames)) = ctx.catalog.series.iter().next() else {
        bail!("SynthSeg export catalog contains no MR series");
    };
    let mut reference_slices = Vec::with_capacity(frames.len());
    let mut seen_paths = BTreeSet::new();
    for frame in frames {
        if frame.storage_kind != MrStorageKind::ClassicMr {
            bail!(
                "SynthSeg requires Classic MR Image Storage; found {:?} at {}",
                frame.storage_kind,
                frame.path.display()
            );
        }
        if seen_paths.insert(frame.path.clone()) {
            reference_slices.push(frame.path.clone());
        }
    }
    reference_slices.sort();
    if reference_slices.is_empty() {
        bail!("no Classic MR slices found for SynthSeg input");
    }

    let nifti_dir = ctx.workspace.work_dir.join("nifti");
    fs::create_dir_all(&nifti_dir).with_context(|| format!("creating {}", nifti_dir.display()))?;
    let dcm2niix_log = ctx.workspace.work_dir.join("dcm2niix.log");
    run_captured(
        &dcm2niix_exe,
        [
            OsStr::new("-z"),
            OsStr::new("y"),
            OsStr::new("-o"),
            nifti_dir.as_os_str(),
            OsStr::new("-f"),
            OsStr::new("input"),
            ctx.export_dir.as_os_str(),
        ],
        &dcm2niix_log,
    )
    .context("converting T1w DICOM to NIfTI with dcm2niix")?;

    let input_nifti = find_single_nifti(&nifti_dir)?;
    let synthseg_out_dir = ctx.workspace.work_dir.join("synthseg-output");
    fs::create_dir_all(&synthseg_out_dir)
        .with_context(|| format!("creating {}", synthseg_out_dir.display()))?;
    let synthseg_log = ctx.workspace.work_dir.join("synthseg.log");
    let mode_opt = ctx
        .resolved_options
        .get("mode")
        .map(String::as_str)
        .unwrap_or("fast");

    // Pinned neurodesk/webapps synthseg CLI contract (`packages/synthseg/bin/synthseg.js`):
    // positional `<input.nii(.gz)> <output-dir> --no-ct --offline --mode <fast|default>`,
    // emitting `<input-stem>_synthseg.nii.gz` inside `<output-dir>`.
    run_captured(
        &synthseg_exe,
        [
            input_nifti.as_os_str(),
            synthseg_out_dir.as_os_str(),
            OsStr::new("--no-ct"),
            OsStr::new("--offline"),
            OsStr::new("--mode"),
            OsStr::new(mode_opt),
        ],
        &synthseg_log,
    )
    .context("running SynthSeg inference")?;

    let labels_nifti = resolve_synthseg_output_nifti(&input_nifti, &synthseg_out_dir)?;

    let label_volume = NiftiVolume::read(&labels_nifti)
        .with_context(|| format!("reading SynthSeg output {}", labels_nifti.display()))?;

    let series_description = ctx
        .manifest
        .outputs
        .first()
        .map(|o| o.series_description.clone())
        .unwrap_or_else(|| "SynthSeg 2.0 labels".to_string());

    let mode = DerivedOutputMode::LabelMap {
        series_description,
        image_type: SYNTHSEG_IMAGE_TYPE.to_string(),
        derivation_description: SYNTHSEG_DERIVATION_DESCRIPTION.to_string(),
    };

    write_derived_classic_series(
        &label_volume,
        &reference_slices,
        &ctx.workspace.derived_dir,
        1,
        &mode,
    )
    .with_context(|| {
        format!(
            "writing SynthSeg derived DICOMs from {}",
            labels_nifti.display()
        )
    })?;

    let expected_study_uid = frames
        .first()
        .map(|f| f.study_instance_uid.clone())
        .ok_or_else(|| anyhow::anyhow!("SynthSeg input series has no frames"))?;

    let published = publish_derived_dicoms_with_validator(
        &ctx.workspace.derived_dir,
        &ctx.workspace.output_dir,
        |staged| {
            validate_derived_classic_mr_files(staged, &expected_study_uid)
                .map_err(|err| err.to_string())
        },
    )
    .context("publishing SynthSeg derived DICOM series to PRIDE output")?;
    println!(
        "Published {} SynthSeg derived DICOM image(s) (mode={mode_opt}) to {}; originals retained in {}",
        published.len(),
        ctx.workspace.output_dir.display(),
        ctx.workspace.derived_dir.display()
    );
    Ok(published)
}

fn resolve_synthseg_output_nifti(input_nifti: &Path, output_dir: &Path) -> Result<PathBuf> {
    let input_name = input_nifti
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            anyhow::anyhow!("invalid SynthSeg input filename: {}", input_nifti.display())
        })?;
    let stem = input_name
        .strip_suffix(".nii.gz")
        .or_else(|| input_name.strip_suffix(".nii"))
        .unwrap_or(input_name);
    let expected = output_dir.join(format!("{stem}_synthseg.nii.gz"));
    match fs::symlink_metadata(&expected) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing symbolic link for SynthSeg output: {}",
                    expected.display()
                );
            }
            if !meta.file_type().is_file() {
                bail!(
                    "expected SynthSeg output is not a regular file: {}",
                    expected.display()
                );
            }
            Ok(expected)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => find_single_nifti(output_dir)
            .with_context(|| {
                format!(
                    "expected SynthSeg output {} not found under {}",
                    expected.display(),
                    output_dir.display()
                )
            }),
        Err(err) => Err(err)
            .with_context(|| format!("inspecting expected SynthSeg output {}", expected.display())),
    }
}

fn find_single_nifti(dir: &Path) -> Result<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)
        .with_context(|| format!("reading NIfTI directory {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("listing NIfTI directory {}", dir.display()))?
    {
        let path = entry.path();
        if entry
            .file_type()
            .with_context(|| format!("inspecting {}", path.display()))?
            .is_symlink()
        {
            bail!(
                "refusing symbolic link in NIfTI directory: {}",
                path.display()
            );
        }
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".nii.gz") || name.ends_with(".nii") {
            found.push(path);
        }
    }
    found.sort();
    if found.len() != 1 {
        bail!(
            "expected exactly 1 NIfTI volume from dcm2niix under {}; found {}",
            dir.display(),
            found.len()
        );
    }
    Ok(found.remove(0))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
    use pride_core::args::JobInvocation;
    use pride_core::manifest::{AppManifest, PinnedAsset};
    use pride_core::paths::PrideEnvironment;
    use pride_dicom::probe::probe_directory;
    use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }

    fn write_t1w_slice(path: &Path, study: &str, series: &str, frame_uid: &str, sop: &str, z: f64) {
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series);
        put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, frame_uid);
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PAT-SS");
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "SYNTHSEG^TEST");
        put_str(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M\\NONE",
        );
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
            &format!("0\\0\\{z}"),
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
            PrimitiveValue::U16(vec![100, 110, 120, 130].into()),
        ));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop),
        )
        .unwrap()
        .write_to_file(path)
        .unwrap();
    }

    fn write_label_nifti(path: &Path) {
        let header = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(path)
            .reference_header(&header)
            .write_nifti(&ndarray::Array3::from_elem((2, 2, 2), 17.0_f32))
            .unwrap();
    }

    #[test]
    fn synthseg_engine_runs_end_to_end_forwarding_mode_and_publishing_labels() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        let input_root = temp.path().join("input");
        let output_root = temp.path().join("output");
        fs::create_dir_all(bundle.join("synthseg")).unwrap();
        fs::create_dir_all(&input_root).unwrap();
        fs::create_dir_all(&output_root).unwrap();

        let template_nii = bundle.join("template.nii.gz");
        write_label_nifti(&template_nii);

        let dcm2niix = bundle.join("dcm2niix");
        fs::write(
            &dcm2niix,
            format!(
                "#!/bin/sh\nset -eu\ncp \"{}\" \"$4/input.nii.gz\"\n",
                template_nii.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&dcm2niix, fs::Permissions::from_mode(0o755)).unwrap();

        let synthseg = bundle.join("synthseg").join("synthseg");
        fs::write(
            &synthseg,
            format!(
                "#!/bin/sh\nset -eu\n[ -f \"$1\" ] && [ -d \"$2\" ] && [ \"$3\" = \"--no-ct\" ] && [ \"$4\" = \"--offline\" ] && [ \"$5\" = \"--mode\" ] && [ \"$6\" = \"default\" ]\ncp \"{}\" \"$2/input_synthseg.nii.gz\"\n",
                template_nii.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&synthseg, fs::Permissions::from_mode(0o755)).unwrap();

        let env = PrideEnvironment {
            input_root: input_root.clone(),
            output_root: output_root.clone(),
            exporter: dcm2niix.clone(),
        };
        let workspace =
            pride_core::paths::JobWorkspace::prepare(&env, "job-ss-1", "synthseg-work").unwrap();
        let export_dir = workspace.input_dir.join("DICOM_0001");
        fs::create_dir_all(&export_dir).unwrap();

        let study = "2.25.8001";
        let series = "2.25.8002";
        let frame_uid = "2.25.8003";
        write_t1w_slice(
            &export_dir.join("t0.dcm"),
            study,
            series,
            frame_uid,
            "2.25.8010",
            0.0,
        );
        write_t1w_slice(
            &export_dir.join("t1.dcm"),
            study,
            series,
            frame_uid,
            "2.25.8011",
            2.0,
        );

        let (catalog, probe_report) = probe_directory(&export_dir, false).unwrap();
        let invocation =
            JobInvocation::parse("job-ss-1", series, &["mode=default".to_string()]).unwrap();
        let mut manifest = AppManifest::load(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/synthseg/app.toml"
        )))
        .unwrap();
        manifest.assets = vec![
            PinnedAsset {
                id: "synthseg-cli".to_string(),
                relative_path: "synthseg/synthseg.exe".to_string(),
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

        let mut opts = BTreeMap::new();
        opts.insert("mode".to_string(), "default".to_string());
        let ctx = EngineContext {
            manifest: &manifest,
            bundle_dir: &bundle,
            workspace: &workspace,
            export_dir: &export_dir,
            catalog: &catalog,
            probe_report: &probe_report,
            invocation: &invocation,
            resolved_options: &opts,
        };

        let published = run(&ctx).unwrap();
        assert_eq!(published.len(), 2);
        let out0 = open_file(&published[0]).unwrap();
        assert_eq!(
            out0.element(tags::SERIES_DESCRIPTION)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "SynthSeg 2.0 labels"
        );
        let pixels = out0.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        assert_eq!(u16::from_le_bytes([pixels[0], pixels[1]]), 17);
    }
}
