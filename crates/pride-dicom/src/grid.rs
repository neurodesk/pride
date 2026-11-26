//! Physical LPS plane geometry and NIfTI volume sampling (`LPS -> RAS`).

use std::path::Path;

use ndarray::Array3;
use nifti::{IntoNdArray, NiftiObject, ReaderOptions};

use crate::{DicomError, Result};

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

/// 3D NIfTI volume with its inverse RAS affine for physical-coordinate sampling.
#[derive(Debug, Clone)]
pub struct NiftiVolume {
    data: Array3<f32>,
    inv_affine: [[f64; 4]; 4],
}

impl NiftiVolume {
    /// Read a 3D NIfTI volume (`.nii` or `.nii.gz`) as `f32` and invert its voxel-to-RAS affine.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if the file cannot be read, is not 3D, or has a singular affine.
    pub fn read(path: &Path) -> Result<Self> {
        let object = ReaderOptions::new()
            .read_file(path)
            .map_err(|err| DicomError::Nifti {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;
        let affine_mat = object.header().affine::<f64>();
        let inv = affine_mat.try_inverse().ok_or_else(|| DicomError::Nifti {
            path: path.to_path_buf(),
            detail: "NIfTI affine matrix is singular".to_string(),
        })?;
        let inv_affine = std::array::from_fn(|r| std::array::from_fn(|c| inv[(r, c)]));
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
        Ok(Self { data, inv_affine })
    }

    /// Construct from an in-memory 3D array and a 4x4 voxel-to-RAS affine (useful for tests).
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if `affine` is singular.
    pub fn from_array(data: Array3<f32>, affine: [[f64; 4]; 4]) -> Result<Self> {
        let inv_affine = invert_4x4(affine).ok_or_else(|| DicomError::Nifti {
            path: std::path::PathBuf::from("<memory>"),
            detail: "affine matrix is singular".to_string(),
        })?;
        Ok(Self { data, inv_affine })
    }

    /// Convert a DICOM LPS coordinate to continuous NIfTI voxel indices `(i, j, k)`.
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
        // Reject points more than half a voxel outside the grid boundaries.
        if voxel[0] < -0.5
            || voxel[1] < -0.5
            || voxel[2] < -0.5
            || voxel[0] > (nx as f64 - 0.5)
            || voxel[1] > (ny as f64 - 0.5)
            || voxel[2] > (nz as f64 - 0.5)
        {
            return None;
        }
        let x = voxel[0].clamp(0.0, (nx - 1) as f64);
        let y = voxel[1].clamp(0.0, (ny - 1) as f64);
        let z = voxel[2].clamp(0.0, (nz - 1) as f64);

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

fn invert_4x4(m: [[f64; 4]; 4]) -> Option<[[f64; 4]; 4]> {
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
        // Voxel (i,j,k) -> RAS = (-i, -j, k) so LPS = (+i, +j, +k).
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
}
