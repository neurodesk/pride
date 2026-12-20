//! Physical LPS plane geometry and safe, panic-free NIfTI volume sampling (`LPS -> RAS`).

use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::bufread::MultiGzDecoder;
use ndarray::{Array3, Array4};
use nifti::{InMemNiftiObject, IntoNdArray, NiftiHeader, NiftiObject, ReaderOptions};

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

    /// Read a confined single-file 3D NIfTI volume (`.nii` or `.nii.gz`) strictly from an
    /// already-verified file handle under `confined_root`.
    ///
    /// Rejects symbolic links / junctions on `confined_root` and every relative component down to
    /// `path`, refuses detached `.hdr`/`.img` (`ni1`) NIfTI headers (never opening sibling files),
    /// and validates spatial units + sform/qform affine.
    ///
    /// # Errors
    /// Returns [`DicomError::SymlinkRefused`], [`DicomError::Io`], or [`DicomError::Nifti`].
    pub fn read_confined_single_file(confined_root: &Path, path: &Path) -> Result<Self> {
        let object = read_confined_nifti_object(confined_root, path)?;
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

/// Either a 3D or 4D confined NIfTI volume decoded in a single pass.
#[derive(Debug, Clone)]
pub enum NiftiVolumeAny {
    /// 3D scalar/label/intensity NIfTI volume `(nx, ny, nz)` (including singleton 4th-axis `(nx, ny, nz, 1)`).
    Vol3d(NiftiVolume),
    /// 4D multi-volume NIfTI `(nx, ny, nz, nt)` with `nt >= 2`.
    Vol4d(NiftiVolume4d),
}

impl NiftiVolumeAny {
    /// Read a confined single-file 3D or 4D NIfTI volume strictly from an already-verified file
    /// handle under `confined_root`.
    ///
    /// # Errors
    /// Returns [`DicomError::SymlinkRefused`], [`DicomError::Io`], or [`DicomError::Nifti`].
    pub fn read_confined_single_file(confined_root: &Path, path: &Path) -> Result<Self> {
        let object = read_confined_nifti_object(confined_root, path)?;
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
        match dyn_vol.ndim() {
            3 => {
                let data = dyn_vol
                    .into_dimensionality::<ndarray::Ix3>()
                    .map_err(|err| DicomError::Nifti {
                        path: path.to_path_buf(),
                        detail: format!("expected 3D NIfTI volume: {err}"),
                    })?;
                Ok(Self::Vol3d(NiftiVolume {
                    data,
                    affine,
                    inv_affine,
                }))
            }
            4 => {
                let data = dyn_vol
                    .into_dimensionality::<ndarray::Ix4>()
                    .map_err(|err| DicomError::Nifti {
                        path: path.to_path_buf(),
                        detail: format!("expected 4D NIfTI volume: {err}"),
                    })?;
                let (nx, ny, nz, nt) = data.dim();
                if nx == 0 || ny == 0 || nz == 0 || nt == 0 {
                    return Err(DicomError::Nifti {
                        path: path.to_path_buf(),
                        detail: format!(
                            "expected non-empty NIfTI dimensions, got ({nx}, {ny}, {nz}, {nt})"
                        ),
                    });
                }
                if nt == 1 {
                    let squeezed = data.index_axis_move(ndarray::Axis(3), 0);
                    Ok(Self::Vol3d(NiftiVolume {
                        data: squeezed,
                        affine,
                        inv_affine,
                    }))
                } else {
                    Ok(Self::Vol4d(NiftiVolume4d {
                        data,
                        affine,
                        inv_affine,
                    }))
                }
            }
            other => Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!("expected 3D or 4D NIfTI volume, got {other}D"),
            }),
        }
    }
}

/// 4D NIfTI volume (e.g., multi-volume diffusion MRI) with its spatial RAS affine and inverse
/// affine in millimeters.
#[derive(Debug, Clone)]
pub struct NiftiVolume4d {
    data: Array4<f32>,
    affine: [[f64; 4]; 4],
    inv_affine: [[f64; 4]; 4],
}

impl NiftiVolume4d {
    /// Read a confined single-file 4D NIfTI volume (`.nii` or `.nii.gz`) strictly from an
    /// already-verified file handle under `confined_root`.
    ///
    /// Rejects symbolic links / junctions, detached `.hdr`/`.img` headers, non-4D arrays, and
    /// singular or uncoded spatial affines.
    ///
    /// # Errors
    /// Returns [`DicomError::SymlinkRefused`], [`DicomError::Io`], or [`DicomError::Nifti`].
    pub fn read_confined_single_file(confined_root: &Path, path: &Path) -> Result<Self> {
        let object = read_confined_nifti_object(confined_root, path)?;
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
            .into_dimensionality::<ndarray::Ix4>()
            .map_err(|err| DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!("expected 4D NIfTI volume: {err}"),
            })?;
        let (nx, ny, nz, nt) = data.dim();
        if nx == 0 || ny == 0 || nz == 0 || nt < 2 {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: format!(
                    "expected 4D NIfTI volume with non-empty spatial dims and >= 2 volumes, got ({nx}, {ny}, {nz}, {nt})"
                ),
            });
        }
        Ok(Self {
            data,
            affine,
            inv_affine,
        })
    }

    /// Construct from an in-memory 4D array `(nx, ny, nz, nt)` and a 4x4 voxel-to-RAS affine in mm.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if `affine` is singular or dimensions are invalid.
    pub fn from_array(data: Array4<f32>, affine: [[f64; 4]; 4]) -> Result<Self> {
        let (nx, ny, nz, nt) = data.dim();
        if nx == 0 || ny == 0 || nz == 0 || nt < 2 {
            return Err(DicomError::Nifti {
                path: PathBuf::from("<memory>"),
                detail: format!(
                    "expected 4D NIfTI array with non-empty spatial dims and >= 2 volumes, got ({nx}, {ny}, {nz}, {nt})"
                ),
            });
        }
        let inv_affine = invert_4x4(affine).ok_or_else(|| DicomError::Nifti {
            path: PathBuf::from("<memory>"),
            detail: "affine matrix is singular".to_string(),
        })?;
        Ok(Self {
            data,
            affine,
            inv_affine,
        })
    }

    /// Write a 4D `f32` volume `(nx, ny, nz, nt)` to a `.nii` or `.nii.gz` file with an explicit
    /// coded sform RAS affine in millimeters.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if the affine contains non-finite values or writing fails.
    pub fn write_f32(path: &Path, data: &Array4<f32>, affine_ras_mm: [[f64; 4]; 4]) -> Result<()> {
        if affine_ras_mm.iter().flatten().any(|v| !v.is_finite()) {
            return Err(DicomError::Nifti {
                path: path.to_path_buf(),
                detail: "cannot write 4D NIfTI with non-finite affine entries".to_string(),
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
                1.0,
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

    /// 4D voxel dimensions `(nx, ny, nz, nt)`.
    pub fn shape(&self) -> (usize, usize, usize, usize) {
        self.data.dim()
    }

    /// 4x4 voxel-to-RAS spatial affine in millimeters.
    pub fn affine_ras_mm(&self) -> [[f64; 4]; 4] {
        self.affine
    }

    /// Read one voxel value at `(i, j, k, t)`, returning `None` if out of bounds.
    pub fn voxel(&self, i: usize, j: usize, k: usize, t: usize) -> Option<f32> {
        self.data.get((i, j, k, t)).copied()
    }

    /// Extract volume index `t` as a 3D [`NiftiVolume`] sharing the validated spatial affine.
    ///
    /// # Errors
    /// Returns [`DicomError::Nifti`] if `t` is out of bounds.
    pub fn volume(&self, t: usize) -> Result<NiftiVolume> {
        let (_, _, _, nt) = self.data.dim();
        if t >= nt {
            return Err(DicomError::Nifti {
                path: PathBuf::from("<memory>"),
                detail: format!("4D volume index {t} out of range (nt={nt})"),
            });
        }
        let vol3 = self.data.index_axis(ndarray::Axis(3), t).to_owned();
        Ok(NiftiVolume {
            data: vol3,
            affine: self.affine,
            inv_affine: self.inv_affine,
        })
    }
}

fn strip_verbatim_for_prefix(p: &Path) -> &Path {
    #[cfg(windows)]
    {
        if let Some(s) = p.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return Path::new(rest);
            }
        }
    }
    p
}

fn read_confined_nifti_object(confined_root: &Path, path: &Path) -> Result<InMemNiftiObject> {
    let root_handle = open_dir_nofollow(confined_root)?;
    let norm_root = strip_verbatim_for_prefix(confined_root);
    let norm_path = strip_verbatim_for_prefix(path);
    let rel = norm_path
        .strip_prefix(norm_root)
        .map_err(|_| DicomError::Nifti {
            path: path.to_path_buf(),
            detail: format!("path escapes confined root '{}'", confined_root.display()),
        })?;
    let mut cur = confined_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur).map_err(|source| DicomError::Io {
                    action: "inspecting NIfTI path component",
                    path: cur.clone(),
                    source,
                })?;
                if meta.file_type().is_symlink() {
                    return Err(DicomError::SymlinkRefused { path: cur });
                }
            }
            _ => {
                return Err(DicomError::Nifti {
                    path: path.to_path_buf(),
                    detail: "refusing non-normal path component in confined NIfTI path".to_string(),
                });
            }
        }
    }
    let mut file = open_regular_nofollow(path)?;

    verify_handle_confined_within(&root_handle, &file, confined_root, path)?;
    drop(root_handle);

    let mut magic = [0_u8; 2];
    file.read_exact(&mut magic)
        .map_err(|source| DicomError::Io {
            action: "reading NIfTI magic bytes",
            path: path.to_path_buf(),
            source,
        })?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| DicomError::Io {
            action: "rewinding NIfTI file",
            path: path.to_path_buf(),
            source,
        })?;

    let reader = BufReader::new(file);
    if magic == [0x1f, 0x8b] {
        InMemNiftiObject::from_reader(MultiGzDecoder::new(reader))
    } else {
        InMemNiftiObject::from_reader(reader)
    }
    .map_err(|err| DicomError::Nifti {
        path: path.to_path_buf(),
        detail: format!("decoding single-file NIfTI stream: {err}"),
    })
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

fn open_dir_nofollow(dir: &Path) -> Result<File> {
    let pre_meta = fs::symlink_metadata(dir).map_err(|source| DicomError::Io {
        action: "inspecting NIfTI staging root",
        path: dir.to_path_buf(),
        source,
    })?;
    if pre_meta.file_type().is_symlink() || !pre_meta.is_dir() {
        return Err(DicomError::SymlinkRefused {
            path: dir.to_path_buf(),
        });
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let handle = opts.open(dir).map_err(|source| DicomError::Io {
        action: "opening NIfTI staging root handle",
        path: dir.to_path_buf(),
        source,
    })?;
    let meta = handle.metadata().map_err(|source| DicomError::Io {
        action: "inspecting NIfTI staging root handle",
        path: dir.to_path_buf(),
        source,
    })?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(DicomError::SymlinkRefused {
                path: dir.to_path_buf(),
            });
        }
    }
    if !meta.is_dir() {
        return Err(DicomError::SymlinkRefused {
            path: dir.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != pre_meta.dev() || meta.ino() != pre_meta.ino() {
            return Err(DicomError::SymlinkRefused {
                path: dir.to_path_buf(),
            });
        }
    }
    Ok(handle)
}

fn open_regular_nofollow(path: &Path) -> Result<File> {
    let pre_meta = fs::symlink_metadata(path).map_err(|source| DicomError::Io {
        action: "inspecting NIfTI file",
        path: path.to_path_buf(),
        source,
    })?;
    if pre_meta.file_type().is_symlink() {
        return Err(DicomError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    if !pre_meta.is_file() {
        return Err(DicomError::Nifti {
            path: path.to_path_buf(),
            detail: "NIfTI path is not a regular file".to_string(),
        });
    }

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let file = opts.open(path).map_err(|source| DicomError::Io {
        action: "opening NIfTI file without following links",
        path: path.to_path_buf(),
        source,
    })?;
    let fmeta = file.metadata().map_err(|source| DicomError::Io {
        action: "inspecting opened NIfTI handle",
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (fmeta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(DicomError::SymlinkRefused {
                path: path.to_path_buf(),
            });
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.dev() != pre_meta.dev() || fmeta.ino() != pre_meta.ino() {
            return Err(DicomError::SymlinkRefused {
                path: path.to_path_buf(),
            });
        }
    }
    if !fmeta.is_file() || fmeta.len() == 0 {
        return Err(DicomError::Nifti {
            path: path.to_path_buf(),
            detail: "opened NIfTI handle is not a non-empty regular file".to_string(),
        });
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
fn handle_resolved_path(handle: &File, fallback_path: &Path) -> Result<PathBuf> {
    use std::os::unix::io::AsRawFd;
    let fd_link = format!("/proc/self/fd/{}", handle.as_raw_fd());
    fs::read_link(&fd_link).map_err(|source| DicomError::Io {
        action: "resolving opened descriptor path",
        path: fallback_path.to_path_buf(),
        source,
    })
}

#[cfg(target_os = "macos")]
fn handle_resolved_path(handle: &File, fallback_path: &Path) -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::io::AsRawFd;

    let mut buf = vec![0_u8; libc::PATH_MAX as usize];
    let rc = unsafe { libc::fcntl(handle.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
    if rc == -1 {
        return Err(DicomError::Io {
            action: "resolving opened macOS descriptor path",
            path: fallback_path.to_path_buf(),
            source: std::io::Error::last_os_error(),
        });
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(PathBuf::from(OsString::from_vec(buf[..len].to_vec())))
}

#[cfg(windows)]
fn handle_resolved_path(handle: &File, fallback_path: &Path) -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            hfile: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }

    const VOLUME_NAME_DOS: u32 = 0x0;
    let raw = handle.as_raw_handle();
    let needed =
        unsafe { GetFinalPathNameByHandleW(raw, std::ptr::null_mut(), 0, VOLUME_NAME_DOS) };
    if needed == 0 {
        return Err(DicomError::Io {
            action: "sizing opened Windows handle path",
            path: fallback_path.to_path_buf(),
            source: std::io::Error::last_os_error(),
        });
    }
    let mut buf = vec![0_u16; needed as usize];
    let written =
        unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), needed, VOLUME_NAME_DOS) };
    if written == 0 || written >= needed {
        return Err(DicomError::Io {
            action: "reading opened Windows handle path",
            path: fallback_path.to_path_buf(),
            source: std::io::Error::last_os_error(),
        });
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..written as usize])))
}

fn verify_handle_confined_within(
    root_handle: &File,
    file_handle: &File,
    root_path: &Path,
    file_path: &Path,
) -> Result<()> {
    let resolved_root = handle_resolved_path(root_handle, root_path)?;
    let resolved_file = handle_resolved_path(file_handle, file_path)?;
    #[cfg(windows)]
    let confined = {
        let root_norm = resolved_root
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        let file_norm = resolved_file.to_string_lossy().to_ascii_lowercase();
        file_norm.starts_with(&format!("{root_norm}\\"))
    };
    #[cfg(not(windows))]
    let confined = resolved_file.starts_with(&resolved_root) && resolved_file != resolved_root;

    if !confined {
        return Err(DicomError::Nifti {
            path: file_path.to_path_buf(),
            detail: format!(
                "opened NIfTI handle '{}' escapes staging root handle '{}'",
                resolved_file.display(),
                resolved_root.display()
            ),
        });
    }
    Ok(())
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

    #[test]
    fn read_confined_single_file_accepts_valid_nii_and_gz_and_rejects_escape_or_detached() {
        let dir = tempfile::tempdir().unwrap();
        let data = Array3::from_elem((2, 2, 2), 11.5_f32);
        let affine = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        for name in ["valid.nii", "valid.nii.gz"] {
            let p = dir.path().join(name);
            NiftiVolume::write_f32(&p, &data, affine).unwrap();
            let loaded = NiftiVolume::read_confined_single_file(dir.path(), &p).unwrap();
            assert_eq!(loaded.shape(), (2, 2, 2));
            assert!((loaded.voxel(0, 0, 0) - 11.5).abs() < 1e-6);
        }

        // Reject file outside staging root (both lexically and directly via opened kernel handles).
        let outside = tempfile::tempdir().unwrap();
        let out_nii = outside.path().join("escape.nii.gz");
        NiftiVolume::write_f32(&out_nii, &data, affine).unwrap();
        assert!(NiftiVolume::read_confined_single_file(dir.path(), &out_nii).is_err());
        let root_h = open_dir_nofollow(dir.path()).unwrap();
        let out_h = open_regular_nofollow(&out_nii).unwrap();
        assert!(verify_handle_confined_within(&root_h, &out_h, dir.path(), &out_nii).is_err());

        // Reject detached .hdr/.img (ni1\0 magic).
        let fake_hdr = dir.path().join("detached.nii");
        let mut hdr = vec![0_u8; 352];
        hdr[0..4].copy_from_slice(&348_i32.to_le_bytes());
        hdr[40..42].copy_from_slice(&3_i16.to_le_bytes());
        hdr[42..44].copy_from_slice(&2_i16.to_le_bytes());
        hdr[44..46].copy_from_slice(&2_i16.to_le_bytes());
        hdr[46..48].copy_from_slice(&2_i16.to_le_bytes());
        hdr[70..72].copy_from_slice(&16_i16.to_le_bytes());
        hdr[72..74].copy_from_slice(&32_i16.to_le_bytes());
        hdr[344..348].copy_from_slice(b"ni1\0");
        fs::write(&fake_hdr, &hdr).unwrap();
        fs::write(dir.path().join("detached.img"), vec![0_u8; 32]).unwrap();
        assert!(NiftiVolume::read_confined_single_file(dir.path(), &fake_hdr).is_err());
    }
}
