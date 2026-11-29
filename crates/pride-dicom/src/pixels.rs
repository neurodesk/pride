//! Classic MR pixel decoding in Philips Floating-Point (FP) signal space and multi-contrast
//! 3D/4D volume assembly from validated [`FrameRecord`] metadata.

use std::collections::BTreeMap;
use std::path::PathBuf;

use dicom::core::PrimitiveValue;
use dicom::dictionary_std::tags;
use dicom::object::{DefaultDicomObject, InMemDicomObject};
use ndarray::Array3;
use pride_core::manifest::TimingSource;

use crate::catalog::{FrameRecord, MrStorageKind};
use crate::grid::{cross, dot, invert_4x4, norm, PlaneGeometry};
use crate::philips::open_dicom_file;
use crate::writer::{is_uncompressed_transfer_syntax, EXPLICIT_VR_BIG_ENDIAN_RETIRED};
use crate::{DicomError, Result};

const ORIENTATION_TOLERANCE: f64 = 1e-4;
const PIXEL_SPACING_TOLERANCE_MM: f64 = 1e-3;
const SLICE_POSITION_TOLERANCE_MM: f64 = 0.05;
const SLICE_SPACING_TOLERANCE_MM: f64 = 0.02;
const TIMING_QUANT_US: f64 = 1000.0;
const TIMING_SPREAD_TOLERANCE_MS: f64 = 1e-3;

/// Validated 3D physical LPS geometry of an ordered Classic MR slice stack.
#[derive(Debug, Clone, PartialEq)]
pub struct StackGeometry {
    /// Shared in-plane rows, columns, direction cosines, and pixel spacing.
    pub plane: PlaneGeometry,
    /// `FrameOfReferenceUID` shared across every slice in the stack.
    pub frame_of_reference_uid: String,
    /// Ordered slice origins `ImagePositionPatient` (LPS, mm), ascending along `plane.slice_normal()`.
    pub slice_positions_lps: Vec<[f64; 3]>,
    /// Center-to-center inter-slice step (mm) along `plane.slice_normal()` (falls back to
    /// `SliceThickness` only for a single-slice stack).
    pub slice_spacing_mm: f64,
    /// Declared `SliceThickness` (mm) when present on the first slice.
    pub slice_thickness_mm: Option<f64>,
    lps_affine: [[f64; 4]; 4],
    inv_lps_affine: [[f64; 4]; 4],
}

impl StackGeometry {
    /// Build and validate a [`StackGeometry`] from an ordered slice list (already sorted ascending
    /// along `plane.slice_normal()`).
    ///
    /// # Errors
    /// Returns [`DicomError::InvalidGeometry`] if slice metadata is missing, non-orthogonal,
    /// inconsistent across slices, or produces a singular voxel-to-LPS affine.
    pub fn from_ordered_frames(ordered_frames: &[&FrameRecord]) -> Result<Self> {
        let Some(first) = ordered_frames.first() else {
            return Err(DicomError::InvalidGeometry {
                reason: "cannot construct stack geometry from empty frame list".to_string(),
            });
        };

        let plane = extract_plane_geometry(first)?;
        let normal = plane.slice_normal();
        let frame_of_reference_uid =
            first
                .frame_of_reference_uid
                .clone()
                .ok_or_else(|| DicomError::InvalidGeometry {
                    reason: format!(
                        "slice '{}' is missing FrameOfReferenceUID",
                        first.path.display()
                    ),
                })?;

        let mut slice_positions_lps = Vec::with_capacity(ordered_frames.len());
        let mut projections = Vec::with_capacity(ordered_frames.len());

        for frame in ordered_frames {
            let other_plane = extract_plane_geometry(frame)?;
            if other_plane.rows != plane.rows || other_plane.columns != plane.columns {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "inconsistent image matrix in '{}': expected {}x{}, got {}x{}",
                        frame.path.display(),
                        plane.rows,
                        plane.columns,
                        other_plane.rows,
                        other_plane.columns
                    ),
                });
            }
            if !vec3_close(
                other_plane.row_direction,
                plane.row_direction,
                ORIENTATION_TOLERANCE,
            ) || !vec3_close(
                other_plane.column_direction,
                plane.column_direction,
                ORIENTATION_TOLERANCE,
            ) {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "inconsistent ImageOrientationPatient in '{}'",
                        frame.path.display()
                    ),
                });
            }
            if (other_plane.row_spacing_mm - plane.row_spacing_mm).abs()
                > PIXEL_SPACING_TOLERANCE_MM
                || (other_plane.column_spacing_mm - plane.column_spacing_mm).abs()
                    > PIXEL_SPACING_TOLERANCE_MM
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!("inconsistent PixelSpacing in '{}'", frame.path.display()),
                });
            }
            let Some(ref for_uid) = frame.frame_of_reference_uid else {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "slice '{}' is missing FrameOfReferenceUID",
                        frame.path.display()
                    ),
                });
            };
            if for_uid != &frame_of_reference_uid {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "mixed FrameOfReferenceUID within series: '{}' vs '{}'",
                        frame_of_reference_uid, for_uid
                    ),
                });
            }
            let pos = frame
                .position_lps
                .ok_or_else(|| DicomError::InvalidGeometry {
                    reason: format!(
                        "slice '{}' is missing ImagePositionPatient",
                        frame.path.display()
                    ),
                })?;
            slice_positions_lps.push(pos);
            projections.push(dot(pos, normal));
        }

        let (slice_step_lps, slice_spacing_mm) = if slice_positions_lps.len() >= 2 {
            let n = slice_positions_lps.len();
            let p0 = slice_positions_lps[0];
            let p_last = slice_positions_lps[n - 1];
            let span = (n - 1) as f64;
            let step = [
                (p_last[0] - p0[0]) / span,
                (p_last[1] - p0[1]) / span,
                (p_last[2] - p0[2]) / span,
            ];
            let step_normal = (projections[n - 1] - projections[0]) / span;
            let first_step = projections[1] - projections[0];
            if !step_normal.is_finite()
                || step_normal <= SLICE_POSITION_TOLERANCE_MM
                || !first_step.is_finite()
                || first_step <= SLICE_SPACING_TOLERANCE_MM
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "slices are duplicate or not strictly ascending along slice normal (step={step_normal:.4} mm)"
                    ),
                });
            }
            for i in 1..n {
                let d_proj = projections[i] - projections[i - 1];
                if d_proj <= SLICE_POSITION_TOLERANCE_MM {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "duplicate or non-monotonic slice position at index {i} (delta={d_proj:.4} mm)"
                        ),
                    });
                }
                let expected_pos = [
                    p0[0] + (i as f64) * step[0],
                    p0[1] + (i as f64) * step[1],
                    p0[2] + (i as f64) * step[2],
                ];
                let delta = norm([
                    slice_positions_lps[i][0] - expected_pos[0],
                    slice_positions_lps[i][1] - expected_pos[1],
                    slice_positions_lps[i][2] - expected_pos[2],
                ]);
                if delta > SLICE_POSITION_TOLERANCE_MM
                    || (d_proj - first_step).abs() > SLICE_SPACING_TOLERANCE_MM
                {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "non-uniform slice geometry at slice {i}: step {d_proj:.4} mm vs first {first_step:.4} mm (affine residual {delta:.4} mm)"
                        ),
                    });
                }
            }
            (step, step_normal)
        } else {
            let thickness = first
                .slice_thickness_mm
                .filter(|t| t.is_finite() && *t > 0.0)
                .ok_or_else(|| DicomError::InvalidGeometry {
                    reason: "single-slice stack is missing positive SliceThickness".to_string(),
                })?;
            (
                [
                    normal[0] * thickness,
                    normal[1] * thickness,
                    normal[2] * thickness,
                ],
                thickness,
            )
        };

        let origin = slice_positions_lps[0];
        let col_step = [
            plane.row_direction[0] * plane.column_spacing_mm,
            plane.row_direction[1] * plane.column_spacing_mm,
            plane.row_direction[2] * plane.column_spacing_mm,
        ];
        let row_step = [
            plane.column_direction[0] * plane.row_spacing_mm,
            plane.column_direction[1] * plane.row_spacing_mm,
            plane.column_direction[2] * plane.row_spacing_mm,
        ];

        let lps_affine = [
            [col_step[0], row_step[0], slice_step_lps[0], origin[0]],
            [col_step[1], row_step[1], slice_step_lps[1], origin[1]],
            [col_step[2], row_step[2], slice_step_lps[2], origin[2]],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let inv_lps_affine = invert_4x4(lps_affine).ok_or_else(|| DicomError::InvalidGeometry {
            reason: "slice stack voxel-to-LPS affine is singular".to_string(),
        })?;

        Ok(Self {
            plane,
            frame_of_reference_uid,
            slice_positions_lps,
            slice_spacing_mm,
            slice_thickness_mm: first.slice_thickness_mm,
            lps_affine,
            inv_lps_affine,
        })
    }

    /// Volume dimensions `(columns, rows, slices)`.
    pub fn shape(&self) -> (usize, usize, usize) {
        (
            self.plane.columns,
            self.plane.rows,
            self.slice_positions_lps.len(),
        )
    }

    /// Physical voxel center (LPS, mm) at continuous voxel index `(col, row, slice)`.
    pub fn continuous_voxel_to_lps(&self, col: f64, row: f64, slice: f64) -> [f64; 3] {
        [
            self.lps_affine[0][0] * col
                + self.lps_affine[0][1] * row
                + self.lps_affine[0][2] * slice
                + self.lps_affine[0][3],
            self.lps_affine[1][0] * col
                + self.lps_affine[1][1] * row
                + self.lps_affine[1][2] * slice
                + self.lps_affine[1][3],
            self.lps_affine[2][0] * col
                + self.lps_affine[2][1] * row
                + self.lps_affine[2][2] * slice
                + self.lps_affine[2][3],
        ]
    }

    /// Convert a physical LPS coordinate (mm) into continuous voxel indices `(col, row, slice)`.
    pub fn lps_to_continuous_voxel(&self, lps: [f64; 3]) -> [f64; 3] {
        let p = [lps[0], lps[1], lps[2], 1.0];
        std::array::from_fn(|row| {
            (0..4)
                .map(|col| self.inv_lps_affine[row][col] * p[col])
                .sum()
        })
    }

    /// 4x4 voxel-to-LPS affine in millimeters.
    pub fn lps_affine(&self) -> [[f64; 4]; 4] {
        self.lps_affine
    }

    /// 4x4 LPS-to-voxel inverse affine in millimeters.
    pub fn inv_lps_affine(&self) -> [[f64; 4]; 4] {
        self.inv_lps_affine
    }

    /// 4x4 voxel-to-RAS affine in millimeters (`diag(-1, -1, +1) * lps_affine`).
    pub fn voxel_to_ras_affine_mm(&self) -> [[f64; 4]; 4] {
        [
            self.lps_affine[0].map(|v| -v),
            self.lps_affine[1].map(|v| -v),
            self.lps_affine[2],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    /// Voxel volume in cubic millimeters (`column_spacing * row_spacing * slice_spacing`).
    pub fn voxel_volume_mm3(&self) -> f64 {
        self.plane.column_spacing_mm * self.plane.row_spacing_mm * self.slice_spacing_mm
    }
}

/// Decoded single-contrast 3D Philips FP volume (e.g. 1-echo or 2-echo RSS DESS).
#[derive(Debug, Clone)]
pub struct SingleVolume {
    /// Validated physical LPS stack geometry.
    pub geometry: StackGeometry,
    /// Decoded Philips Floating-Point signal volume with shape `(columns, rows, slices)`.
    pub data: Array3<f32>,
    /// Ordered source slice paths (one per slice from the first echo).
    pub reference_slice_paths: Vec<PathBuf>,
    /// Optional 0-based Enhanced MR frame indices aligned with `reference_slice_paths`
    /// (`None` for Classic MR, `Some(frame_idx)` for Enhanced MR).
    pub reference_frame_indices: Vec<Option<usize>>,
    /// Number of echoes combined (`1` for single-echo, `2` for 2-echo RSS).
    pub echo_count: usize,
}

impl SingleVolume {
    /// Paired `(path, optional_0_based_frame_index)` selectors ordered ascending along the slice
    /// normal for cell-exact Classic MR derivation from either Classic or Enhanced MR sources.
    pub fn reference_frames(&self) -> Vec<(PathBuf, Option<usize>)> {
        self.reference_slice_paths
            .iter()
            .cloned()
            .zip(self.reference_frame_indices.iter().copied())
            .collect()
    }
}

/// Decoded multi-contrast 4D Philips FP stack (e.g. MAPSS T1rho or MAPSS T2).
#[derive(Debug, Clone)]
pub struct MultiContrastVolume {
    /// Validated physical LPS stack geometry shared across all contrasts.
    pub geometry: StackGeometry,
    /// Strictly ascending contrast times in milliseconds (from the configured [`TimingSource`]).
    pub times_ms: Vec<f64>,
    /// Per-contrast Philips Floating-Point signal volumes, each `(columns, rows, slices)`.
    pub volumes: Vec<Array3<f32>>,
    /// Ordered reference slice paths from the earliest contrast (`times_ms[0]`).
    pub earliest_contrast_slice_paths: Vec<PathBuf>,
    /// Optional 0-based Enhanced MR frame indices aligned with `earliest_contrast_slice_paths`
    /// (`None` for Classic MR, `Some(frame_idx)` for Enhanced MR).
    pub earliest_contrast_frame_indices: Vec<Option<usize>>,
}

impl MultiContrastVolume {
    /// Paired `(path, optional_0_based_frame_index)` selectors for the earliest contrast
    /// (`times_ms[0]`), ordered ascending along the slice normal.
    pub fn earliest_contrast_frames(&self) -> Vec<(PathBuf, Option<usize>)> {
        self.earliest_contrast_slice_paths
            .iter()
            .cloned()
            .zip(self.earliest_contrast_frame_indices.iter().copied())
            .collect()
    }
}

/// Estimate the contrast/echo count of a series by order-independent single-linkage clustering of
/// frames whose physical LPS positions are within [`SLICE_POSITION_TOLERANCE_MM`] (`0.05 mm`),
/// taking the minimum count across connected slice clusters.
///
/// Matches the `0.05 mm` Euclidean tolerance enforced during multi-contrast stack assembly without
/// depending on frame visitation order (so e.g. `+0.049`, `-0.049`, and `0.000 mm` always merge
/// into one slice cluster of count `3`). Returns `0` if `frames` is empty or any frame lacks
/// finite `ImagePositionPatient`.
pub fn estimate_series_contrast_count(frames: &[FrameRecord]) -> usize {
    if frames.is_empty() {
        return 0;
    }
    let mut positions = Vec::with_capacity(frames.len());
    for frame in frames {
        let Some(pos) = frame.position_lps else {
            return 0;
        };
        if !pos.iter().all(|v| v.is_finite()) {
            return 0;
        }
        positions.push(pos);
    }

    let n = positions.len();
    let mut visited = vec![false; n];
    let mut stack = Vec::new();
    let mut min_cluster = usize::MAX;

    for start in 0..n {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push(start);
        let mut count = 0usize;
        while let Some(idx) = stack.pop() {
            count += 1;
            let p = positions[idx];
            for (other_idx, &q) in positions.iter().enumerate() {
                if !visited[other_idx]
                    && norm([p[0] - q[0], p[1] - q[1], p[2] - q[2]]) <= SLICE_POSITION_TOLERANCE_MM
                {
                    visited[other_idx] = true;
                    stack.push(other_idx);
                }
            }
        }
        min_cluster = min_cluster.min(count);
    }

    if min_cluster == usize::MAX {
        0
    } else {
        min_cluster
    }
}

/// Decode one uncompressed Classic MR frame from disk into Philips Floating-Point (FP) signal
/// space, honoring `BitsAllocated`, `BitsStored`, `HighBit`, `PixelRepresentation`, transfer
/// syntax endianness, and [`crate::philips::PhilipsIntensityScaling::decode_floating_point`].
///
/// Returned pixels are in row-major order (`row * columns + col`) of length `rows * columns`.
///
/// # Errors
/// Returns [`DicomError`] if the frame is not Classic MR, uses a compressed transfer syntax, has
/// unsupported bit depth, truncated pixel data, or invalid scaling parameters.
pub fn decode_classic_frame_fp(frame: &FrameRecord) -> Result<Vec<f32>> {
    if frame.storage_kind != MrStorageKind::ClassicMr {
        return Err(DicomError::UnsupportedSopClass {
            path: frame.path.clone(),
            sop_class: frame.sop_class_uid.clone(),
        });
    }
    decode_frame_fp(frame)
}

/// Decode one uncompressed Classic MR or Enhanced MR frame from disk into Philips Floating-Point
/// (FP) signal space, honoring `BitsAllocated`, `BitsStored`, `HighBit`, `PixelRepresentation`,
/// transfer syntax endianness, `NumberOfFrames` / `frame.frame_index`, and per-frame
/// [`crate::philips::PhilipsIntensityScaling::decode_floating_point`].
///
/// Returned pixels are in row-major order (`row * columns + col`) of length `rows * columns`.
///
/// # Errors
/// Returns [`DicomError`] if the frame uses a compressed transfer syntax, has unsupported bit
/// depth, out-of-range `frame_index`, truncated pixel data, or invalid scaling parameters.
pub fn decode_frame_fp(frame: &FrameRecord) -> Result<Vec<f32>> {
    let object = open_dicom_file(&frame.path)?;
    decode_frame_fp_from_object(frame, &object)
}

fn decode_frame_fp_from_object(
    frame: &FrameRecord,
    object: &DefaultDicomObject,
) -> Result<Vec<f32>> {
    let ts_uid = object
        .meta()
        .transfer_syntax()
        .trim_end_matches(['\0', ' ']);
    if !is_uncompressed_transfer_syntax(ts_uid) && !ts_uid.is_empty() {
        return Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "TransferSyntaxUID",
            detail: format!(
                "compressed transfer syntax '{ts_uid}' is not supported for direct FP pixel decoding"
            ),
        });
    }
    let big_endian = ts_uid == EXPLICIT_VR_BIG_ENDIAN_RETIRED;
    decode_uncompressed_pixels_fp(frame, object, big_endian)
}

fn decode_uncompressed_pixels_fp(
    frame: &FrameRecord,
    object: &InMemDicomObject,
    big_endian: bool,
) -> Result<Vec<f32>> {
    let rows = read_required_u16(object, tags::ROWS, "Rows", &frame.path)?;
    let cols = read_required_u16(object, tags::COLUMNS, "Columns", &frame.path)?;
    let samples_per_pixel = read_required_u16(
        object,
        tags::SAMPLES_PER_PIXEL,
        "SamplesPerPixel",
        &frame.path,
    )?;
    if samples_per_pixel != 1 {
        return Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "SamplesPerPixel",
            detail: format!("expected monochrome SamplesPerPixel=1, got {samples_per_pixel}"),
        });
    }
    let bits_allocated =
        read_required_u16(object, tags::BITS_ALLOCATED, "BitsAllocated", &frame.path)?;
    let bits_stored = read_required_u16(object, tags::BITS_STORED, "BitsStored", &frame.path)?;
    let high_bit = read_required_u16(object, tags::HIGH_BIT, "HighBit", &frame.path)?;
    let pixel_rep = read_required_u16(
        object,
        tags::PIXEL_REPRESENTATION,
        "PixelRepresentation",
        &frame.path,
    )?;

    if !matches!(bits_allocated, 8 | 16) {
        return Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "BitsAllocated",
            detail: format!("unsupported BitsAllocated={bits_allocated} (expected 8 or 16)"),
        });
    }
    if bits_stored == 0 || bits_stored > bits_allocated {
        return Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "BitsStored",
            detail: format!("invalid BitsStored={bits_stored} for BitsAllocated={bits_allocated}"),
        });
    }
    if high_bit >= bits_allocated || (high_bit + 1) < bits_stored {
        return Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "HighBit",
            detail: format!(
                "invalid HighBit={high_bit} for BitsAllocated={bits_allocated}, BitsStored={bits_stored}"
            ),
        });
    }
    if pixel_rep > 1 {
        return Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "PixelRepresentation",
            detail: format!("invalid PixelRepresentation={pixel_rep} (expected 0 or 1)"),
        });
    }

    let num_frames: usize = match frame.storage_kind {
        MrStorageKind::ClassicMr => {
            if frame.frame_index != 0 {
                return Err(DicomError::InvalidAttribute {
                    path: frame.path.clone(),
                    attribute: "NumberOfFrames",
                    detail: format!(
                        "Classic MR frame_index must be 0, got {}",
                        frame.frame_index
                    ),
                });
            }
            1
        }
        MrStorageKind::EnhancedMr => {
            let nf = object
                .element(tags::NUMBER_OF_FRAMES)
                .ok()
                .and_then(|el| {
                    el.to_int::<u32>()
                        .ok()
                        .and_then(|v| usize::try_from(v).ok())
                        .or_else(|| {
                            el.to_str()
                                .ok()
                                .and_then(|s| s.trim().parse::<usize>().ok())
                        })
                })
                .filter(|&n| n > 0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: frame.path.clone(),
                    attribute: "NumberOfFrames",
                    detail: "Enhanced MR image missing positive NumberOfFrames".to_string(),
                })?;
            if frame.frame_index >= nf {
                return Err(DicomError::InvalidAttribute {
                    path: frame.path.clone(),
                    attribute: "NumberOfFrames",
                    detail: format!(
                        "frame_index {} out of bounds for NumberOfFrames={nf}",
                        frame.frame_index
                    ),
                });
            }
            nf
        }
    };

    let pixel_count = usize::from(rows)
        .checked_mul(usize::from(cols))
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!("pixel count overflow ({rows}x{cols})"),
        })?;
    let total_pixel_count =
        pixel_count
            .checked_mul(num_frames)
            .ok_or_else(|| DicomError::InvalidGeometry {
                reason: format!("total pixel count overflow ({rows}x{cols}x{num_frames})"),
            })?;
    let bytes_per_sample = usize::from(bits_allocated / 8);
    let frame_bytes =
        pixel_count
            .checked_mul(bytes_per_sample)
            .ok_or_else(|| DicomError::InvalidGeometry {
                reason: "pixel byte length overflow".to_string(),
            })?;
    let expected_total_bytes =
        frame_bytes
            .checked_mul(num_frames)
            .ok_or_else(|| DicomError::InvalidGeometry {
                reason: "total pixel byte length overflow".to_string(),
            })?;

    let pixel_el = object
        .element(tags::PIXEL_DATA)
        .map_err(|_| DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: "PixelData",
            detail: "missing PixelData element".to_string(),
        })?;

    let shift = u32::from((high_bit + 1) - bits_stored);
    let mask = (1_u32 << u32::from(bits_stored)) - 1;
    let sign_bit = 1_u32 << u32::from(bits_stored - 1);
    let sign_sub = 1_i32 << u32::from(bits_stored);

    let decode_sample = |raw_word: u32| -> Result<f32> {
        let masked = (raw_word >> shift) & mask;
        let stored_f64 = if pixel_rep == 1 && (masked & sign_bit) != 0 {
            f64::from((masked as i32) - sign_sub)
        } else {
            f64::from(masked)
        };
        let fp = frame.intensity_scaling.decode_floating_point(stored_f64)?;
        let fp32 = fp as f32;
        if !fp32.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!(
                    "decoded non-finite FP pixel value in '{}'",
                    frame.path.display()
                ),
            });
        }
        Ok(fp32)
    };

    let word_start = frame.frame_index * pixel_count;
    let word_end = word_start + pixel_count;
    let byte_start = frame.frame_index * frame_bytes;
    let byte_end = byte_start + frame_bytes;

    if bits_allocated == 16 {
        // dicom-rs already decodes `VR::OW` PixelData into native-endian `PrimitiveValue::U16`
        // words even for Explicit VR Big Endian transfer syntaxes; only raw byte buffers (`VR::OB`
        // / `PrimitiveValue::U8`) require transfer-syntax endianness decoding.
        // Always validate payload length BEFORE reserving output memory for `pixel_count`.
        match pixel_el.value().primitive() {
            Some(PrimitiveValue::U16(words)) => {
                if words.len() != total_pixel_count {
                    return Err(DicomError::InvalidAttribute {
                        path: frame.path.clone(),
                        attribute: "PixelData",
                        detail: format!(
                            "PixelData u16 word count {} does not match {}x{}x{} ({total_pixel_count})",
                            words.len(),
                            rows,
                            cols,
                            num_frames
                        ),
                    });
                }
                let mut out = Vec::with_capacity(pixel_count);
                for &word in &words[word_start..word_end] {
                    out.push(decode_sample(u32::from(word))?);
                }
                Ok(out)
            }
            Some(PrimitiveValue::U8(raw_bytes)) => {
                if raw_bytes.len() < expected_total_bytes
                    || raw_bytes.len() > expected_total_bytes + 1
                {
                    return Err(DicomError::InvalidAttribute {
                        path: frame.path.clone(),
                        attribute: "PixelData",
                        detail: format!(
                            "PixelData byte length {} does not match {}x{}x{}x{} ({expected_total_bytes} bytes)",
                            raw_bytes.len(),
                            rows,
                            cols,
                            bytes_per_sample,
                            num_frames
                        ),
                    });
                }
                let mut out = Vec::with_capacity(pixel_count);
                for &[b0, b1] in raw_bytes[byte_start..byte_end].as_chunks::<2>().0 {
                    let raw_u16 = if big_endian {
                        u16::from_be_bytes([b0, b1])
                    } else {
                        u16::from_le_bytes([b0, b1])
                    };
                    out.push(decode_sample(u32::from(raw_u16))?);
                }
                Ok(out)
            }
            _ => Err(DicomError::InvalidAttribute {
                path: frame.path.clone(),
                attribute: "PixelData",
                detail: "unsupported uncompressed 16-bit PixelData representation".to_string(),
            }),
        }
    } else {
        let raw_bytes = pixel_el
            .to_bytes()
            .map_err(|err| DicomError::InvalidAttribute {
                path: frame.path.clone(),
                attribute: "PixelData",
                detail: format!("cannot read uncompressed 8-bit PixelData bytes: {err}"),
            })?;
        if raw_bytes.len() < expected_total_bytes || raw_bytes.len() > expected_total_bytes + 1 {
            return Err(DicomError::InvalidAttribute {
                path: frame.path.clone(),
                attribute: "PixelData",
                detail: format!(
                    "PixelData byte length {} does not match {}x{}x{}x{} ({expected_total_bytes} bytes)",
                    raw_bytes.len(),
                    rows,
                    cols,
                    bytes_per_sample,
                    num_frames
                ),
            });
        }
        let mut out = Vec::with_capacity(pixel_count);
        for &byte in &raw_bytes[byte_start..byte_end] {
            out.push(decode_sample(u32::from(byte))?);
        }
        Ok(out)
    }
}

/// Assemble a multi-contrast 4D Philips FP volume from Classic MR frames using an explicit
/// [`TimingSource`] (never guessing or falling back between tags).
///
/// # Errors
/// Returns [`DicomError`] on missing timing, too few contrasts, geometry mismatch, or decode failure.
pub fn assemble_multi_contrast_volume(
    frames: &[FrameRecord],
    timing_source: TimingSource,
    min_contrasts: usize,
) -> Result<MultiContrastVolume> {
    assemble_multi_contrast_volume_opts(frames, timing_source, min_contrasts, false)
}

/// Assemble a multi-contrast 4D Philips FP volume from Classic MR frames or (when
/// `allow_enhanced_mr` is `true`) Enhanced MR multi-frame objects using an explicit
/// [`TimingSource`] (never guessing or falling back between tags).
///
/// Validates that:
/// - every frame uses the same allowed storage class (no Classic/Enhanced mixing),
/// - every frame carries a finite non-negative timing value (`0.0` allowed),
/// - at least `min_contrasts` distinct timing groups exist,
/// - every contrast group has identical slice geometry (rows, columns, orientation, spacing,
///   `FrameOfReferenceUID`, and per-slice `ImagePositionPatient` within `0.05 mm`), and
/// - no duplicate slice positions exist within a single contrast (rejects interleaved series).
///
/// # Errors
/// Returns [`DicomError`] on missing timing, too few contrasts, geometry mismatch, or decode failure.
pub fn assemble_multi_contrast_volume_opts(
    frames: &[FrameRecord],
    timing_source: TimingSource,
    min_contrasts: usize,
    allow_enhanced_mr: bool,
) -> Result<MultiContrastVolume> {
    if frames.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "multi-contrast series contains no frames".to_string(),
        });
    }
    validate_homogeneous_storage_kind(frames, allow_enhanced_mr)?;

    let mut groups: BTreeMap<i64, Vec<(f64, &FrameRecord)>> = BTreeMap::new();
    for frame in frames {
        let timing = extract_explicit_timing(frame, timing_source)?;
        let key = (timing * TIMING_QUANT_US).round() as i64;
        groups.entry(key).or_default().push((timing, frame));
    }

    if groups.len() < min_contrasts {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "series requires at least {min_contrasts} distinct {:?} contrasts, found {}",
                timing_source,
                groups.len()
            ),
        });
    }

    let mut reference_geom: Option<StackGeometry> = None;
    let mut earliest_paths: Vec<PathBuf> = Vec::new();
    let mut earliest_frame_indices: Vec<Option<usize>> = Vec::new();
    let mut times_ms = Vec::with_capacity(groups.len());
    let mut volumes = Vec::with_capacity(groups.len());
    let mut file_cache: BTreeMap<PathBuf, DefaultDicomObject> = BTreeMap::new();

    for (group_idx, (_, entries)) in groups.into_iter().enumerate() {
        let t_min = entries
            .iter()
            .map(|(t, _)| *t)
            .fold(f64::INFINITY, f64::min);
        let t_max = entries
            .iter()
            .map(|(t, _)| *t)
            .fold(f64::NEG_INFINITY, f64::max);
        if (t_max - t_min) > TIMING_SPREAD_TOLERANCE_MS {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "inconsistent {:?} values within contrast group {group_idx}: {t_min:.4}..{t_max:.4} ms",
                    timing_source
                ),
            });
        }
        let t_mean = entries.iter().map(|(t, _)| *t).sum::<f64>() / (entries.len() as f64);

        let group_frames: Vec<&FrameRecord> = entries.into_iter().map(|(_, f)| f).collect();
        let ordered = sort_frames_along_normal(&group_frames)?;
        let geom = StackGeometry::from_ordered_frames(&ordered)?;

        match reference_geom {
            None => {
                earliest_paths = ordered.iter().map(|f| f.path.clone()).collect();
                earliest_frame_indices = ordered
                    .iter()
                    .map(|f| (f.storage_kind == MrStorageKind::EnhancedMr).then_some(f.frame_index))
                    .collect();
                reference_geom = Some(geom);
            }
            Some(ref expected) => {
                verify_matching_stack_geometry(expected, &geom, group_idx)?;
            }
        }

        let vol = decode_ordered_stack_to_array3(&ordered, &mut file_cache)?;
        times_ms.push(t_mean);
        volumes.push(vol);
    }

    let Some(geometry) = reference_geom else {
        return Err(DicomError::InvalidGeometry {
            reason: "no contrast groups decoded".to_string(),
        });
    };

    Ok(MultiContrastVolume {
        geometry,
        times_ms,
        volumes,
        earliest_contrast_slice_paths: earliest_paths,
        earliest_contrast_frame_indices: earliest_frame_indices,
    })
}

/// Assemble a 1-echo or 2-echo Classic MR DESS series in Philips FP signal space.
///
/// # Errors
/// Returns [`DicomError`] if the series is empty, non-Classic MR, has more than 2 echoes, or has
/// mismatched geometry between echoes.
pub fn assemble_dess_rss_volume(frames: &[FrameRecord]) -> Result<SingleVolume> {
    assemble_dess_rss_volume_opts(frames, false)
}

/// Assemble a 1-echo or 2-echo Classic MR or (when `allow_enhanced_mr` is `true`) Enhanced MR DESS
/// series in Philips FP signal space.
///
/// When 2 echoes are present (standard 3D qDESS E1 + E2), computes the root-sum-of-squares
/// `sqrt(e1^2 + e2^2)` voxel-wise after decoding each echo with its own Philips `ScaleSlope`.
///
/// # Errors
/// Returns [`DicomError`] if the series is empty, uses a disallowed/mixed storage class, has more
/// than 2 echoes, or has mismatched geometry between echoes.
pub fn assemble_dess_rss_volume_opts(
    frames: &[FrameRecord],
    allow_enhanced_mr: bool,
) -> Result<SingleVolume> {
    if frames.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "DESS series contains no frames".to_string(),
        });
    }
    validate_homogeneous_storage_kind(frames, allow_enhanced_mr)?;

    let grouped = split_dess_echo_groups(frames)?;
    if grouped.is_empty() || grouped.len() > 2 {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "DESS series expected 1 or 2 echo groups, found {}",
                grouped.len()
            ),
        });
    }

    let mut file_cache: BTreeMap<PathBuf, DefaultDicomObject> = BTreeMap::new();
    let first_ordered = sort_frames_along_normal(&grouped[0])?;
    let geometry = StackGeometry::from_ordered_frames(&first_ordered)?;
    let reference_slice_paths: Vec<PathBuf> =
        first_ordered.iter().map(|f| f.path.clone()).collect();
    let reference_frame_indices: Vec<Option<usize>> = first_ordered
        .iter()
        .map(|f| (f.storage_kind == MrStorageKind::EnhancedMr).then_some(f.frame_index))
        .collect();
    let echo1 = decode_ordered_stack_to_array3(&first_ordered, &mut file_cache)?;

    if grouped.len() == 1 {
        return Ok(SingleVolume {
            geometry,
            data: echo1,
            reference_slice_paths,
            reference_frame_indices,
            echo_count: 1,
        });
    }

    let second_ordered = sort_frames_along_normal(&grouped[1])?;
    let second_geom = StackGeometry::from_ordered_frames(&second_ordered)?;
    verify_matching_stack_geometry(&geometry, &second_geom, 1)?;
    let echo2 = decode_ordered_stack_to_array3(&second_ordered, &mut file_cache)?;

    let (nx, ny, nz) = echo1.dim();
    let rss = Array3::from_shape_fn((nx, ny, nz), |(c, r, k)| {
        let a = f64::from(echo1[[c, r, k]]);
        let b = f64::from(echo2[[c, r, k]]);
        (a * a + b * b).sqrt() as f32
    });

    Ok(SingleVolume {
        geometry,
        data: rss,
        reference_slice_paths,
        reference_frame_indices,
        echo_count: 2,
    })
}

fn validate_homogeneous_storage_kind(
    frames: &[FrameRecord],
    allow_enhanced_mr: bool,
) -> Result<()> {
    let mut saw_classic = false;
    let mut saw_enhanced = false;
    for frame in frames {
        match frame.storage_kind {
            MrStorageKind::ClassicMr => saw_classic = true,
            MrStorageKind::EnhancedMr => {
                if !allow_enhanced_mr {
                    return Err(DicomError::UnsupportedSopClass {
                        path: frame.path.clone(),
                        sop_class: frame.sop_class_uid.clone(),
                    });
                }
                saw_enhanced = true;
            }
        }
    }
    if saw_classic && saw_enhanced {
        return Err(DicomError::InvalidGeometry {
            reason: "series mixes Classic MR and Enhanced MR storage objects".to_string(),
        });
    }
    Ok(())
}

fn split_dess_echo_groups(frames: &[FrameRecord]) -> Result<Vec<Vec<&FrameRecord>>> {
    let mut by_echo_num: BTreeMap<i64, Vec<&FrameRecord>> = BTreeMap::new();
    let all_have_echo_num = frames.iter().all(|f| f.echo_number.is_some());
    if all_have_echo_num {
        for frame in frames {
            if let Some(en) = frame.echo_number {
                by_echo_num.entry(en).or_default().push(frame);
            }
        }
        if by_echo_num.len() >= 2 {
            return Ok(by_echo_num.into_values().collect());
        }
    }

    let mut by_te: BTreeMap<i64, Vec<&FrameRecord>> = BTreeMap::new();
    let all_have_te = frames
        .iter()
        .all(|f| f.echo_time_ms.is_some_and(|te| te.is_finite() && te >= 0.0));
    if all_have_te {
        for frame in frames {
            if let Some(te) = frame.echo_time_ms {
                let key = (te * TIMING_QUANT_US).round() as i64;
                by_te.entry(key).or_default().push(frame);
            }
        }
        if by_te.len() >= 2 {
            return Ok(by_te.into_values().collect());
        }
    }

    let mut by_temporal: BTreeMap<i64, Vec<&FrameRecord>> = BTreeMap::new();
    let all_have_temporal = frames.iter().all(|f| f.temporal_position.is_some());
    if all_have_temporal {
        for frame in frames {
            if let Some(tp) = frame.temporal_position {
                by_temporal.entry(tp).or_default().push(frame);
            }
        }
        if by_temporal.len() >= 2 {
            return Ok(by_temporal.into_values().collect());
        }
    }

    Ok(vec![frames.iter().collect()])
}

fn extract_explicit_timing(frame: &FrameRecord, source: TimingSource) -> Result<f64> {
    let (attr_name, value) = match source {
        TimingSource::TriggerTime => ("TriggerTime", frame.trigger_time_ms),
        TimingSource::EchoTime => ("EchoTime", frame.echo_time_ms),
        TimingSource::InversionTime => ("InversionTime", frame.inversion_time_ms),
    };
    match value {
        Some(v) if v.is_finite() && v >= 0.0 => Ok(v),
        Some(v) => Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: attr_name,
            detail: format!("timing value {v} must be finite and >= 0"),
        }),
        None => Err(DicomError::InvalidAttribute {
            path: frame.path.clone(),
            attribute: attr_name,
            detail: format!(
                "required {:?} attribute {attr_name} is missing on frame",
                source
            ),
        }),
    }
}

fn sort_frames_along_normal<'a>(frames: &[&'a FrameRecord]) -> Result<Vec<&'a FrameRecord>> {
    let Some(first) = frames.first() else {
        return Err(DicomError::InvalidGeometry {
            reason: "cannot sort empty slice group".to_string(),
        });
    };
    let plane = extract_plane_geometry(first)?;
    let normal = plane.slice_normal();

    let mut keyed: Vec<(f64, &'a FrameRecord)> = Vec::with_capacity(frames.len());
    for &frame in frames {
        let pos = frame
            .position_lps
            .ok_or_else(|| DicomError::InvalidGeometry {
                reason: format!(
                    "slice '{}' is missing ImagePositionPatient",
                    frame.path.display()
                ),
            })?;
        let proj = dot(pos, normal);
        if !proj.is_finite() {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "slice '{}' has non-finite ImagePositionPatient",
                    frame.path.display()
                ),
            });
        }
        keyed.push((proj, frame));
    }
    keyed.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.path.cmp(&b.1.path))
            .then_with(|| a.1.frame_index.cmp(&b.1.frame_index))
    });
    Ok(keyed.into_iter().map(|(_, f)| f).collect())
}

fn decode_ordered_stack_to_array3(
    ordered: &[&FrameRecord],
    file_cache: &mut BTreeMap<PathBuf, DefaultDicomObject>,
) -> Result<Array3<f32>> {
    let Some(first) = ordered.first() else {
        return Err(DicomError::InvalidGeometry {
            reason: "cannot decode empty slice stack".to_string(),
        });
    };
    let rows = first.rows.ok_or_else(|| DicomError::InvalidGeometry {
        reason: format!("slice '{}' is missing Rows", first.path.display()),
    })?;
    let cols = first.columns.ok_or_else(|| DicomError::InvalidGeometry {
        reason: format!("slice '{}' is missing Columns", first.path.display()),
    })?;
    let slices = ordered.len();
    let mut data = Array3::<f32>::zeros((cols, rows, slices));
    for (k, frame) in ordered.iter().enumerate() {
        let pixels = if frame.storage_kind == MrStorageKind::EnhancedMr {
            if !file_cache.contains_key(&frame.path) {
                let obj = open_dicom_file(&frame.path)?;
                file_cache.insert(frame.path.clone(), obj);
            }
            let obj = file_cache
                .get(&frame.path)
                .ok_or_else(|| DicomError::InvalidGeometry {
                    reason: format!("missing cached Enhanced MR '{}'", frame.path.display()),
                })?;
            decode_frame_fp_from_object(frame, obj)?
        } else {
            decode_frame_fp(frame)?
        };
        if pixels.len() != rows * cols {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "decoded pixel count {} does not match {}x{} in '{}'",
                    pixels.len(),
                    rows,
                    cols,
                    frame.path.display()
                ),
            });
        }
        for r in 0..rows {
            let row_offset = r * cols;
            for c in 0..cols {
                data[[c, r, k]] = pixels[row_offset + c];
            }
        }
    }
    Ok(data)
}

fn verify_matching_stack_geometry(
    expected: &StackGeometry,
    actual: &StackGeometry,
    contrast_idx: usize,
) -> Result<()> {
    if expected.shape() != actual.shape() {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "contrast {contrast_idx} shape {:?} does not match first contrast {:?}",
                actual.shape(),
                expected.shape()
            ),
        });
    }
    if expected.frame_of_reference_uid != actual.frame_of_reference_uid {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "contrast {contrast_idx} FrameOfReferenceUID '{}' does not match '{}'",
                actual.frame_of_reference_uid, expected.frame_of_reference_uid
            ),
        });
    }
    if !vec3_close(
        expected.plane.row_direction,
        actual.plane.row_direction,
        ORIENTATION_TOLERANCE,
    ) || !vec3_close(
        expected.plane.column_direction,
        actual.plane.column_direction,
        ORIENTATION_TOLERANCE,
    ) {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "contrast {contrast_idx} ImageOrientationPatient does not match first contrast"
            ),
        });
    }
    if (expected.plane.row_spacing_mm - actual.plane.row_spacing_mm).abs()
        > PIXEL_SPACING_TOLERANCE_MM
        || (expected.plane.column_spacing_mm - actual.plane.column_spacing_mm).abs()
            > PIXEL_SPACING_TOLERANCE_MM
    {
        return Err(DicomError::InvalidGeometry {
            reason: format!("contrast {contrast_idx} PixelSpacing does not match first contrast"),
        });
    }
    for (idx, (p_exp, p_act)) in expected
        .slice_positions_lps
        .iter()
        .zip(actual.slice_positions_lps.iter())
        .enumerate()
    {
        let dist = norm([
            p_exp[0] - p_act[0],
            p_exp[1] - p_act[1],
            p_exp[2] - p_act[2],
        ]);
        if dist > SLICE_POSITION_TOLERANCE_MM {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "contrast {contrast_idx} slice {idx} position differs by {dist:.4} mm from first contrast"
                ),
            });
        }
    }
    Ok(())
}

fn extract_plane_geometry(frame: &FrameRecord) -> Result<PlaneGeometry> {
    let rows = frame
        .rows
        .filter(|&r| r > 0)
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!("slice '{}' is missing positive Rows", frame.path.display()),
        })?;
    let columns = frame
        .columns
        .filter(|&c| c > 0)
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!(
                "slice '{}' is missing positive Columns",
                frame.path.display()
            ),
        })?;
    let iop = frame
        .orientation_lps
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!(
                "slice '{}' is missing ImageOrientationPatient",
                frame.path.display()
            ),
        })?;
    let spacing = frame
        .pixel_spacing_mm
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!("slice '{}' is missing PixelSpacing", frame.path.display()),
        })?;
    if !spacing[0].is_finite() || !spacing[1].is_finite() || spacing[0] <= 0.0 || spacing[1] <= 0.0
    {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "slice '{}' has non-positive PixelSpacing {:?}",
                frame.path.display(),
                spacing
            ),
        });
    }
    let row_direction = [iop[0], iop[1], iop[2]];
    let column_direction = [iop[3], iop[4], iop[5]];
    if (norm(row_direction) - 1.0).abs() > ORIENTATION_TOLERANCE
        || (norm(column_direction) - 1.0).abs() > ORIENTATION_TOLERANCE
        || dot(row_direction, column_direction).abs() > ORIENTATION_TOLERANCE
        || norm(cross(row_direction, column_direction)) < 0.99
    {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "slice '{}' has non-orthonormal ImageOrientationPatient",
                frame.path.display()
            ),
        });
    }
    Ok(PlaneGeometry {
        rows,
        columns,
        row_direction,
        column_direction,
        row_spacing_mm: spacing[0],
        column_spacing_mm: spacing[1],
    })
}

fn vec3_close(a: [f64; 3], b: [f64; 3], tol: f64) -> bool {
    (a[0] - b[0]).abs() <= tol && (a[1] - b[1]).abs() <= tol && (a[2] - b[2]).abs() <= tol
}

fn read_required_u16(
    object: &InMemDicomObject,
    tag: dicom::core::Tag,
    attribute: &'static str,
    path: &std::path::Path,
) -> Result<u16> {
    let element = object
        .element(tag)
        .map_err(|_| DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute,
            detail: format!("missing {attribute}"),
        })?;
    element
        .to_int::<u16>()
        .map_err(|err| DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute,
            detail: format!("invalid {attribute}: {err}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::uids;
    use dicom::object::FileMetaTableBuilder;

    use crate::catalog::DicomCatalog;
    use crate::philips::{
        private_tag, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001, PHILIPS_MR_SCALE_INTERCEPT,
        PHILIPS_MR_SCALE_SLOPE,
    };
    use crate::CLASSIC_MR_IMAGE_STORAGE;

    struct TestMrSlice<'a> {
        path: &'a std::path::Path,
        series: &'a str,
        sop: &'a str,
        z: f64,
        trigger_ms: Option<f64>,
        echo_ms: f64,
        rescale_slope: f64,
        rescale_intercept: f64,
        philips_scale_slope: Option<f64>,
        bits_stored: u16,
        pixel_rep: u16,
        pixels: Vec<u16>,
    }

    fn put_s(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
    }

    fn write_test_mr(spec: TestMrSlice<'_>) {
        let mut obj = InMemDicomObject::new_empty();
        put_s(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_s(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, spec.sop);
        put_s(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.500");
        put_s(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, spec.series);
        put_s(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.501");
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
            &format!("0\\0\\{}", spec.z),
        );
        put_s(&mut obj, tags::PIXEL_SPACING, VR::DS, "0.5\\0.5");
        put_s(&mut obj, tags::SLICE_THICKNESS, VR::DS, "3.0");
        put_s(
            &mut obj,
            tags::ECHO_TIME,
            VR::DS,
            &format!("{}", spec.echo_ms),
        );
        if let Some(tt) = spec.trigger_ms {
            put_s(&mut obj, tags::TRIGGER_TIME, VR::DS, &format!("{tt}"));
        }
        put_s(
            &mut obj,
            tags::RESCALE_SLOPE,
            VR::DS,
            &format!("{}", spec.rescale_slope),
        );
        put_s(
            &mut obj,
            tags::RESCALE_INTERCEPT,
            VR::DS,
            &format!("{}", spec.rescale_intercept),
        );
        if let Some(ss) = spec.philips_scale_slope {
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
                PrimitiveValue::from(ss as f32),
            ));
        }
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
            PrimitiveValue::from(spec.bits_stored),
        ));
        obj.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(spec.bits_stored - 1),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(spec.pixel_rep),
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
                .media_storage_sop_instance_uid(spec.sop),
        )
        .unwrap()
        .write_to_file(spec.path)
        .unwrap();
    }

    #[test]
    fn decodes_signed_12bit_and_varying_philips_scale_slope_into_fp_signal() {
        let dir = tempfile::tempdir().unwrap();
        // 12-bit signed: 0x0FFF -> -1, high unused bits 0xF000 should be masked out.
        let p_signed = dir.path().join("signed.dcm");
        write_test_mr(TestMrSlice {
            path: &p_signed,
            series: "2.25.600",
            sop: "2.25.601",
            z: 0.0,
            trigger_ms: Some(0.0),
            echo_ms: 5.0,
            rescale_slope: 2.0,
            rescale_intercept: 10.0,
            philips_scale_slope: Some(0.5),
            bits_stored: 12,
            pixel_rep: 1,
            pixels: vec![0xF000 | 0x0FFF, 0x000A, 0x0000, 0x0005],
        });
        let cat = DicomCatalog::scan(dir.path()).unwrap();
        let frame = &cat.series["2.25.600"][0];
        let fp = decode_classic_frame_fp(frame).unwrap();
        // SV = -1 -> DV = -1*2 + 10 = 8 -> FP = 8 / (2 * 0.5) = 8.0
        assert!((fp[0] - 8.0).abs() < 1e-4);
        // SV = 10 -> DV = 30 -> FP = 30.0
        assert!((fp[1] - 30.0).abs() < 1e-4);
    }

    #[test]
    fn assembles_multi_contrast_with_zero_tsl_and_rejects_missing_timing() {
        let dir = tempfile::tempdir().unwrap();
        // 3 contrasts at TriggerTime 0, 20, 40 ms with varying Philips ScaleSlope!
        for (ti, &(tsl, ss)) in [(0.0_f64, 2.0_f64), (20.0, 4.0), (40.0, 1.0)]
            .iter()
            .enumerate()
        {
            for (si, &z) in [0.0_f64, 3.0].iter().enumerate() {
                let true_signal = 100.0 * (-tsl / 40.0_f64).exp();
                let sv = (true_signal * ss).round() as u16;
                write_test_mr(TestMrSlice {
                    path: &dir.path().join(format!("c{ti}_s{si}.dcm")),
                    series: "2.25.700",
                    sop: &format!("2.25.700.{ti}.{si}"),
                    z,
                    trigger_ms: Some(tsl),
                    echo_ms: 5.0,
                    rescale_slope: 1.0,
                    rescale_intercept: 0.0,
                    philips_scale_slope: Some(ss),
                    bits_stored: 16,
                    pixel_rep: 0,
                    pixels: vec![sv; 4],
                });
            }
        }
        let cat = DicomCatalog::scan(dir.path()).unwrap();
        let frames = &cat.series["2.25.700"];
        assert_eq!(estimate_series_contrast_count(frames), 3);

        let mc = assemble_multi_contrast_volume(frames, TimingSource::TriggerTime, 3).unwrap();
        assert_eq!(mc.times_ms, vec![0.0, 20.0, 40.0]);
        assert_eq!(mc.geometry.shape(), (2, 2, 2));
        assert!((mc.volumes[0][[0, 0, 0]] - 100.0).abs() < 0.6);
        assert!((mc.volumes[1][[0, 0, 0]] - (100.0 * (-0.5_f64).exp()) as f32).abs() < 0.6);
        assert!((mc.volumes[2][[0, 0, 0]] - (100.0 * (-1.0_f64).exp()) as f32).abs() < 0.6);

        // Missing TriggerTime on one frame must fail closed.
        let bad_dir = tempfile::tempdir().unwrap();
        write_test_mr(TestMrSlice {
            path: &bad_dir.path().join("no_tt.dcm"),
            series: "2.25.701",
            sop: "2.25.701.1",
            z: 0.0,
            trigger_ms: None,
            echo_ms: 5.0,
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            philips_scale_slope: None,
            bits_stored: 16,
            pixel_rep: 0,
            pixels: vec![100; 4],
        });
        let bad_cat = DicomCatalog::scan(bad_dir.path()).unwrap();
        assert!(assemble_multi_contrast_volume(
            &bad_cat.series["2.25.701"],
            TimingSource::TriggerTime,
            1
        )
        .is_err());
    }

    #[test]
    fn assembles_two_echo_dess_rss_volume_in_fp_space() {
        let dir = tempfile::tempdir().unwrap();
        for (ei, (te, fp_val)) in [(5.0, 30.0_f64), (25.0, 40.0_f64)].iter().enumerate() {
            for (si, z) in [0.0, 0.7].iter().enumerate() {
                write_test_mr(TestMrSlice {
                    path: &dir.path().join(format!("e{ei}_s{si}.dcm")),
                    series: "2.25.800",
                    sop: &format!("2.25.800.{ei}.{si}"),
                    z: *z,
                    trigger_ms: None,
                    echo_ms: *te,
                    rescale_slope: 1.0,
                    rescale_intercept: 0.0,
                    philips_scale_slope: Some(2.0),
                    bits_stored: 16,
                    pixel_rep: 0,
                    pixels: vec![(*fp_val * 2.0) as u16; 4],
                });
            }
        }
        let cat = DicomCatalog::scan(dir.path()).unwrap();
        let dess = assemble_dess_rss_volume(&cat.series["2.25.800"]).unwrap();
        assert_eq!(dess.echo_count, 2);
        assert_eq!(dess.geometry.shape(), (2, 2, 2));
        // sqrt(30^2 + 40^2) = 50.0
        assert!((dess.data[[0, 0, 0]] - 50.0).abs() < 1e-3);
    }

    #[test]
    fn decodes_explicit_vr_big_endian_ow_pixels_without_double_swapping() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("be.dcm");
        let mut obj = InMemDicomObject::new_empty();
        put_s(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_s(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, "2.25.810.1");
        put_s(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.810");
        put_s(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.811");
        put_s(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.812");
        put_s(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put_s(&mut obj, tags::IMAGE_POSITION_PATIENT, VR::DS, "0\\0\\0");
        put_s(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
        put_s(&mut obj, tags::SLICE_THICKNESS, VR::DS, "1");
        put_s(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
        put_s(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");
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
        put_s(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        // Unequal bytes: 0x0102 = 258, 0x0304 = 772, 0x0506 = 1286, 0x0708 = 1800.
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![0x0102, 0x0304, 0x0506, 0x0708].into()),
        ));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(EXPLICIT_VR_BIG_ENDIAN_RETIRED)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("2.25.810.1"),
        )
        .unwrap()
        .write_to_file(&path)
        .unwrap();

        let cat = DicomCatalog::scan(dir.path()).unwrap();
        let frame = &cat.series["2.25.811"][0];
        let fp = decode_classic_frame_fp(frame).unwrap();
        assert_eq!(fp, vec![258.0, 772.0, 1286.0, 1800.0]);
    }

    #[test]
    fn stack_geometry_rejects_progressive_in_plane_drift_across_long_stack() {
        use crate::philips::PhilipsIntensityScaling;

        // 100 slices with uniform Z step (1.0 mm) but progressive X drift (0.04 mm/slice = 3.96 mm
        // cumulative drift, curved so endpoint-interpolated affine disagrees with mid-stack slices).
        let frames: Vec<FrameRecord> = (0..100)
            .map(|i| {
                let t = i as f64;
                // Quadratic drift: 0 at i=0 and i=99, peaks at +1.0 mm at i=50.
                let x_drift = 4.0 * (t / 99.0) * (1.0 - t / 99.0);
                FrameRecord {
                    path: PathBuf::from(format!("s{i}.dcm")),
                    frame_index: 0,
                    storage_kind: MrStorageKind::ClassicMr,
                    sop_class_uid: CLASSIC_MR_IMAGE_STORAGE.to_string(),
                    sop_instance_uid: format!("2.25.820.{i}"),
                    study_instance_uid: "2.25.820".to_string(),
                    series_instance_uid: "2.25.821".to_string(),
                    frame_of_reference_uid: Some("2.25.822".to_string()),
                    series_number: Some(1),
                    series_description: None,
                    protocol_name: None,
                    image_type: None,
                    image_laterality: None,
                    series_laterality: None,
                    rows: Some(4),
                    columns: Some(4),
                    position_lps: Some([x_drift, 0.0, t]),
                    orientation_lps: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
                    pixel_spacing_mm: Some([1.0, 1.0]),
                    slice_thickness_mm: Some(1.0),
                    echo_time_ms: Some(5.0),
                    echo_number: Some(1),
                    repetition_time_ms: None,
                    flip_angle_deg: None,
                    trigger_time_ms: None,
                    inversion_time_ms: None,
                    temporal_position: None,
                    acquisition_number: None,
                    in_stack_position_number: None,
                    diffusion_b_value: None,
                    diffusion_gradient_orientation: None,
                    intensity_scaling: PhilipsIntensityScaling {
                        rescale_slope: 1.0,
                        rescale_intercept: 0.0,
                        scale_slope: None,
                        scale_intercept: None,
                    },
                }
            })
            .collect();
        let refs: Vec<&FrameRecord> = frames.iter().collect();
        assert!(StackGeometry::from_ordered_frames(&refs).is_err());
    }

    #[test]
    fn contrast_clustering_keeps_sub_tolerance_positions_in_same_slice() {
        use crate::philips::PhilipsIntensityScaling;

        let make_frame = |i: usize, z: f64| FrameRecord {
            path: PathBuf::from(format!("f{i}.dcm")),
            frame_index: 0,
            storage_kind: MrStorageKind::ClassicMr,
            sop_class_uid: CLASSIC_MR_IMAGE_STORAGE.to_string(),
            sop_instance_uid: format!("2.25.830.{i}"),
            study_instance_uid: "2.25.830".to_string(),
            series_instance_uid: "2.25.831".to_string(),
            frame_of_reference_uid: Some("2.25.832".to_string()),
            series_number: Some(1),
            series_description: None,
            protocol_name: None,
            image_type: None,
            image_laterality: None,
            series_laterality: None,
            rows: Some(2),
            columns: Some(2),
            position_lps: Some([0.0, 0.0, z]),
            orientation_lps: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
            pixel_spacing_mm: Some([1.0, 1.0]),
            slice_thickness_mm: Some(3.0),
            echo_time_ms: Some(5.0),
            echo_number: None,
            repetition_time_ms: None,
            flip_angle_deg: None,
            trigger_time_ms: Some((i as f64) * 10.0),
            inversion_time_ms: None,
            temporal_position: None,
            acquisition_number: None,
            in_stack_position_number: None,
            diffusion_b_value: None,
            diffusion_gradient_orientation: None,
            intensity_scaling: PhilipsIntensityScaling {
                rescale_slope: 1.0,
                rescale_intercept: 0.0,
                scale_slope: None,
                scale_intercept: None,
            },
        };
        let frames = vec![
            make_frame(0, 0.049),
            make_frame(1, 0.050),
            make_frame(2, 0.051),
        ];
        assert_eq!(estimate_series_contrast_count(&frames), 3);

        // Order-independent single-linkage clustering: +0.049 and -0.049 both lie within 0.05 mm
        // of 0.0, so even when +0.049 is visited first, all three merge into one slice cluster.
        let spread_frames = vec![
            make_frame(0, 0.049),
            make_frame(1, -0.049),
            make_frame(2, 0.000),
        ];
        assert_eq!(estimate_series_contrast_count(&spread_frames), 3);

        // Gap mismatch [0.0, 0.96, 2.00] (0.08 mm step difference) must be rejected consistently
        // with writer.rs's 0.02 mm spacing tolerance, while [0.0, 1.0, 1.981, 2.962, 3.981]
        // (max gap diff 0.019 mm <= 0.02 mm and affine residual <= 0.05 mm) must pass both.
        let uneven = [make_frame(0, 0.0), make_frame(1, 0.96), make_frame(2, 2.00)];
        let uneven_refs: Vec<&FrameRecord> = uneven.iter().collect();
        assert!(StackGeometry::from_ordered_frames(&uneven_refs).is_err());

        let valid_jitter = [
            make_frame(0, 0.0),
            make_frame(1, 1.0),
            make_frame(2, 1.981),
            make_frame(3, 2.962),
            make_frame(4, 3.981),
        ];
        let valid_refs: Vec<&FrameRecord> = valid_jitter.iter().collect();
        assert!(StackGeometry::from_ordered_frames(&valid_refs).is_ok());
    }

    #[test]
    fn truncated_pixel_data_with_large_declared_dimensions_errors_before_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trunc.dcm");
        let mut obj = InMemDicomObject::new_empty();
        put_s(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_s(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, "2.25.850.1");
        put_s(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.850");
        put_s(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.851");
        put_s(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.852");
        obj.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(65535_u16),
        ));
        obj.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(65535_u16),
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
            PrimitiveValue::U16(vec![1, 2, 3, 4].into()),
        ));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("2.25.850.1"),
        )
        .unwrap()
        .write_to_file(&path)
        .unwrap();

        let frame = FrameRecord {
            path,
            frame_index: 0,
            storage_kind: MrStorageKind::ClassicMr,
            sop_class_uid: CLASSIC_MR_IMAGE_STORAGE.to_string(),
            sop_instance_uid: "2.25.850.1".to_string(),
            study_instance_uid: "2.25.850".to_string(),
            series_instance_uid: "2.25.851".to_string(),
            frame_of_reference_uid: Some("2.25.852".to_string()),
            series_number: Some(1),
            series_description: None,
            protocol_name: None,
            image_type: None,
            image_laterality: None,
            series_laterality: None,
            rows: Some(65535),
            columns: Some(65535),
            position_lps: Some([0.0, 0.0, 0.0]),
            orientation_lps: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
            pixel_spacing_mm: Some([1.0, 1.0]),
            slice_thickness_mm: Some(1.0),
            echo_time_ms: Some(5.0),
            echo_number: None,
            repetition_time_ms: None,
            flip_angle_deg: None,
            trigger_time_ms: None,
            inversion_time_ms: None,
            temporal_position: None,
            acquisition_number: None,
            in_stack_position_number: None,
            diffusion_b_value: None,
            diffusion_gradient_orientation: None,
            intensity_scaling: crate::philips::PhilipsIntensityScaling {
                rescale_slope: 1.0,
                rescale_intercept: 0.0,
                scale_slope: None,
                scale_intercept: None,
            },
        };
        let err = decode_classic_frame_fp(&frame).unwrap_err();
        assert!(matches!(err, DicomError::InvalidAttribute { .. }));
    }

    #[test]
    fn dess_uses_echo_numbers_when_echo_time_is_equal_and_temporal_position_absent() {
        let dir = tempfile::tempdir().unwrap();
        for (echo_num, fp_val) in [(1_i64, 60.0_f64), (2_i64, 80.0_f64)] {
            for (si, &z) in [0.0, 0.7].iter().enumerate() {
                let path = dir.path().join(format!("e{echo_num}_s{si}.dcm"));
                let mut obj = InMemDicomObject::new_empty();
                put_s(
                    &mut obj,
                    tags::SOP_CLASS_UID,
                    VR::UI,
                    CLASSIC_MR_IMAGE_STORAGE,
                );
                put_s(
                    &mut obj,
                    tags::SOP_INSTANCE_UID,
                    VR::UI,
                    &format!("2.25.840.{echo_num}.{si}"),
                );
                put_s(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.840");
                put_s(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.841");
                put_s(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.842");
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
                    &format!("0\\0\\{z}"),
                );
                put_s(&mut obj, tags::PIXEL_SPACING, VR::DS, "0.5\\0.5");
                put_s(&mut obj, tags::SLICE_THICKNESS, VR::DS, "0.7");
                // Identical EchoTime across both echoes, no TemporalPositionIdentifier — only EchoNumbers differs!
                put_s(&mut obj, tags::ECHO_TIME, VR::DS, "6.0");
                put_s(&mut obj, tags::ECHO_NUMBERS, VR::IS, &echo_num.to_string());
                put_s(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
                put_s(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");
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
                put_s(
                    &mut obj,
                    tags::PHOTOMETRIC_INTERPRETATION,
                    VR::CS,
                    "MONOCHROME2",
                );
                obj.put_element(DataElement::new(
                    tags::PIXEL_DATA,
                    VR::OW,
                    PrimitiveValue::U16(vec![fp_val as u16; 4].into()),
                ));
                obj.with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(format!("2.25.840.{echo_num}.{si}")),
                )
                .unwrap()
                .write_to_file(&path)
                .unwrap();
            }
        }
        let cat = DicomCatalog::scan(dir.path()).unwrap();
        let dess = assemble_dess_rss_volume(&cat.series["2.25.841"]).unwrap();
        assert_eq!(dess.echo_count, 2);
        // sqrt(60^2 + 80^2) = 100.0
        assert!((dess.data[[0, 0, 0]] - 100.0).abs() < 1e-3);
    }
}
