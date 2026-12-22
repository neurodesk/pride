//! Generic declarative single-series NIfTI webapp engine (`dcm2niix` -> bundled CLI -> `pride-dicom`).
//!
//! Powers `apps/synthseg`, `apps/synthsr`, `apps/flames`, `apps/n4`, `apps/brainchop`,
//! `apps/totalsegmentator`, `apps/degibbs`, `apps/brain-extraction`, `apps/musclemap`, and any
//! future single-series `neurodesk/webapps` manifest declaring a `[webapp]` pipeline section in
//! `app.toml` (including multi-output pipelines via `[[webapp.extra_outputs]]`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use pride_core::manifest::{
    expand_derivation_description, is_flag_like_option_value, is_safe_nifti_filename,
    strip_nifti_extension_ci, InputRoleSpec, OutputEncodingKind, WebappGridCheck, WebappGridMode,
    WebappOutputSpec, WebappPipelineSpec,
};
use pride_core::paths::strip_windows_verbatim;
use pride_core::process::{
    run_captured_status_with_env_and_timeout, run_captured_status_with_limits,
    CHILD_ENV_SCRUB_LIST, CHILD_ENV_SCRUB_PREFIXES, DEFAULT_ENGINE_TIMEOUT,
};
use pride_core::publish::publish_derived_dicoms_with_validator;
use pride_core::roles::{
    assign_input_roles, assign_input_roles_ignoring_description_hints, SeriesRoleCandidate,
};
use pride_dicom::catalog::MrStorageKind;
use pride_dicom::grid::{norm, NiftiVolume, NiftiVolume4d, NiftiVolumeAny};
use pride_dicom::pixels::estimate_series_contrast_count;
use pride_dicom::qc_report::{
    render_segmentation_qc_report_512, summarize_label_volume, QC_REPORT_HEIGHT, QC_REPORT_WIDTH,
};
use pride_dicom::writer::{
    validate_derived_classic_mr_files_for_mode, validate_reference_4d_dwi_stack,
    validate_reference_4d_multiframe_stack, validate_reference_stack,
    write_burned_in_classic_report_with_uid,
    write_derived_3d_from_4d_dwi_classic_series_with_report,
    write_derived_3d_from_4d_multiframe_classic_series_with_report,
    write_derived_4d_dwi_classic_series_with_report, write_derived_classic_series_with_report_opts,
    write_nifti_grid_classic_series_aligned_opts, DerivedOutputMode, DwiVolumeMatchSpec,
};

use super::{prepare_staged_dicoms, resolve_bundled_asset, EngineContext, EngineOutcome};

/// Execute a declarative `[webapp]` NIfTI pipeline:
/// 1. Collect the single validated Classic MR slice stack.
/// 2. Convert DICOM to NIfTI with bundled `dcm2niix` (with scrubbed child env + private temp dir)
///    and validate the single 3D NIfTI before invoking the webapp CLI.
/// 3. Expand the allowlisted argv template and run the bundled webapp CLI with `ORT_DISABLE_TELEMETRY=1`,
///    scrubbed Node/linker variables, private `<work_dir>/tmp`, and wall-clock timeout.
/// 4. Deterministically locate the expected output NIfTI, convert to Classic MR DICOM (`LabelMap`
///    or `IntensityImage`, `SourceSlices` or `NiftiGrid`), enforce physical coverage + valid-voxel
///    + optional non-zero gates, validate staged copies, and publish atomically.
pub fn run(ctx: &EngineContext<'_>) -> Result<EngineOutcome> {
    let webapp = ctx.manifest.webapp.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "app '{}' invoked generic webapp_nifti engine without a [webapp] manifest section",
            ctx.manifest.id
        )
    })?;
    let output_spec = ctx.manifest.outputs.first().ok_or_else(|| {
        anyhow::anyhow!(
            "app '{}' webapp manifest declares zero [[outputs]] entries",
            ctx.manifest.id
        )
    })?;

    let cli_exe = strip_windows_verbatim(&resolve_bundled_asset(
        ctx.manifest,
        ctx.bundle_dir,
        &webapp.cli_asset_id,
    )?);
    let dcm2niix_exe = strip_windows_verbatim(&resolve_bundled_asset(
        ctx.manifest,
        ctx.bundle_dir,
        &webapp.dcm2niix_asset_id,
    )?);

    let series_count = ctx.catalog.series.len();
    if series_count < ctx.manifest.inputs.min_series
        || series_count > ctx.manifest.inputs.max_series
    {
        bail!(
            "app '{}' expects {}..={} exported MR series; found {series_count}",
            ctx.manifest.id,
            ctx.manifest.inputs.min_series,
            ctx.manifest.inputs.max_series
        );
    }
    let role_override_active = webapp.role_override_option.as_deref().filter(|opt_name| {
        ctx.resolved_options
            .get(*opt_name)
            .is_some_and(|v| v == "true")
    });

    // Assign exported series to declared [[inputs.roles]] (or sole implicit primary series).
    let (primary_role_id, assigned_role_order): (String, Vec<(String, String)>) = if !ctx
        .manifest
        .inputs
        .roles
        .is_empty()
    {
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
                    contrast_count: estimate_series_contrast_count(frames).max(1),
                }
            })
            .collect();
        let assigned_map = if let Some(opt_name) = role_override_active {
            let map = assign_input_roles_ignoring_description_hints(
                &ctx.manifest.inputs.roles,
                &candidates,
            )
            .with_context(|| {
                format!(
                    "matching structural [[inputs.roles]] requirements for app '{}' (with {}=true)",
                    ctx.manifest.id, opt_name
                )
            })?;
            ctx.role_override_applied.store(true, Ordering::Relaxed);
            eprintln!(
                    "WARNING: app '{}' bypassed [[inputs.roles]] description/protocol hint matching because {}=true was explicitly set",
                    ctx.manifest.id, opt_name
                );
            map
        } else {
            assign_input_roles(&ctx.manifest.inputs.roles, &candidates).with_context(|| {
                format!(
                    "matching exported series against declared [[inputs.roles]] for app '{}'",
                    ctx.manifest.id
                )
            })?
        };
        let primary = ctx
            .manifest
            .inputs
            .roles
            .iter()
            .find(|r| r.required)
            .map(|r| r.id.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "app '{}' declares [[inputs.roles]] with no required primary role",
                    ctx.manifest.id
                )
            })?;
        let ordered: Vec<(String, String)> = ctx
            .manifest
            .inputs
            .roles
            .iter()
            .filter_map(|r| {
                assigned_map
                    .get(&r.id)
                    .map(|uid| (r.id.clone(), uid.clone()))
            })
            .collect();
        (primary, ordered)
    } else {
        let Some((series_uid, _)) = ctx.catalog.series.iter().next() else {
            bail!(
                "app '{}' export catalog contains no MR series",
                ctx.manifest.id
            );
        };
        (
            "primary".to_string(),
            vec![("primary".to_string(), series_uid.clone())],
        )
    };

    let allow_enhanced_mr = ctx.manifest.inputs.allow_enhanced_mr;
    let mut role_slices_map: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut role_storage_kinds: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut expected_study_uid: Option<String> = None;

    for (role_id, series_uid) in &assigned_role_order {
        let frames = ctx.catalog.series.get(series_uid).ok_or_else(|| {
            anyhow::anyhow!(
                "assigned series '{series_uid}' for role '{role_id}' missing from catalog"
            )
        })?;
        if let Some(first) = frames.first() {
            match &expected_study_uid {
                Some(prev) if prev != &first.study_instance_uid => {
                    bail!(
                        "app '{}' exported series '{series_uid}' has conflicting StudyInstanceUID '{}' (expected '{prev}')",
                        ctx.manifest.id,
                        first.study_instance_uid
                    );
                }
                None => expected_study_uid = Some(first.study_instance_uid.clone()),
                _ => {}
            }
        }
        let mut ref_slices = Vec::with_capacity(frames.len());
        let mut seen_paths = BTreeSet::new();
        let mut saw_classic = false;
        let mut saw_enhanced = false;
        for frame in frames {
            match frame.storage_kind {
                MrStorageKind::ClassicMr => saw_classic = true,
                MrStorageKind::EnhancedMr => {
                    if !allow_enhanced_mr {
                        bail!(
                            "app '{}' requires Classic MR Image Storage; found {:?} at {}",
                            ctx.manifest.id,
                            frame.storage_kind,
                            frame.path.display()
                        );
                    }
                    saw_enhanced = true;
                }
            }
            if seen_paths.insert(frame.path.clone()) {
                ref_slices.push(frame.path.clone());
            }
        }
        if saw_classic && saw_enhanced {
            bail!(
                "app '{}' exported series '{}' (role '{}') mixes Classic MR and Enhanced MR storage objects",
                ctx.manifest.id,
                series_uid,
                role_id
            );
        }
        ref_slices.sort();
        if ref_slices.is_empty() {
            bail!(
                "no MR reference files found for role '{}' in app '{}'",
                role_id,
                ctx.manifest.id
            );
        }
        let kind_label = if saw_enhanced {
            "enhanced-mr"
        } else {
            "classic-mr"
        };

        // Fail fast BEFORE invoking dcm2niix or long-running webapp inference.
        if webapp.allow_4d_dwi {
            validate_reference_4d_dwi_stack(&ref_slices, allow_enhanced_mr).with_context(|| {
                format!(
                    "validating 4D DWI reference {} stack before invoking dcm2niix / '{}'",
                    kind_label, ctx.manifest.id
                )
            })?;
        } else if webapp.allow_4d_multiframe {
            validate_reference_4d_multiframe_stack(&ref_slices, allow_enhanced_mr).with_context(
                || {
                    format!(
                        "validating 4D multi-frame reference {} stack for role '{}' before invoking dcm2niix / '{}'",
                        kind_label, role_id, ctx.manifest.id
                    )
                },
            )?;
        } else {
            validate_reference_stack(&ref_slices, allow_enhanced_mr).with_context(|| {
                format!(
                    "validating reference {} stack for role '{}' before invoking dcm2niix / '{}'",
                    kind_label, role_id, ctx.manifest.id
                )
            })?;
        }
        role_slices_map.insert(role_id.clone(), ref_slices);
        role_storage_kinds.insert(role_id.clone(), kind_label);
    }

    let expected_study_uid = expected_study_uid
        .ok_or_else(|| anyhow::anyhow!("app '{}' input series has no frames", ctx.manifest.id))?;
    let reference_slices = role_slices_map
        .get(&primary_role_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "primary role '{primary_role_id}' reference slices missing for app '{}'",
                ctx.manifest.id
            )
        })?
        .clone();
    let input_storage_kind = role_storage_kinds
        .get(&primary_role_id)
        .copied()
        .unwrap_or("classic-mr");

    let child_tmp = ctx.workspace.work_dir.join("tmp");
    fs::create_dir(&child_tmp).with_context(|| {
        format!(
            "creating exclusive private child temp directory {}",
            child_tmp.display()
        )
    })?;
    let child_tmp_cli = strip_windows_verbatim(&child_tmp);
    let child_envs: [(&OsStr, &OsStr); 4] = [
        (OsStr::new("ORT_DISABLE_TELEMETRY"), OsStr::new("1")),
        (OsStr::new("TEMP"), child_tmp_cli.as_os_str()),
        (OsStr::new("TMP"), child_tmp_cli.as_os_str()),
        (OsStr::new("TMPDIR"), child_tmp_cli.as_os_str()),
    ];

    let nifti_root = ctx.workspace.work_dir.join("nifti");
    fs::create_dir(&nifti_root)
        .with_context(|| format!("creating exclusive {}", nifti_root.display()))?;
    // Ignore host dcm2niix defaults (-g i) and use built-in compression (-z i).
    // For IntensityImage outputs (e.g. N4, SynthSR, dwidenoise), disable Philips precise float
    // scaling (-p n) so derived intensity ranges stay in native scanner display units rather than
    // sub-unit FP values that compress against the DICOM WindowWidth >= 1 floor.
    let philips_precise_flag = match output_spec.encoding {
        OutputEncodingKind::IntensityImage => "n",
        _ => "y",
    };

    let mut role_niftis_cli: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut primary_input_nifti: Option<PathBuf> = None;
    let mut primary_input_3d: Option<NiftiVolume> = None;
    let mut primary_input_is_4d_multiframe = false;
    let mut primary_input_4d: Option<NiftiVolume4d> = None;
    let mut input_bval_cli: Option<PathBuf> = None;
    let mut input_bvals: Option<Vec<f64>> = None;
    let mut input_bvecs: Option<Vec<[f64; 3]>> = None;

    let multi_series_mode = assigned_role_order.len() > 1;
    let role_dicom_root = if multi_series_mode {
        let dir = ctx.workspace.work_dir.join("role-dicom");
        fs::create_dir(&dir).with_context(|| format!("creating exclusive {}", dir.display()))?;
        Some(dir)
    } else {
        None
    };

    for (role_id, _) in &assigned_role_order {
        let (role_dcm_dir, role_nifti_dir, dcm2niix_log) = if multi_series_mode {
            let dcm_dir = role_dicom_root
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing role-dicom staging root"))?
                .join(role_id);
            fs::create_dir(&dcm_dir)
                .with_context(|| format!("creating exclusive {}", dcm_dir.display()))?;
            let slices = role_slices_map
                .get(role_id)
                .ok_or_else(|| anyhow::anyhow!("missing validated slices for role '{role_id}'"))?;
            for (idx, src) in slices.iter().enumerate() {
                let dst = dcm_dir.join(format!("F{:04}.dcm", idx + 1));
                fs::copy(src, &dst).with_context(|| {
                    format!(
                        "staging DICOM '{}' for role '{}' into {}",
                        src.display(),
                        role_id,
                        dst.display()
                    )
                })?;
            }
            let out_dir = nifti_root.join(role_id);
            fs::create_dir(&out_dir)
                .with_context(|| format!("creating exclusive {}", out_dir.display()))?;
            let log = ctx
                .workspace
                .work_dir
                .join(format!("dcm2niix-{role_id}.log"));
            (dcm_dir, out_dir, log)
        } else {
            (
                ctx.export_dir.to_path_buf(),
                nifti_root.clone(),
                ctx.workspace.work_dir.join("dcm2niix.log"),
            )
        };

        let role_nifti_dir_cli = strip_windows_verbatim(&role_nifti_dir);
        let role_dcm_dir_cli = strip_windows_verbatim(&role_dcm_dir);
        let mut dcm_args: Vec<&OsStr> = vec![
            OsStr::new("-g"),
            OsStr::new("i"),
            OsStr::new("-z"),
            OsStr::new("i"),
            OsStr::new("-p"),
            OsStr::new(philips_precise_flag),
        ];
        if webapp.allow_4d_dwi {
            dcm_args.push(OsStr::new("-b"));
            dcm_args.push(OsStr::new("y"));
        }
        dcm_args.extend_from_slice(&[
            OsStr::new("-o"),
            role_nifti_dir_cli.as_os_str(),
            OsStr::new("-f"),
            OsStr::new("input"),
            role_dcm_dir_cli.as_os_str(),
        ]);

        let dcm2niix_status = run_captured_status_with_env_and_timeout(
            &dcm2niix_exe,
            dcm_args,
            &child_envs,
            CHILD_ENV_SCRUB_LIST,
            &dcm2niix_log,
            Some(DEFAULT_ENGINE_TIMEOUT),
        )
        .with_context(|| format!("converting DICOM series for role '{role_id}' with dcm2niix"))?;
        if !dcm2niix_status.success() {
            bail!(
                "dcm2niix failed for role '{role_id}' with {dcm2niix_status}; see {}",
                dcm2niix_log.display()
            );
        }

        let role_nifti = find_single_nifti(&role_nifti_dir)?;
        if webapp.allow_4d_dwi {
            let vol_4d = NiftiVolume4d::read_confined_single_file(&role_nifti_dir, &role_nifti)
                .with_context(|| {
                    format!(
                        "validating 4D DWI dcm2niix NIfTI {} before invoking '{}'",
                        role_nifti.display(),
                        ctx.manifest.id
                    )
                })?;
            let nt = vol_4d.shape().3;
            let (bval_path, parsed_bvals) = find_and_parse_bval(&role_nifti_dir, &role_nifti, nt)?;
            let parsed_bvecs = find_and_parse_optional_bvec(&role_nifti_dir, &role_nifti, nt)?;
            input_bval_cli = Some(strip_windows_verbatim(&bval_path));
            input_bvals = Some(parsed_bvals);
            input_bvecs = parsed_bvecs;
            primary_input_4d = Some(vol_4d);
        } else if webapp.allow_4d_multiframe {
            let vol_any = NiftiVolumeAny::read_confined_single_file(&role_nifti_dir, &role_nifti)
                .with_context(|| {
                format!(
                    "validating dcm2niix NIfTI output {} for role '{}' before invoking '{}'",
                    role_nifti.display(),
                    role_id,
                    ctx.manifest.id
                )
            })?;
            if role_id == &primary_role_id {
                match vol_any {
                    NiftiVolumeAny::Vol3d(vol_3d) => {
                        primary_input_3d = Some(vol_3d);
                    }
                    NiftiVolumeAny::Vol4d(vol_4d) => {
                        let first_3d = vol_4d.volume(0).with_context(|| {
                            format!(
                                "extracting 3D reference grid from 4D NIfTI {} for '{}'",
                                role_nifti.display(),
                                ctx.manifest.id
                            )
                        })?;
                        primary_input_3d = Some(first_3d);
                        primary_input_is_4d_multiframe = true;
                    }
                }
            }
        } else {
            let vol_3d = NiftiVolume::read_confined_single_file(&role_nifti_dir, &role_nifti)
                .with_context(|| {
                    format!(
                        "validating dcm2niix NIfTI output {} for role '{}' before invoking '{}'",
                        role_nifti.display(),
                        role_id,
                        ctx.manifest.id
                    )
                })?;
            if role_id == &primary_role_id {
                primary_input_3d = Some(vol_3d);
            }
        }
        let role_nifti_cli = strip_windows_verbatim(&role_nifti);
        role_niftis_cli.insert(role_id.clone(), role_nifti_cli);
        if role_id == &primary_role_id {
            primary_input_nifti = Some(role_nifti);
        }
    }

    let input_nifti = primary_input_nifti.ok_or_else(|| {
        anyhow::anyhow!(
            "primary role '{primary_role_id}' did not produce a validated NIfTI for app '{}'",
            ctx.manifest.id
        )
    })?;

    let webapp_out_dir = ctx.workspace.work_dir.join("webapp-output");
    fs::create_dir(&webapp_out_dir)
        .with_context(|| format!("creating exclusive {}", webapp_out_dir.display()))?;

    let input_nifti_cli = strip_windows_verbatim(&input_nifti);
    let webapp_out_dir_cli = strip_windows_verbatim(&webapp_out_dir);
    let output_file_target = match &webapp.output {
        WebappOutputSpec::File { filename } => Some(webapp_out_dir.join(filename)),
        WebappOutputSpec::ReportRole {
            output_filename: Some(filename),
            ..
        } => Some(webapp_out_dir.join(filename)),
        _ => None,
    };
    let output_file_cli = output_file_target.as_deref().map(strip_windows_verbatim);
    let report_file_target = webapp
        .args
        .iter()
        .any(|a| a == "{report}")
        .then(|| ctx.workspace.work_dir.join("webapp-report.json"));
    let report_file_cli = report_file_target.as_deref().map(strip_windows_verbatim);

    let expanded_args = expand_webapp_args(
        webapp,
        &ctx.manifest.inputs.roles,
        &input_nifti_cli,
        &role_niftis_cli,
        input_bval_cli.as_deref(),
        &webapp_out_dir_cli,
        output_file_cli.as_deref(),
        report_file_cli.as_deref(),
        ctx.resolved_options,
    )?;

    let cli_log = ctx
        .workspace
        .work_dir
        .join(format!("{}.log", ctx.manifest.id));
    let timeout = webapp
        .timeout_secs
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_ENGINE_TIMEOUT);
    let cli_status = run_captured_status_with_limits(
        &cli_exe,
        &expanded_args,
        &child_envs,
        CHILD_ENV_SCRUB_LIST,
        CHILD_ENV_SCRUB_PREFIXES,
        &cli_log,
        Some(timeout),
        webapp.max_memory_mib,
    )
    .with_context(|| format!("running '{}' webapp CLI", ctx.manifest.id))?;
    if !cli_status.success() {
        bail!(
            "'{}' webapp CLI failed with {cli_status}; see {}",
            ctx.manifest.id,
            cli_log.display()
        );
    }

    let volume_output_count = 1 + webapp.extra_outputs.len();
    let expected_output_count = volume_output_count + usize::from(webapp.emit_qc_report);
    if ctx.manifest.outputs.len() != expected_output_count {
        bail!(
            "app '{}' declares {} [[outputs]] entries, expected {expected_output_count}",
            ctx.manifest.id,
            ctx.manifest.outputs.len()
        );
    }
    let qc_output_spec = if webapp.emit_qc_report {
        let spec = ctx
            .manifest
            .outputs
            .get(volume_output_count)
            .with_context(|| {
                format!(
                    "missing trailing burned-in QC [[outputs]] entry for app '{}'",
                    ctx.manifest.id
                )
            })?;
        if spec.encoding != OutputEncodingKind::BurnedInReport {
            bail!(
                "app '{}' webapp.emit_qc_report = true requires trailing [[outputs]] entry '{}' to have encoding = \"burned-in-report\", got {:?}",
                ctx.manifest.id,
                spec.id,
                spec.encoding
            );
        }
        Some(spec)
    } else {
        None
    };

    struct WebappOutputJob<'a> {
        series_idx: usize,
        out_spec: &'a pride_core::manifest::OutputSeriesSpec,
        out_selector: &'a WebappOutputSpec,
        image_type: &'a str,
        desc_template: &'a str,
        req_nonzero: bool,
    }

    let mut output_jobs: Vec<WebappOutputJob<'_>> = Vec::with_capacity(volume_output_count);
    output_jobs.push(WebappOutputJob {
        series_idx: 1,
        out_spec: output_spec,
        out_selector: &webapp.output,
        image_type: webapp.image_type.as_str(),
        desc_template: webapp.derivation_description.as_str(),
        req_nonzero: webapp.require_nonzero_voxels,
    });
    for (idx, extra) in webapp.extra_outputs.iter().enumerate() {
        let out_spec = ctx.manifest.outputs.get(idx + 1).with_context(|| {
            format!(
                "missing [[outputs]] entry at index {} for app '{}'",
                idx + 1,
                ctx.manifest.id
            )
        })?;
        output_jobs.push(WebappOutputJob {
            series_idx: idx + 2,
            out_spec,
            out_selector: &extra.output,
            image_type: extra.image_type.as_str(),
            desc_template: extra.derivation_description.as_str(),
            req_nonzero: extra.require_nonzero_voxels,
        });
    }

    let report_artifacts = match report_file_target.as_deref() {
        Some(report_path) => Some(load_webapp_report_artifacts(report_path, &webapp_out_dir)?),
        None => None,
    };

    // Resolve and deduplicate every output NIfTI path before reading/writing any DICOM so two
    // selectors (e.g. literal vs stem-derived) can never publish one volume as two series.
    let mut resolved_outputs: Vec<(WebappOutputJob<'_>, PathBuf)> =
        Vec::with_capacity(output_jobs.len());
    let mut seen_canonical_paths: BTreeMap<PathBuf, String> = BTreeMap::new();
    for job in output_jobs {
        if !job.out_spec.required {
            if let (WebappOutputSpec::ReportRole { role, .. }, Some(map)) =
                (job.out_selector, report_artifacts.as_ref())
            {
                if !map.contains_key(role) {
                    continue;
                }
            }
        }
        let output_nifti = resolve_webapp_output_nifti(
            &input_nifti,
            &webapp_out_dir,
            job.out_selector,
            ctx.resolved_options,
            report_artifacts.as_ref(),
        )?;
        let meta = fs::symlink_metadata(&output_nifti).with_context(|| {
            format!(
                "inspecting '{}' output '{}' ({})",
                ctx.manifest.id,
                job.out_spec.id,
                output_nifti.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            bail!(
                "refusing symbolic link for '{}' output '{}': {}",
                ctx.manifest.id,
                job.out_spec.id,
                output_nifti.display()
            );
        }
        let canonical = fs::canonicalize(&output_nifti).with_context(|| {
            format!(
                "canonicalizing '{}' output '{}' ({})",
                ctx.manifest.id,
                job.out_spec.id,
                output_nifti.display()
            )
        })?;
        if let Some(prev_id) =
            seen_canonical_paths.insert(canonical.clone(), job.out_spec.id.clone())
        {
            bail!(
                "app '{}' output '{}' resolved to the same NIfTI file '{}' as output '{}'",
                ctx.manifest.id,
                job.out_spec.id,
                canonical.display(),
                prev_id
            );
        }
        resolved_outputs.push((job, canonical));
    }
    if resolved_outputs.is_empty() {
        bail!(
            "app '{}' produced no declared volume outputs in --report JSON",
            ctx.manifest.id
        );
    }

    let min_coverage = f64::from(webapp.min_in_bounds_percent) / 100.0;
    let mut modes_by_prefix: BTreeMap<String, DerivedOutputMode> = BTreeMap::new();
    let mut series_reports: Vec<(String, pride_dicom::writer::DerivedSeriesReport)> =
        Vec::with_capacity(resolved_outputs.len());
    let mut qc_label_source: Option<(String, NiftiVolume, f64)> = None;

    for (job, output_nifti) in resolved_outputs {
        let WebappOutputJob {
            series_idx,
            out_spec,
            image_type,
            desc_template,
            req_nonzero,
            ..
        } = job;

        let mut derivation_description = expand_derivation_description(
            desc_template,
            ctx.resolved_options,
            &ctx.bundle_dir.join("app.toml"),
        )
        .with_context(|| {
            format!(
                "expanding derivation_description for app '{}' output '{}'",
                ctx.manifest.id, out_spec.id
            )
        })?;
        if let Some(opt_name) = role_override_active {
            derivation_description.push_str(&format!(" [role check overridden: {opt_name}=true]"));
        }

        let mode = match out_spec.encoding {
            OutputEncodingKind::LabelMap => DerivedOutputMode::LabelMap {
                series_description: out_spec.series_description.clone(),
                image_type: image_type.to_string(),
                derivation_description,
                emit_voxel_count_comment: !req_nonzero,
            },
            OutputEncodingKind::IntensityImage => DerivedOutputMode::IntensityImage {
                series_description: out_spec.series_description.clone(),
                image_type: image_type.to_string(),
                derivation_description,
            },
            OutputEncodingKind::QuantitativeMap => {
                build_quantitative_output_mode(out_spec, image_type, derivation_description)?
            }
            other => bail!(
                "webapp '{}' declared unsupported output encoding {:?} for '{}'",
                ctx.manifest.id,
                other,
                out_spec.id
            ),
        };

        let (report, maybe_3d_output) = if webapp.allow_4d_dwi {
            let input_4d = primary_input_4d.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "app '{}' missing validated 4D DWI input volume",
                    ctx.manifest.id
                )
            })?;
            let bvals = input_bvals.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "app '{}' missing validated 4D DWI .bval sidecar",
                    ctx.manifest.id
                )
            })?;
            let match_spec = DwiVolumeMatchSpec {
                input_4d,
                bvals,
                bvecs: input_bvecs.as_deref(),
            };
            match NiftiVolumeAny::read_confined_single_file(&webapp_out_dir, &output_nifti)
                .with_context(|| {
                    format!(
                        "reading 4D DWI '{}' output '{}' ({})",
                        ctx.manifest.id,
                        out_spec.id,
                        output_nifti.display()
                    )
                })? {
                NiftiVolumeAny::Vol4d(output_4d) => {
                    if out_spec.encoding == OutputEncodingKind::QuantitativeMap {
                        bail!(
                            "app '{}' quantitative-map output '{}' returned a 4D volume ({:?}), expected 3D scalar map",
                            ctx.manifest.id,
                            out_spec.id,
                            output_4d.shape()
                        );
                    }
                    verify_4d_output_grid_against_input(input_4d, &output_4d, &ctx.manifest.id)?;
                    let rep = write_derived_4d_dwi_classic_series_with_report(
                        &output_4d,
                        &reference_slices,
                        &match_spec,
                        &ctx.workspace.derived_dir,
                        series_idx,
                        &mode,
                        allow_enhanced_mr,
                    )
                    .with_context(|| {
                        format!(
                            "writing 4D DWI '{}' derived Classic MR DICOMs for '{}' from {}",
                            ctx.manifest.id,
                            out_spec.id,
                            output_nifti.display()
                        )
                    })?;
                    (rep, None)
                }
                NiftiVolumeAny::Vol3d(output_3d) => {
                    if out_spec.expect_4d {
                        bail!(
                            "app '{}' output '{}' declared dwi-4d encoding (expect_4d=true) but CLI wrote a 3D volume ({:?}); refusing truncated DWI output",
                            ctx.manifest.id,
                            out_spec.id,
                            output_3d.shape()
                        );
                    }
                    verify_3d_output_grid_against_4d_input(input_4d, &output_3d, &ctx.manifest.id)?;
                    let rep = write_derived_3d_from_4d_dwi_classic_series_with_report(
                        &output_3d,
                        &reference_slices,
                        &match_spec,
                        &ctx.workspace.derived_dir,
                        series_idx,
                        &mode,
                        allow_enhanced_mr,
                    )
                    .with_context(|| {
                        format!(
                            "writing 3D derived Classic MR DICOMs from 4D DWI '{}' output '{}' ({})",
                            ctx.manifest.id,
                            out_spec.id,
                            output_nifti.display()
                        )
                    })?;
                    (rep, Some(output_3d))
                }
            }
        } else {
            let input_volume = primary_input_3d.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "app '{}' missing validated 3D primary input volume",
                    ctx.manifest.id
                )
            })?;
            let output_volume =
                NiftiVolume::read_confined_single_file(&webapp_out_dir, &output_nifti)
                    .with_context(|| {
                        format!(
                            "reading '{}' output '{}' ({})",
                            ctx.manifest.id,
                            out_spec.id,
                            output_nifti.display()
                        )
                    })?;
            verify_output_grid_against_input(
                input_volume,
                &output_volume,
                webapp,
                &ctx.manifest.id,
            )?;
            let rep = match webapp.grid_mode {
                WebappGridMode::SourceSlices if primary_input_is_4d_multiframe => {
                    write_derived_3d_from_4d_multiframe_classic_series_with_report(
                        &output_volume,
                        &reference_slices,
                        &ctx.workspace.derived_dir,
                        series_idx,
                        &mode,
                        allow_enhanced_mr,
                    )
                }
                WebappGridMode::SourceSlices => write_derived_classic_series_with_report_opts(
                    &output_volume,
                    &reference_slices,
                    &ctx.workspace.derived_dir,
                    series_idx,
                    &mode,
                    allow_enhanced_mr,
                ),
                WebappGridMode::NiftiGrid => {
                    let preserve_source_for_if_overlapping = match webapp.grid_check {
                        WebappGridCheck::None => matches_resample_1mm_grid(
                            [
                                input_volume.shape().0,
                                input_volume.shape().1,
                                input_volume.shape().2,
                            ],
                            [
                                output_volume.shape().0,
                                output_volume.shape().1,
                                output_volume.shape().2,
                            ],
                            input_volume.affine_ras_mm(),
                            output_volume.affine_ras_mm(),
                            1e-2,
                        )
                        .is_ok(),
                        _ => true,
                    };
                    write_nifti_grid_classic_series_aligned_opts(
                        &output_volume,
                        &reference_slices,
                        &ctx.workspace.derived_dir,
                        series_idx,
                        &mode,
                        preserve_source_for_if_overlapping,
                        allow_enhanced_mr,
                    )
                }
            }
            .with_context(|| {
                format!(
                    "writing '{}' derived Classic MR DICOMs for '{}' from {}",
                    ctx.manifest.id,
                    out_spec.id,
                    output_nifti.display()
                )
            })?;
            (rep, Some(output_volume))
        };

        let coverage = report.in_bounds_fraction();
        let skip_source_coverage = webapp.grid_mode == WebappGridMode::NiftiGrid
            && webapp.grid_check == WebappGridCheck::None;
        if !skip_source_coverage && coverage < min_coverage {
            bail!(
                "'{}' output '{}' ({}) covered only {:.1}% ({}/{}) of source pixels in physical \
                 LPS space (minimum {}%); refusing to publish misaligned series",
                ctx.manifest.id,
                out_spec.id,
                output_nifti.display(),
                coverage * 100.0,
                report.in_bounds_voxels,
                report.total_voxels,
                webapp.min_in_bounds_percent
            );
        }
        if report.invalid_in_bounds_voxels > 0 {
            bail!(
                "'{}' output '{}' ({}) contained {} invalid in-bounds voxel(s) (NaN/Inf, negative, \
                 non-integer, or out-of-range label); refusing to publish corrupt series",
                ctx.manifest.id,
                out_spec.id,
                output_nifti.display(),
                report.invalid_in_bounds_voxels
            );
        }
        if report.valid_voxels == 0 {
            bail!(
                "'{}' output '{}' ({}) yielded 0 valid decoded voxels; refusing to publish blank series",
                ctx.manifest.id,
                out_spec.id,
                output_nifti.display()
            );
        }
        if req_nonzero && report.nonzero_voxels == 0 {
            bail!(
                "'{}' output '{}' ({}) produced 0 non-zero voxels across {} valid voxel(s); refusing \
                 to publish blank series",
                ctx.manifest.id,
                out_spec.id,
                output_nifti.display(),
                report.valid_voxels
            );
        }

        if webapp.emit_qc_report
            && qc_label_source.is_none()
            && out_spec.encoding == OutputEncodingKind::LabelMap
        {
            if let Some(output_volume) = maybe_3d_output {
                qc_label_source = Some((out_spec.id.clone(), output_volume, coverage));
            }
        }

        modes_by_prefix.insert(format!("S{series_idx:02}_"), mode);
        series_reports.push((out_spec.id.clone(), report));
    }

    let grid_mode_label = match webapp.grid_mode {
        WebappGridMode::SourceSlices => "source-slices",
        WebappGridMode::NiftiGrid => "nifti-grid",
    };

    let mut qc_report_info: Option<(String, pride_dicom::qc_report::SegmentationQcSummary)> = None;
    if let Some(qc_spec) = qc_output_spec {
        let (qc_src_id, qc_vol, qc_cov) = qc_label_source.ok_or_else(|| {
            anyhow::anyhow!(
                "app '{}' enabled webapp.emit_qc_report = true but produced no label-map volume to summarize",
                ctx.manifest.id
            )
        })?;
        let qc_summary = summarize_label_volume(
            &qc_vol,
            &ctx.manifest.id,
            &ctx.manifest.version,
            &qc_src_id,
            grid_mode_label,
            qc_cov,
        )
        .with_context(|| {
            format!(
                "summarizing segmentation volume '{}' for '{}' QC report",
                qc_src_id, ctx.manifest.id
            )
        })?;
        let qc_pixels =
            render_segmentation_qc_report_512(&qc_vol, &qc_summary).with_context(|| {
                format!(
                    "rendering 512x512 burned-in QC report for '{}'",
                    ctx.manifest.id
                )
            })?;
        let mut qc_desc = format!(
            "Neurodesk PRIDE {} {} derived-pixels-only segmentation QC report (derived from '{}'; zero source MR pixels)",
            ctx.manifest.id, ctx.manifest.version, qc_src_id
        );
        if let Some(opt_name) = role_override_active {
            qc_desc.push_str(&format!(" [role check overridden: {opt_name}=true]"));
        }
        let qc_mode = DerivedOutputMode::BurnedInReport {
            series_description: qc_spec.series_description.clone(),
            image_type: "DERIVED\\SECONDARY\\QC".to_string(),
            derivation_description: qc_desc,
        };
        let qc_series_idx = volume_output_count + 1;
        let (_qc_path, qc_series_uid) = write_burned_in_classic_report_with_uid(
            &qc_pixels,
            QC_REPORT_WIDTH,
            QC_REPORT_HEIGHT,
            &reference_slices[0],
            &ctx.workspace.derived_dir,
            qc_series_idx,
            &qc_mode,
            allow_enhanced_mr,
        )
        .with_context(|| {
            format!(
                "writing burned-in QC report DICOM for '{}'",
                ctx.manifest.id
            )
        })?;
        modes_by_prefix.insert(format!("S{qc_series_idx:02}_"), qc_mode);
        qc_report_info = Some((qc_series_uid, qc_summary));
    }

    let published = publish_derived_dicoms_with_validator(
        &ctx.workspace.derived_dir,
        &ctx.workspace.output_dir,
        &ctx.workspace.work_dir,
        |staged| {
            prepare_staged_dicoms(staged, ctx.invocation.mode)?;
            let mut grouped: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
            for path in staged {
                let name = path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .ok_or_else(|| format!("non-UTF8 staged filename: {}", path.display()))?;
                let matched_prefix = modes_by_prefix
                    .keys()
                    .find(|prefix| name.starts_with(prefix.as_str()))
                    .ok_or_else(|| {
                        format!(
                            "unexpected derived DICOM filename '{name}' outside expected prefixes {:?}",
                            modes_by_prefix.keys().collect::<Vec<_>>()
                        )
                    })?;
                grouped
                    .entry(matched_prefix.clone())
                    .or_default()
                    .push(path.clone());
            }
            for (prefix, mode) in &modes_by_prefix {
                let files = grouped.get(prefix).ok_or_else(|| {
                    format!("missing staged derived DICOM series for prefix '{prefix}'")
                })?;
                validate_derived_classic_mr_files_for_mode(files, &expected_study_uid, mode)
                    .map_err(|err| err.to_string())?;
            }
            Ok(())
        },
    )
    .with_context(|| {
        format!(
            "publishing '{}' derived DICOM series to PRIDE output",
            ctx.manifest.id
        )
    })?;

    let total_output_series = series_reports.len() + usize::from(qc_report_info.is_some());
    let (_, primary_report) = series_reports
        .first()
        .context("webapp pipeline produced no derived DICOM series reports")?;
    let coverage = primary_report.in_bounds_fraction();
    println!(
        "Published {} '{}' derived DICOM image(s) across {} series (primary coverage={:.1}%, valid_voxels={}, nonzero_voxels={}) to {}; originals retained in {}",
        published.len(),
        ctx.manifest.id,
        total_output_series,
        coverage * 100.0,
        primary_report.valid_voxels,
        primary_report.nonzero_voxels,
        ctx.workspace.output_dir.display(),
        ctx.workspace.derived_dir.display()
    );

    let mut metrics = BTreeMap::new();
    metrics.insert(
        "input_series_count".to_string(),
        serde_json::json!(assigned_role_order.len()),
    );
    if !ctx.manifest.inputs.roles.is_empty() {
        let role_names: Vec<&str> = assigned_role_order
            .iter()
            .map(|(role_id, _)| role_id.as_str())
            .collect();
        metrics.insert("assigned_roles".to_string(), serde_json::json!(role_names));
    }
    if let Some(ref bvals) = input_bvals {
        metrics.insert(
            "dwi_volume_count".to_string(),
            serde_json::json!(bvals.len()),
        );
    }
    metrics.insert(
        "input_storage_kind".to_string(),
        serde_json::json!(input_storage_kind),
    );
    metrics.insert("grid_mode".to_string(), serde_json::json!(grid_mode_label));
    metrics.insert(
        "output_series_count".to_string(),
        serde_json::json!(total_output_series),
    );
    metrics.insert(
        "total_voxels".to_string(),
        serde_json::json!(primary_report.total_voxels),
    );
    metrics.insert(
        "in_bounds_voxels".to_string(),
        serde_json::json!(primary_report.in_bounds_voxels),
    );
    metrics.insert(
        "in_bounds_fraction".to_string(),
        serde_json::json!(coverage),
    );
    metrics.insert(
        "valid_voxels".to_string(),
        serde_json::json!(primary_report.valid_voxels),
    );
    metrics.insert(
        "nonzero_voxels".to_string(),
        serde_json::json!(primary_report.nonzero_voxels),
    );
    for (out_id, rep) in series_reports.iter().skip(1) {
        metrics.insert(
            format!("extra_{out_id}_in_bounds_fraction"),
            serde_json::json!(rep.in_bounds_fraction()),
        );
        metrics.insert(
            format!("extra_{out_id}_nonzero_voxels"),
            serde_json::json!(rep.nonzero_voxels),
        );
    }
    let mut published_series_uids: Vec<String> = series_reports
        .into_iter()
        .map(|(_, rep)| rep.series_instance_uid)
        .collect();
    if let Some((qc_uid, qc_summary)) = qc_report_info {
        metrics.insert(
            "qc_source_output".to_string(),
            serde_json::json!(qc_summary.output_id),
        );
        metrics.insert(
            "qc_foreground_voxels".to_string(),
            serde_json::json!(qc_summary.foreground_voxels),
        );
        metrics.insert(
            "qc_foreground_volume_ml".to_string(),
            serde_json::json!(qc_summary.foreground_volume_ml),
        );
        metrics.insert(
            "qc_label_count".to_string(),
            serde_json::json!(qc_summary.labels.len()),
        );
        metrics.insert(
            "qc_report_series_uid".to_string(),
            serde_json::json!(qc_uid.clone()),
        );
        published_series_uids.push(qc_uid);
    }
    if webapp.role_override_option.is_some() {
        metrics.insert(
            "role_override_requested".to_string(),
            serde_json::json!(role_override_active.is_some()),
        );
        metrics.insert(
            "role_check_overridden".to_string(),
            serde_json::json!(ctx.role_override_applied.load(Ordering::Relaxed)),
        );
    }
    for (k, v) in ctx.resolved_options {
        metrics.insert(format!("option_{k}"), serde_json::json!(v));
    }

    Ok(EngineOutcome {
        published,
        published_series_uids,
        metrics,
    })
}

#[allow(clippy::too_many_arguments)]
fn expand_webapp_args(
    webapp: &WebappPipelineSpec,
    declared_roles: &[InputRoleSpec],
    input_nifti: &Path,
    role_niftis: &BTreeMap<String, PathBuf>,
    input_bval: Option<&Path>,
    output_dir: &Path,
    output_file: Option<&Path>,
    report_file: Option<&Path>,
    resolved_options: &BTreeMap<String, String>,
) -> Result<Vec<OsString>> {
    let mut out = Vec::with_capacity(webapp.args.len());
    let expand_opt = |opt_name: &str| -> Result<OsString> {
        let value = resolved_options.get(opt_name).ok_or_else(|| {
            anyhow::anyhow!("resolved options missing required webapp option '{opt_name}'")
        })?;
        if value.chars().any(char::is_control) || is_flag_like_option_value(value) {
            bail!("refusing flag-like or control-character runtime option '{opt_name}={value}'");
        }
        Ok(OsString::from(value))
    };

    for token in &webapp.args {
        if token == "{input}" {
            out.push(input_nifti.as_os_str().to_os_string());
        } else if token == "{input_bval}" {
            let bval = input_bval.ok_or_else(|| {
                anyhow::anyhow!("webapp.args uses {{input_bval}} without a validated .bval sidecar")
            })?;
            out.push(bval.as_os_str().to_os_string());
        } else if let Some(role_id) = token
            .strip_prefix("{input:")
            .and_then(|s| s.strip_suffix('}'))
        {
            let path = role_niftis.get(role_id).ok_or_else(|| {
                anyhow::anyhow!("webapp.args references unassigned required input role '{role_id}'")
            })?;
            out.push(path.as_os_str().to_os_string());
        } else if token == "{output_dir}" {
            out.push(output_dir.as_os_str().to_os_string());
        } else if token == "{output_file}" {
            let file = output_file.ok_or_else(|| {
                anyhow::anyhow!("webapp.args uses {{output_file}} without a File output spec")
            })?;
            out.push(file.as_os_str().to_os_string());
        } else if token == "{report}" {
            let file = report_file.ok_or_else(|| {
                anyhow::anyhow!("webapp.args uses {{report}} without a report target path")
            })?;
            out.push(file.as_os_str().to_os_string());
        } else if token == "{threads}" {
            let threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 16);
            out.push(OsString::from(threads.to_string()));
        } else if let Some(opt_name) = token
            .strip_prefix("{opt:")
            .and_then(|s| s.strip_suffix('}'))
        {
            out.push(expand_opt(opt_name)?);
        } else {
            out.push(OsString::from(token));
        }
    }

    // Append optional role arguments deterministically in declared [[inputs.roles]] order.
    for role in declared_roles.iter().filter(|r| !r.required) {
        if let Some(role_path) = role_niftis.get(&role.id) {
            let Some(templates) = webapp.optional_role_args.get(&role.id) else {
                bail!(
                    "optional input role '{}' was matched but webapp.optional_role_args.{} is missing",
                    role.id,
                    role.id
                );
            };
            let role_placeholder = format!("{{input:{}}}", role.id);
            for token in templates {
                if token == &role_placeholder {
                    out.push(role_path.as_os_str().to_os_string());
                } else if let Some(opt_name) = token
                    .strip_prefix("{opt:")
                    .and_then(|s| s.strip_suffix('}'))
                {
                    out.push(expand_opt(opt_name)?);
                } else {
                    out.push(OsString::from(token));
                }
            }
        }
    }

    // Append non-empty value-bearing option CLI flags deterministically in BTreeMap key order.
    for (opt_name, templates) in &webapp.option_value_args {
        let Some(val) = resolved_options.get(opt_name) else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        for token in templates {
            if let Some(ref_opt) = token
                .strip_prefix("{opt:")
                .and_then(|s| s.strip_suffix('}'))
            {
                out.push(expand_opt(ref_opt)?);
            } else {
                out.push(OsString::from(token));
            }
        }
    }

    // Append boolean option CLI flag branches deterministically in BTreeMap key order.
    for (opt_name, branches) in &webapp.option_bool_args {
        if let Some(val) = resolved_options.get(opt_name) {
            let selected = if val == "true" {
                &branches.true_args
            } else if val == "false" {
                &branches.false_args
            } else {
                continue;
            };
            for token in selected {
                if let Some(ref_opt) = token
                    .strip_prefix("{opt:")
                    .and_then(|s| s.strip_suffix('}'))
                {
                    out.push(expand_opt(ref_opt)?);
                } else {
                    out.push(OsString::from(token));
                }
            }
        }
    }

    Ok(out)
}

fn build_quantitative_output_mode(
    out_spec: &pride_core::manifest::OutputSeriesSpec,
    image_type: &str,
    derivation_description: String,
) -> Result<DerivedOutputMode> {
    let raw_ucum = out_spec
        .ucum_unit
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("1");
    if raw_ucum.len() > 16 || !raw_ucum.is_ascii() || raw_ucum.chars().any(char::is_control) {
        bail!(
            "invalid UCUM unit '{raw_ucum}' for quantitative output '{}' (must be <= 16 printable ASCII chars)",
            out_spec.id
        );
    }
    let (rescale_type, ucum_code, ucum_meaning) = ucum_display_metadata(raw_ucum);
    let fixed_rescale = match out_spec.fixed_slope.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            let slope: f64 = raw.parse().with_context(|| {
                format!(
                    "invalid fixed_slope '{raw}' for quantitative output '{}'",
                    out_spec.id
                )
            })?;
            if !slope.is_finite() || slope <= 0.0 {
                bail!(
                    "fixed_slope for quantitative output '{}' must be finite and > 0, got '{raw}'",
                    out_spec.id
                );
            }
            Some((slope, 0.0))
        }
        _ => None,
    };
    let lut_label: String = out_spec
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .take(16)
        .collect();
    let lut_label = if lut_label.is_empty() {
        "QUANT_MAP".to_string()
    } else {
        lut_label
    };
    let lut_explanation: String = out_spec
        .series_description
        .chars()
        .filter(|c| c.is_ascii() && !c.is_control())
        .take(64)
        .collect();
    let lut_explanation = if lut_explanation.is_empty() {
        format!("Quantitative map ({ucum_meaning})")
    } else {
        lut_explanation
    };
    Ok(DerivedOutputMode::QuantitativeMap {
        series_description: out_spec.series_description.clone(),
        image_type: image_type.to_string(),
        derivation_description,
        rescale_type,
        lut_label,
        lut_explanation,
        ucum_code,
        ucum_meaning,
        fixed_rescale,
        window: None,
    })
}

fn ucum_display_metadata(ucum: &str) -> (String, String, String) {
    match ucum {
        "mm" => ("MM".to_string(), "mm".to_string(), "millimeter".to_string()),
        "ms" => (
            "MS".to_string(),
            "ms".to_string(),
            "millisecond".to_string(),
        ),
        "s" => ("S".to_string(), "s".to_string(), "second".to_string()),
        "s-1" => (
            "S-1".to_string(),
            "s-1".to_string(),
            "per second".to_string(),
        ),
        "Hz" => ("HZ".to_string(), "Hz".to_string(), "Hertz".to_string()),
        "1" => ("RATIO".to_string(), "1".to_string(), "unity".to_string()),
        "%" => ("PCT".to_string(), "%".to_string(), "percent".to_string()),
        "mm2/s" => (
            "MM2/S".to_string(),
            "mm2/s".to_string(),
            "square millimeter per second".to_string(),
        ),
        "10*-3.mm2/s" => (
            "10-3MM2/S".to_string(),
            "10*-3.mm2/s".to_string(),
            "10^-3 square millimeter per second".to_string(),
        ),
        "10*-6" | "[ppm]" => (
            "PPM".to_string(),
            ucum.to_string(),
            "parts per million".to_string(),
        ),
        "cm/s" => (
            "CM/S".to_string(),
            "cm/s".to_string(),
            "centimeter per second".to_string(),
        ),
        "mg/g" => (
            "MG/G".to_string(),
            "mg/g".to_string(),
            "milligram per gram".to_string(),
        ),
        other => {
            let code = other.to_string();
            (code.clone(), code.clone(), code)
        }
    }
}

fn verify_3d_output_grid_against_4d_input(
    input: &NiftiVolume4d,
    output: &NiftiVolume,
    app_id: &str,
) -> Result<()> {
    const EXACT_AFFINE_TOLERANCE_MM: f64 = 1e-3;
    let (inx, iny, inz, _) = input.shape();
    let (onx, ony, onz) = output.shape();
    matches_exact_input_grid(
        [inx, iny, inz],
        [onx, ony, onz],
        input.affine_ras_mm(),
        output.affine_ras_mm(),
        EXACT_AFFINE_TOLERANCE_MM,
    )
    .map_err(|detail| {
        anyhow::anyhow!("app '{app_id}' 3D-from-4D-DWI exact-input grid check failed: {detail}")
    })
}

fn verify_4d_output_grid_against_input(
    input: &NiftiVolume4d,
    output: &NiftiVolume4d,
    app_id: &str,
) -> Result<()> {
    const EXACT_AFFINE_TOLERANCE_MM: f64 = 1e-3;
    let (inx, iny, inz, int) = input.shape();
    let (onx, ony, onz, ont) = output.shape();
    if int != ont {
        bail!(
            "app '{app_id}' 4D DWI output volume count ({ont}) disagrees with input volume count ({int})"
        );
    }
    matches_exact_input_grid(
        [inx, iny, inz],
        [onx, ony, onz],
        input.affine_ras_mm(),
        output.affine_ras_mm(),
        EXACT_AFFINE_TOLERANCE_MM,
    )
    .map_err(|detail| {
        anyhow::anyhow!("app '{app_id}' 4D DWI exact-input grid check failed: {detail}")
    })
}

fn find_and_parse_bval(
    nifti_dir: &Path,
    input_nifti: &Path,
    expected_volumes: usize,
) -> Result<(PathBuf, Vec<f64>)> {
    let fname = input_nifti
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| {
            anyhow::anyhow!("non-UTF8 input NIfTI filename: {}", input_nifti.display())
        })?;
    let stem = strip_nifti_extension(fname);
    let candidate = nifti_dir.join(format!("{stem}.bval"));
    let meta = fs::symlink_metadata(&candidate).with_context(|| {
        format!(
            "missing required dcm2niix .bval sidecar '{}' beside 4D DWI input '{}'",
            candidate.display(),
            input_nifti.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(
            "refusing non-regular or symlinked .bval sidecar: {}",
            candidate.display()
        );
    }
    let raw = fs::read_to_string(&candidate)
        .with_context(|| format!("reading .bval sidecar {}", candidate.display()))?;
    let mut bvals = Vec::new();
    for tok in raw.split_whitespace() {
        let v: f64 = tok.parse().with_context(|| {
            format!(
                "invalid non-numeric b-value token '{tok}' in {}",
                candidate.display()
            )
        })?;
        if !v.is_finite() || v < 0.0 {
            bail!(
                "invalid b-value {v} in {} (must be finite and >= 0)",
                candidate.display()
            );
        }
        bvals.push(v);
    }
    if bvals.len() != expected_volumes {
        bail!(
            ".bval sidecar '{}' contains {} value(s), expected {} matching 4D NIfTI volume count",
            candidate.display(),
            bvals.len(),
            expected_volumes
        );
    }
    Ok((candidate, bvals))
}

fn find_and_parse_optional_bvec(
    nifti_dir: &Path,
    input_nifti: &Path,
    expected_volumes: usize,
) -> Result<Option<Vec<[f64; 3]>>> {
    let fname = input_nifti
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| {
            anyhow::anyhow!("non-UTF8 input NIfTI filename: {}", input_nifti.display())
        })?;
    let stem = strip_nifti_extension(fname);
    let candidate = nifti_dir.join(format!("{stem}.bvec"));
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("inspecting .bvec sidecar '{}'", candidate.display()));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(
            "refusing non-regular or symlinked .bvec sidecar: {}",
            candidate.display()
        );
    }
    let raw = fs::read_to_string(&candidate)
        .with_context(|| format!("reading .bvec sidecar {}", candidate.display()))?;
    let rows: Vec<Vec<f64>> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.split_whitespace()
                .map(|tok| {
                    let v: f64 = tok.parse().with_context(|| {
                        format!(
                            "invalid non-numeric bvec token '{tok}' in {}",
                            candidate.display()
                        )
                    })?;
                    if !v.is_finite() {
                        bail!("non-finite bvec value in {}", candidate.display());
                    }
                    Ok(v)
                })
                .collect::<Result<Vec<f64>>>()
        })
        .collect::<Result<Vec<Vec<f64>>>>()?;
    if rows.len() != 3 || rows.iter().any(|r| r.len() != expected_volumes) {
        bail!(
            ".bvec sidecar '{}' must have 3 rows of {} finite values each",
            candidate.display(),
            expected_volumes
        );
    }
    let [r0, r1, r2]: [Vec<f64>; 3] = rows.try_into().map_err(|_| {
        anyhow::anyhow!(
            ".bvec sidecar '{}' must contain exactly 3 rows",
            candidate.display()
        )
    })?;
    let out = r0
        .into_iter()
        .zip(r1)
        .zip(r2)
        .map(|((x, y), z)| [x, y, z])
        .collect();
    Ok(Some(out))
}

fn matches_exact_input_grid(
    in_dims: [usize; 3],
    out_dims: [usize; 3],
    in_aff: [[f64; 4]; 4],
    out_aff: [[f64; 4]; 4],
    tol_mm: f64,
) -> std::result::Result<(), String> {
    if in_dims != out_dims {
        return Err(format!(
            "output shape {out_dims:?} disagrees with dcm2niix input shape {in_dims:?}"
        ));
    }
    for r in 0..4 {
        for c in 0..4 {
            if (in_aff[r][c] - out_aff[r][c]).abs() > tol_mm {
                return Err(format!(
                    "output affine mismatch at [{r}][{c}] (input={}, output={})",
                    in_aff[r][c], out_aff[r][c]
                ));
            }
        }
    }
    Ok(())
}

fn matches_resample_1mm_grid(
    in_dims: [usize; 3],
    out_dims: [usize; 3],
    in_aff: [[f64; 4]; 4],
    out_aff: [[f64; 4]; 4],
    tol_mm: f64,
) -> std::result::Result<(), String> {
    // Exact SynthSR / SynthSeg `resample_1mm` transform (`exes/{synthsr,synthseg}/src/volume.rs`):
    // preserves all 3 input voxel axis directions (including any dcm2niix row-order flip),
    // scales each column to 1 mm, shifts origin by half-voxel alignment, and matches output dims.
    let factors: [f64; 3] =
        std::array::from_fn(|a| norm([in_aff[0][a], in_aff[1][a], in_aff[2][a]]));
    if factors.iter().any(|&f| !f.is_finite() || f <= 0.0) {
        return Err("input NIfTI affine has degenerate voxel spacing".to_string());
    }
    let expected_dims: [usize; 3] = std::array::from_fn(|a| {
        let f = factors[a];
        let start = -(f - 1.0) / (2.0 * f);
        let step = 1.0 / f;
        (((start + step * (in_dims[a] as f64 * f).ceil()) - start) / step).ceil() as usize
    });
    if out_dims != expected_dims {
        return Err(format!(
            "output shape {out_dims:?} disagrees with expected 1 mm resampled shape {expected_dims:?} from input shape {in_dims:?}"
        ));
    }
    let mut expected_aff = in_aff;
    for row in expected_aff.iter_mut().take(3) {
        for a in 0..3 {
            row[a] /= factors[a];
        }
        row[3] -= (0..3)
            .map(|a| row[a] * 0.5 * (factors[a] - 1.0))
            .sum::<f64>();
    }
    for r in 0..4 {
        for c in 0..4 {
            if (expected_aff[r][c] - out_aff[r][c]).abs() > tol_mm {
                return Err(format!(
                    "output affine disagrees with expected 1 mm resampled affine at [{r}][{c}] (expected={}, got={})",
                    expected_aff[r][c], out_aff[r][c]
                ));
            }
        }
    }
    Ok(())
}

fn matches_edge_aligned_grid(
    in_dims: [usize; 3],
    out_dims: [usize; 3],
    in_aff: [[f64; 4]; 4],
    out_aff: [[f64; 4]; 4],
    tol_mm: f64,
) -> std::result::Result<(), String> {
    // Exact FLAMeS `networkResolutionGrid` relation (`packages/white-matter-lesions/src/pipeline.js`):
    // accepts exact input grid (scale=1) or edge-aligned downsampling preserving all 3 input axis
    // directions and exact physical FOV.
    if out_dims.contains(&0) {
        return Err(format!("output NIfTI has zero dimension {out_dims:?}"));
    }
    let scale: [f64; 3] = std::array::from_fn(|a| (in_dims[a] as f64) / (out_dims[a] as f64));
    let mut expected_aff = in_aff;
    for r in 0..3 {
        let origin_shift: f64 = (0..3).map(|a| in_aff[r][a] * (scale[a] - 1.0) * 0.5).sum();
        for a in 0..3 {
            expected_aff[r][a] = in_aff[r][a] * scale[a];
        }
        expected_aff[r][3] = in_aff[r][3] + origin_shift;
    }
    for r in 0..4 {
        for c in 0..4 {
            if (expected_aff[r][c] - out_aff[r][c]).abs() > tol_mm {
                return Err(format!(
                    "output affine disagrees with edge-aligned input grid at [{r}][{c}] (expected={}, got={})",
                    expected_aff[r][c], out_aff[r][c]
                ));
            }
        }
    }
    Ok(())
}

fn verify_output_grid_against_input(
    input: &NiftiVolume,
    output: &NiftiVolume,
    webapp: &WebappPipelineSpec,
    app_id: &str,
) -> Result<()> {
    const EXACT_AFFINE_TOLERANCE_MM: f64 = 1e-3;
    const RESAMPLED_AFFINE_TOLERANCE_MM: f64 = 1e-2;
    let in_dims = [input.shape().0, input.shape().1, input.shape().2];
    let out_dims = [output.shape().0, output.shape().1, output.shape().2];
    let in_aff = input.affine_ras_mm();
    let out_aff = output.affine_ras_mm();

    match webapp.grid_check {
        WebappGridCheck::ExactInput => {
            matches_exact_input_grid(in_dims, out_dims, in_aff, out_aff, EXACT_AFFINE_TOLERANCE_MM)
                .map_err(|detail| {
                    anyhow::anyhow!("app '{app_id}' exact-input grid check failed: {detail}")
                })
        }
        WebappGridCheck::Resample1mm => matches_resample_1mm_grid(
            in_dims,
            out_dims,
            in_aff,
            out_aff,
            RESAMPLED_AFFINE_TOLERANCE_MM,
        )
        .map_err(|detail| {
            anyhow::anyhow!(
                "app '{app_id}' resample-1mm grid check failed: {detail}; refusing shifted or reflected output"
            )
        }),
        WebappGridCheck::Resample1mmOrInput => {
            if matches_exact_input_grid(
                in_dims,
                out_dims,
                in_aff,
                out_aff,
                EXACT_AFFINE_TOLERANCE_MM,
            )
            .is_ok()
            {
                return Ok(());
            }
            matches_resample_1mm_grid(
                in_dims,
                out_dims,
                in_aff,
                out_aff,
                RESAMPLED_AFFINE_TOLERANCE_MM,
            )
            .map_err(|detail| {
                anyhow::anyhow!(
                    "app '{app_id}' resample-1mm-or-input grid check failed: {detail}; refusing shifted or reflected output"
                )
            })
        }
        WebappGridCheck::EdgeAligned => matches_edge_aligned_grid(
            in_dims,
            out_dims,
            in_aff,
            out_aff,
            RESAMPLED_AFFINE_TOLERANCE_MM,
        )
        .map_err(|detail| {
            anyhow::anyhow!(
                "app '{app_id}' edge-aligned grid check failed: {detail}; refusing shifted or reflected output"
            )
        }),
        WebappGridCheck::None => {
            if out_dims.contains(&0) {
                anyhow::bail!("app '{app_id}' output NIfTI has zero dimension {out_dims:?}");
            }
            if !out_aff.iter().flatten().all(|v| v.is_finite()) {
                anyhow::bail!("app '{app_id}' output NIfTI affine contains non-finite values");
            }
            for a in 0..3 {
                let spacing = norm([out_aff[0][a], out_aff[1][a], out_aff[2][a]]);
                if !spacing.is_finite() || spacing <= 1e-4 {
                    anyhow::bail!(
                        "app '{app_id}' output NIfTI affine has degenerate voxel spacing on axis {a} ({spacing})"
                    );
                }
            }
            Ok(())
        }
    }
}

fn find_single_nifti(dir: &Path) -> Result<PathBuf> {
    let dir_meta =
        fs::symlink_metadata(dir).with_context(|| format!("inspecting {}", dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        bail!(
            "refusing non-directory or symlinked NIfTI staging directory: {}",
            dir.display()
        );
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("inspecting {}", path.display()))?;
        if meta.file_type().is_symlink() {
            bail!(
                "refusing symbolic link in NIfTI directory: {}",
                path.display()
            );
        }
        if meta.is_file() && is_nifti_path(&path) {
            found.push(path);
        }
    }
    found.sort();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!(
            "dcm2niix produced no NIfTI (.nii/.nii.gz) output under {}",
            dir.display()
        ),
        n => {
            let names: Vec<String> = found
                .iter()
                .filter_map(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                .collect();
            bail!(
                "expected 1 NIfTI volume from dcm2niix under {}; found {n}: {:?}",
                dir.display(),
                names
            )
        }
    }
}

fn strip_nifti_extension(filename: &str) -> &str {
    strip_nifti_extension_ci(filename).unwrap_or(filename)
}

/// Deterministic BIDS derivative filename matching `@neurodesk/webapp-components/file-io/bids-derivatives.js`:
/// - `input.nii.gz`, `desc = "n4"` -> `input_desc-n4.nii.gz`
/// - `input_e1.nii.gz`, `desc = "n4"` -> `input_desc-n4_e1.nii.gz`
fn bids_derivative_nifti_filename(input_filename: &str, desc: &str) -> String {
    let base = strip_nifti_extension(input_filename);
    let (stem, suffix) = match base.rsplit_once('_') {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (head, tail)
        }
        _ => (base, ""),
    };
    let cleaned_stem: String = stem
        .split('_')
        .filter(|ent| !ent.starts_with("desc-"))
        .collect::<Vec<_>>()
        .join("_");
    let effective_stem = if cleaned_stem.is_empty() {
        stem
    } else {
        cleaned_stem.as_str()
    };
    if suffix.is_empty() {
        format!("{effective_stem}_desc-{desc}.nii.gz")
    } else {
        format!("{effective_stem}_desc-{desc}_{suffix}.nii.gz")
    }
}

fn load_webapp_report_artifacts(
    report_path: &Path,
    output_dir: &Path,
) -> Result<BTreeMap<String, PathBuf>> {
    let raw = fs::read_to_string(report_path)
        .with_context(|| format!("reading CLI --report JSON {}", report_path.display()))?;
    let parsed: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing CLI --report JSON {}", report_path.display()))?;
    let artifacts = match (
        parsed.get("artifacts").and_then(|v| v.as_array()),
        parsed.get("outputs").and_then(|v| v.as_array()),
    ) {
        (Some(a), Some(o)) if a.is_empty() && !o.is_empty() => o,
        (Some(a), _) => a,
        (None, Some(o)) => o,
        (None, None) => bail!(
            "CLI --report JSON {} missing 'artifacts' (or 'outputs') array",
            report_path.display()
        ),
    };
    let canonical_out_dir = fs::canonicalize(output_dir)
        .with_context(|| format!("canonicalizing webapp output dir {}", output_dir.display()))?;
    let mut by_role = BTreeMap::new();
    for item in artifacts {
        let Some(role) = item.get("role").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(raw_path) = item.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        let p = PathBuf::from(raw_path);
        let candidate = if p.is_absolute() {
            p
        } else {
            output_dir.join(p)
        };
        let meta = fs::symlink_metadata(&candidate).with_context(|| {
            format!(
                "CLI --report artifact for role '{role}' missing: {}",
                candidate.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            bail!(
                "CLI --report artifact for role '{role}' is symlinked, non-regular, or empty: {}",
                candidate.display()
            );
        }
        let canonical = fs::canonicalize(&candidate).with_context(|| {
            format!(
                "canonicalizing CLI --report artifact for role '{role}': {}",
                candidate.display()
            )
        })?;
        if !canonical.starts_with(&canonical_out_dir) {
            bail!(
                "CLI --report artifact for role '{role}' escapes output directory: {}",
                canonical.display()
            );
        }
        by_role.insert(role.to_string(), canonical);
    }
    Ok(by_role)
}

fn resolve_webapp_output_nifti(
    input_nifti: &Path,
    output_dir: &Path,
    spec: &WebappOutputSpec,
    resolved_options: &BTreeMap<String, String>,
    report_artifacts: Option<&BTreeMap<String, PathBuf>>,
) -> Result<PathBuf> {
    if let WebappOutputSpec::ReportRole { role, .. } = spec {
        let map = report_artifacts.ok_or_else(|| {
            anyhow::anyhow!(
                "output selector 'report-role' ('{role}') requires CLI --report JSON output"
            )
        })?;
        let candidate = map.get(role).ok_or_else(|| {
            anyhow::anyhow!(
                "CLI --report JSON did not include expected artifact role '{role}' (available: {:?})",
                map.keys().collect::<Vec<_>>()
            )
        })?;
        return Ok(candidate.clone());
    }
    let input_name = input_nifti
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| {
            anyhow::anyhow!("invalid input NIfTI filename: {}", input_nifti.display())
        })?;
    let expected_name = match spec {
        WebappOutputSpec::File { filename } | WebappOutputSpec::DirectoryExact { filename } => {
            filename.clone()
        }
        WebappOutputSpec::DirectoryStemSuffix { suffix } => {
            format!("{}{suffix}", strip_nifti_extension(input_name))
        }
        WebappOutputSpec::DirectoryStemOptionSuffix {
            option,
            suffix,
            extension,
        } => {
            let opt_val = resolved_options.get(option).ok_or_else(|| {
                anyhow::anyhow!(
                    "resolved options missing '{option}' required to locate webapp output NIfTI"
                )
            })?;
            format!(
                "{}_{opt_val}{suffix}{extension}",
                strip_nifti_extension(input_name)
            )
        }
        WebappOutputSpec::DirectoryBidsDerivative { desc } => {
            bids_derivative_nifti_filename(input_name, desc)
        }
        WebappOutputSpec::ReportRole { role, .. } => {
            bail!("unexpected report-role '{role}' in filename selector path")
        }
    };
    if !is_safe_nifti_filename(&expected_name) {
        bail!(
            "refusing unsafe resolved webapp output filename '{expected_name}' (from input '{}')",
            input_name
        );
    }

    let candidate = output_dir.join(&expected_name);
    let meta = fs::symlink_metadata(&candidate).with_context(|| {
        format!(
            "expected webapp output NIfTI '{}' not found under {}",
            expected_name,
            output_dir.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        bail!(
            "refusing symbolic link for webapp output: {}",
            candidate.display()
        );
    }
    if !meta.is_file() || meta.len() == 0 {
        bail!(
            "webapp output {} is missing or empty ({} bytes)",
            candidate.display(),
            meta.len()
        );
    }
    Ok(candidate)
}

fn is_nifti_path(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| strip_nifti_extension_ci(name).is_some())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use dicom::core::{DataElement, PrimitiveValue, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
    use pride_core::args::JobInvocation;
    use pride_core::manifest::{AppManifest, PinnedAsset};
    use pride_core::paths::PrideEnvironment;
    use pride_dicom::probe::probe_directory;
    use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

    use super::*;

    fn write_mr_slice(
        path: &Path,
        study: &str,
        series: &str,
        frame_uid: &str,
        sop: &str,
        z: f64,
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
        put(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop);
        put(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study);
        put(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series);
        put(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, frame_uid);
        put(&mut obj, tags::MODALITY, VR::CS, "MR");
        put(&mut obj, tags::PATIENT_ID, VR::LO, "SS_PAT");
        put(&mut obj, tags::PATIENT_NAME, VR::PN, "SS^TEST");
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
            &format!("0\\0\\{z}"),
        );
        put(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put(&mut obj, tags::PIXEL_SPACING, VR::DS, "1.0\\1.0");
        put(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2.0");
        put(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
        put(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
        put(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
        put(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
        put(&mut obj, tags::REPETITION_TIME, VR::DS, "8.0");
        put(&mut obj, tags::ECHO_TIME, VR::DS, "3.5");
        put(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1");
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

    fn write_t1w_slice(path: &Path, study: &str, series: &str, frame_uid: &str, sop: &str, z: f64) {
        write_mr_slice(path, study, series, frame_uid, sop, z, "3D_T1w");
    }

    fn write_mock_dcm2niix(path: &Path, src_nii: &Path, expected_p_flag: &str) {
        fs::write(
            path,
            format!(
                "#!/bin/sh\nset -eu\n[ \"$1\" = \"-g\" ]\n[ \"$2\" = \"i\" ]\n[ \"$3\" = \"-z\" ]\n[ \"$4\" = \"i\" ]\n[ \"$5\" = \"-p\" ]\n[ \"$6\" = \"{expected_p_flag}\" ]\n[ \"$7\" = \"-o\" ]\ncp \"{}\" \"$8/input.nii.gz\"\n",
                src_nii.display()
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_nifti(path: &Path, shape: (usize, usize, usize), srow_z: f32, shift_x: f32, val: f32) {
        let header = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, shift_x],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, srow_z, 0.0],
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(path)
            .reference_header(&header)
            .write_nifti(&ndarray::Array3::from_elem(shape, val))
            .unwrap();
    }

    fn load_test_manifest(app: &str, cli_id: &str, cli_rel: &str) -> AppManifest {
        let mut m = AppManifest::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("test-fixtures/webapp-manifests/{app}.toml")),
        )
        .unwrap();
        m.assets = vec![
            PinnedAsset {
                id: cli_id.to_string(),
                relative_path: cli_rel.to_string(),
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
        m
    }

    #[test]
    fn bids_derivative_filename_matches_neurodesk_webapp_components() {
        assert_eq!(
            bids_derivative_nifti_filename("input.nii.gz", "n4"),
            "input_desc-n4.nii.gz"
        );
        assert_eq!(
            bids_derivative_nifti_filename("input_e1.nii.gz", "n4"),
            "input_desc-n4_e1.nii.gz"
        );
        assert_eq!(
            bids_derivative_nifti_filename("sub-01_desc-old_T1w.nii.gz", "n4"),
            "sub-01_desc-n4_T1w.nii.gz"
        );
    }

    #[test]
    fn synthseg_webapp_forwards_mode_scrubs_env_and_publishes_labels() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        let input_root = temp.path().join("input");
        let output_root = temp.path().join("output");
        fs::create_dir_all(bundle.join("synthseg")).unwrap();
        fs::create_dir_all(&input_root).unwrap();
        fs::create_dir_all(&output_root).unwrap();

        let template_nii = bundle.join("template.nii.gz");
        write_nifti(&template_nii, (2, 2, 2), 2.0, 0.0, 17.0);

        let dcm2niix = bundle.join("dcm2niix");
        write_mock_dcm2niix(&dcm2niix, &template_nii, "y");

        let synthseg = bundle.join("synthseg").join("synthseg");
        fs::write(
            &synthseg,
            format!(
                "#!/bin/sh\nset -eu\n[ -z \"${{NODE_OPTIONS:-}}\" ] && [ \"${{ORT_DISABLE_TELEMETRY:-}}\" = \"1\" ]\n[ -f \"$1\" ] && [ -d \"$2\" ] && [ \"$3\" = \"--no-ct\" ] && [ \"$4\" = \"--offline\" ] && [ \"$5\" = \"--mode\" ] && [ \"$6\" = \"default\" ]\ncp \"{}\" \"$2/input_synthseg.nii.gz\"\n",
                template_nii.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&synthseg, fs::Permissions::from_mode(0o755)).unwrap();

        let env = PrideEnvironment {
            input_root,
            output_root,
            exporter: dcm2niix,
        };
        let workspace =
            pride_core::paths::JobWorkspace::prepare(&env, "job-ss-1", "synthseg-work").unwrap();
        let export_dir = workspace.input_dir.join("DICOM_0001");
        fs::create_dir_all(&export_dir).unwrap();
        write_t1w_slice(
            &export_dir.join("t0.dcm"),
            "2.25.8001",
            "2.25.8002",
            "2.25.8003",
            "2.25.8010",
            0.0,
        );
        write_t1w_slice(
            &export_dir.join("t1.dcm"),
            "2.25.8001",
            "2.25.8002",
            "2.25.8003",
            "2.25.8011",
            2.0,
        );

        let (catalog, probe_report) = probe_directory(&export_dir, false).unwrap();
        let invocation =
            JobInvocation::parse("job-ss-1", "2.25.8002", &["mode=default".to_string()]).unwrap();
        let manifest = load_test_manifest("synthseg", "synthseg-cli", "synthseg/synthseg.exe");
        let opts = manifest.resolve_options(&invocation).unwrap();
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

        let outcome = run(&ctx).unwrap();
        assert_eq!(outcome.published.len(), 2);
        assert_eq!(
            outcome.metrics.get("in_bounds_fraction"),
            Some(&serde_json::json!(1.0))
        );
        let out0 = open_file(&outcome.published[0]).unwrap();
        let pixels = out0.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        assert_eq!(u16::from_le_bytes([pixels[0], pixels[1]]), 17);

        // Also verify SynthSeg's non-integral-spacing 1 mm resampled output (e.g. 21 slices at
        // 3.05 mm -> 65 slices at 1.0 mm with origin shift -(3.05 - 1.0)/2 = -1.025 mm) passes
        // `resample-1mm-or-input`, while a shifted output fails closed.
        let in_non_int = NiftiVolume::from_array(
            ndarray::Array3::from_elem((2, 2, 21), 100.0),
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 3.05, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let out_1mm = NiftiVolume::from_array(
            ndarray::Array3::from_elem((2, 2, 65), 17.0),
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, -1.025],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let ss_webapp = manifest.webapp.as_ref().unwrap();
        verify_output_grid_against_input(&in_non_int, &out_1mm, ss_webapp, "synthseg").unwrap();
        let out_1mm_shifted = NiftiVolume::from_array(
            ndarray::Array3::from_elem((2, 2, 65), 17.0),
            [
                [-1.0, 0.0, 0.0, 0.5],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, -1.025],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        assert!(verify_output_grid_against_input(
            &in_non_int,
            &out_1mm_shifted,
            ss_webapp,
            "synthseg"
        )
        .is_err());
    }

    #[test]
    fn synthsr_flames_and_n4_webapp_contracts_and_guards() {
        // 1. SynthSR: 1 mm isotropic NiftiGrid IntensityImage preserves source FoR on exact
        //    resample_1mm output (including dcm2niix row-flipped input!), while rejecting any
        //    translation, partial shift, far shift, or centered L/R-mirrored reflection.
        for (case, src_row_flip, shape, srow_x, srow_z, should_pass) in [
            (
                "sr-ok",
                false,
                (2, 2, 4),
                [-1.0_f32, 0.0, 0.0, 0.0],
                [0.0_f32, 0.0, 1.0, -0.5],
                true,
            ),
            (
                "sr-ok-row-flip",
                true,
                (2, 2, 4),
                [-1.0_f32, 0.0, 0.0, 0.0],
                [0.0_f32, 0.0, 1.0, -0.5],
                true,
            ),
            (
                "sr-small-shift",
                false,
                (2, 2, 4),
                [-1.0_f32, 0.0, 0.0, 0.25],
                [0.0_f32, 0.0, 1.0, -0.5],
                false,
            ),
            (
                "sr-partial-shift",
                false,
                (4, 2, 4),
                [-1.0_f32, 0.0, 0.0, 2.0],
                [0.0_f32, 0.0, 1.0, -0.5],
                false,
            ),
            (
                "sr-shifted",
                false,
                (2, 2, 4),
                [-1.0_f32, 0.0, 0.0, 500.0],
                [0.0_f32, 0.0, 1.0, -0.5],
                false,
            ),
            (
                "sr-mirrored",
                false,
                (2, 2, 4),
                [1.0_f32, 0.0, 0.0, -1.0],
                [0.0_f32, 0.0, 1.0, -0.5],
                false,
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("synthsr")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_y = if src_row_flip {
                [0.0_f32, 1.0, 0.0, -1.0]
            } else {
                [0.0_f32, -1.0, 0.0, 0.0]
            };
            let src_nii = bundle.join("src.nii.gz");
            let src_hdr = nifti::NiftiHeader {
                sform_code: 1,
                srow_x: [-1.0, 0.0, 0.0, 0.0],
                srow_y: src_y,
                srow_z: [0.0, 0.0, 2.0, 0.0],
                ..Default::default()
            };
            nifti::writer::WriterOptions::new(&src_nii)
                .reference_header(&src_hdr)
                .write_nifti(&ndarray::Array3::from_elem((2, 2, 2), 100.0_f32))
                .unwrap();

            let sr_nii = bundle.join("sr.nii.gz");
            let sr_hdr = nifti::NiftiHeader {
                sform_code: 1,
                srow_x,
                srow_y: src_y,
                srow_z,
                ..Default::default()
            };
            nifti::writer::WriterOptions::new(&sr_nii)
                .reference_header(&sr_hdr)
                .write_nifti(&ndarray::Array3::from_elem(shape, 150.0_f32))
                .unwrap();

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "n");

            let synthsr = bundle.join("synthsr").join("synthsr");
            fs::write(&synthsr, format!("#!/bin/sh\nset -eu\n[ \"$3\" = \"--device\" ] && [ \"$4\" = \"cpu\" ]\ncp \"{}\" \"$2\"\n", sr_nii.display())).unwrap();
            fs::set_permissions(&synthsr, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws = pride_core::paths::JobWorkspace::prepare(&env, case, "synthsr-work").unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.8201",
                "2.25.8202",
                "2.25.8203",
                "2.25.8210",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.8201",
                "2.25.8202",
                "2.25.8203",
                "2.25.8211",
                2.0,
            );
            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse(case, "2.25.8202", &[]).unwrap();
            let manifest = load_test_manifest("synthsr", "synthsr-cli", "synthsr/synthsr.exe");
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let res = run(&ctx);
            if should_pass {
                let outcome = res.unwrap();
                assert_eq!(outcome.published.len(), 4);
                let out0 = open_file(&outcome.published[0]).unwrap();
                assert_eq!(
                    out0.element(tags::FRAME_OF_REFERENCE_UID)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .trim(),
                    "2.25.8203"
                );
                assert!(out0
                    .element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE)
                    .is_err());
            } else {
                assert!(res.is_err(), "expected {case} to fail closed");
                assert_eq!(fs::read_dir(&ws.output_dir).unwrap().count(), 0);
            }
        }

        // 2. FLAMeS: FLAIR healthy all-zero scan SUCCEEDS; finer-than-network-grid FLAIR whose
        //    CLI emits an edge-aligned downsampled lesion grid SUCCEEDS (resamples onto source
        //    FLAIR slices); shifted or mirrored lesion masks FAIL closed even with >50% overlap;
        //    T1w input is REJECTED by role matcher; NaN invalid label FAILS closed.
        for (case, series_desc, mode_kind, val, should_pass) in [
            ("flames-healthy", "3D_FLAIR", "exact", 0.0_f32, true),
            (
                "flames-finer-flair",
                "3D_FLAIR",
                "downsampled",
                1.0_f32,
                true,
            ),
            ("flames-shifted", "3D_FLAIR", "shifted", 1.0_f32, false),
            ("flames-mirrored", "3D_FLAIR", "mirrored", 1.0_f32, false),
            ("flames-wrong-t1w", "3D_T1w", "exact", 0.0_f32, false),
            ("flames-nan", "3D_FLAIR", "exact", f32::NAN, false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("flames")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            let out_nii = bundle.join("lesions.nii");
            match mode_kind {
                "downsampled" => {
                    // High-res 0.5 x 0.5 x 1.0 mm (4x4x4) FLAIR downsampled edge-aligned by
                    // scale=(2,2,2) to 1.0 x 1.0 x 2.0 mm (2x2x2) matching FLAMeS
                    // `networkResolutionGrid` (origin += in_aff_col * (scale - 1) / 2).
                    let fine_hdr = nifti::NiftiHeader {
                        sform_code: 1,
                        srow_x: [-0.5, 0.0, 0.0, 0.25],
                        srow_y: [0.0, -0.5, 0.0, 0.25],
                        srow_z: [0.0, 0.0, 1.0, -0.5],
                        ..Default::default()
                    };
                    nifti::writer::WriterOptions::new(&src_nii)
                        .reference_header(&fine_hdr)
                        .write_nifti(&ndarray::Array3::from_elem((4, 4, 4), 100.0_f32))
                        .unwrap();
                    write_nifti(&out_nii, (2, 2, 2), 2.0, 0.0, val);
                }
                "shifted" => {
                    write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
                    write_nifti(&out_nii, (2, 2, 2), 2.0, 0.5, val);
                }
                "mirrored" => {
                    write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
                    let mir_hdr = nifti::NiftiHeader {
                        sform_code: 1,
                        srow_x: [1.0, 0.0, 0.0, -1.0],
                        srow_y: [0.0, -1.0, 0.0, 0.0],
                        srow_z: [0.0, 0.0, 2.0, 0.0],
                        ..Default::default()
                    };
                    nifti::writer::WriterOptions::new(&out_nii)
                        .reference_header(&mir_hdr)
                        .write_nifti(&ndarray::Array3::from_elem((2, 2, 2), val))
                        .unwrap();
                }
                _ => {
                    write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
                    write_nifti(&out_nii, (2, 2, 2), 2.0, 0.0, val);
                }
            }

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

            let flames = bundle.join("flames").join("flames");
            fs::write(&flames, format!("#!/bin/sh\nset -eu\n[ \"$3\" = \"--offline\" ] && [ \"$4\" = \"--folds\" ] && [ \"$5\" = \"1\" ]\ncp \"{}\" \"$2/input_lesions.nii\"\n", out_nii.display())).unwrap();
            fs::set_permissions(&flames, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws = pride_core::paths::JobWorkspace::prepare(&env, case, "flames-work").unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_mr_slice(
                &exp.join("t0.dcm"),
                "2.25.8301",
                "2.25.8302",
                "2.25.8303",
                "2.25.8310",
                0.0,
                series_desc,
            );
            write_mr_slice(
                &exp.join("t1.dcm"),
                "2.25.8301",
                "2.25.8302",
                "2.25.8303",
                "2.25.8311",
                2.0,
                series_desc,
            );
            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse(case, "2.25.8302", &[]).unwrap();
            let manifest = load_test_manifest("flames", "flames-cli", "flames/flames.exe");
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let res = run(&ctx);
            if should_pass {
                let outcome = res.unwrap();
                assert_eq!(outcome.published.len(), 2);
                let expected_nz = if val == 0.0 { 0 } else { 8 };
                assert_eq!(
                    outcome.metrics.get("nonzero_voxels"),
                    Some(&serde_json::json!(expected_nz))
                );
            } else {
                assert!(res.is_err());
                assert_eq!(fs::read_dir(&ws.output_dir).unwrap().count(), 0);
            }
        }

        // 3. N4: selects exact BIDS derivative `input_desc-n4.nii.gz`, uses `-p n`, ignores
        //    biasfield/brain_mask, and rejects a shifted affine even when >50% overlaps
        //    (via `require_input_grid = true`).
        for (case, n4_shift_x, should_pass) in
            [("n4-ok", 0.0_f32, true), ("n4-shift", 0.5_f32, false)]
        {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("n4")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let n4_nii = bundle.join("n4_out.nii.gz");
            write_nifti(&n4_nii, (2, 2, 2), 2.0, n4_shift_x, 220.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "n");

            let n4_exe = bundle.join("n4").join("n4");
            fs::write(
                &n4_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ \"$#\" -eq 2 ]\ncp \"{}\" \"$2/input_desc-n4.nii.gz\"\ncp \"{}\" \"$2/input_desc-n4_biasfield.nii.gz\"\ncp \"{}\" \"$2/input_desc-brain_mask.nii.gz\"\n",
                    n4_nii.display(),
                    src_nii.display(),
                    src_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&n4_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws = pride_core::paths::JobWorkspace::prepare(&env, case, "n4-work").unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.8401",
                "2.25.8402",
                "2.25.8403",
                "2.25.8410",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.8401",
                "2.25.8402",
                "2.25.8403",
                "2.25.8411",
                2.0,
            );
            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse(case, "2.25.8402", &[]).unwrap();
            let manifest = load_test_manifest("n4", "n4-cli", "n4/n4.exe");
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let res = run(&ctx);
            if should_pass {
                let outcome = res.unwrap();
                assert_eq!(outcome.published.len(), 2);
            } else {
                assert!(res.is_err());
                assert_eq!(fs::read_dir(&ws.output_dir).unwrap().count(), 0);
            }
        }

        // 4. Detached .hdr/.img (ni1\0 magic) must be rejected by read_confined_single_file.
        let det_dir = tempfile::tempdir().unwrap();
        let fake_hdr = det_dir.path().join("detached.nii");
        let mut hdr_bytes = vec![0_u8; 352];
        hdr_bytes[0..4].copy_from_slice(&348_i32.to_le_bytes());
        hdr_bytes[40..42].copy_from_slice(&3_i16.to_le_bytes());
        hdr_bytes[42..44].copy_from_slice(&2_i16.to_le_bytes());
        hdr_bytes[44..46].copy_from_slice(&2_i16.to_le_bytes());
        hdr_bytes[46..48].copy_from_slice(&2_i16.to_le_bytes());
        hdr_bytes[70..72].copy_from_slice(&16_i16.to_le_bytes());
        hdr_bytes[72..74].copy_from_slice(&32_i16.to_le_bytes());
        hdr_bytes[344..348].copy_from_slice(b"ni1\0");
        fs::write(&fake_hdr, &hdr_bytes).unwrap();
        fs::write(det_dir.path().join("detached.img"), vec![0_u8; 32]).unwrap();
        assert!(NiftiVolume::read_confined_single_file(det_dir.path(), &fake_hdr).is_err());
    }

    #[test]
    fn flames_narrows_flair_hints_audits_role_override_and_emits_voxel_count_comments() {
        let cases = [
            (
                "flames-reject-stir",
                "fluid_sensitive_STIR",
                false,
                0.0_f32,
                false,
            ),
            (
                "flames-reject-t1flair",
                "T1W_FLAIR_AX",
                false,
                0.0_f32,
                false,
            ),
            (
                "flames-accept-darkfluid",
                "AX_DARK_FLUID",
                false,
                0.0_f32,
                true,
            ),
            ("flames-override-zero", "AX_3D_BRAIN", true, 0.0_f32, true),
            ("flames-override-pos", "AX_3D_BRAIN", true, 1.0_f32, true),
        ];

        for (case, desc, allow_any, label_val, should_pass) in cases {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("flames")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let out_nii = bundle.join("lesions.nii");
            write_nifti(&out_nii, (2, 2, 2), 2.0, 0.0, label_val);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

            let flames_exe = bundle.join("flames").join("flames");
            fs::write(
                &flames_exe,
                format!(
                    "#!/bin/sh\nset -eu\ncp \"{}\" \"$2/input_lesions.nii\"\n",
                    out_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&flames_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws = pride_core::paths::JobWorkspace::prepare(&env, case, "flames-work").unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_mr_slice(
                &exp.join("f0.dcm"),
                "2.25.8601",
                "2.25.8602",
                "2.25.8603",
                "2.25.8610",
                0.0,
                desc,
            );
            write_mr_slice(
                &exp.join("f1.dcm"),
                "2.25.8601",
                "2.25.8602",
                "2.25.8603",
                "2.25.8611",
                2.0,
                desc,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let raw_opts: Vec<String> = if allow_any {
                vec!["allow_any_series=true".to_string()]
            } else {
                Vec::new()
            };
            let inv = JobInvocation::parse(case, "2.25.8602", &raw_opts).unwrap();
            let manifest = load_test_manifest("flames", "flames-cli", "flames/flames.exe");
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let res = run(&ctx);
            if should_pass {
                let outcome = res.unwrap();
                assert_eq!(outcome.published.len(), 2);
                assert_eq!(
                    outcome.metrics.get("role_check_overridden"),
                    Some(&serde_json::json!(allow_any))
                );
                let expected_comment = if label_val == 0.0 {
                    "Series-wide: 0 nonzero label voxels in derived mask (all-zero mask)"
                } else {
                    "Series-wide: 8 nonzero label voxels in derived mask"
                };
                for path in &outcome.published {
                    let obj = open_file(path).unwrap();
                    let comment = obj
                        .element(tags::IMAGE_COMMENTS)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .trim()
                        .to_string();
                    assert_eq!(comment, expected_comment, "case={case}");
                    let deriv = obj
                        .element(tags::DERIVATION_DESCRIPTION)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .trim()
                        .to_string();
                    if allow_any {
                        assert!(
                            deriv.contains("[role check overridden: allow_any_series=true]"),
                            "missing override marker in DerivationDescription: {deriv}"
                        );
                    } else {
                        assert!(
                            !deriv.contains("role check overridden"),
                            "unexpected override marker in DerivationDescription: {deriv}"
                        );
                    }
                }
            } else {
                assert!(res.is_err(), "expected case '{case}' to fail");
                assert_eq!(fs::read_dir(&ws.output_dir).unwrap().count(), 0);
            }
        }
    }

    #[test]
    fn brainchop_resolves_option_suffix_and_records_model_in_derivation_description() {
        for model in ["mindmap", "mindmap-fast", "mindsnap"] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("brainchop")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let lbl_nii = bundle.join("labels.nii");
            write_nifti(&lbl_nii, (2, 2, 2), 2.0, 0.0, 7.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

            let bc_exe = bundle.join("brainchop").join("brainchop");
            fs::write(
                &bc_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ \"$3\" = \"--model\" ]\nMODEL=\"$4\"\n[ \"$5\" = \"--offline\" ]\ncp \"{}\" \"$2/input_${{MODEL}}.nii\"\n",
                    lbl_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&bc_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let guid = format!("bc-{model}");
            let ws =
                pride_core::paths::JobWorkspace::prepare(&env, &guid, "brainchop-work").unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("b0.dcm"),
                "2.25.8701",
                "2.25.8702",
                "2.25.8703",
                "2.25.8710",
                0.0,
            );
            write_t1w_slice(
                &exp.join("b1.dcm"),
                "2.25.8701",
                "2.25.8702",
                "2.25.8703",
                "2.25.8711",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv =
                JobInvocation::parse(&guid, "2.25.8702", &[format!("model={model}")]).unwrap();
            let manifest =
                load_test_manifest("brainchop", "brainchop-cli", "brainchop/brainchop.exe");
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 2);
            assert_eq!(
                outcome.metrics.get("option_model"),
                Some(&serde_json::json!(model))
            );
            for path in &outcome.published {
                let obj = open_file(path).unwrap();
                let deriv = obj
                    .element(tags::DERIVATION_DESCRIPTION)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim()
                    .to_string();
                assert!(
                    deriv.contains(&format!("(model={model})")),
                    "DerivationDescription must preserve Brainchop model provenance: {deriv}"
                );
            }
        }
    }

    #[test]
    fn totalsegmentator_supports_fast_and_full_resolutions_and_records_provenance() {
        for res_mode in ["fast", "full"] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("totalsegmentator")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let lbl_nii = bundle.join("labels.nii.gz");
            write_nifti(&lbl_nii, (2, 2, 2), 2.0, 0.0, 5.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

            let ts_exe = bundle.join("totalsegmentator").join("totalsegmentator");
            fs::write(
                &ts_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ \"$3\" = \"--task\" ]\n[ \"$4\" = \"total_mr\" ]\n[ \"$5\" = \"--resolution\" ]\n[ \"$6\" = \"{res_mode}\" ]\n[ \"$7\" = \"--offline\" ]\ncp \"{}\" \"$2/input_totalseg_total_mr.nii.gz\"\nprintf 'label\\tvolume_ml\\n5\\t500.0\\n' > \"$2/input_totalseg_total_mr_stats.tsv\"\n",
                    lbl_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&ts_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let guid = format!("ts-{res_mode}");
            let ws = pride_core::paths::JobWorkspace::prepare(&env, &guid, "totalsegmentator-work")
                .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.8801",
                "2.25.8802",
                "2.25.8803",
                "2.25.8810",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.8801",
                "2.25.8802",
                "2.25.8803",
                "2.25.8811",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse(&guid, "2.25.8802", &[format!("resolution={res_mode}")])
                .unwrap();
            let manifest = load_test_manifest(
                "totalsegmentator",
                "totalsegmentator-cli",
                "totalsegmentator/totalsegmentator.exe",
            );
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 2);
            assert_eq!(
                outcome.metrics.get("option_resolution"),
                Some(&serde_json::json!(res_mode))
            );
            for path in &outcome.published {
                let obj = open_file(path).unwrap();
                let deriv = obj
                    .element(tags::DERIVATION_DESCRIPTION)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim()
                    .to_string();
                assert!(
                    deriv.contains(&format!("task=total_mr, resolution={res_mode}")),
                    "DerivationDescription must preserve TotalSegmentator task/resolution: {deriv}"
                );
            }
        }
    }

    #[test]
    fn degibbs_brain_extraction_dual_output_and_musclemap_pipelines_work_end_to_end() {
        // 1. Brain Extraction dual-output (S01 skull-stripped IntensityImage + S02 binary LabelMap)
        {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("brain-extraction")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 120.0);
            let brain_nii = bundle.join("brain.nii");
            write_nifti(&brain_nii, (2, 2, 2), 2.0, 0.0, 110.0);
            let mask_nii = bundle.join("mask.nii");
            write_nifti(&mask_nii, (2, 2, 2), 2.0, 0.0, 1.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "n");

            let be_exe = bundle.join("brain-extraction").join("brain-extraction");
            fs::write(
                &be_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ \"$3\" = \"--method\" ]\n[ \"$4\" = \"bet\" ]\n[ \"$5\" = \"--offline\" ]\ncp \"{}\" \"$2/input_bet_brain.nii\"\ncp \"{}\" \"$2/input_bet_mask.nii\"\n",
                    brain_nii.display(),
                    mask_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&be_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws =
                pride_core::paths::JobWorkspace::prepare(&env, "be-bet", "brain-extraction-work")
                    .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.9101",
                "2.25.9102",
                "2.25.9103",
                "2.25.9110",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.9101",
                "2.25.9102",
                "2.25.9103",
                "2.25.9111",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv =
                JobInvocation::parse("be-bet", "2.25.9102", &["method=bet".to_string()]).unwrap();
            let manifest = load_test_manifest(
                "brain-extraction",
                "brain-extraction-cli",
                "brain-extraction/brain-extraction.exe",
            );
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 4);
            assert_eq!(outcome.published_series_uids.len(), 2);
            assert_ne!(
                outcome.published_series_uids[0],
                outcome.published_series_uids[1]
            );
            assert_eq!(
                outcome.metrics.get("output_series_count"),
                Some(&serde_json::json!(2))
            );
            assert!(
                outcome
                    .metrics
                    .get("extra_mask_nonzero_voxels")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
                    > 0
            );
            let names: Vec<String> = outcome
                .published
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            assert!(names.contains(&"S01_IM_0001.dcm".to_string()));
            assert!(names.contains(&"S02_IM_0001.dcm".to_string()));
        }

        // 1b. Runtime duplicate-resolved-NIfTI guard: distinct selectors resolving to the same
        // file on disk (e.g. DirectoryExact colliding with DirectoryStemOptionSuffix) must fail
        // before writing or publishing any DICOM.
        {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("brain-extraction")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 120.0);
            let brain_nii = bundle.join("brain.nii");
            write_nifti(&brain_nii, (2, 2, 2), 2.0, 0.0, 110.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "n");
            let be_exe = bundle.join("brain-extraction").join("brain-extraction");
            fs::write(
                &be_exe,
                format!(
                    "#!/bin/sh\nset -eu\ncp \"{}\" \"$2/input_bet_brain.nii\"\n",
                    brain_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&be_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws =
                pride_core::paths::JobWorkspace::prepare(&env, "be-dup", "brain-extraction-work")
                    .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.9151",
                "2.25.9152",
                "2.25.9153",
                "2.25.9160",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.9151",
                "2.25.9152",
                "2.25.9153",
                "2.25.9161",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv =
                JobInvocation::parse("be-dup", "2.25.9152", &["method=bet".to_string()]).unwrap();
            let mut manifest = load_test_manifest(
                "brain-extraction",
                "brain-extraction-cli",
                "brain-extraction/brain-extraction.exe",
            );
            manifest.webapp.as_mut().unwrap().extra_outputs[0].output =
                WebappOutputSpec::DirectoryExact {
                    filename: "input_bet_brain.nii".to_string(),
                };
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let err = run(&ctx).unwrap_err();
            assert!(
                err.to_string().contains("resolved to the same NIfTI file"),
                "expected duplicate resolved NIfTI error, got: {err:#}"
            );
            assert!(fs::read_dir(&ws.output_dir).unwrap().next().is_none());
        }

        // 2. Degibbs (BIDS derivative IntensityImage) & MuscleMap (model option LabelMap)
        for (app_id, cli_id, cli_rel, expected_p_flag, cli_script_body, opt_args) in [
            (
                "degibbs",
                "degibbs-cli",
                "degibbs/degibbs.exe",
                "n",
                "cp \"$SRC_OUT\" \"$2/input_desc-degibbs.nii.gz\"\n",
                Vec::<String>::new(),
            ),
            (
                "musclemap",
                "musclemap-cli",
                "musclemap/musclemap.exe",
                "y",
                "[ \"$3\" = \"--model\" ]\n[ \"$4\" = \"abdomen-v0.0\" ]\n[ \"$5\" = \"--offline\" ]\ncp \"$SRC_OUT\" \"$2/input_segmentation.nii\"\n",
                vec!["model=abdomen-v0.0".to_string()],
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join(app_id)).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let out_nii = bundle.join(if app_id == "degibbs" {
                "out.nii.gz"
            } else {
                "out.nii"
            });
            write_nifti(&out_nii, (2, 2, 2), 2.0, 0.0, 12.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, expected_p_flag);

            let cli_exe = bundle.join(app_id).join(app_id);
            fs::write(
                &cli_exe,
                format!(
                    "#!/bin/sh\nset -eu\nSRC_OUT=\"{}\"\n{cli_script_body}",
                    out_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&cli_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let guid = format!("test-{app_id}");
            let ws =
                pride_core::paths::JobWorkspace::prepare(&env, &guid, &format!("{app_id}-work"))
                    .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.9201",
                "2.25.9202",
                "2.25.9203",
                "2.25.9210",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.9201",
                "2.25.9202",
                "2.25.9203",
                "2.25.9211",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse(&guid, "2.25.9202", &opt_args).unwrap();
            let manifest = load_test_manifest(app_id, cli_id, cli_rel);
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 2);
            assert_eq!(outcome.published_series_uids.len(), 1);
        }
    }

    #[cfg(unix)]
    fn write_enhanced_t1w_stack(
        path: &Path,
        study_uid: &str,
        series_uid: &str,
        for_uid: &str,
        sop_uid: &str,
        z_positions: &[f64],
    ) {
        use dicom::core::value::DataSetSequence;
        use dicom::core::{DataElement, PrimitiveValue, VR};
        use dicom::dictionary_std::{tags, uids};
        use dicom::object::{FileMetaTableBuilder, InMemDicomObject};
        use pride_dicom::ENHANCED_MR_IMAGE_STORAGE;

        let num_frames = z_positions.len();
        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        ));
        obj.put_element(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, sop_uid));
        obj.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            study_uid,
        ));
        obj.put_element(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            series_uid,
        ));
        obj.put_element(DataElement::new(
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            for_uid,
        ));
        obj.put_element(DataElement::new(tags::PATIENT_ID, VR::LO, "ENH-TEST-01"));
        obj.put_element(DataElement::new(tags::MODALITY, VR::CS, "MR"));
        obj.put_element(DataElement::new(
            tags::SERIES_DESCRIPTION,
            VR::LO,
            "T1W_3D_ENHANCED",
        ));
        obj.put_element(DataElement::new(
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
        ));
        obj.put_element(DataElement::new(
            tags::NUMBER_OF_FRAMES,
            VR::IS,
            num_frames.to_string(),
        ));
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
        obj.put_element(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        ));

        let shared_ori = InMemDicomObject::from_element_iter([DataElement::new(
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        )]);
        let shared_pm = InMemDicomObject::from_element_iter([
            DataElement::new(tags::PIXEL_SPACING, VR::DS, "1\\1"),
            DataElement::new(tags::SLICE_THICKNESS, VR::DS, "2"),
        ]);
        let shared_fg = InMemDicomObject::from_element_iter([
            DataElement::new(
                tags::PLANE_ORIENTATION_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared_ori]),
            ),
            DataElement::new(
                tags::PIXEL_MEASURES_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared_pm]),
            ),
        ]);
        obj.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![shared_fg]),
        ));

        let per_frames: Vec<InMemDicomObject> = z_positions
            .iter()
            .enumerate()
            .map(|(idx, &z)| {
                let pos = InMemDicomObject::from_element_iter([DataElement::new(
                    tags::IMAGE_POSITION_PATIENT,
                    VR::DS,
                    format!("0\\0\\{z}"),
                )]);
                let fc = InMemDicomObject::from_element_iter([
                    DataElement::new(tags::STACK_ID, VR::SH, "1"),
                    DataElement::new(
                        tags::IN_STACK_POSITION_NUMBER,
                        VR::UL,
                        PrimitiveValue::from((idx + 1) as u32),
                    ),
                ]);
                InMemDicomObject::from_element_iter([
                    DataElement::new(
                        tags::PLANE_POSITION_SEQUENCE,
                        VR::SQ,
                        DataSetSequence::from(vec![pos]),
                    ),
                    DataElement::new(
                        tags::FRAME_CONTENT_SEQUENCE,
                        VR::SQ,
                        DataSetSequence::from(vec![fc]),
                    ),
                ])
            })
            .collect();
        obj.put_element(DataElement::new(
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(per_frames),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![500_u16; num_frames * 4].into()),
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

    #[cfg(unix)]
    #[test]
    fn tumour_report_and_bison_emit_three_series_with_qc_report_and_enhanced_mr_support() {
        use std::os::unix::fs::PermissionsExt;

        use dicom::core::Tag;
        use dicom::dictionary_std::tags;
        use dicom::object::open_file;
        use pride_core::args::JobInvocation;
        use pride_core::paths::PrideEnvironment;
        use pride_dicom::probe::probe_directory;
        use pride_dicom::{CLASSIC_MR_IMAGE_STORAGE, ENHANCED_MR_IMAGE_STORAGE};

        // 1. Tumour Report: Classic MR -> S01 tumour_mask (all-zero allowed) + S02 brain_mask + S03 QC report.
        for (case_label, tumour_fill) in [("positive", 1.0_f32), ("healthy_zero", 0.0_f32)] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("tumour-report")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let tumour_nii = bundle.join("tumour.nii");
            write_nifti(&tumour_nii, (2, 2, 2), 2.0, 0.0, tumour_fill);
            let brain_nii = bundle.join("brain.nii");
            write_nifti(&brain_nii, (2, 2, 2), 2.0, 0.0, 1.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

            let cli_exe = bundle.join("tumour-report").join("tumour-report");
            fs::write(
                &cli_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ \"$3\" = \"--tumour-type\" ]\n[ \"$4\" = \"meningioma\" ]\n[ \"$5\" = \"--offline\" ]\ncp \"{}\" \"$2/input_tumour_mask.nii\"\ncp \"{}\" \"$2/input_brain_mask.nii\"\n",
                    tumour_nii.display(),
                    brain_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&cli_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let guid = format!("tr-{case_label}");
            let ws = pride_core::paths::JobWorkspace::prepare(&env, &guid, "tumour-report-work")
                .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_t1w_slice(
                &exp.join("t0.dcm"),
                "2.25.9301",
                "2.25.9302",
                "2.25.9303",
                "2.25.9310",
                0.0,
            );
            write_t1w_slice(
                &exp.join("t1.dcm"),
                "2.25.9301",
                "2.25.9302",
                "2.25.9303",
                "2.25.9311",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv =
                JobInvocation::parse(&guid, "2.25.9302", &["tumour_type=meningioma".to_string()])
                    .unwrap();
            let manifest = load_test_manifest(
                "tumour-report",
                "tumour-report-cli",
                "tumour-report/tumour-report.exe",
            );
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            // 2 slices S01 + 2 slices S02 + 1 burned-in QC frame S03 = 5 files across 3 series.
            assert_eq!(outcome.published.len(), 5);
            assert_eq!(outcome.published_series_uids.len(), 3);
            assert_eq!(outcome.metrics["output_series_count"], serde_json::json!(3));
            assert_eq!(
                outcome.metrics["input_storage_kind"],
                serde_json::json!("classic-mr")
            );
            assert_eq!(
                outcome.metrics["qc_source_output"],
                serde_json::json!("tumour_mask")
            );
            let qc_file = ws.output_dir.join("S03_IM_0001.dcm");
            assert!(qc_file.is_file());
            let qc_obj = open_file(&qc_file).unwrap();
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
                qc_obj
                    .element(tags::QUALITY_CONTROL_IMAGE)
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
        }

        // 2. BISON on single-stack 3D Enhanced MR -> Classic MR S01 + S02 + S03 QC report.
        {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bundle");
            let input_root = temp.path().join("in");
            let output_root = temp.path().join("out");
            fs::create_dir_all(bundle.join("bison")).unwrap();
            fs::create_dir_all(&input_root).unwrap();
            fs::create_dir_all(&output_root).unwrap();

            let src_nii = bundle.join("src.nii.gz");
            write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
            let labels_nii = bundle.join("labels.nii.gz");
            write_nifti(&labels_nii, (2, 2, 2), 2.0, 0.0, 3.0);
            let mask_nii = bundle.join("mask.nii.gz");
            write_nifti(&mask_nii, (2, 2, 2), 2.0, 0.0, 1.0);

            let dcm2niix = bundle.join("dcm2niix");
            write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

            let cli_exe = bundle.join("bison").join("bison");
            fs::write(
                &cli_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ \"$1\" = \"--t1\" ]\n[ \"$3\" = \"--output\" ]\n[ \"$5\" = \"--offline\" ]\ncp \"{}\" \"$4/input_bison-labels.nii.gz\"\ncp \"{}\" \"$4/input_bison-mask.nii.gz\"\n",
                    labels_nii.display(),
                    mask_nii.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&cli_exe, fs::Permissions::from_mode(0o755)).unwrap();

            let env = PrideEnvironment {
                input_root,
                output_root,
                exporter: dcm2niix,
            };
            let ws =
                pride_core::paths::JobWorkspace::prepare(&env, "bison-enh", "bison-work").unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            let enh_sop = "2.25.9410";
            write_enhanced_t1w_stack(
                &exp.join("enhanced.dcm"),
                "2.25.9401",
                "2.25.9402",
                "2.25.9403",
                enh_sop,
                &[0.0, 2.0],
            );

            let (cat, rep) = probe_directory(&exp, true).unwrap();
            let inv = JobInvocation::parse("bison-enh", "2.25.9402", &[]).unwrap();
            let manifest = load_test_manifest("bison", "bison-cli", "bison/bison.exe");
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 5);
            assert_eq!(outcome.published_series_uids.len(), 3);
            assert_eq!(
                outcome.metrics["input_storage_kind"],
                serde_json::json!("enhanced-mr")
            );
            let s01_0 = open_file(ws.output_dir.join("S01_IM_0001.dcm")).unwrap();
            assert_eq!(
                s01_0
                    .element(tags::SOP_CLASS_UID)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_end_matches('\0'),
                CLASSIC_MR_IMAGE_STORAGE
            );
            let src_item = s01_0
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
                enh_sop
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

    #[cfg(unix)]
    #[test]
    fn multi_series_bison_supports_single_t1_and_two_series_t1_plus_flair_e2e() {
        use std::os::unix::fs::PermissionsExt;

        use dicom::core::{DataElement, PrimitiveValue, VR};
        use dicom::dictionary_std::{tags, uids};
        use dicom::object::{FileMetaTableBuilder, InMemDicomObject};
        use pride_core::args::JobInvocation;
        use pride_core::paths::PrideEnvironment;
        use pride_dicom::probe::probe_directory;
        use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

        let write_named_slice = |path: &Path,
                                 study: &str,
                                 series: &str,
                                 for_uid: &str,
                                 sop: &str,
                                 desc: &str,
                                 z: f64| {
            let mut obj = InMemDicomObject::new_empty();
            for (tag, vr, val) in [
                (tags::SOP_CLASS_UID, VR::UI, CLASSIC_MR_IMAGE_STORAGE),
                (tags::SOP_INSTANCE_UID, VR::UI, sop),
                (tags::STUDY_INSTANCE_UID, VR::UI, study),
                (tags::SERIES_INSTANCE_UID, VR::UI, series),
                (tags::FRAME_OF_REFERENCE_UID, VR::UI, for_uid),
                (tags::MODALITY, VR::CS, "MR"),
                (tags::PATIENT_ID, VR::LO, "BISON_MULTI"),
                (tags::PATIENT_NAME, VR::PN, "BISON^MULTI"),
                (tags::SERIES_DESCRIPTION, VR::LO, desc),
                (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\M_FFE"),
                (tags::SCANNING_SEQUENCE, VR::CS, "GR"),
                (tags::SEQUENCE_VARIANT, VR::CS, "SP"),
                (tags::SCAN_OPTIONS, VR::CS, ""),
                (tags::MR_ACQUISITION_TYPE, VR::CS, "3D"),
                (tags::REPETITION_TIME, VR::DS, "8.0"),
                (tags::ECHO_TIME, VR::DS, "3.5"),
                (tags::ECHO_TRAIN_LENGTH, VR::IS, "1"),
                (tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
                (tags::PIXEL_SPACING, VR::DS, "1.0\\1.0"),
                (tags::SLICE_THICKNESS, VR::DS, "2.0"),
                (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
                (tags::RESCALE_SLOPE, VR::DS, "1"),
                (tags::RESCALE_INTERCEPT, VR::DS, "0"),
                (tags::RESCALE_TYPE, VR::LO, "US"),
            ] {
                obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
            }
            obj.put_element(DataElement::new(
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                PrimitiveValue::from(format!("0\\0\\{z}")),
            ));
            for (tag, val) in [
                (tags::ROWS, 2_u16),
                (tags::COLUMNS, 2_u16),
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
                PrimitiveValue::U16(vec![500_u16; 4].into()),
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
        };

        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(bundle.join("bison")).unwrap();

        let src_nii = bundle.join("src.nii.gz");
        write_nifti(&src_nii, (2, 2, 2), 2.0, 0.0, 100.0);
        let lbl_nii = bundle.join("lbl.nii.gz");
        write_nifti(&lbl_nii, (2, 2, 2), 2.0, 0.0, 9.0);
        let msk_nii = bundle.join("msk.nii.gz");
        write_nifti(&msk_nii, (2, 2, 2), 2.0, 0.0, 1.0);

        let dcm2niix = bundle.join("dcm2niix");
        write_mock_dcm2niix(&dcm2niix, &src_nii, "y");

        // Mock bison.exe: records whether --flair was passed and emits labels + mask.
        let cli_exe = bundle.join("bison").join("bison.exe");
        let marker = bundle.join("bison-args.txt");
        fs::write(
            &cli_exe,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"{}\"\nOUT=''\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --output) OUT=\"$2\"; shift 2 ;;\n    --t1|--flair) [ -f \"$2\" ]; shift 2 ;;\n    *) shift ;;\n  esac\ndone\ncp \"{}\" \"$OUT/input_bison-labels.nii.gz\"\ncp \"{}\" \"$OUT/input_bison-mask.nii.gz\"\n",
                marker.display(),
                lbl_nii.display(),
                msk_nii.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cli_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = load_test_manifest("bison", "bison-cli", "bison/bison.exe");

        // Case 1: Two-series T1w (without "t1" in description!) + 3D_T2_FLAIR.
        {
            let env = PrideEnvironment {
                input_root: temp.path().join("in2"),
                output_root: temp.path().join("out2"),
                exporter: dcm2niix.clone(),
            };
            fs::create_dir_all(&env.input_root).unwrap();
            fs::create_dir_all(&env.output_root).unwrap();
            let ws = pride_core::paths::JobWorkspace::prepare(&env, "bison-multi", "bison-work")
                .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_named_slice(
                &exp.join("t1_0.dcm"),
                "2.25.9501",
                "2.25.9502",
                "2.25.9503",
                "2.25.9510",
                "3D_MPRAGE_SAG",
                0.0,
            );
            write_named_slice(
                &exp.join("t1_1.dcm"),
                "2.25.9501",
                "2.25.9502",
                "2.25.9503",
                "2.25.9511",
                "3D_MPRAGE_SAG",
                2.0,
            );
            write_named_slice(
                &exp.join("fl_0.dcm"),
                "2.25.9501",
                "2.25.9504",
                "2.25.9503",
                "2.25.9520",
                "3D_T2_FLAIR",
                0.0,
            );
            write_named_slice(
                &exp.join("fl_1.dcm"),
                "2.25.9501",
                "2.25.9504",
                "2.25.9503",
                "2.25.9521",
                "3D_T2_FLAIR",
                2.0,
            );

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse("bison-multi", "2.25.9502,2.25.9504", &[]).unwrap();
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 5);
            assert_eq!(
                outcome.metrics["assigned_roles"],
                serde_json::json!(["t1", "flair"])
            );
            let recorded_args = fs::read_to_string(&marker).unwrap();
            assert!(recorded_args.contains("--t1"));
            assert!(recorded_args.contains("--flair"));
        }

        // Case 2: Single-series FLAIR-only input must FAIL CLOSED (t1 excludes flair).
        {
            let env = PrideEnvironment {
                input_root: temp.path().join("in_bad"),
                output_root: temp.path().join("out_bad"),
                exporter: dcm2niix,
            };
            fs::create_dir_all(&env.input_root).unwrap();
            fs::create_dir_all(&env.output_root).unwrap();
            let ws =
                pride_core::paths::JobWorkspace::prepare(&env, "bison-flair-only", "bison-work")
                    .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_named_slice(
                &exp.join("fl_0.dcm"),
                "2.25.9551",
                "2.25.9552",
                "2.25.9553",
                "2.25.9560",
                "3D_T2_FLAIR",
                0.0,
            );
            write_named_slice(
                &exp.join("fl_1.dcm"),
                "2.25.9551",
                "2.25.9552",
                "2.25.9553",
                "2.25.9561",
                "3D_T2_FLAIR",
                2.0,
            );
            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse("bison-flair-only", "2.25.9552", &[]).unwrap();
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            assert!(run(&ctx).is_err());
            assert_eq!(fs::read_dir(&ws.output_dir).unwrap().count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dwi_4d_dwidenoise_preserves_diffusion_bvals_and_rejects_mismatched_volume_count() {
        use std::os::unix::fs::PermissionsExt;

        use dicom::core::{DataElement, PrimitiveValue, VR};
        use dicom::dictionary_std::{tags, uids};
        use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
        use ndarray::Array4;
        use pride_core::args::JobInvocation;
        use pride_core::paths::PrideEnvironment;
        use pride_dicom::grid::NiftiVolume4d;
        use pride_dicom::probe::probe_directory;
        use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(bundle.join("dwidenoise")).unwrap();

        let affine_ras = [
            [-2.0, 0.0, 0.0, 0.0],
            [0.0, -2.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        // Distinct spatial attenuation pattern per volume so each gradient direction has unique pixels.
        let voxel_intensity = |c: usize, r: usize, k: usize, t: usize| -> u16 {
            let base = match t {
                0 => 900 + c * 60 + r * 40 + k * 80,
                1 => 500 + (3 - c) * 90 + r * 20 + k * 30,
                2 => 500 + c * 25 + (3 - r) * 95 + k * 45,
                _ => 500 + c * 35 + r * 35 + (1 - k) * 140,
            };
            base as u16
        };
        let src_arr = Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
            f32::from(voxel_intensity(c, r, k, t))
        });
        let src_4d_path = bundle.join("dwi_in.nii.gz");
        NiftiVolume4d::write_f32(&src_4d_path, &src_arr, affine_ras).unwrap();

        let denoised_arr = Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
            f32::from(voxel_intensity(c, r, k, t)) * 0.98 + 5.0
        });
        let denoised_4d_path = bundle.join("dwi_out.nii.gz");
        NiftiVolume4d::write_f32(&denoised_4d_path, &denoised_arr, affine_ras).unwrap();

        // Negative case 1: swapped b=1000 volumes (t=1 <-> t=2).
        let swapped_arr = Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
            let src_t = match t {
                1 => 2,
                2 => 1,
                other => other,
            };
            f32::from(voxel_intensity(c, r, k, src_t))
        });
        let swapped_4d_path = bundle.join("dwi_swapped.nii.gz");
        NiftiVolume4d::write_f32(&swapped_4d_path, &swapped_arr, affine_ras).unwrap();

        // Negative case 2: volume t=2 entirely NaN while other volumes are valid.
        let nan_arr = Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
            if t == 2 {
                f32::NAN
            } else {
                f32::from(voxel_intensity(c, r, k, t))
            }
        });
        let nan_4d_path = bundle.join("dwi_nan.nii.gz");
        NiftiVolume4d::write_f32(&nan_4d_path, &nan_arr, affine_ras).unwrap();

        let bad_3vol_arr = Array4::from_shape_fn((4, 4, 2, 3), |(_, _, _, t)| 100.0 + t as f32);
        let bad_3vol_path = bundle.join("dwi_bad3.nii.gz");
        NiftiVolume4d::write_f32(&bad_3vol_path, &bad_3vol_arr, affine_ras).unwrap();

        // FSL .bvec for affine_ras (det > 0 -> x flipped):
        // g_lps = [0,0,0], [1,0,0], [0,1,0], [0,0,1] -> fsl = [0,0,0], [-1,0,0], [0,1,0], [0,0,1].
        let dcm2niix = bundle.join("dcm2niix");
        fs::write(
            &dcm2niix,
            format!(
                "#!/bin/sh\nset -eu\nOUT=''\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) OUT=\"$2\"; shift 2 ;;\n    -g|-z|-p|-b|-f) shift 2 ;;\n    *) shift ;;\n  esac\ndone\ncp \"{}\" \"$OUT/input.nii.gz\"\nprintf '0 1000 1000 1000\\n' > \"$OUT/input.bval\"\nprintf '0 -1 0 0\\n0 0 1 0\\n0 0 0 1\\n' > \"$OUT/input.bvec\"\n",
                src_4d_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&dcm2niix, fs::Permissions::from_mode(0o755)).unwrap();

        let cli_exe = bundle.join("dwidenoise").join("dwidenoise.exe");
        let write_mock_dwidenoise = |out_src: &Path| {
            fs::write(
                &cli_exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ -f \"$1\" ]\n[ -d \"$2\" ]\n[ \"$3\" = \"--bval\" ]\n[ -f \"$4\" ]\ncp \"{}\" \"$2/input_desc-denoised.nii.gz\"\n",
                    out_src.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&cli_exe, fs::Permissions::from_mode(0o755)).unwrap();
        };

        let write_dwi_export = |exp: &Path| {
            let bvals = [0.0_f64, 1000.0, 1000.0, 1000.0];
            let grads = [
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.0, 1.0],
            ];
            let mut inst = 1usize;
            for (t, (&bval, &grad)) in bvals.iter().zip(grads.iter()).enumerate() {
                for (k, &z) in [0.0_f64, 2.0].iter().enumerate() {
                    let sop = format!("2.25.9700.{}.{}", t + 1, k + 1);
                    let mut obj = InMemDicomObject::new_empty();
                    for (tag, vr, val) in [
                        (tags::SOP_CLASS_UID, VR::UI, CLASSIC_MR_IMAGE_STORAGE),
                        (tags::SOP_INSTANCE_UID, VR::UI, sop.as_str()),
                        (tags::STUDY_INSTANCE_UID, VR::UI, "2.25.9701"),
                        (tags::SERIES_INSTANCE_UID, VR::UI, "2.25.9702"),
                        (tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.9703"),
                        (tags::MODALITY, VR::CS, "MR"),
                        (tags::PATIENT_ID, VR::LO, "DWI_01"),
                        (tags::PATIENT_NAME, VR::PN, "DWI^TEST"),
                        (tags::SERIES_DESCRIPTION, VR::LO, "DWI_b1000"),
                        (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\DIFFUSION"),
                        (tags::SCANNING_SEQUENCE, VR::CS, "EP"),
                        (tags::SEQUENCE_VARIANT, VR::CS, "SK"),
                        (tags::SCAN_OPTIONS, VR::CS, ""),
                        (tags::MR_ACQUISITION_TYPE, VR::CS, "2D"),
                        (tags::REPETITION_TIME, VR::DS, "4500"),
                        (tags::ECHO_TIME, VR::DS, "82"),
                        (tags::ECHO_TRAIN_LENGTH, VR::IS, "1"),
                        (tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
                        (tags::PIXEL_SPACING, VR::DS, "2.0\\2.0"),
                        (tags::SLICE_THICKNESS, VR::DS, "2.0"),
                        (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
                        (tags::RESCALE_SLOPE, VR::DS, "1"),
                        (tags::RESCALE_INTERCEPT, VR::DS, "0"),
                        (tags::RESCALE_TYPE, VR::LO, "US"),
                    ] {
                        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
                    }
                    obj.put_element(DataElement::new(
                        tags::IMAGE_POSITION_PATIENT,
                        VR::DS,
                        PrimitiveValue::from(format!("0\\0\\{z}")),
                    ));
                    obj.put_element(DataElement::new(
                        tags::INSTANCE_NUMBER,
                        VR::IS,
                        PrimitiveValue::from(inst.to_string()),
                    ));
                    obj.put_element(DataElement::new(
                        tags::TEMPORAL_POSITION_IDENTIFIER,
                        VR::IS,
                        // Simulate Philips exports that repeat TemporalPositionIdentifier=1 across volumes.
                        PrimitiveValue::from("1"),
                    ));
                    obj.put_element(DataElement::new(
                        tags::DIFFUSION_B_VALUE,
                        VR::FD,
                        PrimitiveValue::from(bval),
                    ));
                    obj.put_element(DataElement::new(
                        tags::DIFFUSION_DIRECTIONALITY,
                        VR::CS,
                        PrimitiveValue::from(if bval == 0.0 { "NONE" } else { "DIRECTIONAL" }),
                    ));
                    obj.put_element(DataElement::new(
                        tags::DIFFUSION_GRADIENT_ORIENTATION,
                        VR::FD,
                        PrimitiveValue::F64(grad.to_vec().into()),
                    ));
                    for (tag, val) in [
                        (tags::ROWS, 4_u16),
                        (tags::COLUMNS, 4_u16),
                        (tags::SAMPLES_PER_PIXEL, 1_u16),
                        (tags::BITS_ALLOCATED, 16_u16),
                        (tags::BITS_STORED, 16_u16),
                        (tags::HIGH_BIT, 15_u16),
                        (tags::PIXEL_REPRESENTATION, 0_u16),
                    ] {
                        obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
                    }
                    let mut pixels = Vec::with_capacity(16);
                    for r in 0..4 {
                        for c in 0..4 {
                            pixels.push(voxel_intensity(c, r, k, t));
                        }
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
                            .media_storage_sop_instance_uid(&sop),
                    )
                    .unwrap()
                    .write_to_file(exp.join(format!("IM_{inst:04}.dcm")))
                    .unwrap();
                    inst += 1;
                }
            }
        };

        let manifest =
            load_test_manifest("dwidenoise", "dwidenoise-cli", "dwidenoise/dwidenoise.exe");

        // Positive case: 4 volumes x 2 slices = 8 derived Classic MR slices preserving diffusion metadata.
        write_mock_dwidenoise(&denoised_4d_path);
        {
            let env = PrideEnvironment {
                input_root: temp.path().join("in_ok"),
                output_root: temp.path().join("out_ok"),
                exporter: dcm2niix.clone(),
            };
            fs::create_dir_all(&env.input_root).unwrap();
            fs::create_dir_all(&env.output_root).unwrap();
            let ws = pride_core::paths::JobWorkspace::prepare(&env, "dwi-ok", "dwidenoise-work")
                .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_dwi_export(&exp);

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse("dwi-ok", "2.25.9702", &[]).unwrap();
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let outcome = run(&ctx).unwrap();
            assert_eq!(outcome.published.len(), 8);
            assert_eq!(outcome.metrics["dwi_volume_count"], serde_json::json!(4));

            // Check volume 0 (b=0) vs volume 1 (b=1000, grad=[1,0,0]) diffusion metadata survived.
            let im1 = open_file(ws.output_dir.join("S01_IM_0001.dcm")).unwrap();
            assert_eq!(
                im1.element(tags::DIFFUSION_B_VALUE)
                    .unwrap()
                    .to_float64()
                    .unwrap(),
                0.0
            );
            assert_eq!(
                im1.element(tags::NUMBER_OF_TEMPORAL_POSITIONS)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim(),
                "4"
            );
            let im3 = open_file(ws.output_dir.join("S01_IM_0003.dcm")).unwrap();
            assert_eq!(
                im3.element(tags::DIFFUSION_B_VALUE)
                    .unwrap()
                    .to_float64()
                    .unwrap(),
                1000.0
            );
            assert_eq!(
                im3.element(tags::TEMPORAL_POSITION_IDENTIFIER)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim(),
                "2"
            );
            assert_eq!(
                im3.element(tags::DIFFUSION_GRADIENT_ORIENTATION)
                    .unwrap()
                    .to_multi_float64()
                    .unwrap(),
                vec![1.0, 0.0, 0.0]
            );
        }

        // Negative cases: dropped volume, swapped b=1000 volumes, and all-NaN volume must all fail closed.
        for (case_name, bad_nifti, expected_msg) in [
            ("dwi-bad-count", &bad_3vol_path, "volume count"),
            (
                "dwi-swapped",
                &swapped_4d_path,
                "swapped diffusion gradients",
            ),
            ("dwi-nan", &nan_4d_path, "non-finite"),
        ] {
            write_mock_dwidenoise(bad_nifti);
            let env = PrideEnvironment {
                input_root: temp.path().join(format!("in_{case_name}")),
                output_root: temp.path().join(format!("out_{case_name}")),
                exporter: dcm2niix.clone(),
            };
            fs::create_dir_all(&env.input_root).unwrap();
            fs::create_dir_all(&env.output_root).unwrap();
            let ws = pride_core::paths::JobWorkspace::prepare(&env, case_name, "dwidenoise-work")
                .unwrap();
            let exp = ws.input_dir.join("DICOM_0001");
            fs::create_dir_all(&exp).unwrap();
            write_dwi_export(&exp);

            let (cat, rep) = probe_directory(&exp, false).unwrap();
            let inv = JobInvocation::parse(case_name, "2.25.9702", &[]).unwrap();
            let opts = manifest.resolve_options(&inv).unwrap();
            let role_override_applied = std::sync::atomic::AtomicBool::new(false);
            let ctx = EngineContext {
                manifest: &manifest,
                bundle_dir: &bundle,
                workspace: &ws,
                export_dir: &exp,
                catalog: &cat,
                probe_report: &rep,
                invocation: &inv,
                resolved_options: &opts,
                role_override_applied: &role_override_applied,
            };
            let err = run(&ctx).unwrap_err();
            assert!(
                format!("{err:#}").contains(expected_msg),
                "case '{case_name}': expected '{expected_msg}' in error, got: {err:#}"
            );
            assert_eq!(fs::read_dir(&ws.output_dir).unwrap().count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dwi_4d_input_with_3d_quantitative_map_and_optional_missing_output_succeeds() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(bundle.join("dti")).unwrap();

        let affine = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let mut src_4d = ndarray::Array4::<f32>::zeros((4, 4, 2, 4));
        for t in 0..4 {
            for z in 0..2 {
                for y in 0..4 {
                    for x in 0..4 {
                        src_4d[[x, y, z, t]] =
                            100.0 + (t as f32) * 50.0 + (z as f32) * 10.0 + (x + y) as f32;
                    }
                }
            }
        }
        let src_4d_path = temp.path().join("src_4d.nii.gz");
        NiftiVolume4d::write_f32(&src_4d_path, &src_4d, affine).unwrap();

        let mut fa_3d = ndarray::Array3::<f32>::zeros((4, 4, 2));
        for z in 0..2 {
            for y in 0..4 {
                for x in 0..4 {
                    fa_3d[[x, y, z]] = 0.1 + 0.05 * ((x + y + z) as f32);
                }
            }
        }
        let fa_3d_path = temp.path().join("fa_3d.nii.gz");
        NiftiVolume::write_f32(&fa_3d_path, &fa_3d, affine).unwrap();

        let dcm2niix = bundle.join("dcm2niix");
        fs::write(
            &dcm2niix,
            format!(
                "#!/bin/sh\nset -eu\nOUT=''\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) OUT=\"$2\"; shift 2 ;;\n    -g|-z|-p|-b|-f) shift 2 ;;\n    *) shift ;;\n  esac\ndone\ncp \"{}\" \"$OUT/input.nii.gz\"\nprintf '0 1000 1000 1000\\n' > \"$OUT/input.bval\"\nprintf '0 -1 0 0\\n0 0 1 0\\n0 0 0 1\\n' > \"$OUT/input.bvec\"\n",
                src_4d_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&dcm2niix, fs::Permissions::from_mode(0o755)).unwrap();

        let cli_exe = bundle.join("dti").join("dti.exe");
        fs::write(
            &cli_exe,
            format!(
                "#!/bin/sh\nset -eu\nOUT=''\nREP=''\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) OUT=\"$2\"; shift 2 ;;\n    --report) REP=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\ncp \"{}\" \"$OUT/fa.nii.gz\"\nprintf '{{\"artifacts\":[{{\"role\":\"fa\",\"path\":\"fa.nii.gz\"}}]}}\\n' > \"$REP\"\n",
                fa_3d_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cli_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let manifest_path = bundle.join("app.toml");
        fs::write(
            &manifest_path,
            r#"
id = "dwi2trx"
version = "0.11.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Neurodesk DTI"
install_dir = "inlineDti"
work_dir_name = "dti-work"

[inputs]
min_series = 1
max_series = 1

[webapp]
cli_asset_id = "dti-cli"
dcm2niix_asset_id = "dcm2niix"
allow_4d_dwi = true
args = ["{input}", "-o", "{output_dir}", "--report", "{report}"]
image_type = "DERIVED\\PRIMARY\\DIFFUSION\\FA"
derivation_description = "DTI FA quantitative map"
[webapp.output]
kind = "report-role"
role = "fa"

[[webapp.extra_outputs]]
image_type = "DERIVED\\PRIMARY\\OTHER"
derivation_description = "Optional omitted map"
[webapp.extra_outputs.output]
kind = "report-role"
role = "optional_map"

[[outputs]]
id = "fa"
series_description = "DTI FA"
encoding = "quantitative-map"
ucum_unit = "1"
required = true

[[outputs]]
id = "optional_map"
series_description = "Optional Map"
encoding = "quantitative-map"
ucum_unit = "mm2/s"
required = false

[[assets]]
id = "dti-cli"
relative_path = "dti/dti.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix"

[packaging]
required_notices = ["dti/LICENSE", "dcm2niix.LICENSE"]
"#,
        )
        .unwrap();
        let manifest = AppManifest::load(&manifest_path).unwrap();

        let env = PrideEnvironment {
            input_root: temp.path().join("in_dti"),
            output_root: temp.path().join("out_dti"),
            exporter: dcm2niix.clone(),
        };
        fs::create_dir_all(&env.input_root).unwrap();
        fs::create_dir_all(&env.output_root).unwrap();
        let ws = pride_core::paths::JobWorkspace::prepare(&env, "dti-quant", "dti-work").unwrap();
        let exp = ws.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp).unwrap();

        let bvals = [0.0_f64, 1000.0, 1000.0, 1000.0];
        let grads = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        let mut inst = 1usize;
        for (t, (&bval, &grad)) in bvals.iter().zip(grads.iter()).enumerate() {
            for z in 0..2 {
                let sop = format!("2.25.9803.{}.{}", t + 1, z + 1);
                let mut obj = InMemDicomObject::new_empty();
                for (tag, vr, val) in [
                    (tags::SOP_CLASS_UID, VR::UI, CLASSIC_MR_IMAGE_STORAGE),
                    (tags::SOP_INSTANCE_UID, VR::UI, sop.as_str()),
                    (tags::STUDY_INSTANCE_UID, VR::UI, "2.25.9801"),
                    (tags::SERIES_INSTANCE_UID, VR::UI, "2.25.9802"),
                    (tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.9804"),
                    (tags::MODALITY, VR::CS, "MR"),
                    (tags::PATIENT_ID, VR::LO, "DTI_01"),
                    (tags::PATIENT_NAME, VR::PN, "DTI^TEST"),
                    (tags::SERIES_DESCRIPTION, VR::LO, "DWI_b1000"),
                    (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\DIFFUSION"),
                    (tags::SCANNING_SEQUENCE, VR::CS, "EP"),
                    (tags::SEQUENCE_VARIANT, VR::CS, "SK"),
                    (tags::SCAN_OPTIONS, VR::CS, ""),
                    (tags::MR_ACQUISITION_TYPE, VR::CS, "2D"),
                    (tags::REPETITION_TIME, VR::DS, "4500"),
                    (tags::ECHO_TIME, VR::DS, "82"),
                    (tags::ECHO_TRAIN_LENGTH, VR::IS, "1"),
                    (tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
                    (tags::PIXEL_SPACING, VR::DS, "1.0\\1.0"),
                    (tags::SLICE_THICKNESS, VR::DS, "2.0"),
                    (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
                    (tags::RESCALE_SLOPE, VR::DS, "1"),
                    (tags::RESCALE_INTERCEPT, VR::DS, "0"),
                    (tags::RESCALE_TYPE, VR::LO, "US"),
                ] {
                    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
                }
                obj.put_element(DataElement::new(
                    tags::IMAGE_POSITION_PATIENT,
                    VR::DS,
                    PrimitiveValue::from(format!("0\\0\\{}", (z as f64) * 2.0)),
                ));
                obj.put_element(DataElement::new(
                    tags::INSTANCE_NUMBER,
                    VR::IS,
                    PrimitiveValue::from(inst.to_string()),
                ));
                obj.put_element(DataElement::new(
                    tags::TEMPORAL_POSITION_IDENTIFIER,
                    VR::IS,
                    PrimitiveValue::from((t + 1).to_string()),
                ));
                obj.put_element(DataElement::new(
                    tags::DIFFUSION_B_VALUE,
                    VR::FD,
                    PrimitiveValue::from(bval),
                ));
                obj.put_element(DataElement::new(
                    tags::DIFFUSION_DIRECTIONALITY,
                    VR::CS,
                    PrimitiveValue::from(if bval == 0.0 { "NONE" } else { "DIRECTIONAL" }),
                ));
                obj.put_element(DataElement::new(
                    tags::DIFFUSION_GRADIENT_ORIENTATION,
                    VR::FD,
                    PrimitiveValue::F64(grad.to_vec().into()),
                ));
                for (tag, val) in [
                    (tags::ROWS, 4_u16),
                    (tags::COLUMNS, 4_u16),
                    (tags::SAMPLES_PER_PIXEL, 1_u16),
                    (tags::BITS_ALLOCATED, 16_u16),
                    (tags::BITS_STORED, 16_u16),
                    (tags::HIGH_BIT, 15_u16),
                    (tags::PIXEL_REPRESENTATION, 0_u16),
                ] {
                    obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
                }
                let mut pixels = Vec::with_capacity(16);
                for y in 0..4 {
                    for x in 0..4 {
                        pixels.push(src_4d[[x, y, z, t]] as u16);
                    }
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
                        .media_storage_sop_instance_uid(&sop),
                )
                .unwrap()
                .write_to_file(exp.join(format!("IM_{inst:04}.dcm")))
                .unwrap();
                inst += 1;
            }
        }

        let (cat, rep) = probe_directory(&exp, false).unwrap();
        let inv = JobInvocation::parse("dti-quant", "2.25.9802", &[]).unwrap();
        let opts = manifest.resolve_options(&inv).unwrap();
        let role_override_applied = std::sync::atomic::AtomicBool::new(false);
        let ctx = EngineContext {
            manifest: &manifest,
            bundle_dir: &bundle,
            workspace: &ws,
            export_dir: &exp,
            catalog: &cat,
            probe_report: &rep,
            invocation: &inv,
            resolved_options: &opts,
            role_override_applied: &role_override_applied,
        };
        let outcome = run(&ctx).unwrap();
        // 4D DWI input (4 vols x 2 slices = 8 source slices) -> 2 derived spatial slices (not 8!),
        // and optional_map omitted from --report was skipped cleanly.
        assert_eq!(outcome.published.len(), 2);

        let im0 = open_file(ws.output_dir.join("S01_IM_0001.dcm")).unwrap();
        let slope = im0
            .element(tags::RESCALE_SLOPE)
            .unwrap()
            .to_float64()
            .unwrap();
        let intercept = im0
            .element(tags::RESCALE_INTERCEPT)
            .unwrap()
            .to_float64()
            .unwrap();
        assert_eq!(
            im0.element(tags::RESCALE_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "RATIO"
        );
        assert_eq!(
            im0.element(tags::PIXEL_PADDING_VALUE)
                .unwrap()
                .to_int::<u16>()
                .unwrap(),
            0
        );
        assert!(im0.element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE).is_ok());
        // H1: stale per-volume diffusion and temporal tags must be stripped from derived 3D maps.
        for stripped in [
            tags::DIFFUSION_B_VALUE,
            tags::DIFFUSION_DIRECTIONALITY,
            tags::DIFFUSION_GRADIENT_ORIENTATION,
            tags::TEMPORAL_POSITION_IDENTIFIER,
            tags::NUMBER_OF_TEMPORAL_POSITIONS,
            tags::IMAGES_IN_ACQUISITION,
        ] {
            assert!(
                im0.element(stripped).is_err(),
                "stale DWI tag {stripped:?} leaked onto 3D FA output"
            );
        }
        let raw_bytes = im0.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        let stored_0 = u16::from_le_bytes([raw_bytes[0], raw_bytes[1]]);
        let phys_0 = f64::from(stored_0) * slope + intercept;
        assert!(
            (phys_0 - f64::from(fa_3d[[0, 0, 0]])).abs() < 1e-3,
            "expected physical FA {}, got {phys_0}",
            fa_3d[[0, 0, 0]]
        );

        // H6: an expect_4d = true (dwi-4d) output must reject a 3D NIfTI rather than silently publishing it.
        let mut dwi4d_manifest = manifest.clone();
        dwi4d_manifest.outputs[0].encoding = OutputEncodingKind::IntensityImage;
        dwi4d_manifest.outputs[0].expect_4d = true;
        let ws_trunc =
            pride_core::paths::JobWorkspace::prepare(&env, "dti-trunc", "dti-work").unwrap();
        let exp_trunc = ws_trunc.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp_trunc).unwrap();
        for entry in fs::read_dir(&exp).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), exp_trunc.join(entry.file_name())).unwrap();
        }
        let (cat_t, rep_t) = probe_directory(&exp_trunc, false).unwrap();
        let inv_t = JobInvocation::parse("dti-trunc", "2.25.9802", &[]).unwrap();
        let opts_t = dwi4d_manifest.resolve_options(&inv_t).unwrap();
        let ro_t = std::sync::atomic::AtomicBool::new(false);
        let ctx_t = EngineContext {
            manifest: &dwi4d_manifest,
            bundle_dir: &bundle,
            workspace: &ws_trunc,
            export_dir: &exp_trunc,
            catalog: &cat_t,
            probe_report: &rep_t,
            invocation: &inv_t,
            resolved_options: &opts_t,
            role_override_applied: &ro_t,
        };
        let trunc_err = run(&ctx_t).unwrap_err();
        assert!(
            format!("{trunc_err:#}").contains("expect_4d=true"),
            "expected expect_4d rejection, got: {trunc_err:#}"
        );

        // H5: NaN-background quantitative map (75% NaN) must still pass coverage (>= 50%),
        // while Inf voxels must fail closed.
        let mut nan_bg_fa = ndarray::Array3::<f32>::from_elem((4, 4, 2), f32::NAN);
        for z in 0..2 {
            for y in 1..3 {
                for x in 1..3 {
                    nan_bg_fa[[x, y, z]] = 0.42;
                }
            }
        }
        NiftiVolume::write_f32(&fa_3d_path, &nan_bg_fa, affine).unwrap();
        let ws_nan =
            pride_core::paths::JobWorkspace::prepare(&env, "dti-nan-bg", "dti-work").unwrap();
        let exp_nan = ws_nan.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp_nan).unwrap();
        for entry in fs::read_dir(&exp).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), exp_nan.join(entry.file_name())).unwrap();
        }
        let (cat_n, rep_n) = probe_directory(&exp_nan, false).unwrap();
        let inv_n = JobInvocation::parse("dti-nan-bg", "2.25.9802", &[]).unwrap();
        let opts_n = manifest.resolve_options(&inv_n).unwrap();
        let ro_n = std::sync::atomic::AtomicBool::new(false);
        let ctx_n = EngineContext {
            manifest: &manifest,
            bundle_dir: &bundle,
            workspace: &ws_nan,
            export_dir: &exp_nan,
            catalog: &cat_n,
            probe_report: &rep_n,
            invocation: &inv_n,
            resolved_options: &opts_n,
            role_override_applied: &ro_n,
        };
        assert_eq!(run(&ctx_n).unwrap().published.len(), 2);

        nan_bg_fa[[1, 1, 0]] = f32::INFINITY;
        NiftiVolume::write_f32(&fa_3d_path, &nan_bg_fa, affine).unwrap();
        let ws_inf = pride_core::paths::JobWorkspace::prepare(&env, "dti-inf", "dti-work").unwrap();
        let exp_inf = ws_inf.input_dir.join("DICOM_0001");
        fs::create_dir_all(&exp_inf).unwrap();
        for entry in fs::read_dir(&exp).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), exp_inf.join(entry.file_name())).unwrap();
        }
        let (cat_i, rep_i) = probe_directory(&exp_inf, false).unwrap();
        let inv_i = JobInvocation::parse("dti-inf", "2.25.9802", &[]).unwrap();
        let opts_i = manifest.resolve_options(&inv_i).unwrap();
        let ro_i = std::sync::atomic::AtomicBool::new(false);
        let ctx_i = EngineContext {
            manifest: &manifest,
            bundle_dir: &bundle,
            workspace: &ws_inf,
            export_dir: &exp_inf,
            catalog: &cat_i,
            probe_report: &rep_i,
            invocation: &inv_i,
            resolved_options: &opts_i,
            role_override_applied: &ro_i,
        };
        let inf_err = run(&ctx_i).unwrap_err();
        assert!(
            format!("{inf_err:#}").contains("invalid in-bounds"),
            "expected Inf rejection, got: {inf_err:#}"
        );
    }

    #[test]
    fn load_webapp_report_artifacts_accepts_outputs_fallback_and_enforces_confinement() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("webapp-output");
        fs::create_dir_all(&out_dir).unwrap();
        let fa_file = out_dir.join("input_FA.nii.gz");
        fs::write(&fa_file, b"fake-nifti-bytes").unwrap();
        let outside = dir.path().join("outside.nii.gz");
        fs::write(&outside, b"escape").unwrap();

        // Standard "artifacts" key works.
        let rep_art = dir.path().join("rep-artifacts.json");
        fs::write(
            &rep_art,
            serde_json::json!({
                "schemaVersion": 1,
                "artifacts": [{ "role": "fa", "path": fa_file }]
            })
            .to_string(),
        )
        .unwrap();
        let map_art = load_webapp_report_artifacts(&rep_art, &out_dir).unwrap();
        assert_eq!(
            map_art.get("fa").unwrap(),
            &fs::canonicalize(&fa_file).unwrap()
        );

        // Legacy/alternate "outputs" key (emitted by noddi, dwi2trx, hmc, brain2print, browserqc, easy-mp2rage) works.
        let rep_out = dir.path().join("rep-outputs.json");
        fs::write(
            &rep_out,
            serde_json::json!({
                "schemaVersion": 1,
                "outputs": [{ "role": "fa", "path": "input_FA.nii.gz" }]
            })
            .to_string(),
        )
        .unwrap();
        let map_out = load_webapp_report_artifacts(&rep_out, &out_dir).unwrap();
        assert_eq!(
            map_out.get("fa").unwrap(),
            &fs::canonicalize(&fa_file).unwrap()
        );

        // Confinement is still enforced for "outputs" entries.
        let rep_escape = dir.path().join("rep-escape.json");
        fs::write(
            &rep_escape,
            serde_json::json!({
                "schemaVersion": 1,
                "outputs": [{ "role": "fa", "path": outside }]
            })
            .to_string(),
        )
        .unwrap();
        let esc_err = load_webapp_report_artifacts(&rep_escape, &out_dir).unwrap_err();
        assert!(format!("{esc_err:#}").contains("escapes output directory"));

        // Missing both keys still fails cleanly.
        let rep_missing = dir.path().join("rep-missing.json");
        fs::write(&rep_missing, r#"{"schemaVersion": 1}"#).unwrap();
        let miss_err = load_webapp_report_artifacts(&rep_missing, &out_dir).unwrap_err();
        assert!(format!("{miss_err:#}").contains("missing 'artifacts' (or 'outputs') array"));
    }

    #[test]
    fn expand_webapp_args_omits_empty_option_value_args_and_allows_negative_numeric_values() {
        let mut option_value_args = BTreeMap::new();
        option_value_args.insert(
            "echoTimesMs".to_string(),
            vec!["--echo-times".to_string(), "{opt:echoTimesMs}".to_string()],
        );
        option_value_args.insert(
            "offsetsPpm".to_string(),
            vec!["--offsets-ppm".to_string(), "{opt:offsetsPpm}".to_string()],
        );
        option_value_args.insert(
            "phaseSign".to_string(),
            vec!["--phase-sign".to_string(), "{opt:phaseSign}".to_string()],
        );
        let webapp = WebappPipelineSpec {
            cli_asset_id: "cli".to_string(),
            dcm2niix_asset_id: "dcm2niix".to_string(),
            args: vec![
                "{input}".to_string(),
                "{output_dir}".to_string(),
                "--report".to_string(),
                "{report}".to_string(),
            ],
            optional_role_args: BTreeMap::new(),
            option_bool_args: BTreeMap::new(),
            option_value_args,
            output: WebappOutputSpec::ReportRole {
                role: "map".to_string(),
                output_filename: None,
            },
            extra_outputs: Vec::new(),
            grid_mode: WebappGridMode::SourceSlices,
            image_type: "DERIVED\\PRIMARY\\OTHER".to_string(),
            derivation_description: "Test".to_string(),
            min_in_bounds_percent: 50,
            require_nonzero_voxels: true,
            grid_check: WebappGridCheck::ExactInput,
            timeout_secs: None,
            max_memory_mib: None,
            archive_layout: pride_core::manifest::WebappArchiveLayout::SingleTopDir,
            role_override_option: None,
            emit_qc_report: false,
            allow_4d_dwi: false,
            allow_4d_multiframe: true,
        };
        let mut resolved = BTreeMap::new();
        resolved.insert("echoTimesMs".to_string(), String::new());
        resolved.insert("offsetsPpm".to_string(), "-4.0,-3.5,3.5,4.0".to_string());
        resolved.insert("phaseSign".to_string(), "-1".to_string());

        let expanded = expand_webapp_args(
            &webapp,
            &[],
            Path::new("/in.nii.gz"),
            &BTreeMap::new(),
            None,
            Path::new("/out"),
            None,
            Some(Path::new("/rep.json")),
            &resolved,
        )
        .unwrap();
        let strs: Vec<String> = expanded
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(!strs.iter().any(|s| s == "--echo-times"));
        assert_eq!(
            strs,
            vec![
                "/in.nii.gz",
                "/out",
                "--report",
                "/rep.json",
                "--offsets-ppm",
                "-4.0,-3.5,3.5,4.0",
                "--phase-sign",
                "-1",
            ]
        );

        // Non-numeric flag-like values must still be refused.
        resolved.insert("offsetsPpm".to_string(), "--evil".to_string());
        assert!(expand_webapp_args(
            &webapp,
            &[],
            Path::new("/in.nii.gz"),
            &BTreeMap::new(),
            None,
            Path::new("/out"),
            None,
            Some(Path::new("/rep.json")),
            &resolved,
        )
        .is_err());
    }

    #[test]
    fn grid_check_none_accepts_template_space_nifti_and_rejects_degenerate_affine() {
        let input = NiftiVolume::from_array(
            ndarray::Array3::zeros((16, 20, 12)),
            [
                [1.0, 0.0, 0.0, -8.0],
                [0.0, 1.0, 0.0, -10.0],
                [0.0, 0.0, 2.0, -12.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let template_out = NiftiVolume::from_array(
            ndarray::Array3::zeros((19, 23, 19)),
            [
                [1.0, 0.0, 0.0, -96.0],
                [0.0, 1.0, 0.0, -132.0],
                [0.0, 0.0, 1.0, -78.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let mut webapp = WebappPipelineSpec {
            cli_asset_id: "cli".to_string(),
            dcm2niix_asset_id: "dcm2niix".to_string(),
            args: vec!["{input}".to_string(), "{output_dir}".to_string()],
            optional_role_args: BTreeMap::new(),
            option_bool_args: BTreeMap::new(),
            option_value_args: BTreeMap::new(),
            output: WebappOutputSpec::ReportRole {
                role: "normalized-primary".to_string(),
                output_filename: None,
            },
            extra_outputs: Vec::new(),
            grid_mode: WebappGridMode::NiftiGrid,
            image_type: "DERIVED\\PRIMARY\\OTHER".to_string(),
            derivation_description: "Test".to_string(),
            min_in_bounds_percent: 50,
            require_nonzero_voxels: true,
            grid_check: WebappGridCheck::None,
            timeout_secs: None,
            max_memory_mib: None,
            archive_layout: pride_core::manifest::WebappArchiveLayout::SingleTopDir,
            role_override_option: None,
            emit_qc_report: false,
            allow_4d_dwi: false,
            allow_4d_multiframe: false,
        };
        assert!(verify_output_grid_against_input(&input, &template_out, &webapp, "syncro").is_ok());

        webapp.grid_check = WebappGridCheck::Resample1mm;
        assert!(
            verify_output_grid_against_input(&input, &template_out, &webapp, "syncro").is_err()
        );
    }
}
