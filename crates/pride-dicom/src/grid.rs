//! Physical LPS plane geometry and safe, panic-free NIfTI volume sampling (`LPS -> RAS`).

use std::path::Path;

use ndarray::Array3;
use nifti::{IntoNdArray, NiftiHeader, NiftiObject, ReaderOptions};

use crate::{DicomError, Result};

const NIFTI_UNITS_UNKNOWN: u8 = 0;
const NIFTI_UNITS_METER: u8 = 1;
const NIFTI_UNITS_MM: u8 = 2;
const NIFTI_UNITS_MICRON: u8 = 3;
const QUATERNION_NORM_TOLERANCE: f64 = 1e-5;

/// Shared in-plane geometry of a Classic MR slice stack (DICOM LPS coordinates).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneGeometry {
    /// Number of rows (`height`).
    pub rows: usize,
    /// Number of columns (`width`).
    pub columns: usize,
    /// Unit direction vector along increasing column index (first triplet of `IOP`), LPS.
    pub row_direction: [f64; 3],
    /// Unit direction vector along increasing row index (second triplet of `IOP`), LPS.
    pub column_direction: [f64; 3],
    /// Spacing between adjacent rows (`PixelSpacing[0]`), mm.
    pub row_spacing_mm: f64,
    /// Spacing between adjacent columns (`PixelSpacing[1]`), mm.
    pub column_spacing_mm: f64,
}

impl PlaneGeometry {
    /// Physical patient (LPS) coordinate of pixel `(row, column)` on a slice starting at `origin_lps`.
    pub fn pixel_position_lps(&self, origin_lps: [f64; 3], row: usize, column: usize) -> [f64; 3] {
        let along_row = column as f64 * self.column_spacing_mm;
        let along_col = row as f64 * self.row_spacing_mm;
        std::array::from_fn(|axis| {
            origin_lps[axis]
                + self.row_direction[axis] * along_row
                + self.column_direction[axis] * along_col
        })
    }

    /// Slice normal vector `row_direction x column_direction` (LPS).
    pub fn slice_normal(&self) -> [f64; 3] {
        cross(self.row_direction, self.column_direction)
    }
}

/// 3D NIfTI volume with its RAS affine and inverse affine (in millimeters) for physical-coordinate
/// sampling and direct NIfTI-grid DICOM export.
#[derive(Debug, Clone)]
pub struct NiftiVolume {
    data: Array3<f32>,
    affine: [[f64; 4]; 4],
    inv_affine: [[f64; 4]; 4],
}

impl NiftiVolume {
    /// Read a 3D NIfTI volume (`.nii` or `.nii.gz`) as `f32`, validating spatial units and
    /// extracting its sform/qform voxel-to-RAS affine safely without calling panicking library paths.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if the file cannot be read, lacks a coded sform/qform,
    /// has unsupported spatial units, invalid quaternion/spacings, or a singular affine.
    pub fn read(path: &Path) -> Result<Self> {
        let object = ReaderOptions::new()
            .read_file(path)
            .map_err(|err| DicomError::Nifti {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;
        let affine = extract_validated_nifti_affine_mm(object.header(), path)?;
        let inv_affine = invert_4x4(affine).ok_or_else(|| DicomError::Nifti {
            path: path.to_path_buf(),
            detail: "NIfTI affine matrix is singular".to_string(),
        })?;
        let dyn_vol =
            object
                .into_volume()
                .into_ndarray::<f32>()
                .map_err(|err| DicomError::Nifti {
                    path: path.to_path_buf(),
                    detail: err.to_string(),
                })?;
        let data = dyn_vol
            .into_dimensionality::<ndarray::Ix3>()
            .map_err(|err| DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!("expected 3D NIfTI volume: {err}"),
            })?;
        Ok(Self {
            data,
            affine,
            inv_affine,
        })
    }

    /// Construct from an in-memory 3D array and a 4x4 voxel-to-RAS affine in millimeters.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if `affine` is singular.
    pub fn from_array(data: Array3<f32>, affine: [[f64; 4]; 4]) -> Result<Self> {
        let inv_affine = invert_4x4(affine).ok_or_else(|| DicomError::Nifti {
            path: std::path::PathBuf::from("<memory>"),
            detail: "affine matrix is singular".to_string(),
        })?;
        Ok(Self {
            data,
            affine,
            inv_affine,
        })
    }

    /// Write a 3D `f32` volume to a `.nii` or `.nii.gz` file with an explicit coded sform RAS
    /// affine in millimeters.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if the affine contains non-finite values or writing fails.
    pub fn write_f32(path: &Path, data: &Array3<f32>, affine_ras_mm: [[f64; 4]; 4]) -> Result<()> {
        if affine_ras_mm.iter().flatten().any(|v| !v.is_finite()) {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: "cannot write NIfTI with non-finite affine entries".to_string(),
            });
        }
        let col_step = [
            affine_ras_mm[0][0],
            affine_ras_mm[1][0],
            affine_ras_mm[2][0],
        ];
        let row_step = [
            affine_ras_mm[0][1],
            affine_ras_mm[1][1],
            affine_ras_mm[2][1],
        ];
        let slice_step = [
            affine_ras_mm[0][2],
            affine_ras_mm[1][2],
            affine_ras_mm[2][2],
        ];
        let header = NiftiHeader {
            xyzt_units: NIFTI_UNITS_MM,
            sform_code: 1,
            qform_code: 0,
            pixdim: [
                1.0,
                norm(col_step) as f32,
                norm(row_step) as f32,
                norm(slice_step) as f32,
                0.0,
                0.0,
                0.0,
                0.0,
            ],
            srow_x: affine_ras_mm[0].map(|v| v as f32),
            srow_y: affine_ras_mm[1].map(|v| v as f32),
            srow_z: affine_ras_mm[2].map(|v| v as f32),
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(path)
            .reference_header(&header)
            .write_nifti(data)
            .map_err(|err| DicomError::Nifti {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })
    }

    /// 3D voxel dimensions `(nx, ny, nz)`.
    pub fn shape(&self) -> (usize, usize, usize) {
        self.data.dim()
    }

    /// 4x4 voxel-to-RAS affine in millimeters.
    pub fn affine_ras_mm(&self) -> [[f64; 4]; 4] {
        self.affine
    }

    /// Read one voxel value at `(i, j, k)`.
    pub fn voxel(&self, i: usize, j: usize, k: usize) -> f32 {
        self.data[[i, j, k]]
    }

    /// Convert a DICOM LPS coordinate (mm) to continuous NIfTI voxel indices `(i, j, k)`.
    pub fn lps_to_voxel(&self, lps: [f64; 3]) -> [f64; 3] {
        let ras = [-lps[0], -lps[1], lps[2], 1.0];
        std::array::from_fn(|row| (0..4).map(|col| self.inv_affine[row][col] * ras[col]).sum())
    }

    /// Nearest-neighbor sample at physical LPS coordinate; returns `None` outside the volume.
    pub fn sample_nearest_lps(&self, lps: [f64; 3]) -> Option<f32> {
        let voxel = self.lps_to_voxel(lps);
        let (nx, ny, nz) = self.data.dim();
        let i = voxel[0].round();
        let j = voxel[1].round();
        let k = voxel[2].round();
        if i < 0.0 || j < 0.0 || k < 0.0 {
            return None;
        }
        let (iu, ju, ku) = (i as usize, j as usize, k as usize);
        if iu >= nx || ju >= ny || ku >= nz {
            return None;
        }
        Some(self.data[[iu, ju, ku]])
    }

    /// Validity-aware trilinear sample at physical LPS coordinate; returns `None` if outside the
    /// volume or if any contributing corner voxel is non-finite.
    pub fn sample_trilinear_lps(&self, lps: [f64; 3]) -> Option<f32> {
        let voxel = self.lps_to_voxel(lps);
        let (nx, ny, nz) = self.data.dim();
        if nx == 0 || ny == 0 || nz == 0 {
            return None;
        }
        if voxel[0] < -0.5
            || voxel[1] < -0.5
            || voxel[2] < -0.5
            || voxel[0] > (nx as f64 - 0.5)
            || voxel[1] > (ny as f64 - 0.5)
            || voxel[2] > (nz as f64 - 0.5)
        {
            return None;
        }
        // Snap coordinates within floating-point roundoff (<= 1e-5 voxel) of an integer grid index
        // so on-grid voxels never pick up a spurious weight from an adjacent NaN/background voxel.
        let snap = |v: f64, limit: usize| -> f64 {
            let c = v.clamp(0.0, (limit - 1) as f64);
            let r = c.round();
            if (c - r).abs() <= 1e-5 {
                r
            } else {
                c
            }
        };
        let x = snap(voxel[0], nx);
        let y = snap(voxel[1], ny);
        let z = snap(voxel[2], nz);

        let x0 = x.floor() as usize;
        let y0 = y.floor() as usize;
        let z0 = z.floor() as usize;
        let x1 = (x0 + 1).min(nx - 1);
        let y1 = (y0 + 1).min(ny - 1);
        let z1 = (z0 + 1).min(nz - 1);

        let dx = x - x0 as f64;
        let dy = y - y0 as f64;
        let dz = z - z0 as f64;

        let mut acc = 0.0_f64;
        for (ix, wx) in [(x0, 1.0 - dx), (x1, dx)] {
            for (iy, wy) in [(y0, 1.0 - dy), (y1, dy)] {
                for (iz, wz) in [(z0, 1.0 - dz), (z1, dz)] {
                    let w = wx * wy * wz;
                    if w == 0.0 {
                        continue;
                    }
                    let val = self.data[[ix, iy, iz]];
                    if !val.is_finite() {
                        return None;
                    }
                    acc += w * f64::from(val);
                }
            }
        }
        Some(acc as f32)
    }
}

/// Extract a validated voxel-to-RAS affine in millimeters from a NIfTI header without invoking
/// `nifti::NiftiHeader::affine()` (which panics on `qfac == 0` and ignores spatial units).
pub fn extract_validated_nifti_affine_mm(
    header: &NiftiHeader,
    path: &Path,
) -> Result<[[f64; 4]; 4]> {
    let spatial_code = header.xyzt_units & 0x07;
    let unit_scale = match spatial_code {
        NIFTI_UNITS_UNKNOWN | NIFTI_UNITS_MM => 1.0,
        NIFTI_UNITS_METER => 1000.0,
        NIFTI_UNITS_MICRON => 0.001,
        other => {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!("unsupported NIfTI spatial unit code {other}"),
            });
        }
    };

    let raw = if header.sform_code > 0 {
        let m = [
            header.srow_x.map(f64::from),
            header.srow_y.map(f64::from),
            header.srow_z.map(f64::from),
            [0.0, 0.0, 0.0, 1.0],
        ];
        if m.iter().flatten().any(|v| !v.is_finite()) {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: "NIfTI sform contains non-finite values".to_string(),
            });
        }
        m
    } else if header.qform_code > 0 {
        let sx = f64::from(header.pixdim[1]);
        let sy = f64::from(header.pixdim[2]);
        let sz = f64::from(header.pixdim[3]);
        if ![sx, sy, sz].iter().all(|s| s.is_finite() && *s > 0.0) {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!("NIfTI qform has non-positive pixdim [{sx}, {sy}, {sz}]"),
            });
        }
        let qfac = match f64::from(header.pixdim[0]) {
            q if q == 0.0 || (q - 1.0).abs() < 1e-6 => 1.0,
            q if (q + 1.0).abs() < 1e-6 => -1.0,
            other => {
                return Err(DicomError::Nifti {
                    path: path.to_path_buf(),
                    detail: format!("invalid NIfTI qfac pixdim[0] = {other}"),
                });
            }
        };
        let b = f64::from(header.quatern_b);
        let c = f64::from(header.quatern_c);
        let d = f64::from(header.quatern_d);
        let norm_sq = b * b + c * c + d * d;
        if !norm_sq.is_finite() || norm_sq > 1.0 + QUATERNION_NORM_TOLERANCE {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!("invalid NIfTI quaternion norm squared {norm_sq}"),
            });
        }
        let a = (1.0 - norm_sq).max(0.0).sqrt();
        let r = [
            [
                a * a + b * b - c * c - d * d,
                2.0 * (b * c - a * d),
                2.0 * (b * d + a * c),
            ],
            [
                2.0 * (b * c + a * d),
                a * a + c * c - b * b - d * d,
                2.0 * (c * d - a * b),
            ],
            [
                2.0 * (b * d - a * c),
                2.0 * (c * d + a * b),
                a * a + d * d - b * b - c * c,
            ],
        ];
        let ox = f64::from(header.quatern_x);
        let oy = f64::from(header.quatern_y);
        let oz = f64::from(header.quatern_z);
        if ![ox, oy, oz].iter().all(|v| v.is_finite()) {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: "NIfTI qform offset contains non-finite values".to_string(),
            });
        }
        let sz_signed = sz * qfac;
        [
            [r[0][0] * sx, r[0][1] * sy, r[0][2] * sz_signed, ox],
            [r[1][0] * sx, r[1][1] * sy, r[1][2] * sz_signed, oy],
            [r[2][0] * sx, r[2][1] * sy, r[2][2] * sz_signed, oz],
            [0.0, 0.0, 0.0, 1.0],
        ]
    } else {
        return Err(DicomError::Nifti {
            path: path.to_path_buf(),
            detail: "NIfTI header has neither sform_code > 0 nor qform_code > 0".to_string(),
        });
    };

    let mut scaled = raw;
    for row in scaled.iter_mut().take(3) {
        for cell in row.iter_mut() {
            *cell *= unit_scale;
        }
    }
    Ok(scaled)
}

/// 3D cross product.
pub fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// 3D dot product.
pub fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Euclidean norm of a 3D vector.
pub fn norm(v: [f64; 3]) -> f64 {
    dot(v, v).sqrt()
}

pub(crate) fn invert_4x4(m: [[f64; 4]; 4]) -> Option<[[f64; 4]; 4]> {
    let mut aug = [[0.0_f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            aug[r][c] = m[r][c];
        }
        aug[r][r + 4] = 1.0;
    }
    for col in 0..4 {
        let mut pivot_row = col;
        let mut max_val = aug[col][col].abs();
        for (r, row) in aug.iter().enumerate().skip(col + 1) {
            let v = row[col].abs();
            if v > max_val {
                max_val = v;
                pivot_row = r;
            }
        }
        if !max_val.is_finite() || max_val < 1e-12 {
            return None;
        }
        if pivot_row != col {
            aug.swap(col, pivot_row);
        }
        let pivot = aug[col][col];
        for cell in &mut aug[col] {
            *cell /= pivot;
        }
        let pivot_vals = aug[col];
        for (r, row) in aug.iter_mut().enumerate() {
            if r == col {
                continue;
            }
            let factor = row[col];
            for (c, cell) in row.iter_mut().enumerate() {
                *cell -= factor * pivot_vals[c];
            }
        }
    }
    Some(std::array::from_fn(|r| {
        std::array::from_fn(|c| aug[r][c + 4])
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lps_to_ras_sampling_preserves_left_right_and_trilinear_interpolation() {
        let data = Array3::from_shape_fn((3, 3, 2), |(i, j, k)| (i * 10 + j + k * 100) as f32);
        let affine = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let vol = NiftiVolume::from_array(data, affine).unwrap();
        assert_eq!(vol.sample_nearest_lps([2.0, 1.0, 1.0]), Some(121.0));
        assert_eq!(vol.sample_trilinear_lps([0.5, 0.0, 0.0]), Some(5.0));
        assert_eq!(vol.sample_nearest_lps([5.0, 0.0, 0.0]), None);
    }

    #[test]
    fn qform_with_qfac_zero_and_meter_units_does_not_panic_and_uncoded_fails() {
        let uncoded = NiftiHeader {
            sform_code: 0,
            qform_code: 0,
            ..Default::default()
        };
        assert!(extract_validated_nifti_affine_mm(&uncoded, Path::new("u.nii")).is_err());

        let qform_zero_qfac = NiftiHeader {
            sform_code: 0,
            qform_code: 1,
            xyzt_units: NIFTI_UNITS_METER,
            pixdim: [0.0, 0.001, 0.002, 0.003, 0.0, 0.0, 0.0, 0.0],
            ..Default::default()
        };
        let aff = extract_validated_nifti_affine_mm(&qform_zero_qfac, Path::new("q.nii")).unwrap();
        assert!((aff[0][0] - 1.0).abs() < 1e-6);
        assert!((aff[1][1] - 2.0).abs() < 1e-6);
        assert!((aff[2][2] - 3.0).abs() < 1e-6);
    }

    #[test]
    fn trilinear_snaps_on_grid_roundoff_so_valid_voxel_adjacent_to_nan_survives() {
        let mut data = Array3::from_elem((3, 3, 3), f32::NAN);
        data[[1, 1, 1]] = 42.75_f32;
        let ox = 101.234_f64;
        let oy = -57.891_f64;
        let oz = 13.777_f64;
        let sp = 0.43_f64;
        let dz = 3.3_f64;
        let affine_ras = [
            [-sp, 0.0, 0.0, -ox],
            [0.0, -sp, 0.0, -oy],
            [0.0, 0.0, dz, oz],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let vol = NiftiVolume::from_array(data, affine_ras).unwrap();
        let lps = [ox + sp, oy + sp, oz + dz];
        assert_eq!(vol.sample_trilinear_lps(lps), Some(42.75_f32));
    }
}
