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
    expand_derivation_description, is_safe_nifti_filename, strip_nifti_extension_ci,
    OutputEncodingKind, WebappGridCheck, WebappGridMode, WebappOutputSpec, WebappPipelineSpec,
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
use pride_dicom::grid::{norm, NiftiVolume};
use pride_dicom::qc_report::{
    render_segmentation_qc_report_512, summarize_label_volume, QC_REPORT_HEIGHT, QC_REPORT_WIDTH,
};
use pride_dicom::writer::{
    validate_derived_classic_mr_files_for_mode, validate_reference_stack,
    write_burned_in_classic_report_with_uid, write_derived_classic_series_with_report_opts,
    write_nifti_grid_classic_series_aligned_opts, DerivedOutputMode,
};

use super::{resolve_bundled_asset, EngineContext, EngineOutcome};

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

    if ctx.catalog.series.len() != 1 {
        bail!(
            "app '{}' expects exactly 1 exported Classic MR series; found {}",
            ctx.manifest.id,
            ctx.catalog.series.len()
        );
    }
    let Some((series_uid, frames)) = ctx.catalog.series.iter().next() else {
        bail!(
            "app '{}' export catalog contains no MR series",
            ctx.manifest.id
        );
    };
    let role_override_active = webapp.role_override_option.as_deref().filter(|opt_name| {
        ctx.resolved_options
            .get(*opt_name)
            .is_some_and(|v| v == "true")
    });
    if !ctx.manifest.inputs.roles.is_empty() {
        let first = frames.first();
        let candidate = SeriesRoleCandidate {
            series_uid: series_uid.clone(),
            series_description: first.and_then(|f| f.series_description.clone()),
            protocol_name: first.and_then(|f| f.protocol_name.clone()),
            contrast_count: 1,
        };
        if let Some(opt_name) = role_override_active {
            assign_input_roles_ignoring_description_hints(
                &ctx.manifest.inputs.roles,
                &[candidate],
            )
            .with_context(|| {
                format!(
                    "matching structural [[inputs.roles]] requirements for series '{}' in app '{}' (with {}=true)",
                    series_uid, ctx.manifest.id, opt_name
                )
            })?;
            ctx.role_override_applied.store(true, Ordering::Relaxed);
            eprintln!(
                "WARNING: app '{}' bypassed [[inputs.roles]] description/protocol hint matching for series '{}' because {}=true was explicitly set",
                ctx.manifest.id, series_uid, opt_name
            );
        } else {
            assign_input_roles(&ctx.manifest.inputs.roles, &[candidate]).with_context(|| {
                format!(
                    "matching exported series '{}' against declared [[inputs.roles]] for app '{}'",
                    series_uid, ctx.manifest.id
                )
            })?;
        }
    }
    let allow_enhanced_mr = ctx.manifest.inputs.allow_enhanced_mr;
    let mut reference_slices = Vec::with_capacity(frames.len());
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
            reference_slices.push(frame.path.clone());
        }
    }
    if saw_classic && saw_enhanced {
        bail!(
            "app '{}' exported series '{}' mixes Classic MR and Enhanced MR storage objects",
            ctx.manifest.id,
            series_uid
        );
    }
    reference_slices.sort();
    if reference_slices.is_empty() {
        bail!("no MR reference files found for app '{}'", ctx.manifest.id);
    }
    let input_storage_kind = if saw_enhanced {
        "enhanced-mr"
    } else {
        "classic-mr"
    };

    // Fail fast BEFORE invoking dcm2niix or long-running webapp inference on multi-stack,
    // multi-dynamic, mixed-echo, incomplete-concatenation, or geometrically invalid MR inputs.
    validate_reference_stack(&reference_slices, allow_enhanced_mr).with_context(|| {
        format!(
            "validating reference {} stack before invoking dcm2niix / '{}'",
            input_storage_kind, ctx.manifest.id
        )
    })?;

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

    let nifti_dir = ctx.workspace.work_dir.join("nifti");
    fs::create_dir(&nifti_dir)
        .with_context(|| format!("creating exclusive {}", nifti_dir.display()))?;
    let nifti_dir_cli = strip_windows_verbatim(&nifti_dir);
    let export_dir_cli = strip_windows_verbatim(ctx.export_dir);
    let dcm2niix_log = ctx.workspace.work_dir.join("dcm2niix.log");
    // Ignore host dcm2niix defaults (-g i) and use built-in compression (-z i).
    // For IntensityImage outputs (e.g. N4, SynthSR), disable Philips precise float scaling (-p n)
    // so derived intensity ranges stay in native scanner display units rather than sub-unit FP
    // values that compress against the DICOM WindowWidth >= 1 floor.
    let philips_precise_flag = match output_spec.encoding {
        OutputEncodingKind::IntensityImage => "n",
        _ => "y",
    };
    let dcm2niix_status = run_captured_status_with_env_and_timeout(
        &dcm2niix_exe,
        [
            OsStr::new("-g"),
            OsStr::new("i"),
            OsStr::new("-z"),
            OsStr::new("i"),
            OsStr::new("-p"),
            OsStr::new(philips_precise_flag),
            OsStr::new("-o"),
            nifti_dir_cli.as_os_str(),
            OsStr::new("-f"),
            OsStr::new("input"),
            export_dir_cli.as_os_str(),
        ],
        &child_envs,
        CHILD_ENV_SCRUB_LIST,
        &dcm2niix_log,
        Some(DEFAULT_ENGINE_TIMEOUT),
    )
    .context("converting DICOM series to NIfTI with dcm2niix")?;
    if !dcm2niix_status.success() {
        bail!(
            "dcm2niix failed with {dcm2niix_status}; see {}",
            dcm2niix_log.display()
        );
    }

    let input_nifti = find_single_nifti(&nifti_dir)?;
    // Validate converted 3D single-file NIfTI geometry and readability BEFORE invoking the webapp CLI.
    let input_volume = NiftiVolume::read_confined_single_file(&nifti_dir, &input_nifti)
        .with_context(|| {
            format!(
                "validating dcm2niix NIfTI output {} before invoking '{}'",
                input_nifti.display(),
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
        _ => None,
    };
    let output_file_cli = output_file_target.as_deref().map(strip_windows_verbatim);

    let expanded_args = expand_webapp_args(
        webapp,
        &input_nifti_cli,
        &webapp_out_dir_cli,
        output_file_cli.as_deref(),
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

    // Resolve and deduplicate every output NIfTI path before reading/writing any DICOM so two
    // selectors (e.g. literal vs stem-derived) can never publish one volume as two series.
    let mut resolved_outputs: Vec<(WebappOutputJob<'_>, PathBuf)> =
        Vec::with_capacity(output_jobs.len());
    let mut seen_canonical_paths: BTreeMap<PathBuf, String> = BTreeMap::new();
    for job in output_jobs {
        let output_nifti = resolve_webapp_output_nifti(
            &input_nifti,
            &webapp_out_dir,
            job.out_selector,
            ctx.resolved_options,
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
        resolved_outputs.push((job, output_nifti));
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
        let output_volume = NiftiVolume::read_confined_single_file(&webapp_out_dir, &output_nifti)
            .with_context(|| {
                format!(
                    "reading '{}' output '{}' ({})",
                    ctx.manifest.id,
                    out_spec.id,
                    output_nifti.display()
                )
            })?;
        verify_output_grid_against_input(&input_volume, &output_volume, webapp, &ctx.manifest.id)?;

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
            other => bail!(
                "webapp '{}' declared unsupported output encoding {:?} for '{}'",
                ctx.manifest.id,
                other,
                out_spec.id
            ),
        };

        let report = match webapp.grid_mode {
            WebappGridMode::SourceSlices => write_derived_classic_series_with_report_opts(
                &output_volume,
                &reference_slices,
                &ctx.workspace.derived_dir,
                series_idx,
                &mode,
                allow_enhanced_mr,
            ),
            WebappGridMode::NiftiGrid => write_nifti_grid_classic_series_aligned_opts(
                &output_volume,
                &reference_slices,
                &ctx.workspace.derived_dir,
                series_idx,
                &mode,
                true,
                allow_enhanced_mr,
            ),
        }
        .with_context(|| {
            format!(
                "writing '{}' derived Classic MR DICOMs for '{}' from {}",
                ctx.manifest.id,
                out_spec.id,
                output_nifti.display()
            )
        })?;

        let coverage = report.in_bounds_fraction();
        if coverage < min_coverage {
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
            qc_label_source = Some((out_spec.id.clone(), output_volume, coverage));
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

    let expected_study_uid = frames
        .first()
        .map(|f| f.study_instance_uid.clone())
        .ok_or_else(|| anyhow::anyhow!("app '{}' input series has no frames", ctx.manifest.id))?;

    let published = publish_derived_dicoms_with_validator(
        &ctx.workspace.derived_dir,
        &ctx.workspace.output_dir,
        &ctx.workspace.work_dir,
        |staged| {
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

fn expand_webapp_args(
    webapp: &WebappPipelineSpec,
    input_nifti: &Path,
    output_dir: &Path,
    output_file: Option<&Path>,
    resolved_options: &BTreeMap<String, String>,
) -> Result<Vec<OsString>> {
    let mut out = Vec::with_capacity(webapp.args.len());
    for token in &webapp.args {
        if token == "{input}" {
            out.push(input_nifti.as_os_str().to_os_string());
        } else if token == "{output_dir}" {
            out.push(output_dir.as_os_str().to_os_string());
        } else if token == "{output_file}" {
            let file = output_file.ok_or_else(|| {
                anyhow::anyhow!("webapp.args uses {{output_file}} without a File output spec")
            })?;
            out.push(file.as_os_str().to_os_string());
        } else if let Some(opt_name) = token
            .strip_prefix("{opt:")
            .and_then(|s| s.strip_suffix('}'))
        {
            let value = resolved_options.get(opt_name).ok_or_else(|| {
                anyhow::anyhow!("resolved options missing required webapp option '{opt_name}'")
            })?;
            if value.starts_with('-') {
                bail!("refusing flag-like runtime option '{opt_name}={value}'");
            }
            out.push(OsString::from(value));
        } else {
            out.push(OsString::from(token));
        }
    }
    Ok(out)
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

fn resolve_webapp_output_nifti(
    input_nifti: &Path,
    output_dir: &Path,
    spec: &WebappOutputSpec,
    resolved_options: &BTreeMap<String, String>,
) -> Result<PathBuf> {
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
            &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../apps/{app}/app.toml")),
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
}
