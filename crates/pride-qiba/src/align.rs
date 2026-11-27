//! DESS-to-MAPSS cartilage mask alignment using DICOM `FrameOfReferenceUID` physical LPS
//! coordinates with cross-axis Jacobian sub-voxel supersampling.

use std::collections::BTreeMap;

use ndarray::Array3;
use pride_dicom::pixels::StackGeometry;

use crate::{QibaError, Result};

const MIN_SUPERSAMPLE_FACTOR: usize = 9;
const MAX_SUPERSAMPLE_FACTOR: usize = 15;
const BOUNDARY_OVERSAMPLE_MULTIPLIER: f64 = 8.0;
const AXIS_ALIGNED_TOLERANCE: f64 = 1e-9;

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
    /// Per-axis odd sub-voxel supersampling factors `[col, row, slice]` derived from the target-to-
    /// source Jacobian column norms (`ceil(8 * ||J_axis||)` forced odd in `9..=15`) used for
    /// non-axis-aligned oblique boundary voxels (axis/permutation-aligned voxels use exact
    /// analytical 3D box intersection).
    pub supersample_factors: [usize; 3],
    /// Count of positive (`> 0`) cartilage voxels on the target MAPSS grid.
    pub positive_voxels: usize,
}

/// Project `source_labels` (on `source_geom`, e.g. thin-slice DESS) onto `target_geom` (e.g. thick-
/// slice MAPSS T1rho) via physical LPS coordinates.
///
/// Enforces matching `FrameOfReferenceUID`, computes per-axis supersampling from the composed 3x3
/// target-to-source Jacobian `J = inv(source_lps_affine) * target_lps_affine` (capturing cross-axis
/// resolution ratios on oblique grids), accelerates uniform background/interior voxels via exact
/// 8-corner bounding-box checks, and applies one unambiguous occupancy rule on boundary voxels: a
/// target voxel receives positive label `L` if and only if `L` covers at least `50%`
/// (`count * 2 >= total_subvoxels`) of its sub-voxel samples; otherwise it receives `0`.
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

    let jacobian = target_to_source_jacobian(source_geom, target_geom);
    let axis_aligned = is_axis_or_permutation_aligned(&jacobian);
    let [sub_col, sub_row, sub_slc] = jacobian_supersample_factors(&jacobian)?;
    let total_sub = sub_col * sub_row * sub_slc;
    let col_offsets = subvoxel_offsets(sub_col);
    let row_offsets = subvoxel_offsets(sub_row);
    let slc_offsets = subvoxel_offsets(sub_slc);

    let (src_nx, src_ny, src_nz) = source_labels.dim();
    let (tgt_nx, tgt_ny, tgt_nz) = target_geom.shape();
    let mut out = Array3::<u16>::zeros((tgt_nx, tgt_ny, tgt_nz));
    let mut positive_voxels = 0usize;
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    let mut frac_volumes: BTreeMap<u16, f64> = BTreeMap::new();

    for tk in 0..tgt_nz {
        for tr in 0..tgt_ny {
            for tc in 0..tgt_nx {
                let bounds = target_voxel_source_bounds(source_geom, target_geom, tc, tr, tk);
                if let Some(fast_label) = fast_classify_from_bounds(source_labels, &bounds) {
                    if fast_label > 0 {
                        out[[tc, tr, tk]] = fast_label;
                        positive_voxels += 1;
                    }
                    continue;
                }

                let winner = if axis_aligned {
                    exact_axis_aligned_overlap_vote(source_labels, &bounds, &mut frac_volumes)
                } else {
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
                    counts
                        .iter()
                        .filter(|(_, &cnt)| cnt * 2 >= total_sub)
                        .max_by(|(la, ca), (lb, cb)| ca.cmp(cb).then_with(|| lb.cmp(la)))
                        .map(|(&lbl, _)| lbl)
                        .unwrap_or(0)
                };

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

struct SourceBounds {
    min_s: [f64; 3],
    max_s: [f64; 3],
}

fn target_voxel_source_bounds(
    source_geom: &StackGeometry,
    target_geom: &StackGeometry,
    tc: usize,
    tr: usize,
    tk: usize,
) -> SourceBounds {
    let mut min_s = [f64::INFINITY; 3];
    let mut max_s = [f64::NEG_INFINITY; 3];
    for dc in [-0.5_f64, 0.5] {
        for dr in [-0.5_f64, 0.5] {
            for dk in [-0.5_f64, 0.5] {
                let lps = target_geom.continuous_voxel_to_lps(
                    tc as f64 + dc,
                    tr as f64 + dr,
                    tk as f64 + dk,
                );
                let sv = source_geom.lps_to_continuous_voxel(lps);
                for axis in 0..3 {
                    min_s[axis] = min_s[axis].min(sv[axis]);
                    max_s[axis] = max_s[axis].max(sv[axis]);
                }
            }
        }
    }
    SourceBounds { min_s, max_s }
}

/// Fast exact classification of a target voxel from its projected 8-corner source bounding box:
/// - Returns `Some(0)` if the bounding box contains no positive source labels.
/// - Returns `Some(L)` if the target voxel lies completely inside the source volume and every
///   source voxel in its bounding box carries the exact same positive label `L`.
/// - Returns `None` for boundary/mixed voxels requiring exact overlap or sub-voxel quadrature.
fn fast_classify_from_bounds(source_labels: &Array3<u16>, bounds: &SourceBounds) -> Option<u16> {
    let (src_nx, src_ny, src_nz) = source_labels.dim();
    let dims = [src_nx, src_ny, src_nz];
    let completely_inside =
        (0..3).all(|a| bounds.min_s[a] >= -0.5 && bounds.max_s[a] <= (dims[a] as f64) - 0.5);

    let lo_c = (bounds.min_s[0].floor() as isize - 1).max(0) as usize;
    let hi_c = (bounds.max_s[0].ceil() as isize + 1).min(src_nx as isize - 1);
    let lo_r = (bounds.min_s[1].floor() as isize - 1).max(0) as usize;
    let hi_r = (bounds.max_s[1].ceil() as isize + 1).min(src_ny as isize - 1);
    let lo_k = (bounds.min_s[2].floor() as isize - 1).max(0) as usize;
    let hi_k = (bounds.max_s[2].ceil() as isize + 1).min(src_nz as isize - 1);

    if hi_c < lo_c as isize || hi_r < lo_r as isize || hi_k < lo_k as isize {
        return Some(0);
    }

    let mut seen_label: Option<u16> = None;
    let mut any_zero = false;
    for sk in lo_k..=(hi_k as usize) {
        for sr in lo_r..=(hi_r as usize) {
            for sc in lo_c..=(hi_c as usize) {
                let lbl = source_labels[[sc, sr, sk]];
                if lbl == 0 {
                    any_zero = true;
                } else {
                    match seen_label {
                        None => seen_label = Some(lbl),
                        Some(prev) if prev == lbl => {}
                        Some(_) => return None,
                    }
                }
            }
        }
    }

    match seen_label {
        None => Some(0),
        Some(lbl) if completely_inside && !any_zero => Some(lbl),
        Some(_) => None,
    }
}

/// Exact analytical 3D box-intersection occupancy vote for axis-aligned or permutation-aligned
/// target/source grids (zero quadrature error at the 50% coverage cutoff).
fn exact_axis_aligned_overlap_vote(
    source_labels: &Array3<u16>,
    bounds: &SourceBounds,
    volumes: &mut BTreeMap<u16, f64>,
) -> u16 {
    volumes.clear();
    let total_vol = (bounds.max_s[0] - bounds.min_s[0])
        * (bounds.max_s[1] - bounds.min_s[1])
        * (bounds.max_s[2] - bounds.min_s[2]);
    if !total_vol.is_finite() || total_vol <= 0.0 {
        return 0;
    }

    let (src_nx, src_ny, src_nz) = source_labels.dim();
    let lo_c = (bounds.min_s[0] + 0.5).floor().max(0.0) as usize;
    let hi_c = ((bounds.max_s[0] + 0.5).ceil() as isize - 1).min(src_nx as isize - 1);
    let lo_r = (bounds.min_s[1] + 0.5).floor().max(0.0) as usize;
    let hi_r = ((bounds.max_s[1] + 0.5).ceil() as isize - 1).min(src_ny as isize - 1);
    let lo_k = (bounds.min_s[2] + 0.5).floor().max(0.0) as usize;
    let hi_k = ((bounds.max_s[2] + 0.5).ceil() as isize - 1).min(src_nz as isize - 1);

    if hi_c < lo_c as isize || hi_r < lo_r as isize || hi_k < lo_k as isize {
        return 0;
    }

    for sk in lo_k..=(hi_k as usize) {
        let ov_k =
            (bounds.max_s[2].min(sk as f64 + 0.5) - bounds.min_s[2].max(sk as f64 - 0.5)).max(0.0);
        if ov_k <= 0.0 {
            continue;
        }
        for sr in lo_r..=(hi_r as usize) {
            let ov_r = (bounds.max_s[1].min(sr as f64 + 0.5)
                - bounds.min_s[1].max(sr as f64 - 0.5))
            .max(0.0);
            if ov_r <= 0.0 {
                continue;
            }
            for sc in lo_c..=(hi_c as usize) {
                let lbl = source_labels[[sc, sr, sk]];
                if lbl == 0 {
                    continue;
                }
                let ov_c = (bounds.max_s[0].min(sc as f64 + 0.5)
                    - bounds.min_s[0].max(sc as f64 - 0.5))
                .max(0.0);
                if ov_c > 0.0 {
                    *volumes.entry(lbl).or_insert(0.0) += ov_c * ov_r * ov_k;
                }
            }
        }
    }

    let threshold = total_vol * (0.5 - 1e-12);
    volumes
        .iter()
        .filter(|(_, &vol)| vol >= threshold)
        .max_by(|(la, va), (lb, vb)| va.total_cmp(vb).then_with(|| lb.cmp(la)))
        .map(|(&lbl, _)| lbl)
        .unwrap_or(0)
}

fn target_to_source_jacobian(
    source_geom: &StackGeometry,
    target_geom: &StackGeometry,
) -> [[f64; 3]; 3] {
    let inv_src = source_geom.inv_lps_affine();
    let tgt = target_geom.lps_affine();
    std::array::from_fn(|src_axis| {
        std::array::from_fn(|tgt_axis| {
            (0..3)
                .map(|k| inv_src[src_axis][k] * tgt[k][tgt_axis])
                .sum::<f64>()
        })
    })
}

/// Returns `true` when every column of `jacobian` has exactly one dominant non-zero entry (i.e.
/// the target grid axes are parallel/anti-parallel to source grid axes, including 90-degree
/// axis permutations such as axial-to-sagittal).
fn is_axis_or_permutation_aligned(jacobian: &[[f64; 3]; 3]) -> bool {
    let mut used_src_axes = [false; 3];
    for tgt_axis in 0..3 {
        let mut max_abs = 0.0_f64;
        let mut max_row = 0usize;
        let mut sum_abs = 0.0_f64;
        for (src_axis, row) in jacobian.iter().enumerate() {
            let v = row[tgt_axis].abs();
            sum_abs += v;
            if v > max_abs {
                max_abs = v;
                max_row = src_axis;
            }
        }
        if max_abs <= 0.0 || (sum_abs - max_abs) > max_abs * AXIS_ALIGNED_TOLERANCE {
            return false;
        }
        if used_src_axes[max_row] {
            return false;
        }
        used_src_axes[max_row] = true;
    }
    true
}

/// Compute per-axis sub-voxel supersampling factors from the 3x3 target-to-source Jacobian
/// `J = inv(source_lps_affine) * target_lps_affine` so cross-axis resolution ratios on oblique
/// stacks are captured accurately.
fn jacobian_supersample_factors(jacobian: &[[f64; 3]; 3]) -> Result<[usize; 3]> {
    let mut factors = [MIN_SUPERSAMPLE_FACTOR; 3];
    for (tgt_axis, factor_slot) in factors.iter_mut().enumerate() {
        let sq_norm: f64 = jacobian.iter().map(|row| row[tgt_axis].powi(2)).sum();
        let span = sq_norm.sqrt();
        if !span.is_finite() || span <= 0.0 {
            return Err(QibaError::InvalidAlignment {
                reason: format!(
                    "degenerate Jacobian column norm ({span}) on target axis {tgt_axis}"
                ),
            });
        }
        let raw = ((span * BOUNDARY_OVERSAMPLE_MULTIPLIER).ceil() as usize)
            .clamp(MIN_SUPERSAMPLE_FACTOR, MAX_SUPERSAMPLE_FACTOR);
        *factor_slot = if raw.is_multiple_of(2) {
            (raw + 1).min(MAX_SUPERSAMPLE_FACTOR)
        } else {
            raw
        };
    }
    Ok(factors)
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

    struct TestStackSpec<'a> {
        for_uid: &'a str,
        cols: usize,
        rows: usize,
        pixel_mm: f64,
        origin_xy: [f64; 2],
        iop: [f64; 6],
        slice_origins: &'a [[f64; 3]],
        thickness_mm: f64,
    }

    fn make_oriented_geom(spec: TestStackSpec<'_>) -> StackGeometry {
        let frames: Vec<FrameRecord> = spec
            .slice_origins
            .iter()
            .enumerate()
            .map(|(i, &pos)| FrameRecord {
                path: PathBuf::from(format!("s{i}.dcm")),
                frame_index: 0,
                storage_kind: MrStorageKind::ClassicMr,
                sop_class_uid: CLASSIC_MR_IMAGE_STORAGE.to_string(),
                sop_instance_uid: format!("2.25.1.{i}"),
                study_instance_uid: "2.25.1".to_string(),
                series_instance_uid: "2.25.2".to_string(),
                frame_of_reference_uid: Some(spec.for_uid.to_string()),
                series_number: Some(1),
                series_description: None,
                protocol_name: None,
                image_type: None,
                image_laterality: None,
                series_laterality: None,
                rows: Some(spec.rows),
                columns: Some(spec.cols),
                position_lps: Some([
                    pos[0] + spec.origin_xy[0],
                    pos[1] + spec.origin_xy[1],
                    pos[2],
                ]),
                orientation_lps: Some(spec.iop),
                pixel_spacing_mm: Some([spec.pixel_mm, spec.pixel_mm]),
                slice_thickness_mm: Some(spec.thickness_mm),
                echo_time_ms: Some(5.0),
                echo_number: Some(1),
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

    fn make_geom(
        for_uid: &str,
        cols: usize,
        rows: usize,
        pixel_mm: f64,
        slice_zs: &[f64],
        thickness_mm: f64,
    ) -> StackGeometry {
        let origins: Vec<[f64; 3]> = slice_zs.iter().map(|&z| [0.0, 0.0, z]).collect();
        make_oriented_geom(TestStackSpec {
            for_uid,
            cols,
            rows,
            pixel_mm,
            origin_xy: [0.0, 0.0],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            slice_origins: &origins,
            thickness_mm,
        })
    }

    #[test]
    fn supersamples_thin_dess_into_thick_mapss_with_half_coverage_threshold() {
        // Thin DESS: 0.5 mm in-plane, 0.75 mm slices.
        let dess_zs: Vec<f64> = (0..8).map(|i| i as f64 * 0.75).collect();
        let dess_geom = make_geom("2.25.999", 8, 8, 0.5, &dess_zs, 0.75);
        // Thick MAPSS: 1.0 mm in-plane, 3.0 mm slice step.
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
        // Only fill 1 thin slice at MAPSS voxel (col=3, row=3, slice=1) -> 25% coverage -> 0.
        dess_labels[[6, 6, 4]] = 2;

        let proj = project_labels_for_identity(&dess_labels, &dess_geom, &mapss_geom).unwrap();
        assert_eq!(proj.supersample_factors, [15, 15, 15]);
        assert_eq!(proj.labels[[1, 1, 0]], 1);
        assert_eq!(proj.labels[[3, 3, 1]], 0);
    }

    #[test]
    fn translated_grid_rejects_37_and_38_percent_overlap_and_accepts_above_50_percent() {
        // Source: 1 mm isotropic cells at x = 0, 1, 2; label 1 only at (0, 0, 0) covering x in [-0.5, 0.5].
        let src_geom = make_geom("2.25.777", 3, 2, 1.0, &[0.0, 1.0], 1.0);
        let mut src_labels = Array3::<u16>::zeros((3, 2, 2));
        src_labels[[0, 0, 0]] = 1;
        src_labels[[0, 1, 0]] = 1;

        // Equal 1 mm grid shifted to x = 0.62 -> spans [0.12, 1.12], overlapping [-0.5, 0.5]
        // by exactly 0.38 / 1.0 = 38% (< 50%) -> MUST be rejected (0).
        let tgt_38 = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.777",
            cols: 2,
            rows: 1,
            pixel_mm: 1.0,
            origin_xy: [0.62, 0.0],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            slice_origins: &[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            thickness_mm: 1.0,
        });
        let proj_38 = project_labels_for_identity(&src_labels, &src_geom, &tgt_38).unwrap();
        assert_eq!(proj_38.labels[[0, 0, 0]], 0);

        // Equal 1 mm grid shifted to x = 0.49 -> spans [-0.01, 0.99], overlapping [-0.5, 0.5]
        // by 0.51 / 1.0 = 51% (>= 50%) -> MUST be accepted (1).
        let tgt_51 = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.777",
            cols: 2,
            rows: 1,
            pixel_mm: 1.0,
            origin_xy: [0.49, 0.0],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            slice_origins: &[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            thickness_mm: 1.0,
        });
        let proj_51 = project_labels_for_identity(&src_labels, &src_geom, &tgt_51).unwrap();
        assert_eq!(proj_51.labels[[0, 0, 0]], 1);

        // Target cell width = 2 mm centered at x = 0.76 -> spans [-0.24, 1.76], overlapping source
        // cell [-0.5, 0.5] by 0.74 / 2.0 = 37% (< 50%) -> MUST be rejected (0).
        let tgt_37 = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.777",
            cols: 2,
            rows: 1,
            pixel_mm: 2.0,
            origin_xy: [0.76, 0.5],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            slice_origins: &[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            thickness_mm: 1.0,
        });
        let proj_37 = project_labels_for_identity(&src_labels, &src_geom, &tgt_37).unwrap();
        assert_eq!(proj_37.labels[[0, 0, 0]], 0);

        // Source label across x = 0, 1 ([-0.5, 1.5]) with target 2 mm cell centered at x = 0.25
        // ([-0.75, 1.25]) -> overlap = 1.75 / 2.0 = 87.5% -> MUST be accepted (1).
        src_labels[[1, 0, 0]] = 1;
        src_labels[[1, 1, 0]] = 1;
        let tgt_hi = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.777",
            cols: 2,
            rows: 1,
            pixel_mm: 2.0,
            origin_xy: [0.25, 0.5],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            slice_origins: &[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            thickness_mm: 1.0,
        });
        let proj_hi = project_labels_for_identity(&src_labels, &src_geom, &tgt_hi).unwrap();
        assert_eq!(proj_hi.labels[[0, 0, 0]], 1);
    }

    #[test]
    fn oblique_cross_axis_grid_computes_jacobian_supersampling_and_classifies_accurately() {
        // Source: axial stack with coarse in-plane 2.0 mm and fine Z slices every 0.5 mm.
        let src_zs: Vec<f64> = (0..8).map(|i| i as f64 * 0.5).collect();
        let src_geom = make_geom("2.25.888", 4, 4, 2.0, &src_zs, 0.5);
        // Target: orthogonal (sagittal-like) orientation whose column axis runs along source Z
        // (cross-axis ratio = 2.0 / 0.5 = 4.0 even though nominal pixel spacing is 2.0 vs 2.0!).
        // slice_normal = [0,0,1] x [0,1,0] = [-1,0,0], so x=2 -> x=0 ascends along slice_normal.
        let tgt_geom = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.888",
            cols: 2,
            rows: 2,
            pixel_mm: 2.0,
            origin_xy: [0.0, 0.0],
            iop: [0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
            slice_origins: &[[2.0, 0.0, 0.75], [0.0, 0.0, 0.75]],
            thickness_mm: 2.0,
        });
        let mut src_labels = Array3::<u16>::zeros((4, 4, 8));
        // Label 1 occupies z = 0.0, 0.5, 1.0 (3 thin slices = 1.5 mm out of target col span 2.0 mm = 75%).
        for k in 0..3 {
            for r in 0..2 {
                src_labels[[0, r, k]] = 1;
            }
        }
        // Label 2 occupies only 1 thin slice at x=2.0 (z = 0.0 -> 0.5 mm out of 2.0 mm = 25% -> 0).
        for r in 0..2 {
            src_labels[[1, r, 0]] = 2;
        }

        let proj = project_labels_for_identity(&src_labels, &src_geom, &tgt_geom).unwrap();
        // Target col axis spans 4 source Z voxels -> Jacobian supersampling caps at odd max 15.
        assert_eq!(proj.supersample_factors[0], 15);
        // Target slice 1 sits at x=0, z in [-0.25, 1.75] (75% label 1) -> accepted as 1.
        assert_eq!(proj.labels[[0, 0, 1]], 1);
        // Target slice 0 sits at x=2, z in [-0.25, 1.75] (25% label 2) -> rejected as 0.
        assert_eq!(proj.labels[[0, 0, 0]], 0);
    }

    #[test]
    fn tilted_oblique_grid_uses_odd_supersampling_and_classifies_rotated_boundary() {
        // 30-degree in-plane rotation with 1.2x spacing ratio (ceil(1.2*8)=10 -> forced odd 11).
        let src_geom = make_geom("2.25.889", 6, 6, 1.0, &[0.0, 1.0], 1.0);
        let mut src_labels = Array3::<u16>::zeros((6, 6, 2));
        // Solid 3x3 block of label 1 over x in [0..=2], y in [0..=2], z=0.
        for r in 0..3 {
            for c in 0..3 {
                src_labels[[c, r, 0]] = 1;
            }
        }
        let cos30 = 30.0_f64.to_radians().cos();
        let sin30 = 30.0_f64.to_radians().sin();
        let tgt_geom = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.889",
            cols: 4,
            rows: 4,
            pixel_mm: 1.2,
            origin_xy: [1.0, 1.0],
            iop: [cos30, sin30, 0.0, -sin30, cos30, 0.0],
            slice_origins: &[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            thickness_mm: 1.0,
        });
        let proj = project_labels_for_identity(&src_labels, &src_geom, &tgt_geom).unwrap();
        assert!(proj
            .supersample_factors
            .iter()
            .all(|&f| f >= 9 && f % 2 == 1));
        assert_eq!(proj.supersample_factors[0], 11);
        // Voxel (0, 0, 0) centered at (1, 1, 0) is strictly inside the 3x3 block -> label 1.
        assert_eq!(proj.labels[[0, 0, 0]], 1);
        // Voxel (3, 3, 0) is well outside the block -> label 0.
        assert_eq!(proj.labels[[3, 3, 0]], 0);

        // Even a tiny 5e-5 rad tilt must NOT trigger the axis-aligned box shortcut.
        let eps = 5e-5_f64;
        let tiny_tilt = make_oriented_geom(TestStackSpec {
            for_uid: "2.25.889",
            cols: 2,
            rows: 2,
            pixel_mm: 1.0,
            origin_xy: [0.0, 0.0],
            iop: [eps.cos(), eps.sin(), 0.0, -eps.sin(), eps.cos(), 0.0],
            slice_origins: &[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            thickness_mm: 1.0,
        });
        let j = target_to_source_jacobian(&src_geom, &tiny_tilt);
        assert!(!is_axis_or_permutation_aligned(&j));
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
