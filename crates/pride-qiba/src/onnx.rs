//! Pure-Rust CPU ONNX 2D U-Net inference for DOSMA `goyal_sagittal` DESS knee segmentation.
//!
//! Runs via `tract-onnx` with zero external DLLs or Visual C++ runtime dependencies.
//! Reorients volumes into canonical DOSMA sagittal orientation (`SAGITTAL = ("SI", "AP", "LR")`:
//! rows = Superior->Inferior `-Z`, columns = Anterior->Posterior `+Y`, slices = Left->Right `-X`
//! in DICOM LPS) before slicing and inverts the exact permutation/flip back onto the native DESS
//! grid.
//!
//! Enforces the DOSMA `StanfordQDessBoneUNet2DSagittal` multi-class output contract (`>= 5`
//! channels: `0` = background, `1..=4` = patellar/femoral/medial tibial/lateral tibial cartilage,
//! and any non-cartilage channels `>= 5` such as meniscus/bone are mapped strictly to background
//! `0` after argmax across all channels).

use std::io::Cursor;

use ndarray::Array3;
use pride_dicom::pixels::{SingleVolume, StackGeometry};
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::infer::Factoid;
use tract_onnx::tract_hir::internal::DimLike;

use crate::compartments::{
    DOSMA_FEMORAL_CARTILAGE, DOSMA_LATERAL_TIBIAL_CARTILAGE, DOSMA_MEDIAL_TIBIAL_CARTILAGE,
    DOSMA_PATELLAR_CARTILAGE,
};
use crate::{QibaError, Result};

const WHITEN_EPS: f64 = 1e-8;
const DOSMA_DEFAULT_NET_SIZE: usize = 512;
const MIN_DOSMA_MULTICLASS_CHANNELS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelLayout {
    Nhwc,
    Nchw,
}

/// Validate that `model_bytes` is a runnable, f32 2D multi-class ONNX segmentation model matching
/// the DOSMA `StanfordQDessBoneUNet2DSagittal` contract (`>= 5` channels, finite outputs,
/// unambiguous NHWC or NCHW single-channel input) by optimizing the graph and executing a
/// deterministic 1-slice smoke forward pass during `self-check`.
///
/// # Errors
/// Returns [`QibaError::Onnx`] if parsing, layout inspection, optimization, dtype, output channel
/// count, finiteness, or execution fails.
pub fn validate_onnx_model(model_bytes: &[u8]) -> Result<()> {
    let mut cursor = Cursor::new(model_bytes);
    let mut model = tract_onnx::onnx()
        .model_for_read(&mut cursor)
        .map_err(|err| QibaError::Onnx {
            detail: format!("parsing ONNX model: {err}"),
        })?;
    let (layout, fixed_hw) = inspect_input_spec(&model)?;
    let (h, w) = fixed_hw.unwrap_or((DOSMA_DEFAULT_NET_SIZE, DOSMA_DEFAULT_NET_SIZE));
    let input_fact = match layout {
        ChannelLayout::Nhwc => InferenceFact::dt_shape(f32::datum_type(), tvec!(1, h, w, 1)),
        ChannelLayout::Nchw => InferenceFact::dt_shape(f32::datum_type(), tvec!(1, 1, h, w)),
    };
    model
        .set_input_fact(0, input_fact)
        .map_err(|err| QibaError::Onnx {
            detail: format!("setting ONNX preflight input shape ({h}x{w}): {err}"),
        })?;
    let runnable = model
        .into_optimized()
        .map_err(|err| QibaError::Onnx {
            detail: format!("optimizing ONNX graph during self-check: {err}"),
        })?
        .into_runnable()
        .map_err(|err| QibaError::Onnx {
            detail: format!("building runnable ONNX plan during self-check: {err}"),
        })?;

    let zeros = vec![0.0_f32; h * w];
    let tensor = match layout {
        ChannelLayout::Nhwc => {
            Tensor::from_shape(&[1, h, w, 1], &zeros).map_err(|err| QibaError::Onnx {
                detail: format!("allocating preflight NHWC tensor: {err}"),
            })?
        }
        ChannelLayout::Nchw => {
            Tensor::from_shape(&[1, 1, h, w], &zeros).map_err(|err| QibaError::Onnx {
                detail: format!("allocating preflight NCHW tensor: {err}"),
            })?
        }
    };
    let outputs = runnable
        .run(tvec!(tensor.into()))
        .map_err(|err| QibaError::Onnx {
            detail: format!("executing ONNX preflight smoke forward pass: {err}"),
        })?;
    let out_tensor = outputs.first().ok_or_else(|| QibaError::Onnx {
        detail: "ONNX model produced zero output tensors during self-check".to_string(),
    })?;
    let out_view = out_tensor
        .to_plain_array_view::<f32>()
        .map_err(|err| QibaError::Onnx {
            detail: format!("ONNX output is not f32 during self-check: {err}"),
        })?;
    let _ = decode_output_slice(out_view.shape(), out_view.as_slice(), h, w, layout)?;
    Ok(())
}

/// Canonical DOSMA sagittal reorientation mapping between canonical
/// `(row=S->I, col=A->P, slice=L->R)` and native volume axes `(axis0, axis1, axis2)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SagittalReorientation {
    /// Native axis index corresponding to canonical `(row, col, slice)`.
    native_axis_for: [usize; 3],
    /// Whether each canonical axis runs opposite to the corresponding native axis.
    flip: [bool; 3],
    /// Native volume shape `(nx, ny, nz)`.
    native_dims: [usize; 3],
    /// Canonical volume shape `(rows_si, cols_ap, slices_lr)`.
    canon_dims: [usize; 3],
}

impl SagittalReorientation {
    fn from_geometry(geom: &StackGeometry) -> Result<Self> {
        let (nx, ny, nz) = geom.shape();
        let native_dims = [nx, ny, nz];
        let affine_lps = geom.lps_affine();
        // Unit LPS basis vector for each native volume axis.
        let mut basis = [[0.0_f64; 3]; 3];
        for (axis, b) in basis.iter_mut().enumerate() {
            let v = [
                affine_lps[0][axis],
                affine_lps[1][axis],
                affine_lps[2][axis],
            ];
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            if !len.is_finite() || len <= 1e-12 {
                return Err(QibaError::Onnx {
                    detail: format!("degenerate affine basis on axis {axis}"),
                });
            }
            *b = [v[0] / len, v[1] / len, v[2] / len];
        }

        // Canonical DOSMA sagittal targets (`SAGITTAL = ("SI", "AP", "LR")`) in DICOM LPS:
        //   canonical 0 (row):   Superior -> Inferior = (0, 0, -1)
        //   canonical 1 (col):   Anterior -> Posterior = (0, +1, 0)
        //   canonical 2 (slice): Left -> Right         = (-1, 0, 0)
        let targets = [[0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 0.0]];

        // Choose the permutation of native axes maximizing sum of |dot(basis, target)|.
        let perms = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let mut best_perm = [0, 1, 2];
        let mut best_score = -1.0_f64;
        for perm in perms {
            let score = (0..3)
                .map(|c| {
                    let b = basis[perm[c]];
                    let t = targets[c];
                    (b[0] * t[0] + b[1] * t[1] + b[2] * t[2]).abs()
                })
                .sum::<f64>();
            if score > best_score {
                best_score = score;
                best_perm = perm;
            }
        }

        let mut flip = [false; 3];
        for c in 0..3 {
            let b = basis[best_perm[c]];
            let t = targets[c];
            let d = b[0] * t[0] + b[1] * t[1] + b[2] * t[2];
            flip[c] = d < 0.0;
        }
        let canon_dims = [
            native_dims[best_perm[0]],
            native_dims[best_perm[1]],
            native_dims[best_perm[2]],
        ];

        Ok(Self {
            native_axis_for: best_perm,
            flip,
            native_dims,
            canon_dims,
        })
    }

    fn canon_to_native(&self, r: usize, c: usize, s: usize) -> [usize; 3] {
        let canon = [r, c, s];
        let mut native = [0usize; 3];
        for (ci, &coord) in canon.iter().enumerate() {
            let na = self.native_axis_for[ci];
            native[na] = if self.flip[ci] {
                self.native_dims[na] - 1 - coord
            } else {
                coord
            };
        }
        native
    }
}

/// Segment a 3D DESS (or RSS) volume into DOSMA knee cartilage labels (`1..=4`; non-cartilage
/// classes `>= 5` such as meniscus and bone are suppressed to background `0`) using a pinned
/// multi-class ONNX 2D sagittal U-Net model (`model_bytes`).
///
/// # Errors
/// Returns [`QibaError::Onnx`] or [`QibaError::DimensionMismatch`] if model loading,
/// optimization, layout validation, finiteness, or tensor execution fails.
pub fn segment_dess_onnx(dess_rss: &SingleVolume, model_bytes: &[u8]) -> Result<Array3<u16>> {
    let mut cursor = Cursor::new(model_bytes);
    let mut model = tract_onnx::onnx()
        .model_for_read(&mut cursor)
        .map_err(|err| QibaError::Onnx {
            detail: format!("loading ONNX model: {err}"),
        })?;

    let (layout, fixed_hw) = inspect_input_spec(&model)?;
    let (nx, ny, nz) = dess_rss.geometry.shape();
    if nx == 0 || ny == 0 || nz == 0 {
        return Err(QibaError::Onnx {
            detail: "cannot segment an empty DESS volume".to_string(),
        });
    }
    if dess_rss.data.dim() != (nx, ny, nz) {
        return Err(QibaError::DimensionMismatch {
            reason: format!(
                "DESS data shape {:?} does not match geometry shape {:?}",
                dess_rss.data.dim(),
                (nx, ny, nz)
            ),
        });
    }

    let reorient = SagittalReorientation::from_geometry(&dess_rss.geometry)?;
    let [native_h, native_w, num_slices] = reorient.canon_dims;
    let (net_h, net_w) = fixed_hw.unwrap_or((DOSMA_DEFAULT_NET_SIZE, DOSMA_DEFAULT_NET_SIZE));

    let input_fact = match layout {
        ChannelLayout::Nhwc => {
            InferenceFact::dt_shape(f32::datum_type(), tvec!(1, net_h, net_w, 1))
        }
        ChannelLayout::Nchw => {
            InferenceFact::dt_shape(f32::datum_type(), tvec!(1, 1, net_h, net_w))
        }
    };
    model
        .set_input_fact(0, input_fact)
        .map_err(|err| QibaError::Onnx {
            detail: format!("setting ONNX input shape ({net_h}x{net_w}): {err}"),
        })?;

    let runnable = model
        .into_optimized()
        .map_err(|err| QibaError::Onnx {
            detail: format!("optimizing ONNX graph: {err}"),
        })?
        .into_runnable()
        .map_err(|err| QibaError::Onnx {
            detail: format!("building runnable ONNX plan: {err}"),
        })?;

    // Reorient to canonical DOSMA sagittal order, bicubic-resize every slice to `(net_h, net_w)`
    // with reflected borders + source-range clipping, then whiten across the resized 3D volume.
    let mut resized_slices: Vec<Vec<f32>> = Vec::with_capacity(num_slices);
    for s in 0..num_slices {
        let mut slice_2d = vec![0.0_f32; native_h * native_w];
        for h in 0..native_h {
            for w in 0..native_w {
                let [ix, iy, iz] = reorient.canon_to_native(h, w, s);
                let v = dess_rss.data[[ix, iy, iz]];
                slice_2d[h * native_w + w] = if v.is_finite() { v } else { 0.0 };
            }
        }
        let resized = if (net_h, net_w) == (native_h, native_w) {
            slice_2d
        } else {
            resize_bicubic(&slice_2d, native_h, native_w, net_h, net_w)
        };
        resized_slices.push(resized);
    }
    whiten_slices_in_place(&mut resized_slices);

    let mut raw_labels = Array3::<u16>::zeros((nx, ny, nz));

    for (s, net_in) in resized_slices.into_iter().enumerate() {
        let tensor = match layout {
            ChannelLayout::Nhwc => {
                Tensor::from_shape(&[1, net_h, net_w, 1], &net_in).map_err(|err| {
                    QibaError::Onnx {
                        detail: format!("creating NHWC input tensor: {err}"),
                    }
                })?
            }
            ChannelLayout::Nchw => {
                Tensor::from_shape(&[1, 1, net_h, net_w], &net_in).map_err(|err| {
                    QibaError::Onnx {
                        detail: format!("creating NCHW input tensor: {err}"),
                    }
                })?
            }
        };

        let outputs = runnable
            .run(tvec!(tensor.into()))
            .map_err(|err| QibaError::Onnx {
                detail: format!("running ONNX inference on slice {s}: {err}"),
            })?;
        let out_tensor = outputs.first().ok_or_else(|| QibaError::Onnx {
            detail: "ONNX model produced zero output tensors".to_string(),
        })?;
        let out_view = out_tensor
            .to_plain_array_view::<f32>()
            .map_err(|err| QibaError::Onnx {
                detail: format!("reading f32 ONNX output tensor: {err}"),
            })?;

        let pred_net =
            decode_output_slice(out_view.shape(), out_view.as_slice(), net_h, net_w, layout)?;

        let pred_native = if (net_h, net_w) == (native_h, native_w) {
            pred_net
        } else {
            resize_nearest_u16(&pred_net, net_h, net_w, native_h, native_w)
        };

        for h in 0..native_h {
            for w in 0..native_w {
                let [ix, iy, iz] = reorient.canon_to_native(h, w, s);
                raw_labels[[ix, iy, iz]] = pred_native[h * native_w + w];
            }
        }
    }

    Ok(raw_labels)
}

fn inspect_input_spec(model: &InferenceModel) -> Result<(ChannelLayout, Option<(usize, usize)>)> {
    let fact = model.input_fact(0).map_err(|err| QibaError::Onnx {
        detail: format!("inspecting ONNX input 0: {err}"),
    })?;
    if let Some(dt) = fact.datum_type.concretize() {
        if dt != f32::datum_type() {
            return Err(QibaError::Onnx {
                detail: format!("expected f32 ONNX input tensor; got {dt:?}"),
            });
        }
    }
    let dims: Vec<Option<usize>> = fact
        .shape
        .dims()
        .map(|d| d.concretize().and_then(|v| v.to_usize().ok()))
        .collect();
    if dims.len() != 4 {
        return Err(QibaError::Onnx {
            detail: format!(
                "expected 4D 2D-UNet ONNX input tensor (NHWC or NCHW); got {}D",
                dims.len()
            ),
        });
    }
    match (dims[1] == Some(1), dims[3] == Some(1)) {
        (false, true) => Ok((ChannelLayout::Nhwc, dims[1].zip(dims[2]))),
        (true, false) => Ok((ChannelLayout::Nchw, dims[2].zip(dims[3]))),
        _ => Err(QibaError::Onnx {
            detail: format!(
                "ambiguous or unsupported 4D ONNX input channel layout {dims:?}; expected \
                 single-channel NHWC [N,H,W,1] or NCHW [N,1,H,W]"
            ),
        }),
    }
}

/// Map a winning multi-class channel index under the DOSMA `StanfordQDessBoneUNet2DSagittal`
/// schema into a cartilage label (`1..=4`), mapping background (`0`) and all non-cartilage tissue
/// classes (`>= 5`, e.g. meniscus and bone) strictly to `0`.
fn map_dosma_channel_to_cartilage_label(winning_channel: usize) -> u16 {
    match winning_channel {
        1 => DOSMA_PATELLAR_CARTILAGE,
        2 => DOSMA_FEMORAL_CARTILAGE,
        3 => DOSMA_MEDIAL_TIBIAL_CARTILAGE,
        4 => DOSMA_LATERAL_TIBIAL_CARTILAGE,
        _ => 0,
    }
}

fn decode_output_slice(
    shape: &[usize],
    flat_opt: Option<&[f32]>,
    h: usize,
    w: usize,
    input_layout: ChannelLayout,
) -> Result<Vec<u16>> {
    let flat = flat_opt.ok_or_else(|| QibaError::Onnx {
        detail: "ONNX output tensor is not contiguous in memory".to_string(),
    })?;

    // Check input_layout FIRST so square cases where `channels == h == w` are decoded
    // unambiguously in the model's declared channel layout.
    let (channels, is_nhwc) = match input_layout {
        ChannelLayout::Nhwc => match shape {
            [1, oh, ow, c] if *oh == h && *ow == w => (*c, true),
            [1, c, oh, ow] if *oh == h && *ow == w => (*c, false),
            other => {
                return Err(QibaError::Onnx {
                    detail: format!(
                        "unexpected ONNX output shape {other:?} for spatial size ({h}, {w})"
                    ),
                });
            }
        },
        ChannelLayout::Nchw => match shape {
            [1, c, oh, ow] if *oh == h && *ow == w => (*c, false),
            [1, oh, ow, c] if *oh == h && *ow == w => (*c, true),
            other => {
                return Err(QibaError::Onnx {
                    detail: format!(
                        "unexpected ONNX output shape {other:?} for spatial size ({h}, {w})"
                    ),
                });
            }
        },
    };

    if channels < MIN_DOSMA_MULTICLASS_CHANNELS {
        return Err(QibaError::Onnx {
            detail: format!(
                "unsupported ONNX segmentation output channel count {channels}; production DOSMA \
                 contract requires >= {MIN_DOSMA_MULTICLASS_CHANNELS} multi-class channels \
                 (0=background, 1=patellar, 2=femoral, 3=medial tibial, 4=lateral tibial, \
                 >=5 non-cartilage suppressed to 0)"
            ),
        });
    }

    if flat.iter().any(|v| !v.is_finite()) {
        return Err(QibaError::Onnx {
            detail: "ONNX segmentation output contains non-finite (NaN/Inf) values".to_string(),
        });
    }

    let get_val = |y: usize, x: usize, ch: usize| -> f32 {
        let idx = if is_nhwc {
            (y * w + x) * channels + ch
        } else {
            (ch * h + y) * w + x
        };
        flat.get(idx).copied().unwrap_or(f32::NEG_INFINITY)
    };

    let mut out = vec![0_u16; h * w];
    for y in 0..h {
        for x in 0..w {
            let mut best_ch = 0usize;
            let mut best_val = get_val(y, x, 0);
            for ch in 1..channels {
                let v = get_val(y, x, ch);
                if v > best_val {
                    best_val = v;
                    best_ch = ch;
                }
            }
            out[y * w + x] = map_dosma_channel_to_cartilage_label(best_ch);
        }
    }

    Ok(out)
}

fn whiten_slices_in_place(slices: &mut [Vec<f32>]) {
    let mut sum = 0.0_f64;
    let mut count = 0usize;
    for slice in slices.iter() {
        for &v in slice {
            if v.is_finite() {
                sum += f64::from(v);
                count += 1;
            }
        }
    }
    if count == 0 {
        for slice in slices.iter_mut() {
            slice.fill(0.0);
        }
        return;
    }
    let mean = sum / (count as f64);
    let mut var_sum = 0.0_f64;
    for slice in slices.iter() {
        for &v in slice {
            if v.is_finite() {
                let d = f64::from(v) - mean;
                var_sum += d * d;
            }
        }
    }
    let std = (var_sum / (count as f64)).sqrt() + WHITEN_EPS;
    for slice in slices.iter_mut() {
        for v in slice.iter_mut() {
            *v = if v.is_finite() {
                ((f64::from(*v) - mean) / std) as f32
            } else {
                0.0
            };
        }
    }
}

fn cubic_kernel(t: f64) -> f64 {
    let a = -0.5_f64; // Catmull-Rom cubic spline kernel
    let x = t.abs();
    if x <= 1.0 {
        ((a + 2.0) * x - (a + 3.0)) * x * x + 1.0
    } else if x < 2.0 {
        (((a * x - 5.0 * a) * x + 8.0 * a) * x) - 4.0 * a
    } else {
        0.0
    }
}

/// Reflected border index matching `skimage.transform.resize(..., mode='reflect')`.
fn reflect_index(mut idx: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let n = len as isize;
    while idx < 0 || idx >= n {
        if idx < 0 {
            idx = -idx - 1;
        }
        if idx >= n {
            idx = 2 * n - idx - 1;
        }
    }
    idx as usize
}

fn resize_bicubic(src: &[f32], sh: usize, sw: usize, dh: usize, dw: usize) -> Vec<f32> {
    let mut dst = vec![0.0_f32; dh * dw];
    if sh == 0 || sw == 0 || dh == 0 || dw == 0 {
        return dst;
    }
    let (mut src_min, mut src_max) = (f64::INFINITY, f64::NEG_INFINITY);
    for &v in src {
        if v.is_finite() {
            let vf = f64::from(v);
            if vf < src_min {
                src_min = vf;
            }
            if vf > src_max {
                src_max = vf;
            }
        }
    }
    if !src_min.is_finite() || !src_max.is_finite() {
        return dst;
    }

    let sy_scale = (sh as f64) / (dh as f64);
    let sx_scale = (sw as f64) / (dw as f64);
    let max_y = sh.saturating_sub(1) as f64;
    let max_x = sw.saturating_sub(1) as f64;

    for dy in 0..dh {
        let fy = (((dy as f64) + 0.5) * sy_scale - 0.5).clamp(0.0, max_y);
        let iy = fy.floor() as isize;
        let wy_arr = [
            cubic_kernel(fy - (iy - 1) as f64),
            cubic_kernel(fy - iy as f64),
            cubic_kernel(fy - (iy + 1) as f64),
            cubic_kernel(fy - (iy + 2) as f64),
        ];
        for dx in 0..dw {
            let fx = (((dx as f64) + 0.5) * sx_scale - 0.5).clamp(0.0, max_x);
            let ix = fx.floor() as isize;
            let wx_arr = [
                cubic_kernel(fx - (ix - 1) as f64),
                cubic_kernel(fx - ix as f64),
                cubic_kernel(fx - (ix + 1) as f64),
                cubic_kernel(fx - (ix + 2) as f64),
            ];
            let mut acc = 0.0_f64;
            let mut w_sum = 0.0_f64;
            for (ky, &wy) in wy_arr.iter().enumerate() {
                let sy = reflect_index(iy + ky as isize - 1, sh);
                for (kx, &wx) in wx_arr.iter().enumerate() {
                    let sx = reflect_index(ix + kx as isize - 1, sw);
                    let w = wy * wx;
                    acc += w * f64::from(src[sy * sw + sx]);
                    w_sum += w;
                }
            }
            dst[dy * dw + dx] = if w_sum.abs() > 1e-12 {
                (acc / w_sum).clamp(src_min, src_max) as f32
            } else {
                0.0
            };
        }
    }
    dst
}

fn resize_nearest_u16(src: &[u16], sh: usize, sw: usize, dh: usize, dw: usize) -> Vec<u16> {
    let mut dst = vec![0_u16; dh * dw];
    let sy_scale = (sh as f64) / (dh as f64);
    let sx_scale = (sw as f64) / (dw as f64);
    for dy in 0..dh {
        let sy = ((((dy as f64) + 0.5) * sy_scale).floor() as usize).min(sh.saturating_sub(1));
        for dx in 0..dw {
            let sx = ((((dx as f64) + 0.5) * sx_scale).floor() as usize).min(sw.saturating_sub(1));
            dst[dy * dw + dx] = src[sy * sw + sx];
        }
    }
    dst
}

/// Build a tiny valid 6-channel NCHW ONNX protobuf model (`(1, 1, 8, 8) -> (1, 6, 8, 8)`) using an
/// asymmetric `3x3` `Conv` (with `pads=[1,1,1,1]`) and 6-channel bias matching the production DOSMA
/// multi-class contract:
/// - Channel 0 (background): baseline `0.25`
/// - Channel 1 (patellar): suppressed (`-10.0`)
/// - Channel 2 (femoral): positive weight `+1.0` at center + asymmetric `+0.5` right neighbor (wins
///   on bright interior regions)
/// - Channel 3 (medial tibial): suppressed (`-10.0`)
/// - Channel 4 (lateral tibial): suppressed (`-10.0`)
/// - Channel 5 (non-cartilage meniscus/bone): negative weight `-2.0` on strong negative whitened
///   signal with bias `-2.0` (wins on very dark/negative voxels and MUST be suppressed to `0` by
///   the decoder!)
#[cfg(any(test, feature = "test-helpers"))]
pub fn build_synthetic_test_onnx_model() -> Vec<u8> {
    fn varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    fn tag_bytes(field: u32, payload: &[u8], out: &mut Vec<u8>) {
        varint(((field as u64) << 3) | 2, out);
        varint(payload.len() as u64, out);
        out.extend_from_slice(payload);
    }
    fn tag_varint(field: u32, val: u64, out: &mut Vec<u8>) {
        varint((field as u64) << 3, out);
        varint(val, out);
    }
    fn value_info(name: &str, dims: &[u64]) -> Vec<u8> {
        let mut shape = Vec::new();
        for &d in dims {
            let mut dim = Vec::new();
            tag_varint(1, d, &mut dim);
            tag_bytes(1, &dim, &mut shape);
        }
        let mut tensor_type = Vec::new();
        tag_varint(1, 1, &mut tensor_type); // FLOAT = 1
        tag_bytes(2, &shape, &mut tensor_type);
        let mut type_proto = Vec::new();
        tag_bytes(1, &tensor_type, &mut type_proto);
        let mut vi = Vec::new();
        tag_bytes(1, name.as_bytes(), &mut vi);
        tag_bytes(2, &type_proto, &mut vi);
        vi
    }
    fn tensor_f32(name: &str, dims: &[u64], values: &[f32]) -> Vec<u8> {
        let mut t = Vec::new();
        for &d in dims {
            tag_varint(1, d, &mut t);
        }
        tag_varint(2, 1, &mut t); // FLOAT = 1
        tag_bytes(8, name.as_bytes(), &mut t);
        let mut raw = Vec::with_capacity(values.len() * 4);
        for &v in values {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        tag_bytes(9, &raw, &mut t);
        t
    }
    fn attr_ints(name: &str, vals: &[u64]) -> Vec<u8> {
        let mut a = Vec::new();
        tag_bytes(1, name.as_bytes(), &mut a);
        for &v in vals {
            tag_varint(8, v, &mut a); // AttributeProto.ints = 8
        }
        tag_varint(20, 7, &mut a); // AttributeType::INTS = 7
        a
    }

    // Conv weights shape [6, 1, 3, 3]:
    let mut weights = vec![0.0_f32; 6 * 9];
    // Channel 2 (femoral cartilage): asymmetric kernel (center=+1.0, right=+0.5)
    weights[2 * 9 + 4] = 1.0;
    weights[2 * 9 + 5] = 0.5;
    // Channel 5 (non-cartilage meniscus/bone): activates strongly on negative whitened pixels
    weights[5 * 9 + 4] = -2.0;

    let bias: [f32; 6] = [0.25, -10.0, 0.0, -10.0, -10.0, -2.0];

    let mut node = Vec::new();
    tag_bytes(1, b"x", &mut node);
    tag_bytes(1, b"w", &mut node);
    tag_bytes(1, b"b", &mut node);
    tag_bytes(2, b"y", &mut node);
    tag_bytes(4, b"Conv", &mut node);
    tag_bytes(5, &attr_ints("pads", &[1, 1, 1, 1]), &mut node);

    let mut graph = Vec::new();
    tag_bytes(1, &node, &mut graph);
    tag_bytes(2, b"test_dosma_6ch_conv", &mut graph);
    tag_bytes(5, &tensor_f32("w", &[6, 1, 3, 3], &weights), &mut graph);
    tag_bytes(5, &tensor_f32("b", &[6], &bias), &mut graph);
    tag_bytes(11, &value_info("x", &[1, 1, 8, 8]), &mut graph);
    tag_bytes(12, &value_info("y", &[1, 6, 8, 8]), &mut graph);

    let mut opset = Vec::new();
    tag_bytes(1, b"", &mut opset);
    tag_varint(2, 13, &mut opset);

    let mut model = Vec::new();
    tag_varint(1, 7, &mut model);
    tag_bytes(7, &graph, &mut model);
    tag_bytes(8, &opset, &mut model);
    model
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use pride_dicom::catalog::{FrameRecord, MrStorageKind};
    use pride_dicom::philips::PhilipsIntensityScaling;
    use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

    use super::*;

    fn make_oriented_geometry(
        nx: usize,
        ny: usize,
        nz: usize,
        iop: [f64; 6],
        slice_step: [f64; 3],
    ) -> StackGeometry {
        let frames: Vec<FrameRecord> = (0..nz)
            .map(|k| FrameRecord {
                path: PathBuf::from(format!("f_{k}.dcm")),
                frame_index: 0,
                storage_kind: MrStorageKind::ClassicMr,
                sop_class_uid: CLASSIC_MR_IMAGE_STORAGE.to_string(),
                sop_instance_uid: format!("2.25.10.{k}"),
                study_instance_uid: "2.25.10".to_string(),
                series_instance_uid: "2.25.10.1".to_string(),
                frame_of_reference_uid: Some("2.25.10.99".to_string()),
                series_number: Some(1),
                series_description: Some("3D_DESS_LEFT".to_string()),
                protocol_name: None,
                image_type: None,
                image_laterality: Some("L".to_string()),
                series_laterality: None,
                rows: Some(ny),
                columns: Some(nx),
                position_lps: Some([
                    slice_step[0] * (k as f64),
                    slice_step[1] * (k as f64),
                    slice_step[2] * (k as f64),
                ]),
                orientation_lps: Some(iop),
                pixel_spacing_mm: Some([0.5, 0.5]),
                slice_thickness_mm: Some(1.0),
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

    #[test]
    fn sagittal_reorientation_maps_axial_coronal_sagittal_flipped_and_oblique_and_roundtrips() {
        let cases: &[(&str, [f64; 6], [f64; 3])] = &[
            ("axial", [1.0, 0.0, 0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
            ("coronal", [1.0, 0.0, 0.0, 0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
            (
                "sagittal_lr",
                [0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
                [1.0, 0.0, 0.0],
            ),
            (
                "sagittal_flipped",
                [0.0, -1.0, 0.0, 0.0, 0.0, -1.0],
                [1.0, 0.0, 0.0],
            ),
            // 15-degree oblique sagittal
            (
                "oblique_sagittal",
                [0.258_819, 0.965_926, 0.0, 0.0, 0.0, 1.0],
                [0.965_926, -0.258_819, 0.0],
            ),
        ];

        for &(name, iop, step) in cases {
            let geom = make_oriented_geometry(6, 5, 4, iop, step);
            let reorient = SagittalReorientation::from_geometry(&geom).unwrap();
            let [ch, cw, cs] = reorient.canon_dims;
            assert_eq!(ch * cw * cs, 6 * 5 * 4, "case {name}");

            // Canonical row step must move Superior -> Inferior (LPS -Z).
            let p0 = reorient.canon_to_native(0, 0, 0);
            let p_row = reorient.canon_to_native(1, 0, 0);
            let p_col = reorient.canon_to_native(0, 1, 0);
            let p_slc = reorient.canon_to_native(0, 0, 1);

            let lps0 = geom.continuous_voxel_to_lps(p0[0] as f64, p0[1] as f64, p0[2] as f64);
            let lps_r =
                geom.continuous_voxel_to_lps(p_row[0] as f64, p_row[1] as f64, p_row[2] as f64);
            let lps_c =
                geom.continuous_voxel_to_lps(p_col[0] as f64, p_col[1] as f64, p_col[2] as f64);
            let lps_s =
                geom.continuous_voxel_to_lps(p_slc[0] as f64, p_slc[1] as f64, p_slc[2] as f64);

            assert!(lps_r[2] < lps0[2], "case {name}: row must go S->I (-Z)");
            assert!(lps_c[1] > lps0[1], "case {name}: col must go A->P (+Y)");
            assert!(lps_s[0] < lps0[0], "case {name}: slice must go L->R (-X)");

            // Bijection check: every canonical voxel maps to a distinct native voxel.
            let mut visited = Array3::<bool>::from_elem((6, 5, 4), false);
            for s in 0..cs {
                for r in 0..ch {
                    for c in 0..cw {
                        let [ix, iy, iz] = reorient.canon_to_native(r, c, s);
                        assert!(
                            !visited[[ix, iy, iz]],
                            "case {name}: duplicate native coord"
                        );
                        visited[[ix, iy, iz]] = true;
                    }
                }
            }
            assert!(
                visited.iter().all(|&v| v),
                "case {name}: missed native coord"
            );
        }
    }

    #[test]
    fn decode_output_slice_handles_nhwc_nchw_suppresses_non_cartilage_and_rejects_bad_outputs() {
        // 6-channel NHWC (1, 2, 2, 6):
        // (0,0) -> ch 2 wins (Femoral Cartilage = 2)
        // (0,1) -> ch 5 wins (Meniscus/bone -> MUST map to 0!)
        // (1,0) -> ch 4 wins (Lateral Tibial = 4)
        // (1,1) -> ch 0 wins (Background = 0)
        let mut nhwc = vec![0.0_f32; 2 * 2 * 6];
        nhwc[2] = 5.0;
        nhwc[6 + 5] = 9.0;
        nhwc[12 + 4] = 7.0;
        nhwc[18] = 3.0;
        let out_nhwc =
            decode_output_slice(&[1, 2, 2, 6], Some(&nhwc), 2, 2, ChannelLayout::Nhwc).unwrap();
        assert_eq!(
            out_nhwc,
            vec![
                DOSMA_FEMORAL_CARTILAGE,
                0,
                DOSMA_LATERAL_TIBIAL_CARTILAGE,
                0
            ]
        );

        // Equivalent 6-channel NCHW (1, 6, 2, 2):
        let mut nchw = vec![0.0_f32; 6 * 2 * 2];
        nchw[2 * 4] = 5.0; // (0,0), ch 2
        nchw[5 * 4 + 1] = 9.0; // (0,1), ch 5 (non-cartilage -> 0)
        nchw[4 * 4 + 2] = 7.0; // (1,0), ch 4
        nchw[3] = 3.0; // (1,1), ch 0
        let out_nchw =
            decode_output_slice(&[1, 6, 2, 2], Some(&nchw), 2, 2, ChannelLayout::Nchw).unwrap();
        assert_eq!(out_nchw, out_nhwc);

        // Channels < 5 (including 1-channel and 4-channel) MUST be rejected.
        assert!(
            decode_output_slice(&[1, 2, 2, 4], Some(&[0.0; 16]), 2, 2, ChannelLayout::Nhwc)
                .is_err()
        );
        assert!(
            decode_output_slice(&[1, 1, 2, 2], Some(&[0.0; 4]), 2, 2, ChannelLayout::Nchw).is_err()
        );

        // Non-finite (NaN / Inf) outputs MUST be rejected.
        let mut with_nan = nhwc.clone();
        with_nan[1] = f32::NAN;
        assert!(
            decode_output_slice(&[1, 2, 2, 6], Some(&with_nan), 2, 2, ChannelLayout::Nhwc).is_err()
        );
    }

    #[test]
    fn loads_and_runs_asymmetric_multiclass_onnx_and_suppresses_non_cartilage_channel() {
        let model_bytes = build_synthetic_test_onnx_model();
        validate_onnx_model(&model_bytes).unwrap();

        let (nx, ny, nz) = (8, 8, 4);
        let mut data = Array3::<f32>::from_elem((nx, ny, nz), 50.0);
        // Bright cartilage region on cols 2..5, rows 2..5
        for c in 2..5 {
            for r in 2..5 {
                for k in 1..3 {
                    data[[c, r, k]] = 300.0;
                }
            }
        }
        // Very dark non-cartilage (bone/meniscus) pocket at [0, 0, 1] -> strongly negative whitened
        // value so channel 5 wins over background, testing that channel 5 is mapped to 0!
        data[[0, 0, 1]] = -500.0;

        let geometry =
            make_oriented_geometry(nx, ny, nz, [0.0, 1.0, 0.0, 0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let dess = SingleVolume {
            data,
            geometry,
            echo_count: 2,
            reference_slice_paths: Vec::new(),
        };

        let seg = segment_dess_onnx(&dess, &model_bytes).unwrap();
        assert_eq!(seg.dim(), (nx, ny, nz));
        // Interior bright voxel maps to DOSMA_FEMORAL_CARTILAGE (2).
        assert_eq!(seg[[3, 3, 1]], DOSMA_FEMORAL_CARTILAGE);
        // Very dark pocket where channel 5 wins MUST be suppressed to 0 (never 5!).
        assert_eq!(seg[[0, 0, 1]], 0);
        // Verify no label > 4 ever appears anywhere in the output.
        assert!(seg.iter().all(|&lbl| lbl <= 4));
    }
}
