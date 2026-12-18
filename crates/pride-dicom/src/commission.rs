//! Offline scanner commissioning analyzer for Phase 0 `dicom-probe.json` reports.
//!
//! Translates raw de-identified [`ProbeReport`] telemetry into actionable site-commissioning
//! findings: Classic vs Enhanced MR export readiness, Philips `ScaleSlope` variation across
//! contrasts, `qiba-msk` timing tag and registration mode recommendations (`for-identity` vs
//! `rigid`), multi-contrast warnings for single-stack `[webapp]` apps, 4D DWI readiness for
//! `dwidenoise`, and a per-app compatibility matrix.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::catalog::MrStorageKind;
use crate::probe::{ProbeReport, SeriesProbeSummary};

const COMMISSIONING_SCHEMA_VERSION: u32 = 1;
const TIMING_QUANT_US: f64 = 1000.0;

/// Overall readiness level for an app or check during scanner commissioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommissioningStatus {
    /// Export metadata satisfies all requirements cleanly.
    Ready,
    /// Supported with site-specific configuration or operator attention.
    Caution,
    /// Blocked by export errors or incompatible series structure.
    Blocked,
}

/// Recommended `qiba-msk` timing carrier for one multi-contrast series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QibaTimingRecommendation {
    /// De-identified series alias (`series_01`, ...).
    pub series_alias: String,
    /// Suggested QIBA MSK role (`dess`, `mapss_t1rho`, `mapss_t2`, or `unassigned`).
    pub suggested_role: String,
    /// Recommended `timing_source` (`"trigger_time"`, `"echo_time"`, `"inversion_time"`, or `None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_timing_source: Option<String>,
    /// Number of distinct contrast groups observed.
    pub distinct_contrasts: usize,
    /// Whether Philips private `ScaleSlope` varies across contrast groups (requiring FP decoding).
    pub scale_slope_varies_across_contrasts: bool,
    /// Actionable commissioning notes for this series.
    pub notes: Vec<String>,
}

/// Per-series commissioning breakdown derived from [`SeriesProbeSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeriesCommissioningAnalysis {
    /// De-identified series alias (`series_01`, ...).
    pub series_alias: String,
    /// Observed storage kinds (`classic-mr`, `enhanced-mr`).
    pub storage_kinds: Vec<MrStorageKind>,
    /// Total 2D frame count.
    pub frame_count: usize,
    /// Estimated contrast/volume count per slice position.
    pub estimated_contrasts: usize,
    /// Whether the stack orientation is oblique relative to cardinal patient axes.
    pub is_oblique: bool,
    /// Whether the series contains multiple echoes, contrasts, or dynamics.
    pub is_multi_contrast: bool,
    /// Whether the series looks like a 4D diffusion MRI stack suitable for `dwidenoise`.
    pub is_4d_dwi_candidate: bool,
    /// Whether Philips private `ScaleSlope` varies across frames in this series.
    pub scale_slope_varies: bool,
    /// Non-fatal warnings (e.g. mDixon multi-contrast warning, oblique orientation).
    pub warnings: Vec<String>,
    /// Informative notes.
    pub notes: Vec<String>,
}

/// Readiness entry for one Neurodesk PRIDE app in the commissioning matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCompatibilityEntry {
    /// App identifier matching `apps/<id>/app.toml`.
    pub app_id: String,
    /// Readiness status for the inspected export.
    pub status: CommissioningStatus,
    /// Human-readable rationale for the status.
    pub reason: String,
}

/// Complete offline scanner commissioning report generated from a [`ProbeReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommissioningReport {
    /// Schema version of this JSON document.
    pub schema_version: u32,
    /// Total number of MR series inspected.
    pub total_series: usize,
    /// Distinct storage kinds observed across the entire export.
    pub storage_modes: Vec<MrStorageKind>,
    /// Unreadable file count propagated from the probe report.
    pub unreadable_file_count: usize,
    /// Malformed MR file count propagated from the probe report.
    pub malformed_mr_file_count: usize,
    /// Whether all inspected series share one single `FrameOfReferenceUID` alias.
    pub shared_frame_of_reference: bool,
    /// Recommended `qiba-msk` `registration=` option (`"for-identity"` or `"rigid"`).
    pub recommended_qiba_registration: String,
    /// Per-series diagnostic analyses.
    pub series_analyses: Vec<SeriesCommissioningAnalysis>,
    /// Series-level `qiba-msk` timing & scaling recommendations.
    pub qiba_recommendations: Vec<QibaTimingRecommendation>,
    /// App-level compatibility summary across the Neurodesk PRIDE suite.
    pub app_compatibility: Vec<AppCompatibilityEntry>,
    /// Prioritized site commissioning checklist items.
    pub action_items: Vec<String>,
}

/// Analyze a de-identified [`ProbeReport`] into an actionable [`CommissioningReport`].
pub fn analyze_probe_report(report: &ProbeReport) -> CommissioningReport {
    let mut storage_set: Vec<MrStorageKind> = Vec::new();
    let mut all_for_aliases: BTreeSet<String> = BTreeSet::new();
    let mut series_analyses = Vec::with_capacity(report.series.len());
    let mut qiba_recommendations = Vec::new();
    let mut action_items: Vec<String> = Vec::new();

    if report.unreadable_file_count > 0 {
        action_items.push(format!(
            "Investigate {} unreadable file(s) in the PRIDE export before deploying clinical apps.",
            report.unreadable_file_count
        ));
    }
    if report.malformed_mr_file_count > 0 {
        action_items.push(format!(
            "Investigate {} malformed MR file(s) (missing UIDs, pixel data, or invalid scaling).",
            report.malformed_mr_file_count
        ));
    }

    let mut has_single_contrast_3d = false;
    let mut has_dwi_candidate = false;
    let mut has_invalid_dwi_series = false;
    let mut has_mixed_storage = false;
    let mut any_missing_for = false;
    let mut any_unknown_completeness = false;

    for series in &report.series {
        for &kind in &series.storage_kinds {
            if !storage_set.contains(&kind) {
                storage_set.push(kind);
            }
        }
        let series_missing_for_known_nonzero =
            series.missing_for_frame_count.is_some_and(|n| n > 0);
        let series_missing_pos_known_nonzero =
            series.missing_position_frame_count.is_some_and(|n| n > 0);
        let series_completeness_unknown = series.missing_for_frame_count.is_none()
            || series.missing_position_frame_count.is_none();
        if series_completeness_unknown {
            any_unknown_completeness = true;
        }
        let series_has_valid_single_for = series.frame_of_reference_aliases.len() == 1
            && series.missing_for_frame_count == Some(0);
        let series_has_complete_positions = series.missing_position_frame_count == Some(0);
        if series.frame_of_reference_aliases.is_empty() || series_missing_for_known_nonzero {
            any_missing_for = true;
        }
        for alias in &series.frame_of_reference_aliases {
            all_for_aliases.insert(alias.clone());
        }

        let distinct_te = distinct_quantized_values(
            series
                .timing_scaling_groups
                .iter()
                .filter_map(|g| g.echo_time_ms),
        );
        let distinct_tr = distinct_quantized_values(
            series
                .timing_scaling_groups
                .iter()
                .filter_map(|g| g.trigger_time_ms),
        );
        let distinct_ti = distinct_quantized_values(
            series
                .timing_scaling_groups
                .iter()
                .filter_map(|g| g.inversion_time_ms),
        );
        let distinct_tp = series
            .timing_scaling_groups
            .iter()
            .filter_map(|g| g.temporal_position)
            .collect::<BTreeSet<_>>()
            .len();

        let estimated_contrasts = series
            .estimated_contrast_count
            .max(distinct_te)
            .max(distinct_tr)
            .max(distinct_ti)
            .max(distinct_tp)
            .max(series.distinct_echo_count)
            .max(1);
        let is_multi_contrast = estimated_contrasts > 1;
        let has_diffusion_tags =
            !series.diffusion_b_values.is_empty() || series.has_diffusion_gradients;
        // Require >=2 weighted (b>=50) volumes with verified complete slice geometry; never fall
        // back to a loose contrast-count heuristic that could mistake 2x b=0 + 1x b=1000 for DWI.
        let has_enough_weighted_vols = series_has_complete_positions
            && (series.dwi_weighted_volume_count >= 2
                || (series.dwi_weighted_volume_count == 0
                    && series
                        .diffusion_b_values
                        .iter()
                        .filter(|&&b| b >= 50.0)
                        .count()
                        >= 2));
        let is_4d_dwi_candidate = estimated_contrasts >= 2
            && has_diffusion_tags
            && has_enough_weighted_vols
            && series_has_valid_single_for
            && series_has_complete_positions
            && series.storage_kinds.len() == 1;
        if has_diffusion_tags
            && (series.frame_of_reference_aliases.len() != 1
                || series_missing_for_known_nonzero
                || series_missing_pos_known_nonzero
                || series.storage_kinds.len() > 1)
        {
            has_invalid_dwi_series = true;
        }
        let scale_slope_varies =
            series.has_philips_scale_slope && series.distinct_scaling_count > 1;

        if !is_multi_contrast
            && !is_4d_dwi_candidate
            && series_has_valid_single_for
            && series_has_complete_positions
            && series.storage_kinds.len() == 1
        {
            has_single_contrast_3d = true;
        }
        if is_4d_dwi_candidate {
            has_dwi_candidate = true;
        }

        let mut warnings = Vec::new();
        let mut notes = Vec::new();
        if series.storage_kinds.len() > 1 {
            has_mixed_storage = true;
            warnings.push(
                "Series mixes Classic MR and Enhanced MR objects; PRIDE apps reject mixed-SOP series."
                    .to_string(),
            );
        }
        if series.frame_of_reference_aliases.is_empty() {
            warnings.push(
                "Series is missing FrameOfReferenceUID; physical alignment and derived DICOM export require a valid FrameOfReferenceUID."
                    .to_string(),
            );
        } else {
            if let Some(missing_for) = series.missing_for_frame_count.filter(|&n| n > 0) {
                warnings.push(format!(
                    "Series has {missing_for} frame(s) missing FrameOfReferenceUID; every frame must carry a consistent FrameOfReferenceUID."
                ));
            }
            if series.frame_of_reference_aliases.len() > 1 {
                warnings.push(format!(
                    "Series contains {} distinct FrameOfReferenceUIDs; single-stack apps require one FoR.",
                    series.frame_of_reference_aliases.len()
                ));
            }
        }
        if let Some(missing_pos) = series.missing_position_frame_count.filter(|&n| n > 0) {
            warnings.push(format!(
                "Series has {missing_pos} frame(s) missing ImagePositionPatient; physical 3D/4D stack validation requires valid slice positions on every frame."
            ));
        }
        if series_completeness_unknown {
            warnings.push(
                "Probe report predates per-frame FrameOfReferenceUID/ImagePositionPatient completeness counters; re-run `pride-runner probe` before confirming readiness."
                    .to_string(),
            );
        }
        if series.matrix_sizes.len() > 1 {
            warnings.push(format!(
                "Series contains multiple matrix sizes ({:?}); verify no localizer/reformatted frames are mixed in.",
                series.matrix_sizes
            ));
        }
        if series.is_oblique {
            notes.push(
                "Oblique slice plane detected; physical LPS resampling and NIfTI-grid export preserve exact orientation."
                    .to_string(),
            );
        }
        if is_multi_contrast && !is_4d_dwi_candidate {
            warnings.push(format!(
                "Multi-contrast/multi-echo series ({estimated_contrasts} contrasts/slice); single-contrast [webapp] apps require splitting contrasts (e.g. mDixon Water/Fat) into separate series."
            ));
        }
        if scale_slope_varies {
            notes.push(format!(
                "Philips private ScaleSlope (2005,xx0E) varies across {} scaling groups; FP signal decoding FP=(SV*RS+RI)/(RS*SS) is mandatory.",
                series.distinct_scaling_count
            ));
        }
        if is_4d_dwi_candidate {
            notes.push(format!(
                "4D diffusion candidate detected (b-values={:?}, gradients={}); eligible for dwidenoise when >=2 diffusion-weighted volumes are present.",
                series.diffusion_b_values, series.has_diffusion_gradients
            ));
        }

        if let Some(qiba_rec) = build_qiba_recommendation(
            series,
            estimated_contrasts,
            distinct_te,
            distinct_tr,
            distinct_ti,
            scale_slope_varies,
            is_4d_dwi_candidate,
        ) {
            qiba_recommendations.push(qiba_rec);
        }

        series_analyses.push(SeriesCommissioningAnalysis {
            series_alias: series.series_alias.clone(),
            storage_kinds: series.storage_kinds.clone(),
            frame_count: series.frame_count,
            estimated_contrasts,
            is_oblique: series.is_oblique,
            is_multi_contrast,
            is_4d_dwi_candidate,
            scale_slope_varies,
            warnings,
            notes,
        });
    }

    let shared_frame_of_reference = !any_missing_for
        && !any_unknown_completeness
        && all_for_aliases.len() == 1
        && !report.series.is_empty();
    let recommended_qiba_registration = if shared_frame_of_reference {
        "for-identity".to_string()
    } else {
        "rigid".to_string()
    };

    if any_missing_for {
        action_items.push(
            "One or more exported series lack FrameOfReferenceUID; PRIDE derived DICOM apps require a valid FrameOfReferenceUID on every input series."
                .to_string(),
        );
    }
    if any_unknown_completeness {
        action_items.push(
            "Saved probe report omits per-frame FrameOfReferenceUID/ImagePositionPatient completeness counters; re-run `pride-runner probe` on the DICOM export before confirming readiness."
                .to_string(),
        );
    }
    if report.series.len() >= 2
        && !shared_frame_of_reference
        && !any_missing_for
        && !any_unknown_completeness
    {
        action_items.push(format!(
            "Exported series span {} distinct FrameOfReferenceUIDs; use registration=rigid for cross-series alignment (e.g. qiba-msk).",
            all_for_aliases.len()
        ));
    }
    if storage_set.contains(&MrStorageKind::EnhancedMr) {
        action_items.push(
            "Scanner exported Enhanced MR (multi-frame). All 12 [webapp] pipelines and qiba-msk support Enhanced MR; qsmxt currently requires Classic MR (allow_enhanced_mr = false)."
                .to_string(),
        );
    }
    if qiba_recommendations
        .iter()
        .any(|r| r.recommended_timing_source.is_none() && r.distinct_contrasts >= 3)
    {
        action_items.push(
            "One or more multi-contrast series lack varying TriggerTime/EchoTime/InversionTime; inspect Philips private timing tags before enabling qiba-msk."
                .to_string(),
        );
    }

    let has_fatal_export_errors =
        report.unreadable_file_count > 0 || report.malformed_mr_file_count > 0 || has_mixed_storage;
    let app_compatibility = build_app_compatibility_matrix(
        report,
        &storage_set,
        has_fatal_export_errors,
        any_missing_for,
        any_unknown_completeness,
        has_single_contrast_3d,
        has_dwi_candidate,
        has_invalid_dwi_series,
        shared_frame_of_reference,
        &qiba_recommendations,
    );

    CommissioningReport {
        schema_version: COMMISSIONING_SCHEMA_VERSION,
        total_series: report.series.len(),
        storage_modes: storage_set,
        unreadable_file_count: report.unreadable_file_count,
        malformed_mr_file_count: report.malformed_mr_file_count,
        shared_frame_of_reference,
        recommended_qiba_registration,
        series_analyses,
        qiba_recommendations,
        app_compatibility,
        action_items,
    }
}

/// Format a concise human-readable text commissioning summary suitable for terminal logs or
/// de-identified site commissioning tickets.
pub fn render_commissioning_summary(report: &CommissioningReport) -> String {
    let mut out = String::new();
    out.push_str("=== Neurodesk PRIDE Scanner Commissioning Report ===\n");
    out.push_str(&format!(
        "Series inspected: {} | Storage modes: {:?} | Shared FoR: {} | Unreadable: {} | Malformed MR: {}\n",
        report.total_series,
        report.storage_modes,
        if report.shared_frame_of_reference {
            "yes"
        } else {
            "no"
        },
        report.unreadable_file_count,
        report.malformed_mr_file_count
    ));
    out.push_str(&format!(
        "Recommended qiba-msk registration: {}\n\n",
        report.recommended_qiba_registration
    ));

    out.push_str("Per-series findings:\n");
    for s in &report.series_analyses {
        out.push_str(&format!(
            "  - {}: {:?}, {} frame(s), ~{} contrast(s), oblique={}, dwi={}, scale_varies={}\n",
            s.series_alias,
            s.storage_kinds,
            s.frame_count,
            s.estimated_contrasts,
            s.is_oblique,
            s.is_4d_dwi_candidate,
            s.scale_slope_varies
        ));
        for w in &s.warnings {
            out.push_str(&format!("      WARN: {w}\n"));
        }
        for n in &s.notes {
            out.push_str(&format!("      NOTE: {n}\n"));
        }
    }

    if !report.qiba_recommendations.is_empty() {
        out.push_str("\nQIBA MSK recommendations:\n");
        for rec in &report.qiba_recommendations {
            out.push_str(&format!(
                "  - {} -> role={}, timing_source={}, contrasts={}, scale_varies={}\n",
                rec.series_alias,
                rec.suggested_role,
                rec.recommended_timing_source.as_deref().unwrap_or("none"),
                rec.distinct_contrasts,
                rec.scale_slope_varies_across_contrasts
            ));
            for note in &rec.notes {
                out.push_str(&format!("      {note}\n"));
            }
        }
    }

    out.push_str("\nApp compatibility matrix:\n");
    for entry in &report.app_compatibility {
        let status = match entry.status {
            CommissioningStatus::Ready => "READY  ",
            CommissioningStatus::Caution => "CAUTION",
            CommissioningStatus::Blocked => "BLOCKED",
        };
        out.push_str(&format!(
            "  [{status}] {:<20} {}\n",
            entry.app_id, entry.reason
        ));
    }

    if !report.action_items.is_empty() {
        out.push_str("\nAction items:\n");
        for item in &report.action_items {
            out.push_str(&format!("  * {item}\n"));
        }
    }
    out
}

fn distinct_quantized_values<I: Iterator<Item = f64>>(iter: I) -> usize {
    iter.filter(|v| v.is_finite())
        .map(|v| (v * TIMING_QUANT_US).round() as i64)
        .collect::<BTreeSet<_>>()
        .len()
}

fn build_qiba_recommendation(
    series: &SeriesProbeSummary,
    estimated_contrasts: usize,
    distinct_te: usize,
    distinct_tr: usize,
    distinct_ti: usize,
    scale_slope_varies: bool,
    is_4d_dwi: bool,
) -> Option<QibaTimingRecommendation> {
    if is_4d_dwi {
        return None;
    }
    let desc_lower = series
        .series_description
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let proto_lower = series
        .protocol_name
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let combined = format!("{desc_lower} {proto_lower}");

    if estimated_contrasts >= 3 {
        let (timing_source, default_role, mut notes) = if distinct_tr >= 3 {
            (
                Some("trigger_time".to_string()),
                "mapss_t1rho".to_string(),
                vec![format!(
                    "Found {distinct_tr} distinct TriggerTime values; matches default qiba-msk mapss_t1rho timing_source."
                )],
            )
        } else if distinct_te >= 3 {
            (
                Some("echo_time".to_string()),
                if combined.contains("t1rho") || combined.contains("t1_rho") {
                    "mapss_t1rho".to_string()
                } else {
                    "mapss_t2".to_string()
                },
                vec![format!(
                    "Found {distinct_te} distinct EchoTime values; configure timing_source = \"echo_time\"."
                )],
            )
        } else if distinct_ti >= 3 {
            (
                Some("inversion_time".to_string()),
                "mapss_t1rho".to_string(),
                vec![format!(
                    "Found {distinct_ti} distinct InversionTime values; configure timing_source = \"inversion_time\"."
                )],
            )
        } else {
            (
                None,
                "unassigned".to_string(),
                vec![
                    "Multi-contrast series has <3 distinct TriggerTime, EchoTime, and InversionTime values; qiba-msk will fail closed until timing tag mapping is verified."
                        .to_string(),
                ],
            )
        };
        if scale_slope_varies {
            notes.push(
                "Philips private ScaleSlope varies across contrasts; FP decoding is essential for accurate relaxation fitting."
                    .to_string(),
            );
        }
        return Some(QibaTimingRecommendation {
            series_alias: series.series_alias.clone(),
            suggested_role: default_role,
            recommended_timing_source: timing_source,
            distinct_contrasts: estimated_contrasts,
            scale_slope_varies_across_contrasts: scale_slope_varies,
            notes,
        });
    }

    if combined.contains("dess") || estimated_contrasts == 2 {
        let mut notes = vec![format!(
            "Candidate {estimated_contrasts}-echo anatomical/DESS series (RSS combination supported for 1- or 2-echo DESS)."
        )];
        if scale_slope_varies {
            notes.push(
                "Echoes have distinct Philips ScaleSlope values; FP RSS decoding normalizes both echoes before combining."
                    .to_string(),
            );
        }
        return Some(QibaTimingRecommendation {
            series_alias: series.series_alias.clone(),
            suggested_role: "dess".to_string(),
            recommended_timing_source: None,
            distinct_contrasts: estimated_contrasts,
            scale_slope_varies_across_contrasts: scale_slope_varies,
            notes,
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_app_compatibility_matrix(
    report: &ProbeReport,
    storage_modes: &[MrStorageKind],
    has_fatal_export_errors: bool,
    any_missing_for: bool,
    any_unknown_completeness: bool,
    has_single_contrast_3d: bool,
    has_dwi_candidate: bool,
    has_invalid_dwi_series: bool,
    shared_frame_of_reference: bool,
    qiba_recommendations: &[QibaTimingRecommendation],
) -> Vec<AppCompatibilityEntry> {
    let mut entries = Vec::new();
    let probe_entry = AppCompatibilityEntry {
        app_id: "probe".to_string(),
        status: if report.series.is_empty() {
            CommissioningStatus::Blocked
        } else if has_fatal_export_errors || any_unknown_completeness {
            CommissioningStatus::Caution
        } else {
            CommissioningStatus::Ready
        },
        reason: if report.series.is_empty() {
            "No readable MR series found in export.".to_string()
        } else if has_fatal_export_errors {
            "Probe succeeded with export integrity warnings (see unreadable/malformed counts)."
                .to_string()
        } else if any_unknown_completeness {
            "Legacy probe report omits per-frame FoR/position completeness counters; re-run `pride-runner probe` on the DICOM export."
                .to_string()
        } else {
            "Clean Classic/Enhanced MR export verified.".to_string()
        },
    };
    entries.push(probe_entry);

    // QSMxT currently requires Classic MR (`allow_enhanced_mr = false`) magnitude + phase GRE.
    let has_enhanced = storage_modes.contains(&MrStorageKind::EnhancedMr);
    let (qsmxt_status, qsmxt_reason) = if has_fatal_export_errors || report.series.is_empty() {
        (
            CommissioningStatus::Blocked,
            "Export contains no valid MR series or has unreadable/malformed/mixed-SOP files.",
        )
    } else if has_enhanced {
        (
            CommissioningStatus::Blocked,
            "qsmxt requires Classic MR Image Storage (allow_enhanced_mr = false); scanner exported Enhanced MR.",
        )
    } else if any_missing_for {
        (
            CommissioningStatus::Blocked,
            "Export is missing FrameOfReferenceUID required for derived Classic MR export.",
        )
    } else {
        (
            CommissioningStatus::Caution,
            "Classic MR export present; verify multi-echo GRE magnitude + phase series for QSMxT.",
        )
    };
    entries.push(AppCompatibilityEntry {
        app_id: "qsmxt".to_string(),
        status: qsmxt_status,
        reason: qsmxt_reason.to_string(),
    });

    let single_3d_status = if has_fatal_export_errors {
        (
            CommissioningStatus::Blocked,
            "Export contains unreadable, malformed, or mixed-SOP MR files.",
        )
    } else if has_single_contrast_3d {
        (
            CommissioningStatus::Ready,
            "At least one single-contrast 3D Classic or Enhanced MR series with valid FoR is ready.",
        )
    } else if any_missing_for {
        (
            CommissioningStatus::Blocked,
            "No series with a valid FrameOfReferenceUID found for derived DICOM export.",
        )
    } else if any_unknown_completeness {
        (
            CommissioningStatus::Caution,
            "Legacy probe report omits per-frame FoR/position completeness counters; re-run `pride-runner probe` before confirming readiness.",
        )
    } else {
        (
            CommissioningStatus::Caution,
            "Only multi-contrast or 4D series observed; split contrasts before running single-volume 3D apps.",
        )
    };
    // Capability-based readiness for any drop-in neurodesk/webapps CLI archive (zero hardcoded app IDs).
    entries.push(AppCompatibilityEntry {
        app_id: "webapp-single-3d".to_string(),
        status: single_3d_status.0,
        reason: single_3d_status.1.to_string(),
    });
    let multi_contrast_status = if single_3d_status.0 == CommissioningStatus::Ready {
        if report.series.len() >= 2 {
            (
                CommissioningStatus::Ready,
                "At least two 3D series with valid FoR present for multi-contrast webapps.",
            )
        } else {
            (
                CommissioningStatus::Caution,
                "Only one 3D series observed; export at least two contrasts for multi-contrast webapps.",
            )
        }
    } else {
        single_3d_status
    };
    entries.push(AppCompatibilityEntry {
        app_id: "webapp-multi-contrast-3d".to_string(),
        status: multi_contrast_status.0,
        reason: multi_contrast_status.1.to_string(),
    });

    // 4D DWI webapps require >=2 diffusion-weighted volumes, complete slice positions,
    // and one consistent FrameOfReferenceUID across every frame.
    entries.push(AppCompatibilityEntry {
        app_id: "webapp-4d-dwi".to_string(),
        status: if has_fatal_export_errors || any_missing_for {
            CommissioningStatus::Blocked
        } else if has_dwi_candidate {
            CommissioningStatus::Ready
        } else if has_invalid_dwi_series {
            CommissioningStatus::Blocked
        } else {
            CommissioningStatus::Caution
        },
        reason: if has_fatal_export_errors {
            "Export contains unreadable, malformed, or mixed-SOP MR files.".to_string()
        } else if any_missing_for {
            "Export has frames missing FrameOfReferenceUID required for derived 4D DWI Classic MR export."
                .to_string()
        } else if has_dwi_candidate {
            "Multi-volume 4D diffusion series with >=2 diffusion-weighted volumes and valid geometry detected."
                .to_string()
        } else if has_invalid_dwi_series {
            "Diffusion series has mixed FrameOfReferenceUIDs or missing ImagePositionPatient; 4D DWI validator will reject it."
                .to_string()
        } else if any_unknown_completeness {
            "Legacy probe report omits per-frame FoR/position completeness counters; re-run `pride-runner probe` before confirming 4D DWI readiness."
                .to_string()
        } else {
            "No multi-volume 4D diffusion series (>=2 volumes, >=2 b>=50 volumes) observed in this export."
                .to_string()
        },
    });

    // qiba-msk requires explicit DESS + valid MAPSS T1rho (>=3 contrasts with varying timing) + complete FoR.
    let has_valid_t1rho = qiba_recommendations.iter().any(|r| {
        r.suggested_role == "mapss_t1rho"
            && r.distinct_contrasts >= 3
            && r.recommended_timing_source.is_some()
    });
    let has_explicit_dess = qiba_recommendations
        .iter()
        .any(|r| r.suggested_role == "dess");
    let (qiba_status, qiba_reason) = if has_fatal_export_errors || any_missing_for {
        (
            CommissioningStatus::Blocked,
            if any_missing_for {
                "Export contains series missing FrameOfReferenceUID; cannot run qiba-msk."
                    .to_string()
            } else {
                "Export contains unreadable, malformed, or mixed-SOP MR files.".to_string()
            },
        )
    } else if has_valid_t1rho && has_explicit_dess {
        if shared_frame_of_reference {
            (
                CommissioningStatus::Ready,
                "DESS + multi-contrast MAPSS T1rho with valid timing and shared FoR (registration=for-identity)."
                    .to_string(),
            )
        } else {
            (
                CommissioningStatus::Caution,
                "DESS + multi-contrast MAPSS T1rho detected across distinct FoRs; use registration=rigid."
                    .to_string(),
            )
        }
    } else {
        (
            CommissioningStatus::Caution,
            "Export does not yet contain both an identified DESS series and a >=3-contrast MAPSS T1rho series with varying timing tags."
                .to_string(),
        )
    };
    entries.push(AppCompatibilityEntry {
        app_id: "qiba-msk".to_string(),
        status: qiba_status,
        reason: qiba_reason,
    });

    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::TimingScalingGroup;

    fn sample_group(te: Option<f64>, tr: Option<f64>, ss: Option<f64>) -> TimingScalingGroup {
        TimingScalingGroup {
            echo_time_ms: te,
            trigger_time_ms: tr,
            inversion_time_ms: None,
            temporal_position: None,
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            philips_scale_slope: ss,
            frame_count: 16,
        }
    }

    #[test]
    fn analyzes_qiba_and_dwi_commissioning_scenarios() {
        let report = ProbeReport {
            skipped_non_mr_files: 1,
            unreadable_file_count: 0,
            malformed_mr_file_count: 0,
            series: vec![
                SeriesProbeSummary {
                    series_alias: "series_01".to_string(),
                    series_number: Some(101),
                    series_description: Some("3D_qDESS_sag".to_string()),
                    protocol_name: None,
                    storage_kinds: vec![MrStorageKind::EnhancedMr],
                    frame_count: 32,
                    frame_of_reference_aliases: vec!["for_01".to_string()],
                    missing_for_frame_count: Some(0),
                    missing_position_frame_count: Some(0),
                    matrix_sizes: vec![(64, 64)],
                    pixel_spacing_mm: Some([0.5, 0.5]),
                    slice_thickness_mm: Some(1.5),
                    is_oblique: false,
                    estimated_contrast_count: 2,
                    distinct_echo_count: 2,
                    diffusion_b_values: Vec::new(),
                    has_diffusion_gradients: false,
                    dwi_weighted_volume_count: 0,
                    timing_scaling_groups: vec![
                        sample_group(Some(5.0), None, Some(1.2)),
                        sample_group(Some(25.0), None, Some(0.8)),
                    ],
                    has_philips_scale_slope: true,
                    distinct_scaling_count: 2,
                },
                SeriesProbeSummary {
                    series_alias: "series_02".to_string(),
                    series_number: Some(201),
                    series_description: Some("MAPSS_T1rho".to_string()),
                    protocol_name: None,
                    storage_kinds: vec![MrStorageKind::EnhancedMr],
                    frame_count: 64,
                    frame_of_reference_aliases: vec!["for_02".to_string()],
                    missing_for_frame_count: Some(0),
                    missing_position_frame_count: Some(0),
                    matrix_sizes: vec![(64, 64)],
                    pixel_spacing_mm: Some([0.5, 0.5]),
                    slice_thickness_mm: Some(3.0),
                    is_oblique: true,
                    estimated_contrast_count: 4,
                    distinct_echo_count: 1,
                    diffusion_b_values: Vec::new(),
                    has_diffusion_gradients: false,
                    dwi_weighted_volume_count: 0,
                    timing_scaling_groups: vec![
                        sample_group(Some(3.0), Some(0.0), Some(2.0)),
                        sample_group(Some(3.0), Some(10.0), Some(2.5)),
                        sample_group(Some(3.0), Some(40.0), Some(3.0)),
                        sample_group(Some(3.0), Some(80.0), Some(3.5)),
                    ],
                    has_philips_scale_slope: true,
                    distinct_scaling_count: 4,
                },
                SeriesProbeSummary {
                    series_alias: "series_03".to_string(),
                    series_number: Some(301),
                    series_description: Some("DWI_b1000".to_string()),
                    protocol_name: None,
                    storage_kinds: vec![MrStorageKind::ClassicMr],
                    frame_count: 120,
                    frame_of_reference_aliases: vec!["for_02".to_string()],
                    missing_for_frame_count: Some(0),
                    missing_position_frame_count: Some(0),
                    matrix_sizes: vec![(96, 96)],
                    pixel_spacing_mm: Some([2.0, 2.0]),
                    slice_thickness_mm: Some(2.0),
                    is_oblique: false,
                    estimated_contrast_count: 6,
                    distinct_echo_count: 1,
                    diffusion_b_values: vec![0.0, 1000.0],
                    has_diffusion_gradients: true,
                    dwi_weighted_volume_count: 5,
                    timing_scaling_groups: vec![sample_group(Some(80.0), None, Some(1.0))],
                    has_philips_scale_slope: true,
                    distinct_scaling_count: 1,
                },
            ],
        };

        let comm = analyze_probe_report(&report);
        assert!(!comm.shared_frame_of_reference);
        assert_eq!(comm.recommended_qiba_registration, "rigid");
        assert_eq!(comm.qiba_recommendations.len(), 2);
        assert_eq!(
            comm.qiba_recommendations[1]
                .recommended_timing_source
                .as_deref(),
            Some("trigger_time")
        );
        assert!(comm.qiba_recommendations[1].scale_slope_varies_across_contrasts);

        let dwi_entry = comm
            .app_compatibility
            .iter()
            .find(|e| e.app_id == "webapp-4d-dwi")
            .unwrap();
        assert_eq!(dwi_entry.status, CommissioningStatus::Ready);

        let qsmxt_entry = comm
            .app_compatibility
            .iter()
            .find(|e| e.app_id == "qsmxt")
            .unwrap();
        assert_eq!(qsmxt_entry.status, CommissioningStatus::Blocked);

        let qiba_entry = comm
            .app_compatibility
            .iter()
            .find(|e| e.app_id == "qiba-msk")
            .unwrap();
        assert_eq!(qiba_entry.status, CommissioningStatus::Caution);

        let summary = render_commissioning_summary(&comm);
        assert!(summary.contains("Recommended qiba-msk registration: rigid"));
        assert!(summary.contains("webapp-4d-dwi"));
        assert!(summary.contains("[BLOCKED] qsmxt"));
    }

    #[test]
    fn commissioning_never_marks_single_dwi_or_missing_for_t2_only_qiba_ready() {
        // Case 1: Single directional DWI volume (1 volume per slice) -> dwidenoise must NOT be Ready.
        let single_dwi = ProbeReport {
            skipped_non_mr_files: 0,
            unreadable_file_count: 0,
            malformed_mr_file_count: 0,
            series: vec![SeriesProbeSummary {
                series_alias: "series_01".to_string(),
                series_number: Some(1),
                series_description: Some("DWI_single_dir".to_string()),
                protocol_name: None,
                storage_kinds: vec![MrStorageKind::ClassicMr],
                frame_count: 16,
                frame_of_reference_aliases: vec!["for_01".to_string()],
                missing_for_frame_count: Some(0),
                missing_position_frame_count: Some(0),
                matrix_sizes: vec![(64, 64)],
                pixel_spacing_mm: Some([2.0, 2.0]),
                slice_thickness_mm: Some(2.0),
                is_oblique: false,
                estimated_contrast_count: 1,
                distinct_echo_count: 1,
                diffusion_b_values: vec![1000.0],
                has_diffusion_gradients: true,
                dwi_weighted_volume_count: 1,
                timing_scaling_groups: vec![sample_group(Some(80.0), None, None)],
                has_philips_scale_slope: false,
                distinct_scaling_count: 1,
            }],
        };
        let comm1 = analyze_probe_report(&single_dwi);
        let dwi_status = comm1
            .app_compatibility
            .iter()
            .find(|e| e.app_id == "webapp-4d-dwi")
            .unwrap()
            .status;
        assert_ne!(dwi_status, CommissioningStatus::Ready);

        // Case 2: Routine axial T2 + MAPSS T2 with missing FoR -> qiba-msk must NOT be Ready and
        // shared_frame_of_reference must be false.
        let missing_for_t2 = ProbeReport {
            skipped_non_mr_files: 0,
            unreadable_file_count: 0,
            malformed_mr_file_count: 0,
            series: vec![
                SeriesProbeSummary {
                    series_alias: "series_01".to_string(),
                    series_number: Some(1),
                    series_description: Some("AX_T2W".to_string()),
                    protocol_name: None,
                    storage_kinds: vec![MrStorageKind::ClassicMr],
                    frame_count: 16,
                    frame_of_reference_aliases: vec!["for_01".to_string()],
                    missing_for_frame_count: Some(0),
                    missing_position_frame_count: Some(0),
                    matrix_sizes: vec![(64, 64)],
                    pixel_spacing_mm: Some([0.5, 0.5]),
                    slice_thickness_mm: Some(3.0),
                    is_oblique: false,
                    estimated_contrast_count: 1,
                    distinct_echo_count: 1,
                    diffusion_b_values: Vec::new(),
                    has_diffusion_gradients: false,
                    dwi_weighted_volume_count: 0,
                    timing_scaling_groups: vec![sample_group(Some(90.0), None, None)],
                    has_philips_scale_slope: false,
                    distinct_scaling_count: 1,
                },
                SeriesProbeSummary {
                    series_alias: "series_02".to_string(),
                    series_number: Some(2),
                    series_description: Some("MAPSS_T2".to_string()),
                    protocol_name: None,
                    storage_kinds: vec![MrStorageKind::ClassicMr],
                    frame_count: 64,
                    frame_of_reference_aliases: Vec::new(),
                    missing_for_frame_count: Some(64),
                    missing_position_frame_count: Some(0),
                    matrix_sizes: vec![(64, 64)],
                    pixel_spacing_mm: Some([0.5, 0.5]),
                    slice_thickness_mm: Some(3.0),
                    is_oblique: false,
                    estimated_contrast_count: 4,
                    distinct_echo_count: 4,
                    diffusion_b_values: Vec::new(),
                    has_diffusion_gradients: false,
                    dwi_weighted_volume_count: 0,
                    timing_scaling_groups: vec![
                        sample_group(Some(10.0), None, None),
                        sample_group(Some(20.0), None, None),
                        sample_group(Some(30.0), None, None),
                        sample_group(Some(40.0), None, None),
                    ],
                    has_philips_scale_slope: false,
                    distinct_scaling_count: 1,
                },
            ],
        };
        let comm2 = analyze_probe_report(&missing_for_t2);
        assert!(!comm2.shared_frame_of_reference);
        let qiba_status = comm2
            .app_compatibility
            .iter()
            .find(|e| e.app_id == "qiba-msk")
            .unwrap()
            .status;
        assert_eq!(qiba_status, CommissioningStatus::Blocked);

        // Case 3a: Partial missing FrameOfReferenceUID on a single frame of a 4D DWI series ->
        // shared_frame_of_reference must be false and dwidenoise must be Blocked.
        let partial_missing_for_dwi = ProbeReport {
            skipped_non_mr_files: 0,
            unreadable_file_count: 0,
            malformed_mr_file_count: 0,
            series: vec![SeriesProbeSummary {
                series_alias: "series_01".to_string(),
                series_number: Some(1),
                series_description: Some("DWI_partial_for".to_string()),
                protocol_name: None,
                storage_kinds: vec![MrStorageKind::ClassicMr],
                frame_count: 24,
                frame_of_reference_aliases: vec!["for_01".to_string()],
                missing_for_frame_count: Some(1),
                missing_position_frame_count: Some(0),
                matrix_sizes: vec![(64, 64)],
                pixel_spacing_mm: Some([2.0, 2.0]),
                slice_thickness_mm: Some(2.0),
                is_oblique: false,
                estimated_contrast_count: 4,
                distinct_echo_count: 1,
                diffusion_b_values: vec![0.0, 1000.0],
                has_diffusion_gradients: true,
                dwi_weighted_volume_count: 3,
                timing_scaling_groups: vec![sample_group(Some(80.0), None, None)],
                has_philips_scale_slope: false,
                distinct_scaling_count: 1,
            }],
        };
        let comm3a = analyze_probe_report(&partial_missing_for_dwi);
        assert!(!comm3a.shared_frame_of_reference);
        assert_eq!(
            comm3a
                .app_compatibility
                .iter()
                .find(|e| e.app_id == "webapp-4d-dwi")
                .unwrap()
                .status,
            CommissioningStatus::Blocked
        );

        // Case 3b: Mixed FrameOfReferenceUIDs inside one DWI series -> dwidenoise must be Blocked.
        let mixed_for_dwi = ProbeReport {
            skipped_non_mr_files: 0,
            unreadable_file_count: 0,
            malformed_mr_file_count: 0,
            series: vec![SeriesProbeSummary {
                series_alias: "series_01".to_string(),
                series_number: Some(1),
                series_description: Some("DWI_mixed_for".to_string()),
                protocol_name: None,
                storage_kinds: vec![MrStorageKind::ClassicMr],
                frame_count: 24,
                frame_of_reference_aliases: vec!["for_01".to_string(), "for_02".to_string()],
                missing_for_frame_count: Some(0),
                missing_position_frame_count: Some(0),
                matrix_sizes: vec![(64, 64)],
                pixel_spacing_mm: Some([2.0, 2.0]),
                slice_thickness_mm: Some(2.0),
                is_oblique: false,
                estimated_contrast_count: 4,
                distinct_echo_count: 1,
                diffusion_b_values: vec![0.0, 1000.0],
                has_diffusion_gradients: true,
                dwi_weighted_volume_count: 3,
                timing_scaling_groups: vec![sample_group(Some(80.0), None, None)],
                has_philips_scale_slope: false,
                distinct_scaling_count: 1,
            }],
        };
        let comm3b = analyze_probe_report(&mixed_for_dwi);
        assert!(!comm3b.shared_frame_of_reference);
        assert_eq!(
            comm3b
                .app_compatibility
                .iter()
                .find(|e| e.app_id == "webapp-4d-dwi")
                .unwrap()
                .status,
            CommissioningStatus::Blocked
        );

        // Case 3c: Two b=0 + one b=1000 with missing ImagePositionPatient -> dwidenoise must NOT be Ready.
        let two_b0_one_b1000_missing_pos = ProbeReport {
            skipped_non_mr_files: 0,
            unreadable_file_count: 0,
            malformed_mr_file_count: 0,
            series: vec![SeriesProbeSummary {
                series_alias: "series_01".to_string(),
                series_number: Some(1),
                series_description: Some("DWI_2b0_1b1000".to_string()),
                protocol_name: None,
                storage_kinds: vec![MrStorageKind::ClassicMr],
                frame_count: 18,
                frame_of_reference_aliases: vec!["for_01".to_string()],
                missing_for_frame_count: Some(0),
                missing_position_frame_count: Some(1),
                matrix_sizes: vec![(64, 64)],
                pixel_spacing_mm: Some([2.0, 2.0]),
                slice_thickness_mm: Some(2.0),
                is_oblique: false,
                estimated_contrast_count: 0,
                distinct_echo_count: 1,
                diffusion_b_values: vec![0.0, 1000.0],
                has_diffusion_gradients: true,
                dwi_weighted_volume_count: 0,
                timing_scaling_groups: vec![
                    TimingScalingGroup {
                        echo_time_ms: Some(80.0),
                        trigger_time_ms: None,
                        inversion_time_ms: None,
                        temporal_position: Some(1),
                        rescale_slope: 1.0,
                        rescale_intercept: 0.0,
                        philips_scale_slope: None,
                        frame_count: 6,
                    },
                    TimingScalingGroup {
                        echo_time_ms: Some(80.0),
                        trigger_time_ms: None,
                        inversion_time_ms: None,
                        temporal_position: Some(2),
                        rescale_slope: 1.0,
                        rescale_intercept: 0.0,
                        philips_scale_slope: None,
                        frame_count: 6,
                    },
                    TimingScalingGroup {
                        echo_time_ms: Some(80.0),
                        trigger_time_ms: None,
                        inversion_time_ms: None,
                        temporal_position: Some(3),
                        rescale_slope: 1.0,
                        rescale_intercept: 0.0,
                        philips_scale_slope: None,
                        frame_count: 6,
                    },
                ],
                has_philips_scale_slope: false,
                distinct_scaling_count: 1,
            }],
        };
        let comm3c = analyze_probe_report(&two_b0_one_b1000_missing_pos);
        assert_eq!(
            comm3c
                .app_compatibility
                .iter()
                .find(|e| e.app_id == "webapp-4d-dwi")
                .unwrap()
                .status,
            CommissioningStatus::Blocked
        );

        // Case 4: Legacy saved ProbeReport JSON omitting missing_for_frame_count and
        // missing_position_frame_count must treat completeness as unknown (never default to 0),
        // keeping shared_frame_of_reference=false and dwidenoise/bison at Caution (never Ready).
        let legacy_json = r#"{
            "skipped_non_mr_files": 0,
            "unreadable_file_count": 0,
            "malformed_mr_file_count": 0,
            "series": [{
                "series_alias": "series_01",
                "series_number": 1,
                "storage_kinds": ["classic-mr"],
                "frame_count": 24,
                "frame_of_reference_aliases": ["for_01"],
                "matrix_sizes": [[64, 64]],
                "estimated_contrast_count": 4,
                "distinct_echo_count": 1,
                "diffusion_b_values": [0.0, 1000.0],
                "has_diffusion_gradients": true,
                "dwi_weighted_volume_count": 3,
                "timing_scaling_groups": [],
                "has_philips_scale_slope": false,
                "distinct_scaling_count": 1
            }]
        }"#;
        let legacy_probe: ProbeReport = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy_probe.series[0].missing_for_frame_count, None);
        assert_eq!(legacy_probe.series[0].missing_position_frame_count, None);
        let comm4 = analyze_probe_report(&legacy_probe);
        assert!(!comm4.shared_frame_of_reference);
        assert!(
            comm4
                .app_compatibility
                .iter()
                .all(|e| e.status != CommissioningStatus::Ready),
            "legacy probe JSON without completeness counters must never mark any app Ready: {:?}",
            comm4.app_compatibility
        );
        assert_eq!(
            comm4
                .app_compatibility
                .iter()
                .find(|e| e.app_id == "probe")
                .unwrap()
                .status,
            CommissioningStatus::Caution
        );
        assert_eq!(
            comm4
                .app_compatibility
                .iter()
                .find(|e| e.app_id == "webapp-4d-dwi")
                .unwrap()
                .status,
            CommissioningStatus::Caution
        );
        assert!(comm4
            .action_items
            .iter()
            .any(|item| item.contains("re-run `pride-runner probe`")));
    }
}
