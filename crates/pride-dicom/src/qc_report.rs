//! Reusable derived-pixels-only 512x512 monochrome burned-in segmentation QC report rasterizer.
//!
//! Renders strictly derived label/contour orthogonal views (Axial, Coronal, Sagittal) oriented into
//! canonical radiological patient planes using the NIfTI RAS affine and centered on the foreground
//! center of mass, together with per-label voxel counts and exact physical volumes (mL, via
//! `|det(affine_3x3)|`). Zero raw source MR pixels are copied into the burned-in image.
//!
//! Note: the output DICOM dataset still clones Patient/Study header metadata so Philips PRIDE files
//! the QC series under the source exam; only the burned-in pixel bitmap is free of source MR pixels
//! and patient identifiers.
//!
//! Uses an original Apache-2.0 5x7 monochrome ASCII bitmap font authored inline for this workspace
//! (no third-party font files or external dependencies).

use std::collections::BTreeMap;

use crate::grid::{norm, NiftiVolume};
use crate::{DicomError, Result};

/// Burned-in segmentation QC report width in pixels.
pub const QC_REPORT_WIDTH: u16 = 512;
/// Burned-in segmentation QC report height in pixels.
pub const QC_REPORT_HEIGHT: u16 = 512;

const BG_VALUE: u16 = 160;
const HEADER_BG_VALUE: u16 = 480;
const VIEW_LETTERBOX_VALUE: u16 = 120;
const VIEW_ZERO_VALUE: u16 = 220;
const DIVIDER_VALUE: u16 = 1400;
const TEXT_VALUE: u16 = 3900;
const SUBTEXT_VALUE: u16 = 3000;
const CONTOUR_VALUE: u16 = 4095;

/// Volume statistics for a single positive discrete segmentation label.
#[derive(Debug, Clone, PartialEq)]
pub struct LabelVolumeStat {
    /// Positive discrete label value (`>= 1`).
    pub label: u16,
    /// Number of voxels assigned to this label.
    pub voxel_count: usize,
    /// Physical volume in milliliters (`cm^3`), computed using `|det(affine_3x3)| / 1000`.
    pub volume_ml: f64,
}

/// Volumetric summary computed from a derived 3D segmentation [`NiftiVolume`].
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentationQcSummary {
    /// Lowercase app identifier (e.g. `"tumour-report"`, `"bison"`).
    pub app_id: String,
    /// Package version from `app.toml`.
    pub app_version: String,
    /// Logical output identifier summarized (e.g. `"tumour_mask"`, `"tissue_labels"`).
    pub output_id: String,
    /// Output DICOM geometry mode label (e.g. `"source-slices"`, `"nifti-grid"`).
    pub grid_mode: String,
    /// Physical source-slice coverage fraction (`0.0..=1.0`).
    pub coverage_fraction: f64,
    /// NIfTI volume dimensions `[nx, ny, nz]`.
    pub volume_shape: [usize; 3],
    /// Physical voxel axis step lengths in mm `[sx, sy, sz]`.
    pub voxel_spacing_mm: [f64; 3],
    /// Exact physical volume per voxel in mm^3 (`|det(affine_3x3)|`).
    pub voxel_volume_mm3: f64,
    /// Total foreground (`label > 0`) voxel count in the volume.
    pub foreground_voxels: usize,
    /// Total foreground physical volume in milliliters (`cm^3`).
    pub foreground_volume_ml: f64,
    /// Distinct non-zero labels sorted by descending voxel count (tie-broken by ascending label).
    pub labels: Vec<LabelVolumeStat>,
    /// Focus voxel indices `[cx, cy, cz]` (foreground center of mass, or geometric midpoint if empty).
    pub focus_indices: [usize; 3],
}

/// Canonical patient-axis mapping derived from the 3x3 RAS spatial matrix of a NIfTI affine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PatientAxisMap {
    /// Voxel axis index (0, 1, or 2) most closely aligned with Left-Right (`+X` in RAS).
    lr_axis: usize,
    /// Voxel axis index most closely aligned with Posterior-Anterior (`+Y` in RAS).
    ap_axis: usize,
    /// Voxel axis index most closely aligned with Inferior-Superior (`+Z` in RAS).
    si_axis: usize,
    /// True if increasing `lr_axis` moves toward patient Right (`+X` in RAS).
    lr_pos_is_right: bool,
    /// True if increasing `ap_axis` moves toward patient Anterior (`+Y` in RAS).
    ap_pos_is_ant: bool,
    /// True if increasing `si_axis` moves toward patient Superior (`+Z` in RAS).
    si_pos_is_sup: bool,
    /// True if any voxel axis is tilted more than ~8 degrees (`cos < 0.99`) off cardinal RAS axes.
    is_oblique: bool,
}

impl PatientAxisMap {
    fn from_ras_affine(aff: [[f64; 4]; 4]) -> Result<Self> {
        const OBLIQUE_COSINE_MIN: f64 = 0.99;
        let mut basis = [[0.0_f64; 3]; 3];
        for (a, b) in basis.iter_mut().enumerate() {
            let col = [aff[0][a], aff[1][a], aff[2][a]];
            let len = norm(col);
            if !len.is_finite() || len <= 1e-12 {
                return Err(DicomError::InvalidGeometry {
                    reason: format!("QC affine column {a} has degenerate length {len}"),
                });
            }
            *b = [col[0] / len, col[1] / len, col[2] / len];
        }
        const PERMS: [[usize; 3]; 6] = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let mut best_perm = PERMS[0];
        let mut best_score = -1.0_f64;
        for perm in PERMS {
            // perm = [lr_axis, ap_axis, si_axis] mapped to RAS [X, Y, Z].
            let score = basis[perm[0]][0].abs() + basis[perm[1]][1].abs() + basis[perm[2]][2].abs();
            if score > best_score {
                best_score = score;
                best_perm = perm;
            }
        }
        let is_oblique = basis[best_perm[0]][0].abs() < OBLIQUE_COSINE_MIN
            || basis[best_perm[1]][1].abs() < OBLIQUE_COSINE_MIN
            || basis[best_perm[2]][2].abs() < OBLIQUE_COSINE_MIN;
        Ok(Self {
            lr_axis: best_perm[0],
            ap_axis: best_perm[1],
            si_axis: best_perm[2],
            lr_pos_is_right: basis[best_perm[0]][0] >= 0.0,
            ap_pos_is_ant: basis[best_perm[1]][1] >= 0.0,
            si_pos_is_sup: basis[best_perm[2]][2] >= 0.0,
            is_oblique,
        })
    }
}

fn affine_spatial_det_abs(aff: [[f64; 4]; 4]) -> f64 {
    let a = aff[0][0];
    let b = aff[0][1];
    let c = aff[0][2];
    let d = aff[1][0];
    let e = aff[1][1];
    let f = aff[1][2];
    let g = aff[2][0];
    let h = aff[2][1];
    let i = aff[2][2];
    (a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g)).abs()
}

/// Decode one discrete label voxel value using the same strict finite non-negative integer check
/// enforced by [`crate::writer`] (`0..=u16::MAX`, within `1e-5` of an integer).
fn decode_label_voxel(v: f32) -> Option<u16> {
    if !v.is_finite() || v < 0.0 || v > f32::from(u16::MAX) {
        return None;
    }
    let rounded = v.round();
    if (v - rounded).abs() > 1e-5 {
        return None;
    }
    Some(rounded as u16)
}

/// Compute a [`SegmentationQcSummary`] from a derived 3D label [`NiftiVolume`].
///
/// Physical voxel volume is computed from `|det(affine_3x3)|` so sheared / oblique affines report
/// exact physical milliliters rather than an axis-length product upper bound.
///
/// # Errors
/// Returns [`DicomError::InvalidGeometry`] if the volume has empty dimensions, non-positive or
/// singular affine geometry, or invalid (non-finite, negative, fractional, or out-of-range) label
/// voxels.
pub fn summarize_label_volume(
    volume: &NiftiVolume,
    app_id: &str,
    app_version: &str,
    output_id: &str,
    grid_mode: &str,
    coverage_fraction: f64,
) -> Result<SegmentationQcSummary> {
    let (nx, ny, nz) = volume.shape();
    if nx == 0 || ny == 0 || nz == 0 {
        return Err(DicomError::InvalidGeometry {
            reason: format!("QC label volume has empty dimension ({nx}, {ny}, {nz})"),
        });
    }
    let aff = volume.affine_ras_mm();
    let sx = norm([aff[0][0], aff[1][0], aff[2][0]]);
    let sy = norm([aff[0][1], aff[1][1], aff[2][1]]);
    let sz = norm([aff[0][2], aff[1][2], aff[2][2]]);
    let voxel_volume_mm3 = affine_spatial_det_abs(aff);
    if ![sx, sy, sz].iter().all(|s| s.is_finite() && *s > 0.0)
        || !voxel_volume_mm3.is_finite()
        || voxel_volume_mm3 <= 1e-12
    {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "QC label volume has invalid or singular affine geometry (spacing=[{sx}, {sy}, {sz}], |det|={voxel_volume_mm3})"
            ),
        });
    }
    let voxel_vol_ml = voxel_volume_mm3 / 1000.0;

    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    let mut foreground_voxels: usize = 0;
    let mut sum_x: u128 = 0;
    let mut sum_y: u128 = 0;
    let mut sum_z: u128 = 0;

    for z in 0..nz {
        for y in 0..ny {
            for x in 0..nx {
                let raw = volume.voxel(x, y, z);
                let Some(lbl) = decode_label_voxel(raw) else {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "QC label volume contains invalid label value {raw} at ({x}, {y}, {z})"
                        ),
                    });
                };
                if lbl > 0 {
                    *counts.entry(lbl).or_insert(0) += 1;
                    foreground_voxels += 1;
                    sum_x += x as u128;
                    sum_y += y as u128;
                    sum_z += z as u128;
                }
            }
        }
    }

    let focus_indices = if foreground_voxels > 0 {
        let fg = foreground_voxels as u128;
        [
            ((sum_x / fg) as usize).min(nx - 1),
            ((sum_y / fg) as usize).min(ny - 1),
            ((sum_z / fg) as usize).min(nz - 1),
        ]
    } else {
        [nx / 2, ny / 2, nz / 2]
    };

    let mut labels: Vec<LabelVolumeStat> = counts
        .into_iter()
        .map(|(label, voxel_count)| LabelVolumeStat {
            label,
            voxel_count,
            volume_ml: (voxel_count as f64) * voxel_vol_ml,
        })
        .collect();
    labels.sort_by(|a, b| {
        b.voxel_count
            .cmp(&a.voxel_count)
            .then_with(|| a.label.cmp(&b.label))
    });

    Ok(SegmentationQcSummary {
        app_id: app_id.to_string(),
        app_version: app_version.to_string(),
        output_id: output_id.to_string(),
        grid_mode: grid_mode.to_string(),
        coverage_fraction: if coverage_fraction.is_finite() {
            coverage_fraction.clamp(0.0, 1.0)
        } else {
            0.0
        },
        volume_shape: [nx, ny, nz],
        voxel_spacing_mm: [sx, sy, sz],
        voxel_volume_mm3,
        foreground_voxels,
        foreground_volume_ml: (foreground_voxels as f64) * voxel_vol_ml,
        labels,
        focus_indices,
    })
}

/// Extract a 2D label slice from `volume` by mapping horizontal display coordinates (`left -> right`)
/// and vertical display coordinates (`top -> bottom`) onto specified voxel axes and directions.
#[allow(clippy::too_many_arguments)]
fn extract_oriented_slice(
    volume: &NiftiVolume,
    dims: [usize; 3],
    fixed_axis: usize,
    fixed_index: usize,
    horiz_axis: usize,
    horiz_increasing: bool,
    vert_axis: usize,
    vert_increasing: bool,
) -> (usize, usize, Vec<u16>) {
    let cols = dims[horiz_axis];
    let rows = dims[vert_axis];
    let mut out = vec![0_u16; cols * rows];
    for r in 0..rows {
        let v_idx = if vert_increasing { r } else { rows - 1 - r };
        for c in 0..cols {
            let h_idx = if horiz_increasing { c } else { cols - 1 - c };
            let mut coord = [0usize; 3];
            coord[fixed_axis] = fixed_index;
            coord[horiz_axis] = h_idx;
            coord[vert_axis] = v_idx;
            out[r * cols + c] =
                decode_label_voxel(volume.voxel(coord[0], coord[1], coord[2])).unwrap_or(0);
        }
    }
    (cols, rows, out)
}

/// Render a 512x512 12-bit (`0..=4095`) monochrome burned-in segmentation QC report frame
/// containing:
/// - a header banner (`app_id`, version, output ID, grid mode, physical coverage; no patient PHI),
/// - three orthogonal derived-only label/contour views (`AXIAL`, `CORONAL`, `SAGITTAL`) reoriented
///   into radiological patient planes using the NIfTI RAS affine and sliced at
///   `summary.focus_indices` with aspect-preserved physical proportions and `R`/`L`/`A`/`P`/`S`/`I`
///   edge markers (zero source MR pixels),
/// - volume dimensions, physical voxel spacing, and total foreground volume (mL), and
/// - a top-labels volume table sorted by descending voxel count.
///
/// # Errors
/// Returns [`DicomError::InvalidGeometry`] if `volume` dimensions disagree with
/// `summary.volume_shape`, if `summary.focus_indices` are out of bounds, or if the affine is
/// degenerate.
pub fn render_segmentation_qc_report_512(
    volume: &NiftiVolume,
    summary: &SegmentationQcSummary,
) -> Result<Vec<u16>> {
    let (nx, ny, nz) = volume.shape();
    let dims = [nx, ny, nz];
    if dims != summary.volume_shape || nx == 0 || ny == 0 || nz == 0 {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "QC summary shape {:?} disagrees with volume shape ({nx}, {ny}, {nz})",
                summary.volume_shape
            ),
        });
    }
    let [cx, cy, cz] = summary.focus_indices;
    if cx >= nx || cy >= ny || cz >= nz {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "QC focus indices {:?} out of bounds for shape ({nx}, {ny}, {nz})",
                summary.focus_indices
            ),
        });
    }
    let [sx, sy, sz] = summary.voxel_spacing_mm;
    if ![sx, sy, sz].iter().all(|s| s.is_finite() && *s > 0.0) {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "QC summary voxel spacing {:?} must be finite and positive",
                summary.voxel_spacing_mm
            ),
        });
    }
    let axis_map = PatientAxisMap::from_ras_affine(volume.affine_ras_mm())?;
    let spacings = summary.voxel_spacing_mm;

    let w = usize::from(QC_REPORT_WIDTH);
    let h = usize::from(QC_REPORT_HEIGHT);
    let mut canvas = Canvas::new(w, h, BG_VALUE);

    // Header bar.
    canvas.fill_rect(0, 0, w, 46, HEADER_BG_VALUE);
    let title = format!("{} QC REPORT", summary.app_id.to_ascii_uppercase());
    canvas.draw_text(12, 8, 2, TEXT_VALUE, &title);
    let subtitle = format!(
        "VER:{}  OUT:{}  COV:{:.1}%  GRID:{}",
        summary.app_version,
        summary.output_id,
        summary.coverage_fraction * 100.0,
        summary.grid_mode
    );
    canvas.draw_text(12, 31, 1, SUBTEXT_VALUE, &subtitle);
    canvas.fill_rect(0, 46, w, 2, DIVIDER_VALUE);

    // Extract true anatomical views using the RAS affine orientation map (radiological convention):
    // - AXIAL (fixed S/I):   left->right = Right->Left (decreasing RAS X), top->bottom = Ant->Post (decreasing RAS Y)
    // - CORONAL (fixed A/P): left->right = Right->Left (decreasing RAS X), top->bottom = Sup->Inf  (decreasing RAS Z)
    // - SAGITTAL (fixed L/R): left->right = Ant->Post  (decreasing RAS Y), top->bottom = Sup->Inf  (decreasing RAS Z)
    let ax_fixed = summary.focus_indices[axis_map.si_axis];
    let (ax_cols, ax_rows, axial) = extract_oriented_slice(
        volume,
        dims,
        axis_map.si_axis,
        ax_fixed,
        axis_map.lr_axis,
        !axis_map.lr_pos_is_right,
        axis_map.ap_axis,
        !axis_map.ap_pos_is_ant,
    );
    let cor_fixed = summary.focus_indices[axis_map.ap_axis];
    let (cor_cols, cor_rows, coronal) = extract_oriented_slice(
        volume,
        dims,
        axis_map.ap_axis,
        cor_fixed,
        axis_map.lr_axis,
        !axis_map.lr_pos_is_right,
        axis_map.si_axis,
        !axis_map.si_pos_is_sup,
    );
    let sag_fixed = summary.focus_indices[axis_map.lr_axis];
    let (sag_cols, sag_rows, sagittal) = extract_oriented_slice(
        volume,
        dims,
        axis_map.lr_axis,
        sag_fixed,
        axis_map.ap_axis,
        !axis_map.ap_pos_is_ant,
        axis_map.si_axis,
        !axis_map.si_pos_is_sup,
    );

    // 3 views across 512px: 12 + 152 + 16 + 152 + 16 + 152 + 12 = 512.
    let box_size = 152usize;
    let box_y = 56usize;
    let view_prefix = if axis_map.is_oblique { "OBL " } else { "" };
    canvas.draw_label_slice_box(
        12,
        box_y,
        box_size,
        LabelSlice2d {
            labels: &axial,
            cols: ax_cols,
            rows: ax_rows,
            col_spacing_mm: spacings[axis_map.lr_axis],
            row_spacing_mm: spacings[axis_map.ap_axis],
            markers: ["A", "P", "R", "L"],
        },
    );
    canvas.draw_text(
        12,
        box_y + box_size + 5,
        1,
        SUBTEXT_VALUE,
        &format!(
            "{view_prefix}AXIAL SI={}/{}",
            ax_fixed + 1,
            dims[axis_map.si_axis]
        ),
    );

    canvas.draw_label_slice_box(
        180,
        box_y,
        box_size,
        LabelSlice2d {
            labels: &coronal,
            cols: cor_cols,
            rows: cor_rows,
            col_spacing_mm: spacings[axis_map.lr_axis],
            row_spacing_mm: spacings[axis_map.si_axis],
            markers: ["S", "I", "R", "L"],
        },
    );
    canvas.draw_text(
        180,
        box_y + box_size + 5,
        1,
        SUBTEXT_VALUE,
        &format!(
            "{view_prefix}CORONAL AP={}/{}",
            cor_fixed + 1,
            dims[axis_map.ap_axis]
        ),
    );

    canvas.draw_label_slice_box(
        348,
        box_y,
        box_size,
        LabelSlice2d {
            labels: &sagittal,
            cols: sag_cols,
            rows: sag_rows,
            col_spacing_mm: spacings[axis_map.ap_axis],
            row_spacing_mm: spacings[axis_map.si_axis],
            markers: ["S", "I", "A", "P"],
        },
    );
    canvas.draw_text(
        348,
        box_y + box_size + 5,
        1,
        SUBTEXT_VALUE,
        &format!(
            "{view_prefix}SAGITTAL LR={}/{}",
            sag_fixed + 1,
            dims[axis_map.lr_axis]
        ),
    );

    // Geometry & foreground summary block.
    canvas.fill_rect(10, 226, w - 20, 1, DIVIDER_VALUE);
    canvas.draw_text(
        12,
        233,
        1,
        TEXT_VALUE,
        &format!("SHAPE: {nx}X{ny}X{nz}   VOXEL: {sx:.2}X{sy:.2}X{sz:.2} MM"),
    );
    canvas.draw_text(
        12,
        247,
        1,
        TEXT_VALUE,
        &format!(
            "FOREGROUND: {} VOX ({:.3} ML)   LABELS: {}",
            summary.foreground_voxels,
            summary.foreground_volume_ml,
            summary.labels.len()
        ),
    );
    canvas.draw_text(
        12,
        261,
        1,
        SUBTEXT_VALUE,
        "DERIVED LABELS ONLY - ZERO SOURCE MR PIXELS",
    );

    // Per-label volume table.
    let mut y = 282usize;
    canvas.fill_rect(10, y - 6, w - 20, 1, DIVIDER_VALUE);
    canvas.draw_text(12, y, 1, TEXT_VALUE, "SEGMENTATION VOLUMES (TOP LABELS)");
    y += 14;
    canvas.draw_text(
        12,
        y,
        1,
        SUBTEXT_VALUE,
        "LABEL        VOXELS      VOLUME (ML)     SHARE",
    );
    y += 12;

    if summary.labels.is_empty() {
        canvas.draw_text(12, y + 6, 1, TEXT_VALUE, "0 NONZERO VOXELS (ALL-ZERO MASK)");
    } else {
        const MAX_ROWS: usize = 12;
        let total_fg = summary.foreground_voxels.max(1) as f64;
        for stat in summary.labels.iter().take(MAX_ROWS) {
            if y + 12 >= h - 42 {
                break;
            }
            let pct = (stat.voxel_count as f64) * 100.0 / total_fg;
            let row_text = format!(
                "LBL {:<6} {:>9}   {:>11.3}    {:>5.1}%",
                stat.label, stat.voxel_count, stat.volume_ml, pct
            );
            canvas.draw_text(12, y, 1, TEXT_VALUE, &row_text);
            y += 12;
        }
        if summary.labels.len() > MAX_ROWS && y + 12 < h - 28 {
            let remaining = summary.labels.len() - MAX_ROWS;
            canvas.draw_text(
                12,
                y,
                1,
                SUBTEXT_VALUE,
                &format!("... +{remaining} ADDITIONAL LABELS"),
            );
            y += 12;
        }
        if y + 14 < h - 16 {
            canvas.fill_rect(10, y, w - 20, 1, DIVIDER_VALUE);
            y += 4;
            let total_row = format!(
                "TOTAL      {:>9}   {:>11.3}    100.0%",
                summary.foreground_voxels, summary.foreground_volume_ml
            );
            canvas.draw_text(12, y, 1, TEXT_VALUE, &total_row);
        }
    }

    canvas.draw_text(
        12,
        h - 14,
        1,
        SUBTEXT_VALUE,
        "NEURODESK PRIDE SEGMENTATION QC - RESEARCH USE ONLY",
    );

    Ok(canvas.pixels)
}

struct LabelSlice2d<'a> {
    labels: &'a [u16],
    cols: usize,
    rows: usize,
    col_spacing_mm: f64,
    row_spacing_mm: f64,
    /// Orientation edge labels `[top, bottom, left, right]` (e.g. `["A", "P", "R", "L"]`).
    markers: [&'static str; 4],
}

struct Canvas {
    pixels: Vec<u16>,
    width: usize,
    height: usize,
}

impl Canvas {
    fn new(width: usize, height: usize, bg: u16) -> Self {
        Self {
            pixels: vec![bg; width * height],
            width,
            height,
        }
    }

    fn fill_rect(&mut self, x: usize, y: usize, rw: usize, rh: usize, val: u16) {
        let y_end = (y + rh).min(self.height);
        let x_end = (x + rw).min(self.width);
        for py in y..y_end {
            let row = py * self.width;
            for px in x..x_end {
                self.pixels[row + px] = val;
            }
        }
    }

    fn draw_text(&mut self, x: usize, y: usize, scale: usize, val: u16, text: &str) {
        let advance = 6 * scale;
        for (idx, ch) in text.chars().enumerate() {
            let gx = x + idx * advance;
            if gx + 5 * scale > self.width {
                break;
            }
            let glyph = glyph_5x7(ch.to_ascii_uppercase());
            for (row_idx, &bits) in glyph.iter().enumerate() {
                for col_idx in 0..5 {
                    if (bits & (1 << (4 - col_idx))) != 0 {
                        self.fill_rect(
                            gx + col_idx * scale,
                            y + row_idx * scale,
                            scale,
                            scale,
                            val,
                        );
                    }
                }
            }
        }
    }

    fn draw_label_slice_box(&mut self, x0: usize, y0: usize, size: usize, view: LabelSlice2d<'_>) {
        self.fill_rect(x0, y0, size, size, VIEW_LETTERBOX_VALUE);

        let inner_size = size.saturating_sub(2);
        let phys_w = (view.cols as f64) * view.col_spacing_mm;
        let phys_h = (view.rows as f64) * view.row_spacing_mm;
        let max_phys = phys_w.max(phys_h).max(1e-6);
        let draw_w = ((inner_size as f64) * (phys_w / max_phys))
            .round()
            .clamp(1.0, inner_size as f64) as usize;
        let draw_h = ((inner_size as f64) * (phys_h / max_phys))
            .round()
            .clamp(1.0, inner_size as f64) as usize;
        let off_x = x0 + 1 + (inner_size.saturating_sub(draw_w)) / 2;
        let off_y = y0 + 1 + (inner_size.saturating_sub(draw_h)) / 2;

        for ty in 0..draw_h {
            let sr = ((ty * view.rows) / draw_h).min(view.rows - 1);
            for tx in 0..draw_w {
                let sc = ((tx * view.cols) / draw_w).min(view.cols - 1);
                let lbl = view.labels[sr * view.cols + sc];
                let val = if lbl == 0 {
                    VIEW_ZERO_VALUE
                } else if is_label_boundary(view.labels, view.cols, view.rows, sc, sr, lbl) {
                    CONTOUR_VALUE
                } else {
                    950 + (((usize::from(lbl) * 419) % 2100) as u16)
                };
                let px = off_x + tx;
                let py = off_y + ty;
                if px < self.width && py < self.height {
                    self.pixels[py * self.width + px] = val;
                }
            }
        }

        // Draw crisp radiological orientation markers (top, bottom, left, right).
        let mid_x = x0 + size / 2 - 2;
        let mid_y = y0 + size / 2 - 3;
        self.draw_text(mid_x, y0 + 3, 1, SUBTEXT_VALUE, view.markers[0]);
        self.draw_text(mid_x, y0 + size - 10, 1, SUBTEXT_VALUE, view.markers[1]);
        self.draw_text(x0 + 3, mid_y, 1, SUBTEXT_VALUE, view.markers[2]);
        self.draw_text(x0 + size - 8, mid_y, 1, SUBTEXT_VALUE, view.markers[3]);

        self.fill_rect(x0, y0, size, 1, DIVIDER_VALUE);
        self.fill_rect(x0, y0 + size.saturating_sub(1), size, 1, DIVIDER_VALUE);
        self.fill_rect(x0, y0, 1, size, DIVIDER_VALUE);
        self.fill_rect(x0 + size.saturating_sub(1), y0, 1, size, DIVIDER_VALUE);
    }
}

fn is_label_boundary(
    labels: &[u16],
    cols: usize,
    rows: usize,
    col: usize,
    row: usize,
    lbl: u16,
) -> bool {
    if col == 0 || row == 0 || col + 1 >= cols || row + 1 >= rows {
        return true;
    }
    labels[row * cols + (col - 1)] != lbl
        || labels[row * cols + (col + 1)] != lbl
        || labels[(row - 1) * cols + col] != lbl
        || labels[(row + 1) * cols + col] != lbl
}

/// Original Apache-2.0 5x7 monochrome uppercase ASCII bitmap font (each byte encodes 5 columns in
/// bits 4..=0 from left to right across 7 rows).
const fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '>' => [0x10, 0x08, 0x04, 0x02, 0x04, 0x08, 0x10],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
    }
}

#[cfg(test)]
mod tests {
    use ndarray::Array3;

    use super::*;

    fn sample_affine(sx: f64, sy: f64, sz: f64) -> [[f64; 4]; 4] {
        [
            [sx, 0.0, 0.0, -10.0],
            [0.0, sy, 0.0, -10.0],
            [0.0, 0.0, sz, -10.0],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    #[test]
    fn summarizes_and_renders_multiclass_label_volume() {
        let mut data = Array3::<f32>::zeros((16, 16, 12));
        for z in 3..9 {
            for y in 4..12 {
                for x in 4..10 {
                    data[[x, y, z]] = 1.0;
                }
                for x in 10..13 {
                    data[[x, y, z]] = 2.0;
                }
            }
        }
        let vol = NiftiVolume::from_array(data, sample_affine(1.0, 1.0, 2.0)).unwrap();
        let summary = summarize_label_volume(
            &vol,
            "bison",
            "0.2.20261119",
            "tissue_labels",
            "source-slices",
            1.0,
        )
        .unwrap();

        assert_eq!(summary.volume_shape, [16, 16, 12]);
        assert_eq!(summary.labels.len(), 2);
        assert_eq!(summary.labels[0].label, 1);
        assert_eq!(summary.labels[0].voxel_count, 6 * 8 * 6);
        assert!((summary.labels[0].volume_ml - 0.576).abs() < 1e-6);
        assert_eq!(summary.labels[1].label, 2);
        assert_eq!(summary.labels[1].voxel_count, 6 * 8 * 3);
        assert_eq!(summary.foreground_voxels, 6 * 8 * 9);
        assert!((summary.foreground_volume_ml - 0.864).abs() < 1e-6);

        let img = render_segmentation_qc_report_512(&vol, &summary).unwrap();
        assert_eq!(img.len(), 512 * 512);
        assert!(img.contains(&TEXT_VALUE));
        assert!(img.contains(&CONTOUR_VALUE));
        assert!(img.iter().all(|&p| p <= 4095));
    }

    #[test]
    fn computes_exact_determinant_volume_for_sheared_affine() {
        // Sheared 2x2x2 voxel grid: column 0 = [1, 2, 0] (norm sqrt(5)), column 1 = [0, 1, 0],
        // column 2 = [0, 0, 1]. Exact |det| = 1.0 mm^3 per voxel (8 voxels = 0.008 mL), NOT
        // sqrt(5)*1*1*8/1000 = 0.01789 mL!
        let sheared = [
            [1.0, 0.0, 0.0, 0.0],
            [2.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let data = Array3::<f32>::from_elem((2, 2, 2), 1.0);
        let vol = NiftiVolume::from_array(data, sheared).unwrap();
        let summary =
            summarize_label_volume(&vol, "app", "1.0.0", "mask", "source-slices", 1.0).unwrap();
        assert!((summary.voxel_volume_mm3 - 1.0).abs() < 1e-9);
        assert!((summary.foreground_volume_ml - 0.008).abs() < 1e-9);
    }

    #[test]
    fn reorients_sagittal_acquisition_into_true_anatomical_views() {
        // Philips sagittal 3D T1w affine:
        // voxel axis 0 = S->I (RAS [0, 0, -1])
        // voxel axis 1 = A->P (RAS [0, -1, 0])
        // voxel axis 2 = L->R (RAS [+1, 0, 0])
        let sag_aff = [
            [0.0, 0.0, 1.0, -5.0],
            [0.0, -1.0, 0.0, 5.0],
            [-1.0, 0.0, 0.0, 5.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let axis_map = PatientAxisMap::from_ras_affine(sag_aff).unwrap();
        assert_eq!(axis_map.si_axis, 0);
        assert!(!axis_map.si_pos_is_sup);
        assert_eq!(axis_map.ap_axis, 1);
        assert!(!axis_map.ap_pos_is_ant);
        assert_eq!(axis_map.lr_axis, 2);
        assert!(axis_map.lr_pos_is_right);
        assert!(!axis_map.is_oblique);

        // A 30-degree oblique rotation must be flagged as oblique so captions say OBL AXIAL/etc.
        let angle = std::f64::consts::FRAC_PI_6;
        let obl_aff = [
            [angle.cos(), -angle.sin(), 0.0, 0.0],
            [angle.sin(), angle.cos(), 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        assert!(PatientAxisMap::from_ras_affine(obl_aff).unwrap().is_oblique);

        // Place a marker in the Superior (axis 0 = 1), Anterior (axis 1 = 1), Right (axis 2 = 6) corner.
        let mut data = Array3::<f32>::zeros((8, 10, 12));
        data[[1, 1, 6]] = 1.0;
        let vol = NiftiVolume::from_array(data, sag_aff).unwrap();
        let summary =
            summarize_label_volume(&vol, "tumour-report", "0.1.0", "mask", "source-slices", 1.0)
                .unwrap();
        // Verify axial view slices fixed SI axis (0) at focus index 1, producing (LR=12, AP=10).
        let (ax_cols, ax_rows, axial) = extract_oriented_slice(
            &vol,
            [8, 10, 12],
            axis_map.si_axis,
            summary.focus_indices[axis_map.si_axis],
            axis_map.lr_axis,
            !axis_map.lr_pos_is_right,
            axis_map.ap_axis,
            !axis_map.ap_pos_is_ant,
        );
        assert_eq!((ax_cols, ax_rows), (12, 10));
        // Radiological axial: Right (lr=6 -> col = 11 - 6 = 5) on left half, Anterior (ap=1 -> row=1) near top.
        assert_eq!(axial[12 + 5], 1);

        let img = render_segmentation_qc_report_512(&vol, &summary).unwrap();
        assert_eq!(img.len(), 512 * 512);
        assert!(img.contains(&CONTOUR_VALUE));
    }

    #[test]
    fn renders_all_zero_mask_cleanly_at_midpoint() {
        let data = Array3::<f32>::zeros((10, 12, 8));
        let vol = NiftiVolume::from_array(data, sample_affine(1.0, 1.0, 1.0)).unwrap();
        let summary = summarize_label_volume(
            &vol,
            "tumour-report",
            "0.1.20261124",
            "tumour_mask",
            "source-slices",
            0.98,
        )
        .unwrap();

        assert_eq!(summary.foreground_voxels, 0);
        assert!(summary.labels.is_empty());
        assert_eq!(summary.focus_indices, [5, 6, 4]);

        let img = render_segmentation_qc_report_512(&vol, &summary).unwrap();
        assert_eq!(img.len(), 512 * 512);
        assert!(img.contains(&TEXT_VALUE));
        assert!(!img.contains(&CONTOUR_VALUE));
    }

    #[test]
    fn rejects_fractional_or_negative_label_voxels() {
        let mut data = Array3::<f32>::zeros((4, 4, 4));
        data[[1, 1, 1]] = 1.5;
        let vol = NiftiVolume::from_array(data, sample_affine(1.0, 1.0, 1.0)).unwrap();
        let err =
            summarize_label_volume(&vol, "app", "1.0.0", "mask", "source-slices", 1.0).unwrap_err();
        assert!(err.to_string().contains("invalid label value"));
    }
}
