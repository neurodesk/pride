//! DESS-to-MAPSS cartilage mask alignment using DICOM `FrameOfReferenceUID` physical LPS
//! coordinates with dynamic per-axis sub-voxel supersampling.

use std::collections::BTreeMap;

use ndarray::Array3;
use pride_dicom::pixels::StackGeometry;

use crate::{QibaError, Result};

const MAX_SUPERSAMPLE_FACTOR: usize = 16;

/// Supported DESS-to-MAPSS alignment strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignmentMode {
    /// Physical LPS identity mapping requiring identical `FrameOfReferenceUID` on DESS and MAPSS.
    ForIdentity,
}

impl AlignmentMode {
    /// Parse an option string from `app.toml` / PRIDE XML.
    ///
    /// # Errors
    /// Returns [`QibaError::InvalidAlignment`] for unsupported alignment mode names.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "for-identity" => Ok(Self::ForIdentity),
            other => Err(QibaError::InvalidAlignment {
                reason: format!(
                    "unsupported registration mode '{other}' (supported: 'for-identity')"
                ),
            }),
        }
    }
}

/// Output of projecting a high-resolution DESS cartilage label map onto the MAPSS voxel grid.
#[derive(Debug, Clone)]
pub struct ProjectionSummary {
    /// Projected cartilage labels on the MAPSS grid `(columns, rows, slices)`.
    pub labels: Array3<u16>,
    /// Per-axis sub-voxel supersampling factors `[col, row, slice]` derived from
    /// `ceil(target_spacing / source_spacing)` using actual inter-slice center steps.
    pub supersample_factors: [usize; 3],
    /// Count of positive (`> 0`) cartilage voxels on the target MAPSS grid.
    pub positive_voxels: usize,
}

/// Project `source_labels` (on `source_geom`, e.g. thin-slice DESS) onto `target_geom` (e.g. thick-
/// slice MAPSS T1rho) via physical LPS coordinates.
///
/// Enforces matching `FrameOfReferenceUID`, computes dynamic per-axis supersampling
/// `ceil(target_spacing / source_spacing)` using actual inter-slice center steps (`slice_spacing_mm`),
/// and applies one unambiguous occupancy rule: a target voxel receives positive label `L` if and
/// only if `L` covers at least `50%` (`count * 2 >= total_subvoxels`) of its sub-voxel samples;
/// otherwise it receives `0` (background).
///
/// # Errors
/// Returns [`QibaError::DimensionMismatch`], [`QibaError::FrameOfReferenceMismatch`], or
/// [`QibaError::InvalidAlignment`].
pub fn project_labels_for_identity(
    source_labels: &Array3<u16>,
    source_geom: &StackGeometry,
    target_geom: &StackGeometry,
) -> Result<ProjectionSummary> {
    if source_labels.dim() != source_geom.shape() {
        return Err(QibaError::DimensionMismatch {
            reason: format!(
                "source label shape {:?} does not match DESS geometry {:?}",
                source_labels.dim(),
                source_geom.shape()
            ),
        });
    }
    if source_geom.frame_of_reference_uid != target_geom.frame_of_reference_uid {
        return Err(QibaError::FrameOfReferenceMismatch {
            dess: source_geom.frame_of_reference_uid.clone(),
            mapss: target_geom.frame_of_reference_uid.clone(),
        });
    }

    let sub_col = supersample_factor(
        target_geom.plane.column_spacing_mm,
        source_geom.plane.column_spacing_mm,
    )?;
    let sub_row = supersample_factor(
        target_geom.plane.row_spacing_mm,
        source_geom.plane.row_spacing_mm,
    )?;
    let sub_slc = supersample_factor(target_geom.slice_spacing_mm, source_geom.slice_spacing_mm)?;

    let total_sub = sub_col * sub_row * sub_slc;
    let col_offsets = subvoxel_offsets(sub_col);
    let row_offsets = subvoxel_offsets(sub_row);
    let slc_offsets = subvoxel_offsets(sub_slc);

    let (src_nx, src_ny, src_nz) = source_labels.dim();
    let (tgt_nx, tgt_ny, tgt_nz) = target_geom.shape();
    let mut out = Array3::<u16>::zeros((tgt_nx, tgt_ny, tgt_nz));
    let mut positive_voxels = 0usize;
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();

    for tk in 0..tgt_nz {
        for tr in 0..tgt_ny {
            for tc in 0..tgt_nx {
                counts.clear();
                for &dk in &slc_offsets {
                    for &dr in &row_offsets {
                        for &dc in &col_offsets {
                            let lps = target_geom.continuous_voxel_to_lps(
                                tc as f64 + dc,
                                tr as f64 + dr,
                                tk as f64 + dk,
                            );
                            let sv = source_geom.lps_to_continuous_voxel(lps);
                            let sc = sv[0].round();
                            let sr = sv[1].round();
                            let sk = sv[2].round();
                            if sc < 0.0 || sr < 0.0 || sk < 0.0 {
                                continue;
                            }
                            let (scu, sru, sku) = (sc as usize, sr as usize, sk as usize);
                            if scu >= src_nx || sru >= src_ny || sku >= src_nz {
                                continue;
                            }
                            let lbl = source_labels[[scu, sru, sku]];
                            if lbl > 0 {
                                *counts.entry(lbl).or_insert(0) += 1;
                            }
                        }
                    }
                }

                // Single unambiguous voting rule: positive label must occupy >= 50% of sub-voxels
                // (deterministic tie-break by smallest label ID if two labels hit exact 50%).
                let winner = counts
                    .iter()
                    .filter(|(_, &cnt)| cnt * 2 >= total_sub)
                    .max_by(|(la, ca), (lb, cb)| ca.cmp(cb).then_with(|| lb.cmp(la)))
                    .map(|(&lbl, _)| lbl)
                    .unwrap_or(0);

                if winner > 0 {
                    out[[tc, tr, tk]] = winner;
                    positive_voxels += 1;
                }
            }
        }
    }

    Ok(ProjectionSummary {
        labels: out,
        supersample_factors: [sub_col, sub_row, sub_slc],
        positive_voxels,
    })
}

fn supersample_factor(target_spacing_mm: f64, source_spacing_mm: f64) -> Result<usize> {
    if !target_spacing_mm.is_finite()
        || !source_spacing_mm.is_finite()
        || target_spacing_mm <= 0.0
        || source_spacing_mm <= 0.0
    {
        return Err(QibaError::InvalidAlignment {
            reason: format!(
                "non-positive voxel spacing (target={target_spacing_mm}, source={source_spacing_mm})"
            ),
        });
    }
    let ratio = (target_spacing_mm / source_spacing_mm).ceil();
    let clamped = ratio.clamp(1.0, MAX_SUPERSAMPLE_FACTOR as f64) as usize;
    Ok(clamped)
}

fn subvoxel_offsets(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| ((i as f64) + 0.5) / (n as f64) - 0.5)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use pride_dicom::catalog::{FrameRecord, MrStorageKind};
    use pride_dicom::philips::PhilipsIntensityScaling;
    use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

    fn make_geom(
        for_uid: &str,
        cols: usize,
        rows: usize,
        pixel_mm: f64,
        slice_zs: &[f64],
        thickness_mm: f64,
    ) -> StackGeometry {
        let frames: Vec<FrameRecord> = slice_zs
            .iter()
            .enumerate()
            .map(|(i, &z)| FrameRecord {
                path: PathBuf::from(format!("s{i}.dcm")),
                frame_index: 0,
                storage_kind: MrStorageKind::ClassicMr,
                sop_class_uid: CLASSIC_MR_IMAGE_STORAGE.to_string(),
                sop_instance_uid: format!("2.25.1.{i}"),
                study_instance_uid: "2.25.1".to_string(),
                series_instance_uid: "2.25.2".to_string(),
                frame_of_reference_uid: Some(for_uid.to_string()),
                series_number: Some(1),
                series_description: None,
                protocol_name: None,
                image_type: None,
                rows: Some(rows),
                columns: Some(cols),
                position_lps: Some([0.0, 0.0, z]),
                orientation_lps: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
                pixel_spacing_mm: Some([pixel_mm, pixel_mm]),
                slice_thickness_mm: Some(thickness_mm),
                echo_time_ms: Some(5.0),
                repetition_time_ms: None,
                flip_angle_deg: None,
                trigger_time_ms: None,
                inversion_time_ms: None,
                temporal_position: None,
                in_stack_position_number: None,
                intensity_scaling: PhilipsIntensityScaling {
                    rescale_slope: 1.0,
                    rescale_intercept: 0.0,
                    scale_slope: None,
                    scale_intercept: None,
                },
            })
            .collect();
        let refs: Vec<&FrameRecord> = frames.iter().collect();
        StackGeometry::from_ordered_frames(&refs).unwrap()
    }

    #[test]
    fn supersamples_thin_dess_into_thick_mapss_with_half_coverage_threshold() {
        // Thin DESS: 0.5 mm in-plane, 0.75 mm slices (z = 0.0, 0.75, 1.5, 2.25, 3.0, 3.75, 4.5, 5.25).
        let dess_zs: Vec<f64> = (0..8).map(|i| i as f64 * 0.75).collect();
        let dess_geom = make_geom("2.25.999", 8, 8, 0.5, &dess_zs, 0.75);
        // Thick MAPSS: 1.0 mm in-plane, 3.0 mm slice step (z = 1.125, 4.125 -> covers z=[0..2.25] & [3..5.25]).
        let mapss_geom = make_geom("2.25.999", 4, 4, 1.0, &[1.125, 4.125], 3.0);

        let mut dess_labels = Array3::<u16>::zeros((8, 8, 8));
        // Fill full MAPSS voxel (col=1, row=1, slice=0) with label 1 (100% coverage -> label 1).
        for k in 0..4 {
            for r in 1..4 {
                for c in 1..4 {
                    dess_labels[[c, r, k]] = 1;
                }
            }
        }
        // Only fill 1 thin slice at MAPSS voxel (col=3, row=3, slice=1) -> 25% coverage -> must become 0!
        dess_labels[[6, 6, 4]] = 2;

        let proj = project_labels_for_identity(&dess_labels, &dess_geom, &mapss_geom).unwrap();
        assert_eq!(proj.supersample_factors, [2, 2, 4]);
        assert_eq!(proj.labels[[1, 1, 0]], 1);
        assert_eq!(proj.labels[[3, 3, 1]], 0);
    }

    #[test]
    fn rejects_mismatched_frame_of_reference_uid() {
        let dess = make_geom("2.25.100", 4, 4, 0.5, &[0.0, 1.0], 1.0);
        let mapss = make_geom("2.25.200", 4, 4, 0.5, &[0.0, 1.0], 1.0);
        let labels = Array3::<u16>::zeros((4, 4, 2));
        let err = project_labels_for_identity(&labels, &dess, &mapss).unwrap_err();
        assert!(matches!(err, QibaError::FrameOfReferenceMismatch { .. }));
    }
}
