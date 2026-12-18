//! Phase 2 QIBA MSK quantitative knee cartilage engine (`apps/qiba-msk`).
//!
//! Orchestrates:
//! 1. Deterministic one-to-one role assignment (`dess`, `mapss_t1rho`, optional `mapss_t2`).
//! 2. Classic MR Philips Floating-Point (FP) decoding (2-echo RSS for DESS; explicit
//!    `TimingSource`-driven 4D assembly for MAPSS T1rho and optional T2).
//! 3. DESS cartilage segmentation via [`CartilageSegmenter`] (bundled portable CPU ONNX CLI in
//!    production; in-memory trait implementation in cross-platform CI tests).
//! 4. `for-identity` LPS projection with dynamic per-axis supersampling onto the MAPSS grid.
//! 5. Variable-projection 1-D bounded Brent mono-exponential T1rho / T2 fitting (`NaN` on boundary
//!    hits or `R^2 < 0.70`).
//! 6. Per-label & aggregate compartment statistics, `qiba-msk-metrics.json`, and 512x512 burned-in
//!    QC summary report.
//! 7. Fixed-index derived Classic MR series export (`S01` labels, `S02` T1rho, optional `S03` T2,
//!    `S04` QC report) and atomic PRIDE publication.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use ndarray::Array3;
use pride_core::manifest::{sha256_reader, AppManifest, InputRoleSpec, OutputSeriesSpec};
use pride_core::paths::strip_windows_verbatim;
use pride_core::process::{run_captured_with_timeout, DEFAULT_ENGINE_TIMEOUT};
use pride_core::publish::publish_derived_dicoms_with_validator;
use pride_core::roles::{assign_input_roles, SeriesRoleCandidate};
use pride_dicom::catalog::DicomCatalog;
use pride_dicom::grid::NiftiVolume;
use pride_dicom::pixels::{
    assemble_dess_rss_volume_opts, assemble_multi_contrast_volume_opts,
    estimate_series_contrast_count, SingleVolume, StackGeometry,
};
use pride_dicom::writer::{
    validate_derived_classic_mr_files, write_burned_in_classic_report_from_frame,
    write_cell_exact_classic_series_from_frames, DerivedOutputMode,
};
use pride_qiba::align::{
    estimate_rigid_dess_to_mapss, project_labels_with_transform, AlignmentMode,
    RigidRegistrationConfig,
};
use pride_qiba::compartments::{compute_compartment_stats, KneeLaterality, LabelSchema};
use pride_qiba::fit::{fit_relaxation_volume, RelaxationFitConfig};
use pride_qiba::onnx::segment_dess_onnx;
use pride_qiba::report::{render_qc_report_512, QibaMetricsReport, REPORT_HEIGHT, REPORT_WIDTH};

use super::{prepare_staged_dicoms, resolve_bundled_asset, EngineContext, EngineOutcome};

const ROLE_DESS: &str = "dess";
const ROLE_MAPSS_T1RHO: &str = "mapss_t1rho";
const ROLE_MAPSS_T2: &str = "mapss_t2";

const OUTPUT_CARTILAGE_LABELS: &str = "cartilage_labels";
const OUTPUT_T1RHO_MAP: &str = "t1rho_map";
const OUTPUT_T2_MAP: &str = "t2_map";
const OUTPUT_QC_REPORT: &str = "qc_report";

const SERIES_IDX_LABELS: usize = 1;
const SERIES_IDX_T1RHO: usize = 2;
const SERIES_IDX_T2: usize = 3;
const SERIES_IDX_QC_REPORT: usize = 4;

const DEFAULT_FIXED_SLOPE_MS: f64 = 0.01;
const NIFTI_AFFINE_LINEAR_TOLERANCE: f64 = 1e-3;
const NIFTI_AFFINE_ORIGIN_TOLERANCE_MM: f64 = 0.05;

const ASSET_QIBA_SEG_CLI: &str = "qiba-seg-cli";
const ASSET_DOSMA_MODEL: &str = "dosma-goyal-sagittal-onnx";

const LABELS_IMAGE_TYPE: &str = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION";
const LABELS_DERIVATION: &str =
    "QIBA MSK DESS cartilage segmentation projected onto MAPSS T1rho grid (for-identity)";
const T1RHO_IMAGE_TYPE: &str = "DERIVED\\PRIMARY\\OTHER\\T1RHO";
const T1RHO_DERIVATION: &str =
    "QIBA MSK MAPSS T1rho mono-exponential relaxation map in ms (Philips FP signal space)";
const T2_IMAGE_TYPE: &str = "DERIVED\\PRIMARY\\OTHER\\T2";
const T2_DERIVATION: &str =
    "QIBA MSK MAPSS T2 mono-exponential relaxation map in ms (Philips FP signal space)";
const QC_IMAGE_TYPE: &str = "DERIVED\\SECONDARY\\OTHER";
const QC_DERIVATION: &str = "QIBA MSK burned-in cartilage T1rho/T2 quantitative QC report";

/// Trait boundary for DESS cartilage segmentation (pure-Rust in-process `tract-onnx` by default,
/// optional portable CPU ONNX CLI when `qiba-seg-cli` is declared, and deterministic in-memory
/// segmenters in cross-platform unit/integration tests).
pub trait CartilageSegmenter {
    /// Segment `dess_volume` (`(columns, rows, slices)`) and return an integer label map of the
    /// exact same 3D shape (`0` = background, positive values = cartilage labels).
    ///
    /// # Errors
    /// Returns an error if segmentation fails or returns a mismatched volume shape.
    fn segment_dess(
        &self,
        dess_volume: &SingleVolume,
        work_dir: &Path,
        seg_model: &str,
    ) -> Result<Array3<u16>>;

    /// Compartment label schema produced by this segmenter (defaults to [`LabelSchema::generic`]).
    fn label_schema(&self) -> LabelSchema {
        LabelSchema::generic()
    }
}

/// Pure-Rust in-process [`CartilageSegmenter`] powered by `pride-qiba::onnx` (`tract-onnx`),
/// requiring zero external executables or Visual C++ runtime DLLs.
pub struct OnnxCartilageSegmenter {
    model_bytes: Vec<u8>,
}

impl OnnxCartilageSegmenter {
    /// Construct an in-process ONNX segmenter from pre-loaded model bytes.
    pub fn new(model_bytes: Vec<u8>) -> Self {
        Self { model_bytes }
    }

    /// Load and SHA-256-verify `dosma-goyal-sagittal-onnx` from `ctx.bundle_dir`.
    ///
    /// # Errors
    /// Returns an error if the ONNX asset is missing, escapes `bundle_dir`, or fails SHA-256
    /// verification.
    pub fn from_bundle(ctx: &EngineContext<'_>) -> Result<Self> {
        let asset = ctx
            .manifest
            .assets
            .iter()
            .find(|a| a.id == ASSET_DOSMA_MODEL)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "app manifest '{}' does not declare required asset '{ASSET_DOSMA_MODEL}'",
                    ctx.manifest.id
                )
            })?;
        let canon_bundle =
            AppManifest::validate_bundle_root(ctx.bundle_dir).with_context(|| {
                format!(
                    "validating bundle root {} for '{ASSET_DOSMA_MODEL}'",
                    ctx.bundle_dir.display()
                )
            })?;
        let (model_path, mut file) = ctx
            .manifest
            .open_confined_file(&canon_bundle, &asset.relative_path)
            .with_context(|| format!("opening bundled ONNX asset '{ASSET_DOSMA_MODEL}'"))?;
        let mut model_bytes = Vec::new();
        file.read_to_end(&mut model_bytes)
            .with_context(|| format!("reading ONNX model {}", model_path.display()))?;
        if let Some(expected_sha) = asset.file_sha256.as_deref() {
            let actual_sha = sha256_reader(&mut Cursor::new(&model_bytes), &model_path)?;
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                bail!(
                    "SHA-256 mismatch for ONNX asset '{ASSET_DOSMA_MODEL}' ({}): expected {expected_sha}, got {actual_sha}",
                    model_path.display()
                );
            }
        }
        Ok(Self::new(model_bytes))
    }
}

impl CartilageSegmenter for OnnxCartilageSegmenter {
    fn segment_dess(
        &self,
        dess_volume: &SingleVolume,
        _work_dir: &Path,
        _seg_model: &str,
    ) -> Result<Array3<u16>> {
        segment_dess_onnx(dess_volume, &self.model_bytes)
            .context("running pure-Rust tract-onnx DESS cartilage segmentation")
    }

    fn label_schema(&self) -> LabelSchema {
        LabelSchema::dosma_knee()
    }
}

/// Production [`CartilageSegmenter`] invoking the bundle-confined portable CPU ONNX CLI
/// (`qiba-seg/qiba-seg.exe`) with the pinned ONNX model (`models/goyal_sagittal.onnx`).
pub struct CliCartilageSegmenter {
    cli_exe: PathBuf,
    model_path: PathBuf,
}

impl CliCartilageSegmenter {
    /// Resolve `qiba-seg-cli` and `dosma-goyal-sagittal-onnx` inside `bundle_dir`.
    ///
    /// # Errors
    /// Returns an error if either asset is missing, undeclared, a symlink, or escapes `bundle_dir`.
    pub fn from_bundle(ctx: &EngineContext<'_>) -> Result<Self> {
        let cli_exe = resolve_bundled_asset(ctx.manifest, ctx.bundle_dir, ASSET_QIBA_SEG_CLI)?;
        let model_path = resolve_bundled_asset(ctx.manifest, ctx.bundle_dir, ASSET_DOSMA_MODEL)?;
        Ok(Self {
            cli_exe,
            model_path,
        })
    }
}

impl CartilageSegmenter for CliCartilageSegmenter {
    fn segment_dess(
        &self,
        dess_volume: &SingleVolume,
        work_dir: &Path,
        seg_model: &str,
    ) -> Result<Array3<u16>> {
        let seg_dir = work_dir.join("seg");
        fs::create_dir_all(&seg_dir).with_context(|| format!("creating {}", seg_dir.display()))?;
        let dess_nifti = seg_dir.join("dess_rss.nii.gz");
        let labels_nifti = seg_dir.join("dess_labels.nii.gz");
        let seg_log = work_dir.join("qiba-seg.log");

        NiftiVolume::write_f32(
            &dess_nifti,
            &dess_volume.data,
            dess_volume.geometry.voxel_to_ras_affine_mm(),
        )
        .with_context(|| format!("writing DESS RSS NIfTI {}", dess_nifti.display()))?;

        let cli_exe = strip_windows_verbatim(&self.cli_exe);
        let dess_nifti_cli = strip_windows_verbatim(&dess_nifti);
        let labels_nifti_cli = strip_windows_verbatim(&labels_nifti);
        let model_path_cli = strip_windows_verbatim(&self.model_path);

        run_captured_with_timeout(
            &cli_exe,
            [
                OsStr::new("--input"),
                dess_nifti_cli.as_os_str(),
                OsStr::new("--output"),
                labels_nifti_cli.as_os_str(),
                OsStr::new("--model"),
                model_path_cli.as_os_str(),
                OsStr::new("--model-id"),
                OsStr::new(seg_model),
            ],
            &seg_log,
            Some(DEFAULT_ENGINE_TIMEOUT),
        )
        .context("running QIBA MSK cartilage segmentation CLI")?;

        load_validated_cli_labels(&labels_nifti, &dess_volume.geometry)
    }

    fn label_schema(&self) -> LabelSchema {
        LabelSchema::dosma_knee()
    }
}

fn load_validated_cli_labels(
    labels_nifti: &Path,
    expected_geom: &StackGeometry,
) -> Result<Array3<u16>> {
    let label_vol = NiftiVolume::read(labels_nifti)
        .with_context(|| format!("reading segmentation labels {}", labels_nifti.display()))?;
    let expected_shape = expected_geom.shape();
    if label_vol.shape() != expected_shape {
        bail!(
            "qiba-seg output shape {:?} does not match DESS volume shape {:?}",
            label_vol.shape(),
            expected_shape
        );
    }

    let expected_affine = expected_geom.voxel_to_ras_affine_mm();
    let actual_affine = label_vol.affine_ras_mm();
    for r in 0..3 {
        for c in 0..3 {
            let diff = (actual_affine[r][c] - expected_affine[r][c]).abs();
            if !diff.is_finite() || diff > NIFTI_AFFINE_LINEAR_TOLERANCE {
                bail!(
                    "qiba-seg output NIfTI affine orientation/scale mismatch at ({r},{c}): got {}, expected {}",
                    actual_affine[r][c],
                    expected_affine[r][c]
                );
            }
        }
    }
    let dx = actual_affine[0][3] - expected_affine[0][3];
    let dy = actual_affine[1][3] - expected_affine[1][3];
    let dz = actual_affine[2][3] - expected_affine[2][3];
    let origin_dist = (dx * dx + dy * dy + dz * dz).sqrt();
    if !origin_dist.is_finite() || origin_dist > NIFTI_AFFINE_ORIGIN_TOLERANCE_MM {
        bail!(
            "qiba-seg output NIfTI affine origin displacement {origin_dist:.4} mm exceeds {NIFTI_AFFINE_ORIGIN_TOLERANCE_MM} mm tolerance"
        );
    }

    let (nx, ny, nz) = expected_shape;
    let labels = Array3::from_shape_fn((nx, ny, nz), |(c, r, k)| {
        let v = label_vol.voxel(c, r, k);
        if v.is_finite() && v > 0.0 {
            let id = v.round().clamp(0.0, f32::from(u16::MAX)) as u16;
            // Suppress non-cartilage classes (> 4, e.g. meniscus/bone) identically to the
            // in-process DOSMA ONNX decoder so they can never contaminate cartilage maps.
            if id <= 4 {
                id
            } else {
                0
            }
        } else {
            0
        }
    });
    Ok(labels)
}

/// Execute the QIBA MSK PRIDE workflow.
///
/// Uses [`CliCartilageSegmenter`] when the manifest declares `qiba-seg-cli`, and defaults to the
/// pure-Rust in-process [`OnnxCartilageSegmenter`] (`tract-onnx`) otherwise.
///
/// # Errors
/// Returns an error if bundled assets are missing, inputs fail role/timing/geometry/laterality
/// validation, segmentation/fitting fails, or DICOM export/publication fails.
pub fn run(ctx: &EngineContext<'_>) -> Result<EngineOutcome> {
    if ctx
        .manifest
        .assets
        .iter()
        .any(|asset| asset.id == ASSET_QIBA_SEG_CLI)
    {
        let segmenter = CliCartilageSegmenter::from_bundle(ctx)?;
        run_with_segmenter(ctx, &segmenter)
    } else {
        let segmenter = OnnxCartilageSegmenter::from_bundle(ctx)?;
        run_with_segmenter(ctx, &segmenter)
    }
}

/// Validate knee laterality consistency across EVERY series in `catalog` and the explicit
/// `laterality_opt` (`"auto"`, `"left"`, or `"right"`), failing closed on bilateral (`B`),
/// unpaired (`U`), unrecognized DICOM codes, intra-frame `ImageLaterality` vs `Laterality`
/// contradictions, cross-series `L` vs `R` contradictions, or explicit-vs-metadata conflicts.
///
/// Returns `Ok(Some(side))` when unilateral laterality is established and consistent, or
/// `Ok(None)` when `laterality_opt == "auto"` and no series specifies laterality (allowed because
/// the multi-class DOSMA schema natively separates medial and lateral tibial cartilage).
fn validate_catalog_laterality_consistency(
    catalog: &DicomCatalog,
    laterality_opt: &str,
) -> Result<Option<KneeLaterality>> {
    let explicit = match laterality_opt {
        "left" => Some(KneeLaterality::Left),
        "right" => Some(KneeLaterality::Right),
        "auto" => None,
        other => bail!("unsupported QIBA MSK laterality option '{other}'"),
    };

    let mut dicom_side: Option<KneeLaterality> = None;
    let mut desc_side: Option<KneeLaterality> = None;

    for (uid, frames) in &catalog.series {
        for frame in frames {
            // Check BOTH ImageLaterality (0020,0062) and series Laterality (0020,0060) separately
            // so an intra-frame conflict (e.g. ImageLaterality='L' vs Laterality='R') or bilateral
            // code ('B') is never hidden.
            let img_side = match frame.image_laterality.as_deref() {
                Some(raw) => KneeLaterality::parse_dicom_code(raw)
                    .with_context(|| format!("invalid ImageLaterality in series '{uid}'"))?,
                None => None,
            };
            let ser_side = match frame.series_laterality.as_deref() {
                Some(raw) => KneeLaterality::parse_dicom_code(raw)
                    .with_context(|| format!("invalid Laterality in series '{uid}'"))?,
                None => None,
            };
            if let (Some(img), Some(ser)) = (img_side, ser_side) {
                if img != ser {
                    bail!(
                        "intra-frame laterality contradiction in series '{uid}': \
                         ImageLaterality={img:?} vs Laterality={ser:?}"
                    );
                }
            }
            for side in [img_side, ser_side].into_iter().flatten() {
                if let Some(prev) = dicom_side {
                    if prev != side {
                        bail!(
                            "contradictory DICOM ImageLaterality/Laterality across exported \
                             series (saw both {prev:?} and {side:?} in series '{uid}'); \
                             refusing to mix left/right knees"
                        );
                    }
                } else {
                    dicom_side = Some(side);
                }
            }

            for text in [
                frame.series_description.as_deref(),
                frame.protocol_name.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(side) = KneeLaterality::parse_description_hint(text)
                    .with_context(|| format!("parsing laterality hint in series '{uid}'"))?
                {
                    if let Some(prev) = desc_side {
                        if prev != side {
                            bail!(
                                "contradictory left/right series description hints across exported \
                                 series (saw both {prev:?} and {side:?} in series '{uid}')"
                            );
                        }
                    } else {
                        desc_side = Some(side);
                    }
                }
            }
        }
    }

    if let (Some(dcm), Some(desc)) = (dicom_side, desc_side) {
        if dcm != desc {
            bail!(
                "DICOM ImageLaterality/Laterality ({dcm:?}) contradicts series description hint \
                 ({desc:?}); refusing to guess knee side"
            );
        }
    }

    if explicit.is_none() && dicom_side.is_none() && desc_side.is_none() {
        return Ok(None);
    }

    let dicom_str = dicom_side.map(|s| match s {
        KneeLaterality::Left => "L",
        KneeLaterality::Right => "R",
    });
    let desc_str = desc_side.map(|s| match s {
        KneeLaterality::Left => "left",
        KneeLaterality::Right => "right",
    });
    let resolved = KneeLaterality::resolve(laterality_opt, dicom_str, desc_str)
        .context("resolving consistent QIBA MSK knee laterality")?;
    Ok(Some(resolved))
}

/// Execute the QIBA MSK PRIDE workflow with a caller-provided [`CartilageSegmenter`].
///
/// Separated from [`run`] so cross-platform integration tests can exercise the complete DICOM
/// ingestion, Philips FP decoding, alignment, relaxation fitting, statistics, burned-in report,
/// and atomic publication pipeline on both Linux and Windows CI without external model binaries.
///
/// # Errors
/// Returns an error on invalid options, role assignment failure, missing timing tags, mismatched
/// `FrameOfReferenceUID`, segmentation/fitting error, or DICOM publication error.
pub fn run_with_segmenter(
    ctx: &EngineContext<'_>,
    segmenter: &dyn CartilageSegmenter,
) -> Result<EngineOutcome> {
    let seg_model = ctx
        .resolved_options
        .get("seg_model")
        .map(String::as_str)
        .unwrap_or("goyal_sagittal");
    let registration_raw = ctx
        .resolved_options
        .get("registration")
        .map(String::as_str)
        .unwrap_or("for-identity");
    let alignment_mode =
        AlignmentMode::parse(registration_raw).context("parsing QIBA MSK registration option")?;
    let allow_enhanced_mr = ctx.manifest.inputs.allow_enhanced_mr;
    let laterality_opt = ctx
        .resolved_options
        .get("laterality")
        .map(String::as_str)
        .unwrap_or("auto");
    // Enforce cross-series / intra-frame knee laterality consistency BEFORE any segmenter runs
    // (covering both OnnxCartilageSegmenter and CliCartilageSegmenter).
    let _resolved_laterality =
        validate_catalog_laterality_consistency(ctx.catalog, laterality_opt)?;

    // 1. Deterministic one-to-one role assignment using hint specificity + slice contrast counts.
    let candidates: Vec<SeriesRoleCandidate> = ctx
        .catalog
        .series
        .iter()
        .map(|(uid, frames)| {
            let first = frames.first();
            SeriesRoleCandidate {
                series_uid: uid.clone(),
                series_description: first.and_then(|f| f.series_description.clone()),
                protocol_name: first.and_then(|f| f.protocol_name.clone()),
                contrast_count: estimate_series_contrast_count(frames),
            }
        })
        .collect();
    let assigned = assign_input_roles(&ctx.manifest.inputs.roles, &candidates)
        .context("assigning exported series to QIBA MSK input roles")?;

    let dess_uid = assigned
        .get(ROLE_DESS)
        .ok_or_else(|| anyhow::anyhow!("required role '{ROLE_DESS}' was not assigned"))?;
    let t1rho_uid = assigned
        .get(ROLE_MAPSS_T1RHO)
        .ok_or_else(|| anyhow::anyhow!("required role '{ROLE_MAPSS_T1RHO}' was not assigned"))?;
    let t2_uid = assigned.get(ROLE_MAPSS_T2);

    let t1rho_role = find_role_spec(&ctx.manifest.inputs.roles, ROLE_MAPSS_T1RHO)?;
    let t1rho_timing = t1rho_role.timing_source.ok_or_else(|| {
        anyhow::anyhow!(
            "manifest role '{ROLE_MAPSS_T1RHO}' must configure an explicit timing_source"
        )
    })?;

    // 2. Decode DESS (1- or 2-echo RSS) and MAPSS T1rho (and optional T2) in Philips FP space
    //    (supporting both Classic MR and Enhanced MR when manifest.inputs.allow_enhanced_mr = true).
    let dess_frames =
        ctx.catalog.series.get(dess_uid).ok_or_else(|| {
            anyhow::anyhow!("assigned DESS series '{dess_uid}' missing from catalog")
        })?;
    let dess_vol = assemble_dess_rss_volume_opts(dess_frames, allow_enhanced_mr)
        .with_context(|| format!("decoding DESS series '{dess_uid}'"))?;

    let t1rho_frames = ctx.catalog.series.get(t1rho_uid).ok_or_else(|| {
        anyhow::anyhow!("assigned MAPSS T1rho series '{t1rho_uid}' missing from catalog")
    })?;
    let t1rho_mc = assemble_multi_contrast_volume_opts(
        t1rho_frames,
        t1rho_timing,
        t1rho_role.min_contrasts,
        allow_enhanced_mr,
    )
    .with_context(|| format!("decoding MAPSS T1rho series '{t1rho_uid}' using {t1rho_timing:?}"))?;

    let t2_mc = if let Some(uid) = t2_uid {
        let t2_role = find_role_spec(&ctx.manifest.inputs.roles, ROLE_MAPSS_T2)?;
        let t2_timing = t2_role.timing_source.ok_or_else(|| {
            anyhow::anyhow!(
                "manifest role '{ROLE_MAPSS_T2}' must configure an explicit timing_source"
            )
        })?;
        let t2_frames = ctx.catalog.series.get(uid).ok_or_else(|| {
            anyhow::anyhow!("assigned MAPSS T2 series '{uid}' missing from catalog")
        })?;
        let mc = assemble_multi_contrast_volume_opts(
            t2_frames,
            t2_timing,
            t2_role.min_contrasts,
            allow_enhanced_mr,
        )
        .with_context(|| format!("decoding MAPSS T2 series '{uid}' using {t2_timing:?}"))?;
        Some(mc)
    } else {
        None
    };

    // 3. Segment DESS volume via CartilageSegmenter.
    let dess_labels = segmenter
        .segment_dess(&dess_vol, &ctx.workspace.work_dir, seg_model)
        .context("segmenting DESS cartilage volume")?;
    if dess_labels.dim() != dess_vol.geometry.shape() {
        bail!(
            "segmenter returned label shape {:?}, expected DESS shape {:?}",
            dess_labels.dim(),
            dess_vol.geometry.shape()
        );
    }

    // 4. Align & project DESS cartilage labels onto MAPSS T1rho (and MAPSS T2 when present).
    let rigid_reg_cfg = RigidRegistrationConfig::default();
    let t1rho_rigid = match alignment_mode {
        AlignmentMode::ForIdentity => None,
        AlignmentMode::Rigid => {
            let first_contrast = t1rho_mc.volumes.first().ok_or_else(|| {
                anyhow::anyhow!("MAPSS T1rho stack contains no decoded contrast volumes")
            })?;
            let reg = estimate_rigid_dess_to_mapss(
                &dess_vol,
                first_contrast,
                &t1rho_mc.geometry,
                &rigid_reg_cfg,
            )
            .context("estimating rigid 6-DOF DESS-to-MAPSS T1rho registration")?;
            Some(reg)
        }
    };
    let t1rho_proj = project_labels_with_transform(
        &dess_labels,
        &dess_vol.geometry,
        &t1rho_mc.geometry,
        t1rho_rigid.as_ref().map(|r| &r.transform),
    )
    .context("projecting DESS labels onto MAPSS T1rho grid")?;

    // 5. Variable-projection mono-exponential fitting for T1rho and optional T2.
    let t1rho_cfg = RelaxationFitConfig::t1rho_default();
    let t1rho_fit = fit_relaxation_volume(
        &t1rho_mc.times_ms,
        &t1rho_mc.volumes,
        &t1rho_proj.labels,
        &t1rho_cfg,
    )
    .context("fitting MAPSS T1rho relaxation map")?;
    if t1rho_fit.roi_voxels == 0 {
        bail!(
            "QIBA MSK cartilage projection yielded 0 ROI voxels on the MAPSS T1rho grid \
             (likely DESS/MAPSS geometry or motion mismatch); refusing to publish blank maps"
        );
    }
    if t1rho_fit.valid_fit_voxels == 0 {
        bail!(
            "QIBA MSK MAPSS T1rho mono-exponential fitting yielded 0 valid fits across {} \
             projected ROI voxel(s) (all voxels hit bounds, failed R^2, or were non-decaying); \
             refusing to publish blank maps",
            t1rho_fit.roi_voxels
        );
    }

    let label_schema = segmenter.label_schema();
    let t1rho_compartments = compute_compartment_stats(
        &t1rho_proj.labels,
        &t1rho_fit.t_map_ms,
        &t1rho_fit.r2_map,
        t1rho_mc.geometry.voxel_volume_mm3(),
        &label_schema,
    )
    .context("computing T1rho compartment statistics")?;

    let t2_results = if let Some(ref mc_t2) = t2_mc {
        let t2_rigid_owned = match alignment_mode {
            AlignmentMode::ForIdentity => None,
            AlignmentMode::Rigid => {
                // Always register DESS independently to MAPSS T2 even if T1rho and T2 share a
                // FrameOfReferenceUID, because patient motion can occur between the two scans.
                let first_t2 = mc_t2.volumes.first().ok_or_else(|| {
                    anyhow::anyhow!("MAPSS T2 stack contains no decoded contrast volumes")
                })?;
                Some(
                    estimate_rigid_dess_to_mapss(
                        &dess_vol,
                        first_t2,
                        &mc_t2.geometry,
                        &rigid_reg_cfg,
                    )
                    .context("estimating rigid 6-DOF DESS-to-MAPSS T2 registration")?,
                )
            }
        };
        let t2_proj = project_labels_with_transform(
            &dess_labels,
            &dess_vol.geometry,
            &mc_t2.geometry,
            t2_rigid_owned.as_ref().map(|r| &r.transform),
        )
        .context("projecting DESS labels onto MAPSS T2 grid")?;
        let t2_cfg = RelaxationFitConfig::t2_default();
        let t2_fit =
            fit_relaxation_volume(&mc_t2.times_ms, &mc_t2.volumes, &t2_proj.labels, &t2_cfg)
                .context("fitting MAPSS T2 relaxation map")?;
        if t2_fit.roi_voxels == 0 {
            bail!(
                "QIBA MSK cartilage projection yielded 0 ROI voxels on the MAPSS T2 grid \
                 (likely DESS/MAPSS geometry or motion mismatch); refusing to publish blank maps"
            );
        }
        if t2_fit.valid_fit_voxels == 0 {
            bail!(
                "QIBA MSK MAPSS T2 mono-exponential fitting yielded 0 valid fits across {} \
                 projected ROI voxel(s) (all voxels hit bounds, failed R^2, or were non-decaying); \
                 refusing to publish blank maps",
                t2_fit.roi_voxels
            );
        }
        let t2_stats = compute_compartment_stats(
            &t2_proj.labels,
            &t2_fit.t_map_ms,
            &t2_fit.r2_map,
            mc_t2.geometry.voxel_volume_mm3(),
            &label_schema,
        )
        .context("computing T2 compartment statistics")?;
        Some((mc_t2, t2_cfg, t2_fit, t2_stats, t2_rigid_owned))
    } else {
        None
    };

    // 6. Write de-identified JSON metrics report and render 512x512 burned-in QC summary.
    let metrics_report = QibaMetricsReport {
        app_version: ctx.manifest.version.clone(),
        seg_model: seg_model.to_string(),
        registration: registration_raw.to_string(),
        dess_echo_count: dess_vol.echo_count,
        supersample_factors: t1rho_proj.supersample_factors,
        t1rho_times_ms: t1rho_mc.times_ms.clone(),
        t1rho_fit_config: t1rho_cfg,
        t1rho_compartments,
        t2_times_ms: t2_results
            .as_ref()
            .map(|(mc, _, _, _, _)| mc.times_ms.clone()),
        t2_fit_config: t2_results.as_ref().map(|(_, cfg, _, _, _)| *cfg),
        t2_compartments: t2_results.as_ref().map(|(_, _, _, stats, _)| stats.clone()),
        rigid_registration: t1rho_rigid.clone(),
        t2_rigid_registration: t2_results
            .as_ref()
            .and_then(|(_, _, _, _, reg)| reg.clone()),
    };
    let metrics_path = ctx.workspace.work_dir.join("qiba-msk-metrics.json");
    let metrics_json = serde_json::to_string_pretty(&metrics_report)?;
    fs::write(&metrics_path, format!("{metrics_json}\n"))
        .with_context(|| format!("writing {}", metrics_path.display()))?;

    let (cols, rows, slices) = t1rho_mc.geometry.shape();
    let mid_slice = slices / 2;
    let mut t1rho_mid = Vec::with_capacity(cols * rows);
    let mut labels_mid = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        for c in 0..cols {
            t1rho_mid.push(t1rho_fit.t_map_ms[[c, r, mid_slice]]);
            labels_mid.push(t1rho_proj.labels[[c, r, mid_slice]]);
        }
    }
    let qc_pixels = render_qc_report_512(&metrics_report, &t1rho_mid, &labels_mid, cols, rows)
        .context("rendering 512x512 burned-in QIBA MSK QC report")?;

    // 7. Write derived Classic MR series at fixed indices S01..S04 (S03 omitted when T2 absent).
    let labels_spec = find_output_spec(&ctx.manifest.outputs, OUTPUT_CARTILAGE_LABELS);
    let t1rho_spec = find_output_spec(&ctx.manifest.outputs, OUTPUT_T1RHO_MAP);
    let t2_spec = find_output_spec(&ctx.manifest.outputs, OUTPUT_T2_MAP);
    let qc_spec = find_output_spec(&ctx.manifest.outputs, OUTPUT_QC_REPORT);

    let reg_note = t1rho_rigid
        .as_ref()
        .map(|r| {
            format!(
                " [rigid T=({:.1},{:.1},{:.1})mm R=({:.1},{:.1},{:.1})deg NCC={:.3}]",
                r.transform.translation_mm[0],
                r.transform.translation_mm[1],
                r.transform.translation_mm[2],
                r.transform.rotation_deg[0],
                r.transform.rotation_deg[1],
                r.transform.rotation_deg[2],
                r.ncc_after
            )
        })
        .unwrap_or_default();

    let t1rho_ref_frames = t1rho_mc.earliest_contrast_frames();
    let labels_f32 = t1rho_proj.labels.mapv(f32::from);
    let labels_mode = DerivedOutputMode::LabelMap {
        series_description: labels_spec
            .map(|s| s.series_description.clone())
            .unwrap_or_else(|| "QIBA MSK Cartilage Labels".to_string()),
        image_type: LABELS_IMAGE_TYPE.to_string(),
        derivation_description: format!("{LABELS_DERIVATION}{reg_note}"),
        emit_voxel_count_comment: false,
    };
    write_cell_exact_classic_series_from_frames(
        &labels_f32,
        &t1rho_ref_frames,
        &ctx.workspace.derived_dir,
        SERIES_IDX_LABELS,
        &labels_mode,
        allow_enhanced_mr,
    )
    .context("writing S01 cartilage label DICOM series")?;

    let t1rho_slope = parse_output_fixed_slope(t1rho_spec)?;
    let t1rho_mode = DerivedOutputMode::QuantitativeMap {
        series_description: t1rho_spec
            .map(|s| s.series_description.clone())
            .unwrap_or_else(|| "MAPSS T1rho (ms)".to_string()),
        image_type: T1RHO_IMAGE_TYPE.to_string(),
        derivation_description: format!("{T1RHO_DERIVATION}{reg_note}"),
        rescale_type: "MS".to_string(),
        lut_label: "T1RHO_MS".to_string(),
        lut_explanation: "Cartilage T1rho relaxation time in milliseconds".to_string(),
        ucum_code: t1rho_spec
            .and_then(|s| s.ucum_unit.clone())
            .unwrap_or_else(|| "ms".to_string()),
        ucum_meaning: "millisecond".to_string(),
        fixed_rescale: Some((t1rho_slope, 0.0)),
        window: Some(("50".to_string(), "100".to_string())),
    };
    write_cell_exact_classic_series_from_frames(
        &t1rho_fit.t_map_ms,
        &t1rho_ref_frames,
        &ctx.workspace.derived_dir,
        SERIES_IDX_T1RHO,
        &t1rho_mode,
        allow_enhanced_mr,
    )
    .context("writing S02 MAPSS T1rho DICOM series")?;

    if let Some((mc_t2, _, ref t2_fit, _, ref t2_rigid)) = t2_results {
        let t2_reg_note = t2_rigid
            .as_ref()
            .map(|r| {
                format!(
                    " [rigid T=({:.1},{:.1},{:.1})mm R=({:.1},{:.1},{:.1})deg NCC={:.3}]",
                    r.transform.translation_mm[0],
                    r.transform.translation_mm[1],
                    r.transform.translation_mm[2],
                    r.transform.rotation_deg[0],
                    r.transform.rotation_deg[1],
                    r.transform.rotation_deg[2],
                    r.ncc_after
                )
            })
            .unwrap_or_default();
        let t2_slope = parse_output_fixed_slope(t2_spec)?;
        let t2_mode = DerivedOutputMode::QuantitativeMap {
            series_description: t2_spec
                .map(|s| s.series_description.clone())
                .unwrap_or_else(|| "MAPSS T2 (ms)".to_string()),
            image_type: T2_IMAGE_TYPE.to_string(),
            derivation_description: format!("{T2_DERIVATION}{t2_reg_note}"),
            rescale_type: "MS".to_string(),
            lut_label: "T2_MS".to_string(),
            lut_explanation: "Cartilage T2 relaxation time in milliseconds".to_string(),
            ucum_code: t2_spec
                .and_then(|s| s.ucum_unit.clone())
                .unwrap_or_else(|| "ms".to_string()),
            ucum_meaning: "millisecond".to_string(),
            fixed_rescale: Some((t2_slope, 0.0)),
            window: Some(("40".to_string(), "80".to_string())),
        };
        let t2_ref_frames = mc_t2.earliest_contrast_frames();
        write_cell_exact_classic_series_from_frames(
            &t2_fit.t_map_ms,
            &t2_ref_frames,
            &ctx.workspace.derived_dir,
            SERIES_IDX_T2,
            &t2_mode,
            allow_enhanced_mr,
        )
        .context("writing S03 MAPSS T2 DICOM series")?;
    }

    let qc_mode = DerivedOutputMode::BurnedInReport {
        series_description: qc_spec
            .map(|s| s.series_description.clone())
            .unwrap_or_else(|| "QIBA MSK QC Report".to_string()),
        image_type: QC_IMAGE_TYPE.to_string(),
        derivation_description: format!("{QC_DERIVATION}{reg_note}"),
    };
    let (qc_ref_path, qc_ref_frame) = t1rho_ref_frames
        .first()
        .ok_or_else(|| anyhow::anyhow!("MAPSS T1rho series has no reference frames"))?;
    write_burned_in_classic_report_from_frame(
        &qc_pixels,
        REPORT_HEIGHT,
        REPORT_WIDTH,
        (qc_ref_path.as_path(), *qc_ref_frame),
        &ctx.workspace.derived_dir,
        SERIES_IDX_QC_REPORT,
        &qc_mode,
        allow_enhanced_mr,
    )
    .context("writing S04 QIBA MSK burned-in QC report DICOM")?;

    // 8. Validate staged Classic MR DICOMs and atomically publish into PRIDE output directory.
    let expected_study_uid = t1rho_frames
        .first()
        .map(|f| f.study_instance_uid.clone())
        .ok_or_else(|| anyhow::anyhow!("MAPSS T1rho series has no frames"))?;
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
    .context("publishing QIBA MSK derived DICOM series to PRIDE output")?;
    println!(
        "Published {} QIBA MSK derived DICOM image(s) (seg_model={seg_model}, registration={registration_raw}, valid_t1rho={}/{}) to {}; metrics in {}",
        published.len(),
        t1rho_fit.valid_fit_voxels,
        t1rho_fit.roi_voxels,
        ctx.workspace.output_dir.display(),
        metrics_path.display()
    );
    let mut metrics = BTreeMap::new();
    metrics.insert("seg_model".to_string(), serde_json::json!(seg_model));
    metrics.insert(
        "registration".to_string(),
        serde_json::json!(registration_raw),
    );
    if let Some(ref reg) = t1rho_rigid {
        metrics.insert(
            "rigid_ncc_before".to_string(),
            serde_json::json!(reg.ncc_before),
        );
        metrics.insert(
            "rigid_ncc_after".to_string(),
            serde_json::json!(reg.ncc_after),
        );
        metrics.insert(
            "rigid_overlap_fraction".to_string(),
            serde_json::json!(reg.overlap_fraction),
        );
        metrics.insert(
            "rigid_translation_mm".to_string(),
            serde_json::json!(reg.transform.translation_mm),
        );
        metrics.insert(
            "rigid_rotation_deg".to_string(),
            serde_json::json!(reg.transform.rotation_deg),
        );
    }
    if let Some((_, _, _, _, Some(ref reg))) = t2_results {
        metrics.insert(
            "t2_rigid_ncc_before".to_string(),
            serde_json::json!(reg.ncc_before),
        );
        metrics.insert(
            "t2_rigid_ncc_after".to_string(),
            serde_json::json!(reg.ncc_after),
        );
        metrics.insert(
            "t2_rigid_overlap_fraction".to_string(),
            serde_json::json!(reg.overlap_fraction),
        );
        metrics.insert(
            "t2_rigid_translation_mm".to_string(),
            serde_json::json!(reg.transform.translation_mm),
        );
        metrics.insert(
            "t2_rigid_rotation_deg".to_string(),
            serde_json::json!(reg.transform.rotation_deg),
        );
    }
    metrics.insert(
        "t1rho_roi_voxels".to_string(),
        serde_json::json!(t1rho_fit.roi_voxels),
    );
    metrics.insert(
        "t1rho_valid_fit_voxels".to_string(),
        serde_json::json!(t1rho_fit.valid_fit_voxels),
    );
    if let Some((_, _, ref t2_fit, _, _)) = t2_results {
        metrics.insert(
            "t2_roi_voxels".to_string(),
            serde_json::json!(t2_fit.roi_voxels),
        );
        metrics.insert(
            "t2_valid_fit_voxels".to_string(),
            serde_json::json!(t2_fit.valid_fit_voxels),
        );
    }
    Ok(EngineOutcome {
        published,
        published_series_uids: Vec::new(),
        metrics,
    })
}

fn find_role_spec<'a>(roles: &'a [InputRoleSpec], role_id: &str) -> Result<&'a InputRoleSpec> {
    roles
        .iter()
        .find(|r| r.id == role_id)
        .ok_or_else(|| anyhow::anyhow!("app manifest is missing input role '{role_id}'"))
}

fn find_output_spec<'a>(
    outputs: &'a [OutputSeriesSpec],
    output_id: &str,
) -> Option<&'a OutputSeriesSpec> {
    outputs.iter().find(|o| o.id == output_id)
}

fn parse_output_fixed_slope(spec: Option<&OutputSeriesSpec>) -> Result<f64> {
    match spec.and_then(|s| s.fixed_slope.as_deref()) {
        Some(raw) => {
            let parsed: f64 = raw
                .parse()
                .with_context(|| format!("parsing fixed_slope '{raw}'"))?;
            if !parsed.is_finite() || parsed <= 0.0 {
                bail!("fixed_slope must be finite and positive, got {parsed}");
            }
            Ok(parsed)
        }
        None => Ok(DEFAULT_FIXED_SLOPE_MS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;

    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
    use pride_core::args::JobInvocation;
    use pride_core::manifest::AppManifest;
    use pride_core::paths::{JobWorkspace, PrideEnvironment};
    use pride_dicom::philips::{
        private_tag, PhilipsIntensityScaling, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001,
        PHILIPS_MR_SCALE_INTERCEPT, PHILIPS_MR_SCALE_SLOPE,
    };
    use pride_dicom::probe::probe_directory;
    use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

    struct StaticSegmenter {
        labels: Array3<u16>,
    }

    impl CartilageSegmenter for StaticSegmenter {
        fn segment_dess(
            &self,
            _dess_volume: &SingleVolume,
            _work_dir: &Path,
            _seg_model: &str,
        ) -> Result<Array3<u16>> {
            Ok(self.labels.clone())
        }
    }

    struct SynthSlice<'a> {
        path: &'a Path,
        series_uid: &'a str,
        series_desc: &'a str,
        frame_of_ref: &'a str,
        sop_uid: &'a str,
        rows: u16,
        cols: u16,
        pixel_mm: f64,
        slice_z: f64,
        thickness_mm: f64,
        trigger_ms: Option<f64>,
        echo_ms: f64,
        philips_scale_slope: f64,
        pixels: Vec<u16>,
    }

    fn put_s(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
    }

    fn write_synth_mr(spec: SynthSlice<'_>) {
        let mut obj = InMemDicomObject::new_empty();
        put_s(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_s(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, spec.sop_uid);
        put_s(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.9500");
        put_s(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, spec.series_uid);
        put_s(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            spec.frame_of_ref,
        );
        put_s(&mut obj, tags::PATIENT_ID, VR::LO, "QIBA-PAT-1");
        put_s(&mut obj, tags::PATIENT_NAME, VR::PN, "QIBA^KNEE");
        put_s(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, spec.series_desc);
        put_s(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M\\NONE",
        );
        put_s(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put_s(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &format!("0\\0\\{}", spec.slice_z),
        );
        put_s(
            &mut obj,
            tags::PIXEL_SPACING,
            VR::DS,
            &format!("{}\\{}", spec.pixel_mm, spec.pixel_mm),
        );
        put_s(
            &mut obj,
            tags::SLICE_THICKNESS,
            VR::DS,
            &format!("{}", spec.thickness_mm),
        );
        put_s(
            &mut obj,
            tags::ECHO_TIME,
            VR::DS,
            &format!("{}", spec.echo_ms),
        );
        if let Some(tt) = spec.trigger_ms {
            put_s(&mut obj, tags::TRIGGER_TIME, VR::DS, &format!("{tt}"));
        }
        put_s(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
        put_s(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");

        put_s(
            &mut obj,
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        );
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(0.0_f32),
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(spec.philips_scale_slope as f32),
        ));

        obj.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(spec.rows),
        ));
        obj.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(spec.cols),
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
        put_s(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(spec.pixels.into()),
        ));

        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(spec.sop_uid),
        )
        .unwrap()
        .write_to_file(spec.path)
        .unwrap();
    }

    fn build_synthetic_qiba_fixture(
        export_dir: &Path,
        include_t2: bool,
        dess_for: &str,
        mapss_for: &str,
        omit_t1rho_trigger_time: bool,
    ) -> (Array3<u16>, String) {
        let dess_uid = "2.25.9501";
        let t1rho_uid = "2.25.9502";
        let t2_uid = "2.25.9503";

        // 2-echo high-res DESS: 8x8, 0.5 mm in-plane, 6 slices at z = 0, 1, 2, 3, 4, 5 mm.
        for (ei, (te, ss, fp)) in [(5.0, 2.0, 300.0_f64), (25.0, 1.5, 400.0_f64)]
            .iter()
            .enumerate()
        {
            for k in 0..6 {
                let sv = (fp * ss).round() as u16;
                let mut dess_px = vec![sv; 64];
                // Bright synthetic cartilage on the region covering MAPSS voxel (col=1, row=1, k=0)
                // so the in-process synthetic ONNX model detects a real cartilage ROI and fits T1rho.
                if k < 3 {
                    for r in 1..4 {
                        for c in 1..4 {
                            dess_px[r * 8 + c] = sv.saturating_mul(6);
                        }
                    }
                }
                write_synth_mr(SynthSlice {
                    path: &export_dir.join(format!("dess_e{ei}_s{k}.dcm")),
                    series_uid: dess_uid,
                    series_desc: "3D_qDESS_sag",
                    frame_of_ref: dess_for,
                    sop_uid: &format!("2.25.9501.{ei}.{k}"),
                    rows: 8,
                    cols: 8,
                    pixel_mm: 0.5,
                    slice_z: k as f64,
                    thickness_mm: 1.0,
                    trigger_ms: None,
                    echo_ms: *te,
                    philips_scale_slope: *ss,
                    pixels: dess_px,
                });
            }
        }

        // Ground-truth DESS labels:
        // - Label 1 covers MAPSS voxel (col=1, row=1, slice=0) completely (DESS c in 1..4, r in 1..4, k in 0..3).
        // - Label 2 covers MAPSS voxel (col=2, row=2, slice=1) completely (DESS c in 3..6, r in 3..6, k in 3..6).
        let mut dess_labels = Array3::<u16>::zeros((8, 8, 6));
        for k in 0..3 {
            for r in 1..4 {
                for c in 1..4 {
                    dess_labels[[c, r, k]] = 1;
                }
            }
        }
        for k in 3..6 {
            for r in 3..6 {
                for c in 3..6 {
                    dess_labels[[c, r, k]] = 2;
                }
            }
        }

        // MAPSS T1rho: 4x4, 1.0 mm in-plane, 2 slices at z = 1.0, 4.0 mm (3 mm step).
        // Varying Philips ScaleSlope across TSLs tests true FP decoding!
        let t1rho_tsls: [(f64, f64); 4] = [(0.0, 2.0), (10.0, 4.5), (40.0, 1.25), (80.0, 3.0)];
        for (ti, &(tsl, ss)) in t1rho_tsls.iter().enumerate() {
            for (k, &z) in [1.0, 4.0].iter().enumerate() {
                let mut px = vec![(50.0 * ss).round() as u16; 16];
                // (col=1, row=1, k=0) -> Label 1: T1rho = 42.5 ms, S0 = 900.
                if k == 0 {
                    let s = 900.0 * (-tsl / 42.5_f64).exp();
                    px[5] = (s * ss).round() as u16;
                }
                // (col=2, row=2, k=1) -> Label 2: T1rho = 35.0 ms, S0 = 800.
                if k == 1 {
                    let s = 800.0 * (-tsl / 35.0_f64).exp();
                    px[10] = (s * ss).round() as u16;
                }
                write_synth_mr(SynthSlice {
                    path: &export_dir.join(format!("t1rho_c{ti}_s{k}.dcm")),
                    series_uid: t1rho_uid,
                    series_desc: "MAPSS_T1rho_sag",
                    frame_of_ref: mapss_for,
                    sop_uid: &format!("2.25.9502.{ti}.{k}"),
                    rows: 4,
                    cols: 4,
                    pixel_mm: 1.0,
                    slice_z: z,
                    thickness_mm: 3.0,
                    trigger_ms: (!omit_t1rho_trigger_time).then_some(tsl),
                    echo_ms: 6.0,
                    philips_scale_slope: ss,
                    pixels: px,
                });
            }
        }

        if include_t2 {
            let t2_tes: [(f64, f64); 4] = [(0.0, 3.0), (13.7, 1.5), (27.3, 5.0), (54.7, 2.2)];
            for (ti, &(te, ss)) in t2_tes.iter().enumerate() {
                for (k, &z) in [1.0, 4.0].iter().enumerate() {
                    let mut px = vec![(40.0 * ss).round() as u16; 16];
                    if k == 0 {
                        let s = 750.0 * (-te / 31.2_f64).exp();
                        px[5] = (s * ss).round() as u16;
                    }
                    if k == 1 {
                        let s = 700.0 * (-te / 27.8_f64).exp();
                        px[10] = (s * ss).round() as u16;
                    }
                    write_synth_mr(SynthSlice {
                        path: &export_dir.join(format!("t2_c{ti}_s{k}.dcm")),
                        series_uid: t2_uid,
                        series_desc: "MAPSS_T2_sag",
                        frame_of_ref: mapss_for,
                        sop_uid: &format!("2.25.9503.{ti}.{k}"),
                        rows: 4,
                        cols: 4,
                        pixel_mm: 1.0,
                        slice_z: z,
                        thickness_mm: 3.0,
                        trigger_ms: None,
                        echo_ms: te,
                        philips_scale_slope: ss,
                        pixels: px,
                    });
                }
            }
            (dess_labels, format!("{dess_uid},{t1rho_uid},{t2_uid}"))
        } else {
            (dess_labels, format!("{dess_uid},{t1rho_uid}"))
        }
    }

    fn load_qiba_manifest() -> AppManifest {
        AppManifest::load(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/qiba-msk/app.toml"
        )))
        .unwrap()
    }

    #[test]
    fn qiba_msk_engine_end_to_end_recovers_t1rho_and_t2_across_varying_philips_scale_slopes() {
        let temp = tempfile::tempdir().unwrap();
        let input_root = temp.path().join("input");
        let output_root = temp.path().join("output");
        fs::create_dir_all(&input_root).unwrap();
        fs::create_dir_all(&output_root).unwrap();

        let env = PrideEnvironment {
            input_root,
            output_root,
            exporter: temp.path().join("unused_exporter"),
        };
        let workspace = JobWorkspace::prepare(&env, "job-qiba-1", "qiba-msk-work").unwrap();
        let export_dir = workspace.input_dir.join("DICOM_0001");
        fs::create_dir_all(&export_dir).unwrap();

        let (dess_labels, uid_list) =
            build_synthetic_qiba_fixture(&export_dir, true, "2.25.9900", "2.25.9900", false);
        let (catalog, probe_report) = probe_directory(&export_dir, false).unwrap();
        let invocation = JobInvocation::parse("job-qiba-1", &uid_list, &[]).unwrap();
        let manifest = load_qiba_manifest();
        let opts = manifest.resolve_options(&invocation).unwrap();

        let role_override_applied = std::sync::atomic::AtomicBool::new(false);
        let ctx = EngineContext {
            manifest: &manifest,
            bundle_dir: temp.path(),
            workspace: &workspace,
            export_dir: &export_dir,
            catalog: &catalog,
            probe_report: &probe_report,
            invocation: &invocation,
            resolved_options: &opts,
            role_override_applied: &role_override_applied,
        };
        let seg = StaticSegmenter {
            labels: dess_labels,
        };

        let published = run_with_segmenter(&ctx, &seg).unwrap().published;
        // S01 (2) + S02 (2) + S03 (2) + S04 (1) = 7 Classic MR derived DICOMs.
        assert_eq!(published.len(), 7);

        let by_name: BTreeMap<String, PathBuf> = published
            .into_iter()
            .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), p))
            .collect();
        assert!(by_name.contains_key("S01_IM_0001.dcm"));
        assert!(by_name.contains_key("S02_IM_0001.dcm"));
        assert!(by_name.contains_key("S03_IM_0001.dcm"));
        assert!(by_name.contains_key("S04_IM_0001.dcm"));

        // Verify S02 T1rho slice 0 (Label 1 = 42.5 ms) & slice 1 (Label 2 = 35.0 ms) within < 0.5 ms!
        let read_u16_px = |path: &Path| -> Vec<u16> {
            let obj = open_file(path).unwrap();
            obj.element(tags::PIXEL_DATA)
                .unwrap()
                .to_bytes()
                .unwrap()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
                .collect()
        };
        let t1rho_s0 = read_u16_px(&by_name["S02_IM_0001.dcm"]);
        let t1rho_s1 = read_u16_px(&by_name["S02_IM_0002.dcm"]);
        let t1rho_lbl1_ms = f64::from(t1rho_s0[5]) * 0.01;
        let t1rho_lbl2_ms = f64::from(t1rho_s1[10]) * 0.01;
        assert!(
            (t1rho_lbl1_ms - 42.5).abs() < 0.5,
            "got T1rho Label 1 = {t1rho_lbl1_ms} ms"
        );
        assert!(
            (t1rho_lbl2_ms - 35.0).abs() < 0.5,
            "got T1rho Label 2 = {t1rho_lbl2_ms} ms"
        );
        // Background voxel must be PixelPaddingValue = 0.
        assert_eq!(t1rho_s0[0], 0);

        // Verify S03 T2 slice 0 (Label 1 = 31.2 ms) & slice 1 (Label 2 = 27.8 ms) within < 0.5 ms!
        let t2_s0 = read_u16_px(&by_name["S03_IM_0001.dcm"]);
        let t2_s1 = read_u16_px(&by_name["S03_IM_0002.dcm"]);
        let t2_lbl1_ms = f64::from(t2_s0[5]) * 0.01;
        let t2_lbl2_ms = f64::from(t2_s1[10]) * 0.01;
        assert!(
            (t2_lbl1_ms - 31.2).abs() < 0.5,
            "got T2 Label 1 = {t2_lbl1_ms} ms"
        );
        assert!(
            (t2_lbl2_ms - 27.8).abs() < 0.5,
            "got T2 Label 2 = {t2_lbl2_ms} ms"
        );

        // Verify S04 burned-in QC report metadata & reset Philips ScaleSlope.
        let qc_obj = open_file(&by_name["S04_IM_0001.dcm"]).unwrap();
        assert_eq!(
            qc_obj
                .element(tags::BURNED_IN_ANNOTATION)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "YES"
        );
        assert_eq!(
            qc_obj.element(tags::ROWS).unwrap().to_int::<u16>().unwrap(),
            512
        );
        assert_eq!(
            qc_obj
                .element(tags::COLUMNS)
                .unwrap()
                .to_int::<u16>()
                .unwrap(),
            512
        );
        let qc_scale = PhilipsIntensityScaling::from_object(&qc_obj).unwrap();
        assert!((qc_scale.scale_slope.unwrap() - 1.0).abs() < 1e-6);

        // Verify qiba-msk-metrics.json exists and contains valid T1rho & T2 summaries.
        let metrics_raw =
            fs::read_to_string(workspace.work_dir.join("qiba-msk-metrics.json")).unwrap();
        let metrics: serde_json::Value = serde_json::from_str(&metrics_raw).unwrap();
        assert_eq!(metrics["dess_echo_count"], 2);
        assert!(metrics["t2_compartments"].is_array());
    }

    #[test]
    fn qiba_msk_engine_without_t2_preserves_fixed_series_indices_s01_s02_s04() {
        let temp = tempfile::tempdir().unwrap();
        let input_root = temp.path().join("input");
        let output_root = temp.path().join("output");
        fs::create_dir_all(&input_root).unwrap();
        fs::create_dir_all(&output_root).unwrap();

        let env = PrideEnvironment {
            input_root,
            output_root,
            exporter: temp.path().join("unused_exporter"),
        };
        let workspace = JobWorkspace::prepare(&env, "job-qiba-2", "qiba-msk-work").unwrap();
        let export_dir = workspace.input_dir.join("DICOM_0001");
        fs::create_dir_all(&export_dir).unwrap();

        let (dess_labels, uid_list) =
            build_synthetic_qiba_fixture(&export_dir, false, "2.25.9901", "2.25.9901", false);
        let (catalog, probe_report) = probe_directory(&export_dir, false).unwrap();
        let invocation = JobInvocation::parse("job-qiba-2", &uid_list, &[]).unwrap();
        let manifest = load_qiba_manifest();
        let opts = manifest.resolve_options(&invocation).unwrap();

        let role_override_applied = std::sync::atomic::AtomicBool::new(false);
        let ctx = EngineContext {
            manifest: &manifest,
            bundle_dir: temp.path(),
            workspace: &workspace,
            export_dir: &export_dir,
            catalog: &catalog,
            probe_report: &probe_report,
            invocation: &invocation,
            resolved_options: &opts,
            role_override_applied: &role_override_applied,
        };
        let seg = StaticSegmenter {
            labels: dess_labels,
        };

        let published = run_with_segmenter(&ctx, &seg).unwrap().published;
        // S01 (2) + S02 (2) + S04 (1) = 5 files; S03 must be intentionally absent.
        assert_eq!(published.len(), 5);
        let names: Vec<String> = published
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("S01_")));
        assert!(names.iter().any(|n| n.starts_with("S02_")));
        assert!(!names.iter().any(|n| n.starts_with("S03_")));
        assert!(names.iter().any(|n| n.starts_with("S04_")));
    }

    #[test]
    fn qiba_msk_engine_rejects_mismatched_frame_of_reference_and_missing_timing() {
        let manifest = load_qiba_manifest();

        // Case 1: Mismatched FrameOfReferenceUID between DESS and MAPSS.
        let temp1 = tempfile::tempdir().unwrap();
        let env1 = PrideEnvironment {
            input_root: temp1.path().join("in"),
            output_root: temp1.path().join("out"),
            exporter: temp1.path().join("unused"),
        };
        fs::create_dir_all(&env1.input_root).unwrap();
        fs::create_dir_all(&env1.output_root).unwrap();
        let ws1 = JobWorkspace::prepare(&env1, "job-qiba-badfor", "qiba-msk-work").unwrap();
        let exp1 = ws1.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp1).unwrap();
        let (labels1, uids1) =
            build_synthetic_qiba_fixture(&exp1, false, "2.25.1111", "2.25.2222", false);
        let (cat1, rep1) = probe_directory(&exp1, false).unwrap();
        let inv1 = JobInvocation::parse("job-qiba-badfor", &uids1, &[]).unwrap();
        let opts1 = manifest.resolve_options(&inv1).unwrap();
        let role_override_applied1 = std::sync::atomic::AtomicBool::new(false);
        let ctx1 = EngineContext {
            manifest: &manifest,
            bundle_dir: temp1.path(),
            workspace: &ws1,
            export_dir: &exp1,
            catalog: &cat1,
            probe_report: &rep1,
            invocation: &inv1,
            resolved_options: &opts1,
            role_override_applied: &role_override_applied1,
        };
        assert!(run_with_segmenter(&ctx1, &StaticSegmenter { labels: labels1 }).is_err());

        // Case 2: Missing TriggerTime on MAPSS T1rho (must fail closed rather than guess EchoTime).
        let temp2 = tempfile::tempdir().unwrap();
        let env2 = PrideEnvironment {
            input_root: temp2.path().join("in"),
            output_root: temp2.path().join("out"),
            exporter: temp2.path().join("unused"),
        };
        fs::create_dir_all(&env2.input_root).unwrap();
        fs::create_dir_all(&env2.output_root).unwrap();
        let ws2 = JobWorkspace::prepare(&env2, "job-qiba-nott", "qiba-msk-work").unwrap();
        let exp2 = ws2.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp2).unwrap();
        let (labels2, uids2) =
            build_synthetic_qiba_fixture(&exp2, false, "2.25.3333", "2.25.3333", true);
        let (cat2, rep2) = probe_directory(&exp2, false).unwrap();
        let inv2 = JobInvocation::parse("job-qiba-nott", &uids2, &[]).unwrap();
        let opts2 = manifest.resolve_options(&inv2).unwrap();
        let role_override_applied2 = std::sync::atomic::AtomicBool::new(false);
        let ctx2 = EngineContext {
            manifest: &manifest,
            bundle_dir: temp2.path(),
            workspace: &ws2,
            export_dir: &exp2,
            catalog: &cat2,
            probe_report: &rep2,
            invocation: &inv2,
            resolved_options: &opts2,
            role_override_applied: &role_override_applied2,
        };
        assert!(run_with_segmenter(&ctx2, &StaticSegmenter { labels: labels2 }).is_err());
    }

    #[test]
    fn cli_label_loader_accepts_matching_asymmetric_nifti_and_rejects_flipped_or_translated() {
        let temp = tempfile::tempdir().unwrap();
        let exp = temp.path().join("export");
        fs::create_dir_all(&exp).unwrap();
        build_synthetic_qiba_fixture(&exp, false, "2.25.4444", "2.25.4444", false);
        let (cat, _) = probe_directory(&exp, false).unwrap();
        let dess = assemble_dess_rss_volume_opts(&cat.series["2.25.9501"], false).unwrap();
        let affine = dess.geometry.voxel_to_ras_affine_mm();

        // Asymmetric label at a single corner (col=1, row=2, slice=3) so flips/translations change location.
        let mut asym = Array3::<f32>::zeros(dess.geometry.shape());
        asym[[1, 2, 3]] = 2.0;

        let ok_path = temp.path().join("ok.nii.gz");
        NiftiVolume::write_f32(&ok_path, &asym, affine).unwrap();
        let loaded = load_validated_cli_labels(&ok_path, &dess.geometry).unwrap();
        assert_eq!(loaded[[1, 2, 3]], 2);
        assert_eq!(loaded[[6, 2, 3]], 0);

        // Same shape, X-axis flipped in affine -> must fail closed.
        let mut flipped = affine;
        flipped[0][0] = -flipped[0][0];
        let flip_path = temp.path().join("flipped.nii.gz");
        NiftiVolume::write_f32(&flip_path, &asym, flipped).unwrap();
        assert!(load_validated_cli_labels(&flip_path, &dess.geometry).is_err());

        // Same shape, origin translated by 2.0 mm -> must fail closed.
        let mut translated = affine;
        translated[0][3] += 2.0;
        let trans_path = temp.path().join("translated.nii.gz");
        NiftiVolume::write_f32(&trans_path, &asym, translated).unwrap();
        assert!(load_validated_cli_labels(&trans_path, &dess.geometry).is_err());

        // Same shape, diagonal origin shift of 0.049 mm per axis (~0.085 mm Euclidean > 0.05 mm) -> must fail closed.
        let mut diag_shift = affine;
        diag_shift[0][3] += 0.049;
        diag_shift[1][3] += 0.049;
        diag_shift[2][3] += 0.049;
        let diag_path = temp.path().join("diag_shift.nii.gz");
        NiftiVolume::write_f32(&diag_path, &asym, diag_shift).unwrap();
        assert!(load_validated_cli_labels(&diag_path, &dess.geometry).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cli_segmenter_adapter_validates_physical_grid_on_asymmetric_same_shape_output() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let exp = temp.path().join("export");
        let work_ok = temp.path().join("work_ok");
        let work_bad = temp.path().join("work_bad");
        fs::create_dir_all(&exp).unwrap();
        fs::create_dir_all(&work_ok).unwrap();
        fs::create_dir_all(&work_bad).unwrap();

        build_synthetic_qiba_fixture(&exp, false, "2.25.5555", "2.25.5555", false);
        let (cat, _) = probe_directory(&exp, false).unwrap();
        let dess = assemble_dess_rss_volume_opts(&cat.series["2.25.9501"], false).unwrap();
        let affine = dess.geometry.voxel_to_ras_affine_mm();

        let mut asym = Array3::<f32>::zeros(dess.geometry.shape());
        asym[[2, 1, 4]] = 3.0;
        let ok_fixture = temp.path().join("fixture_ok.nii.gz");
        NiftiVolume::write_f32(&ok_fixture, &asym, affine).unwrap();

        let mut flipped_affine = affine;
        flipped_affine[1][1] = -flipped_affine[1][1];
        let bad_fixture = temp.path().join("fixture_flipped.nii.gz");
        NiftiVolume::write_f32(&bad_fixture, &asym, flipped_affine).unwrap();

        let model_path = temp.path().join("model.onnx");
        fs::write(&model_path, b"dummy").unwrap();

        let cli_ok = temp.path().join("qiba-seg-ok");
        fs::write(
            &cli_ok,
            format!(
                "#!/bin/sh\nset -eu\ncp \"{}\" \"$4\"\n",
                ok_fixture.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cli_ok, fs::Permissions::from_mode(0o755)).unwrap();

        let seg_ok = CliCartilageSegmenter {
            cli_exe: cli_ok,
            model_path: model_path.clone(),
        };
        let labels = seg_ok
            .segment_dess(&dess, &work_ok, "goyal_sagittal")
            .unwrap();
        assert_eq!(labels[[2, 1, 4]], 3);

        let cli_bad = temp.path().join("qiba-seg-bad");
        fs::write(
            &cli_bad,
            format!(
                "#!/bin/sh\nset -eu\ncp \"{}\" \"$4\"\n",
                bad_fixture.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cli_bad, fs::Permissions::from_mode(0o755)).unwrap();

        let seg_bad = CliCartilageSegmenter {
            cli_exe: cli_bad,
            model_path,
        };
        assert!(seg_bad
            .segment_dess(&dess, &work_bad, "goyal_sagittal")
            .is_err());
    }

    #[test]
    fn qiba_msk_in_process_onnx_segmenter_runs_end_to_end_and_rejects_contradictory_laterality() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        let input_root = temp.path().join("input");
        let output_root = temp.path().join("output");
        fs::create_dir_all(bundle.join("models")).unwrap();
        fs::create_dir_all(&input_root).unwrap();
        fs::create_dir_all(&output_root).unwrap();

        let model_bytes = pride_qiba::onnx::build_synthetic_test_onnx_model();
        let model_path = bundle.join("models").join("goyal_sagittal.onnx");
        fs::write(&model_path, &model_bytes).unwrap();
        let model_sha = pride_core::manifest::sha256_file(&model_path).unwrap();

        let env = PrideEnvironment {
            input_root,
            output_root,
            exporter: temp.path().join("unused_exporter"),
        };
        let workspace = JobWorkspace::prepare(&env, "job-qiba-onnx", "qiba-msk-work").unwrap();
        let export_dir = workspace.input_dir.join("DICOM_0001");
        fs::create_dir_all(&export_dir).unwrap();

        let (_unused_labels, uid_list) =
            build_synthetic_qiba_fixture(&export_dir, false, "2.25.9910", "2.25.9910", false);
        let (catalog, probe_report) = probe_directory(&export_dir, false).unwrap();

        let mut manifest = load_qiba_manifest();
        manifest.assets[0].file_sha256 = Some(model_sha);

        // `laterality=auto` succeeds when DICOM laterality is absent (multi-class DOSMA separates
        // medial/lateral tibial cartilage natively without centroid splitting).
        let inv_auto = JobInvocation::parse("job-qiba-onnx", &uid_list, &[]).unwrap();
        let opts_auto = manifest.resolve_options(&inv_auto).unwrap();
        let role_override_applied = std::sync::atomic::AtomicBool::new(false);
        let ctx_auto = EngineContext {
            manifest: &manifest,
            bundle_dir: &bundle,
            workspace: &workspace,
            export_dir: &export_dir,
            catalog: &catalog,
            probe_report: &probe_report,
            invocation: &inv_auto,
            resolved_options: &opts_auto,
            role_override_applied: &role_override_applied,
        };
        let published = run(&ctx_auto).unwrap().published;
        assert_eq!(published.len(), 5);

        // Contradictory DICOM ImageLaterality across series must fail closed even if explicit option is set.
        let mut mixed_catalog = catalog.clone();
        if let Some(frames) = mixed_catalog.series.get_mut("2.25.9501") {
            for f in frames {
                f.image_laterality = Some("L".to_string());
            }
        }
        if let Some(frames) = mixed_catalog.series.get_mut("2.25.9502") {
            for f in frames {
                f.image_laterality = Some("R".to_string());
            }
        }
        assert!(validate_catalog_laterality_consistency(&mixed_catalog, "left").is_err());
        assert!(validate_catalog_laterality_consistency(&mixed_catalog, "auto").is_err());

        // Intra-frame ImageLaterality ('L') vs series Laterality ('R') must fail closed.
        let mut intra_conflict = catalog.clone();
        if let Some(frames) = intra_conflict.series.get_mut("2.25.9501") {
            for f in frames {
                f.image_laterality = Some("L".to_string());
                f.series_laterality = Some("R".to_string());
            }
        }
        assert!(validate_catalog_laterality_consistency(&intra_conflict, "auto").is_err());

        // Bilateral ('B') DICOM laterality must fail closed even with an explicit option.
        let mut bilateral = catalog.clone();
        if let Some(frames) = bilateral.series.get_mut("2.25.9501") {
            for f in frames {
                f.image_laterality = Some("B".to_string());
            }
        }
        assert!(validate_catalog_laterality_consistency(&bilateral, "auto").is_err());
        assert!(validate_catalog_laterality_consistency(&bilateral, "left").is_err());
    }

    #[test]
    fn qiba_msk_refuses_zero_roi_and_zero_valid_fits_before_publishing() {
        let manifest = AppManifest::load(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/qiba-msk/app.toml"
        )))
        .unwrap();

        // Case 1: Empty cartilage segmentation -> 0 projected ROI voxels on MAPSS T1rho grid.
        let temp1 = tempfile::tempdir().unwrap();
        let env1 = PrideEnvironment {
            input_root: temp1.path().join("in"),
            output_root: temp1.path().join("out"),
            exporter: temp1.path().join("unused"),
        };
        fs::create_dir_all(&env1.input_root).unwrap();
        fs::create_dir_all(&env1.output_root).unwrap();
        let ws1 = JobWorkspace::prepare(&env1, "job-qiba-empty-roi", "qiba-msk-work").unwrap();
        let exp1 = ws1.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp1).unwrap();
        let (labels_shape, uids1) =
            build_synthetic_qiba_fixture(&exp1, false, "2.25.5555", "2.25.5555", false);
        let empty_labels = Array3::<u16>::zeros(labels_shape.dim());
        let (cat1, rep1) = probe_directory(&exp1, false).unwrap();
        let inv1 = JobInvocation::parse("job-qiba-empty-roi", &uids1, &[]).unwrap();
        let opts1 = manifest.resolve_options(&inv1).unwrap();
        let role_override_applied1 = std::sync::atomic::AtomicBool::new(false);
        let ctx1 = EngineContext {
            manifest: &manifest,
            bundle_dir: temp1.path(),
            workspace: &ws1,
            export_dir: &exp1,
            catalog: &cat1,
            probe_report: &rep1,
            invocation: &inv1,
            resolved_options: &opts1,
            role_override_applied: &role_override_applied1,
        };
        let err1 = run_with_segmenter(
            &ctx1,
            &StaticSegmenter {
                labels: empty_labels,
            },
        )
        .unwrap_err();
        assert!(
            format!("{err1:#}").contains("0 ROI voxels"),
            "unexpected error for empty ROI: {err1:#}"
        );
        assert_eq!(fs::read_dir(&ws1.output_dir).unwrap().count(), 0);

        // Case 2: Non-empty ROI placed only on constant background voxels (zero valid mono-exponential fits).
        let temp2 = tempfile::tempdir().unwrap();
        let env2 = PrideEnvironment {
            input_root: temp2.path().join("in"),
            output_root: temp2.path().join("out"),
            exporter: temp2.path().join("unused"),
        };
        fs::create_dir_all(&env2.input_root).unwrap();
        fs::create_dir_all(&env2.output_root).unwrap();
        let ws2 = JobWorkspace::prepare(&env2, "job-qiba-zero-fits", "qiba-msk-work").unwrap();
        let exp2 = ws2.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp2).unwrap();
        let (labels_shape2, uids2) =
            build_synthetic_qiba_fixture(&exp2, false, "2.25.6666", "2.25.6666", false);
        // Label background corner covering MAPSS voxel (col=0, row=0, k=0) completely, which has
        // constant signal across all TSLs (non-decaying -> roi_voxels > 0, valid_fit_voxels == 0).
        let mut bad_fit_labels = Array3::<u16>::zeros(labels_shape2.dim());
        for k in 0..3 {
            for r in 0..2 {
                for c in 0..2 {
                    bad_fit_labels[[c, r, k]] = 2;
                }
            }
        }
        let (cat2, rep2) = probe_directory(&exp2, false).unwrap();
        let inv2 = JobInvocation::parse("job-qiba-zero-fits", &uids2, &[]).unwrap();
        let opts2 = manifest.resolve_options(&inv2).unwrap();
        let role_override_applied2 = std::sync::atomic::AtomicBool::new(false);
        let ctx2 = EngineContext {
            manifest: &manifest,
            bundle_dir: temp2.path(),
            workspace: &ws2,
            export_dir: &exp2,
            catalog: &cat2,
            probe_report: &rep2,
            invocation: &inv2,
            resolved_options: &opts2,
            role_override_applied: &role_override_applied2,
        };
        let err2 = run_with_segmenter(
            &ctx2,
            &StaticSegmenter {
                labels: bad_fit_labels,
            },
        )
        .unwrap_err();
        assert!(
            format!("{err2:#}").contains("0 valid fits"),
            "unexpected error for zero valid fits: {err2:#}"
        );
        assert_eq!(fs::read_dir(&ws2.output_dir).unwrap().count(), 0);
    }

    #[test]
    fn qiba_msk_rigid_registration_and_enhanced_mr_e2e() {
        use dicom::core::value::DataSetSequence;
        use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
        use dicom::dictionary_std::{tags, uids};
        use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
        use pride_core::args::JobInvocation;
        use pride_core::paths::{JobWorkspace, PrideEnvironment};
        use pride_dicom::philips::{
            private_tag, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001, PHILIPS_MR_SCALE_INTERCEPT,
            PHILIPS_MR_SCALE_SLOPE,
        };
        use pride_dicom::probe::probe_directory;
        use pride_dicom::{CLASSIC_MR_IMAGE_STORAGE, ENHANCED_MR_IMAGE_STORAGE};

        fn put_s(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: impl Into<String>) {
            obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val.into())));
        }

        type EnhancedFrameSpec = (
            [f64; 3],
            Option<f64>,
            Option<i64>,
            Option<f64>,
            f64,
            Vec<u16>,
        );

        // Write a multi-frame Enhanced MR file with Philips per-frame ScaleSlope & explicit timing.
        #[allow(clippy::too_many_arguments)]
        fn write_enhanced_series(
            path: &Path,
            study_uid: &str,
            series_uid: &str,
            for_uid: &str,
            sop_uid: &str,
            series_desc: &str,
            dims: (usize, usize),
            spacing_mm: [f64; 2],
            slice_thickness_mm: f64,
            frames_spec: &[EnhancedFrameSpec],
        ) {
            let (nx, ny) = dims;
            let mut obj = InMemDicomObject::new_empty();
            put_s(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            );
            put_s(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
            put_s(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
            put_s(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
            put_s(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, for_uid);
            put_s(&mut obj, tags::MODALITY, VR::CS, "MR");
            put_s(&mut obj, tags::PATIENT_ID, VR::LO, "QIBA_ENH_01");
            put_s(&mut obj, tags::PATIENT_NAME, VR::PN, "QIBA^ENHANCED");
            put_s(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, series_desc);
            put_s(&mut obj, tags::IMAGE_LATERALITY, VR::CS, "L");
            put_s(
                &mut obj,
                tags::IMAGE_TYPE,
                VR::CS,
                "ORIGINAL\\PRIMARY\\M_FFE\\NONE",
            );
            put_s(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
            put_s(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
            put_s(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
            put_s(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
            put_s(
                &mut obj,
                tags::NUMBER_OF_FRAMES,
                VR::IS,
                frames_spec.len().to_string(),
            );
            for (tag, val) in [
                (tags::ROWS, ny as u16),
                (tags::COLUMNS, nx as u16),
                (tags::SAMPLES_PER_PIXEL, 1_u16),
                (tags::BITS_ALLOCATED, 16_u16),
                (tags::BITS_STORED, 16_u16),
                (tags::HIGH_BIT, 15_u16),
                (tags::PIXEL_REPRESENTATION, 0_u16),
            ] {
                obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
            }
            put_s(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );

            let mut shared = InMemDicomObject::new_empty();
            let mut ori = InMemDicomObject::new_empty();
            put_s(
                &mut ori,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            shared.put_element(DataElement::new(
                tags::PLANE_ORIENTATION_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![ori]),
            ));
            let mut pm = InMemDicomObject::new_empty();
            put_s(
                &mut pm,
                tags::PIXEL_SPACING,
                VR::DS,
                format!("{}\\{}", spacing_mm[0], spacing_mm[1]),
            );
            put_s(
                &mut pm,
                tags::SLICE_THICKNESS,
                VR::DS,
                slice_thickness_mm.to_string(),
            );
            shared.put_element(DataElement::new(
                tags::PIXEL_MEASURES_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![pm]),
            ));
            let mut timing = InMemDicomObject::new_empty();
            timing.put_element(DataElement::new(
                tags::REPETITION_TIME,
                VR::FD,
                PrimitiveValue::from(10.0_f64),
            ));
            timing.put_element(DataElement::new(
                tags::ECHO_TRAIN_LENGTH,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            shared.put_element(DataElement::new(
                tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![timing]),
            ));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared]),
            ));

            let mut all_pixels: Vec<u16> = Vec::with_capacity(nx * ny * frames_spec.len());
            let mut per_frames = Vec::with_capacity(frames_spec.len());
            for (ipp, te, echo_num, tsl, ss, pix) in frames_spec {
                all_pixels.extend_from_slice(pix);
                let mut pf = InMemDicomObject::new_empty();
                let mut pos = InMemDicomObject::new_empty();
                put_s(
                    &mut pos,
                    tags::IMAGE_POSITION_PATIENT,
                    VR::DS,
                    format!("{}\\{}\\{}", ipp[0], ipp[1], ipp[2]),
                );
                pf.put_element(DataElement::new(
                    tags::PLANE_POSITION_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![pos]),
                ));
                if te.is_some() || echo_num.is_some() {
                    let mut me = InMemDicomObject::new_empty();
                    if let Some(te_val) = te {
                        me.put_element(DataElement::new(
                            tags::EFFECTIVE_ECHO_TIME,
                            VR::FD,
                            PrimitiveValue::from(*te_val),
                        ));
                    }
                    if let Some(en) = echo_num {
                        put_s(&mut me, tags::ECHO_NUMBERS, VR::IS, en.to_string());
                    }
                    pf.put_element(DataElement::new(
                        tags::MR_ECHO_SEQUENCE,
                        VR::SQ,
                        DataSetSequence::from(vec![me]),
                    ));
                }
                if let Some(tsl_val) = tsl {
                    let mut cs = InMemDicomObject::new_empty();
                    cs.put_element(DataElement::new(
                        tags::NOMINAL_CARDIAC_TRIGGER_DELAY_TIME,
                        VR::FD,
                        PrimitiveValue::from(*tsl_val),
                    ));
                    pf.put_element(DataElement::new(
                        tags::CARDIAC_SYNCHRONIZATION_SEQUENCE,
                        VR::SQ,
                        DataSetSequence::from(vec![cs]),
                    ));
                }
                let mut xform = InMemDicomObject::new_empty();
                put_s(&mut xform, tags::RESCALE_SLOPE, VR::DS, "1");
                put_s(&mut xform, tags::RESCALE_INTERCEPT, VR::DS, "0");
                put_s(&mut xform, tags::RESCALE_TYPE, VR::LO, "US");
                pf.put_element(DataElement::new(
                    tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![xform]),
                ));
                // Philips private per-frame ScaleSlope & ScaleIntercept in block 0x10.
                put_s(
                    &mut pf,
                    Tag(PHILIPS_MR_GROUP, 0x0010),
                    VR::LO,
                    PHILIPS_MR_IMAGING_DD_001,
                );
                pf.put_element(DataElement::new(
                    private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
                    VR::FL,
                    PrimitiveValue::from(0.0_f32),
                ));
                pf.put_element(DataElement::new(
                    private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
                    VR::FL,
                    PrimitiveValue::from(*ss as f32),
                ));
                per_frames.push(pf);
            }
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(per_frames),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(all_pixels.into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop_uid),
            )
            .unwrap()
            .write_to_file(path)
            .unwrap();
        }

        // Build asymmetric knee anatomy shifted by (+3.0, -2.0, +1.0) mm between DESS and MAPSS
        // with DIFFERENT FrameOfReferenceUIDs!
        let shift = [3.0_f64, -2.0, 1.0];
        let nx = 20usize;
        let ny = 20usize;
        let nz_dess = 10usize;
        let nz_mapss = 5usize;
        let anatomy = |p: [f64; 3]| -> f64 {
            let d1 = ((p[0] - 10.0) / 5.0).powi(2)
                + ((p[1] - 9.0) / 4.0).powi(2)
                + ((p[2] - 7.5) / 4.5).powi(2);
            let d2 = ((p[0] - 13.0) / 2.5).powi(2)
                + ((p[1] - 12.0) / 2.5).powi(2)
                + ((p[2] - 8.0) / 3.0).powi(2);
            900.0 * (-1.6 * d1).exp() + 500.0 * (-2.2 * d2).exp()
        };
        let is_cartilage = |p: [f64; 3]| -> bool {
            let d = ((p[0] - 13.0) / 3.5).powi(2)
                + ((p[1] - 12.0) / 3.5).powi(2)
                + ((p[2] - 8.0) / 4.0).powi(2);
            d <= 1.0
        };

        let temp = tempfile::tempdir().unwrap();
        let exp = temp.path().join("DICOM_ENH");
        fs::create_dir_all(&exp).unwrap();

        let mut dess_frames = Vec::new();
        for &(echo_num, te, scale_slope, weight) in &[
            (1_i64, 5.0_f64, 1.25_f64, 0.8_f64),
            (2_i64, 24.0, 0.75, 0.6),
        ] {
            for k in 0..nz_dess {
                let z = k as f64 * 1.5;
                let mut pix = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let fp = anatomy([c as f64, r as f64, z]) * weight;
                        let sv = (fp * scale_slope).round().clamp(0.0, 65535.0) as u16;
                        pix.push(sv);
                    }
                }
                dess_frames.push((
                    [0.0, 0.0, z],
                    Some(te),
                    Some(echo_num),
                    None,
                    scale_slope,
                    pix,
                ));
            }
        }
        write_enhanced_series(
            &exp.join("dess_enh.dcm"),
            "2.25.7700",
            "2.25.7701",
            "2.25.7710",
            "2.25.7701.1",
            "3D_qDESS_sag",
            (nx, ny),
            [1.0, 1.0],
            1.5,
            &dess_frames,
        );

        let tsls = [0.0_f64, 10.0, 40.0, 80.0];
        let mapss_slopes = [1.5_f64, 2.0, 2.5, 3.0];
        let true_t1rho = 45.0_f64;
        let mut mapss_frames = Vec::new();
        for (&tsl, &ss) in tsls.iter().zip(mapss_slopes.iter()) {
            for k in 0..nz_mapss {
                let z = 0.75 + k as f64 * 3.0;
                let mut pix = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        // MAPSS voxel at (c, r, z) corresponds to DESS anatomy at (c+shift[0], r+shift[1], z+shift[2]).
                        let p_dess = [c as f64 + shift[0], r as f64 + shift[1], z + shift[2]];
                        let base = anatomy(p_dess);
                        let decay = if is_cartilage(p_dess) {
                            (-tsl / true_t1rho).exp()
                        } else {
                            (-tsl / 65.0).exp()
                        };
                        let fp = base * decay;
                        let sv = (fp * ss).round().clamp(0.0, 65535.0) as u16;
                        pix.push(sv);
                    }
                }
                mapss_frames.push(([0.0, 0.0, z], Some(3.0), None, Some(tsl), ss, pix));
            }
        }
        let mapss_sop = "2.25.7702.1";
        write_enhanced_series(
            &exp.join("mapss_t1rho_enh.dcm"),
            "2.25.7700",
            "2.25.7702",
            "2.25.7720",
            mapss_sop,
            "MAPSS_T1rho_sag",
            (nx, ny),
            [1.0, 1.0],
            3.0,
            &mapss_frames,
        );

        let dess_labels = Array3::from_shape_fn((nx, ny, nz_dess), |(c, r, k)| {
            let p = [c as f64, r as f64, k as f64 * 1.5];
            if is_cartilage(p) {
                2
            } else {
                0
            }
        });
        let manifest_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/qiba-msk/app.toml");
        let manifest = AppManifest::load(&manifest_path).unwrap();
        let (cat, rep) = probe_directory(&exp, false).unwrap();

        // 1. Default registration=for-identity must fail closed on differing FrameOfReferenceUIDs.
        {
            let env = PrideEnvironment {
                input_root: temp.path().join("in_for"),
                output_root: temp.path().join("out_for"),
                exporter: temp.path().join("unused"),
            };
            fs::create_dir_all(&env.input_root).unwrap();
            fs::create_dir_all(&env.output_root).unwrap();
            let ws = JobWorkspace::prepare(&env, "qiba-enh-for", "qiba-msk-work").unwrap();
            let inv = JobInvocation::parse("qiba-enh-for", "2.25.7701,2.25.7702", &[]).unwrap();
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: temp.path(),
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let err = run_with_segmenter(
                &ctx,
                &StaticSegmenter {
                    labels: dess_labels.clone(),
                },
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("FrameOfReferenceUID mismatch"),
                "expected FrameOfReferenceUID mismatch, got: {err:#}"
            );
        }

        // 2. registration=rigid must recover the shift on Enhanced MR inputs and publish accurate T1rho!
        {
            let env = PrideEnvironment {
                input_root: temp.path().join("in_rigid"),
                output_root: temp.path().join("out_rigid"),
                exporter: temp.path().join("unused"),
            };
            fs::create_dir_all(&env.input_root).unwrap();
            fs::create_dir_all(&env.output_root).unwrap();
            let ws = JobWorkspace::prepare(&env, "qiba-enh-rigid", "qiba-msk-work").unwrap();
            let inv = JobInvocation::parse(
                "qiba-enh-rigid",
                "2.25.7701,2.25.7702",
                &["registration=rigid".to_string()],
            )
            .unwrap();
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: temp.path(),
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run_with_segmenter(
                &ctx,
                &StaticSegmenter {
                    labels: dess_labels,
                },
            )
            .unwrap();
            // 5 label slices + 5 T1rho slices + 1 QC report = 11 published Classic MR DICOMs.
            assert_eq!(outcome.published.len(), 11);
            assert_eq!(outcome.metrics["registration"], serde_json::json!("rigid"));

            let metrics_json: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(ws.work_dir.join("qiba-msk-metrics.json")).unwrap(),
            )
            .unwrap();
            assert!(
                metrics_json["rigid_registration"]["ncc_after"]
                    .as_f64()
                    .unwrap()
                    > 0.95
            );
            let whole = metrics_json["t1rho_compartments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == "Whole Cartilage")
                .unwrap();
            let mean_t1rho = whole["mean_ms"].as_f64().unwrap();
            assert!(
                (mean_t1rho - true_t1rho).abs() < 2.0,
                "expected recovered T1rho near {true_t1rho} ms after rigid registration, got {mean_t1rho:.2} ms"
            );

            // Verify S02 derived Classic MR references Enhanced MR MAPSS contrast-0 frame 1..5.
            let s02_1 = open_file(ws.output_dir.join("S02_IM_0001.dcm")).unwrap();
            assert_eq!(
                s02_1
                    .element(tags::SOP_CLASS_UID)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_end_matches('\0'),
                CLASSIC_MR_IMAGE_STORAGE
            );
            let src_item = s02_1
                .element(tags::SOURCE_IMAGE_SEQUENCE)
                .unwrap()
                .items()
                .unwrap()
                .first()
                .unwrap();
            assert_eq!(
                src_item
                    .element(Tag(0x0008, 0x1150))
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_end_matches('\0'),
                ENHANCED_MR_IMAGE_STORAGE
            );
            assert_eq!(
                src_item
                    .element(Tag(0x0008, 0x1155))
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_end_matches('\0'),
                mapss_sop
            );
            assert_eq!(
                src_item
                    .element(tags::REFERENCED_FRAME_NUMBER)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim(),
                "1"
            );
        }
    }
}
