//! Pure-Rust CPU ONNX 2D U-Net inference for DOSMA `goyal_sagittal` DESS knee segmentation.
//!
//! Runs via `tract-onnx` with zero external DLLs or Visual C++ runtime dependencies.
//! Reorients volumes into canonical DOSMA sagittal orientation (rows = Superior->Inferior `-Z`,
//! columns = Anterior->Posterior `+Y`, slices = Right->Left `+X` in DICOM LPS) before slicing
//! and inverts the exact permutation/flip back onto the native DESS grid.

use std::io::Cursor;

use ndarray::Array3;
use pride_dicom::pixels::{SingleVolume, StackGeometry};
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::infer::Factoid;
use tract_onnx::tract_hir::internal::DimLike;

use crate::compartments::{
    KneeLaterality, DOSMA_FEMORAL_CARTILAGE, DOSMA_LATERAL_TIBIAL_CARTILAGE,
    DOSMA_MEDIAL_TIBIAL_CARTILAGE, DOSMA_PATELLAR_CARTILAGE,
};
use crate::{QibaError, Result};

const WHITEN_EPS: f64 = 1e-8;
const SIGMOID_THRESHOLD: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelLayout {
    Nhwc,
    Nchw,
}

/// Validate that `model_bytes` is a runnable, f32 2D ONNX segmentation model with a supported
/// output channel count (`1`, `4`, or `>= 5`) by optimizing the graph and executing a deterministic
/// 1-slice smoke forward pass during `self-check`.
///
/// # Errors
/// Returns [`QibaError::Onnx`] if parsing, optimization, dtype, output channel count, or execution
/// fails.
pub fn validate_onnx_model(model_bytes: &[u8]) -> Result<()> {
    let mut cursor = Cursor::new(model_bytes);
    let mut model = tract_onnx::onnx()
        .model_for_read(&mut cursor)
        .map_err(|err| QibaError::Onnx {
            detail: format!("parsing ONNX model: {err}"),
        })?;
    let (layout, fixed_hw) = inspect_input_spec(&model)?;
    let (h, w) = fixed_hw.unwrap_or((32, 32));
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

/// Canonical DOSMA sagittal reorientation mapping between canonical `(row=S->I, col=A->P, slice=R->L)`
/// and native volume axes `(axis0, axis1, axis2)`.
#[derive(Debug, Clone, Copy)]
struct SagittalReorientation {
    /// Native axis index corresponding to canonical `(row, col, slice)`.
    native_axis_for: [usize; 3],
    /// Whether each canonical axis runs opposite to the corresponding native axis.
    flip: [bool; 3],
    /// Native volume shape `(nx, ny, nz)`.
    native_dims: [usize; 3],
    /// Canonical volume shape `(rows_si, cols_ap, slices_rl)`.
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

        // Canonical DOSMA sagittal targets in DICOM LPS:
        //   canonical 0 (row):   Superior -> Inferior = (0, 0, -1)
        //   canonical 1 (col):   Anterior -> Posterior = (0, +1, 0)
        //   canonical 2 (slice): Right -> Left        = (+1, 0, 0)
        let targets = [[0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]];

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

/// Segment a 3D DESS (or RSS) volume into DOSMA-native cartilage labels using a verified ONNX
/// 2D sagittal U-Net model (`model_bytes`).
///
/// # Errors
/// Returns [`QibaError::Onnx`] if model loading, optimization, or tensor execution fails.
pub fn segment_dess_onnx(
    dess_rss: &SingleVolume,
    model_bytes: &[u8],
    laterality: KneeLaterality,
) -> Result<Array3<u16>> {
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
    let (net_h, net_w) = fixed_hw.unwrap_or((native_h, native_w));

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

    // Match DOSMA `StanfordQDessBoneUNet2DSagittal.__preprocess_volume__`:
    // 1) reorient to canonical sagittal order,
    // 2) bicubic-resize every slice to `(net_h, net_w)`,
    // 3) whiten across the full resized 3D volume (`(v - mean) / (std + 1e-8)`).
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
    let mut combined_tibia_flag = false;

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

        let (pred_net, used_combined_tibia) =
            decode_output_slice(out_view.shape(), out_view.as_slice(), net_h, net_w, layout)?;
        combined_tibia_flag |= used_combined_tibia;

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

    if combined_tibia_flag {
        split_combined_tibia_lps(&mut raw_labels, &dess_rss.geometry, laterality);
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
    if dims[3] == Some(1) {
        let hw = dims[1].zip(dims[2]);
        Ok((ChannelLayout::Nhwc, hw))
    } else if dims[1] == Some(1) {
        let hw = dims[2].zip(dims[3]);
        Ok((ChannelLayout::Nchw, hw))
    } else {
        let hw = dims[1].zip(dims[2]);
        Ok((ChannelLayout::Nhwc, hw))
    }
}

fn decode_output_slice(
    shape: &[usize],
    flat_opt: Option<&[f32]>,
    h: usize,
    w: usize,
    input_layout: ChannelLayout,
) -> Result<(Vec<u16>, bool)> {
    let flat = flat_opt.ok_or_else(|| QibaError::Onnx {
        detail: "ONNX output tensor is not contiguous in memory".to_string(),
    })?;

    let (channels, is_nhwc) = match shape {
        [1, oh, ow, c] if *oh == h && *ow == w => (*c, true),
        [1, c, oh, ow] if *oh == h && *ow == w => (*c, false),
        [1, oh, ow] if *oh == h && *ow == w => (1, input_layout == ChannelLayout::Nhwc),
        other => {
            return Err(QibaError::Onnx {
                detail: format!(
                    "unexpected ONNX output shape {other:?} for spatial size ({h}, {w})"
                ),
            });
        }
    };

    if channels == 0 || channels == 2 || channels == 3 {
        return Err(QibaError::Onnx {
            detail: format!(
                "unsupported ONNX segmentation output channel count {channels}; expected 1 \
                 (binary femoral), 4 (DOSMA fc/tc/pc/men), or >=5 (DOSMA multi-class)"
            ),
        });
    }

    let get_val = |y: usize, x: usize, ch: usize| -> f32 {
        let idx = if is_nhwc {
            (y * w + x) * channels + ch
        } else {
            (ch * h + y) * w + x
        };
        flat.get(idx).copied().unwrap_or(0.0)
    };

    let mut out = vec![0_u16; h * w];
    let mut used_combined_tibia = false;

    if channels == 1 {
        for y in 0..h {
            for x in 0..w {
                if get_val(y, x, 0) > SIGMOID_THRESHOLD {
                    out[y * w + x] = DOSMA_FEMORAL_CARTILAGE;
                }
            }
        }
    } else if channels == 4 {
        used_combined_tibia = true;
        for y in 0..h {
            for x in 0..w {
                let fc = get_val(y, x, 0);
                let tc = get_val(y, x, 1);
                let pc = get_val(y, x, 2);
                let mut best_label = 0_u16;
                let mut best_prob = SIGMOID_THRESHOLD;
                if pc > best_prob {
                    best_prob = pc;
                    best_label = DOSMA_PATELLAR_CARTILAGE;
                }
                if fc > best_prob {
                    best_prob = fc;
                    best_label = DOSMA_FEMORAL_CARTILAGE;
                }
                if tc > best_prob {
                    best_label = DOSMA_MEDIAL_TIBIAL_CARTILAGE;
                }
                out[y * w + x] = best_label;
            }
        }
    } else {
        for y in 0..h {
            for x in 0..w {
                let mut best_ch = 0usize;
                let mut best_val = f32::NEG_INFINITY;
                for ch in 0..channels {
                    let v = get_val(y, x, ch);
                    if v > best_val {
                        best_val = v;
                        best_ch = ch;
                    }
                }
                out[y * w + x] = best_ch as u16;
            }
        }
    }

    Ok((out, used_combined_tibia))
}

fn split_combined_tibia_lps(
    labels: &mut Array3<u16>,
    geom: &StackGeometry,
    laterality: KneeLaterality,
) {
    let (nx, ny, nz) = labels.dim();
    let mut sum_x = 0.0_f64;
    let mut count = 0usize;
    for k in 0..nz {
        for r in 0..ny {
            for c in 0..nx {
                if labels[[c, r, k]] == DOSMA_MEDIAL_TIBIAL_CARTILAGE {
                    sum_x += geom.continuous_voxel_to_lps(c as f64, r as f64, k as f64)[0];
                    count += 1;
                }
            }
        }
    }
    if count == 0 {
        return;
    }
    let mid_x = sum_x / (count as f64);
    let medial_is_greater_x = laterality.medial_is_greater_x();
    for k in 0..nz {
        for r in 0..ny {
            for c in 0..nx {
                if labels[[c, r, k]] == DOSMA_MEDIAL_TIBIAL_CARTILAGE {
                    let x = geom.continuous_voxel_to_lps(c as f64, r as f64, k as f64)[0];
                    let is_medial = if medial_is_greater_x {
                        x >= mid_x
                    } else {
                        x <= mid_x
                    };
                    labels[[c, r, k]] = if is_medial {
                        DOSMA_MEDIAL_TIBIAL_CARTILAGE
                    } else {
                        DOSMA_LATERAL_TIBIAL_CARTILAGE
                    };
                }
            }
        }
    }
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

fn resize_bicubic(src: &[f32], sh: usize, sw: usize, dh: usize, dw: usize) -> Vec<f32> {
    let mut dst = vec![0.0_f32; dh * dw];
    let sy_scale = (sh as f64) / (dh as f64);
    let sx_scale = (sw as f64) / (dw as f64);
    let max_y = sh.saturating_sub(1) as isize;
    let max_x = sw.saturating_sub(1) as isize;

    for dy in 0..dh {
        let fy = (((dy as f64) + 0.5) * sy_scale - 0.5).clamp(0.0, max_y as f64);
        let iy = fy.floor() as isize;
        let wy_arr = [
            cubic_kernel(fy - (iy - 1) as f64),
            cubic_kernel(fy - iy as f64),
            cubic_kernel(fy - (iy + 1) as f64),
            cubic_kernel(fy - (iy + 2) as f64),
        ];
        for dx in 0..dw {
            let fx = (((dx as f64) + 0.5) * sx_scale - 0.5).clamp(0.0, max_x as f64);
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
                let sy = (iy + ky as isize - 1).clamp(0, max_y) as usize;
                for (kx, &wx) in wx_arr.iter().enumerate() {
                    let sx = (ix + kx as isize - 1).clamp(0, max_x) as usize;
                    let w = wy * wx;
                    acc += w * f64::from(src[sy * sw + sx]);
                    w_sum += w;
                }
            }
            dst[dy * dw + dx] = if w_sum.abs() > 1e-12 {
                (acc / w_sum) as f32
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

/// Build a tiny valid ONNX protobuf model (1-channel NHWC `(1, 8, 8, 1)` -> `(1, 8, 8, 1)`
/// Sigmoid) for offline integration tests without external binary fixtures.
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

    let mut node = Vec::new();
    tag_bytes(1, b"x", &mut node);
    tag_bytes(2, b"y", &mut node);
    tag_bytes(4, b"Sigmoid", &mut node);

    let mut graph = Vec::new();
    tag_bytes(1, &node, &mut graph);
    tag_bytes(2, b"test_seg_unet", &mut graph);
    tag_bytes(11, &value_info("x", &[1, 8, 8, 1]), &mut graph);
    tag_bytes(12, &value_info("y", &[1, 8, 8, 1]), &mut graph);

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

    fn make_sagittal_geometry(nx: usize, ny: usize, nz: usize) -> StackGeometry {
        let frames: Vec<FrameRecord> = (0..nz)
            .map(|k| FrameRecord {
                path: PathBuf::from(format!("sag_{k}.dcm")),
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
                rows: Some(ny),
                columns: Some(nx),
                position_lps: Some([k as f64, 0.0, 0.0]),
                // Sagittal: row_dir = +Y (A->P), col_dir = +Z (I->S) => slice normal = +X (R->L)
                orientation_lps: Some([0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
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
    fn loads_and_runs_pure_rust_onnx_segmentation_model_and_splits_tibia_by_laterality() {
        let model_bytes = build_synthetic_test_onnx_model();
        validate_onnx_model(&model_bytes).unwrap();

        let (nx, ny, nz) = (8, 8, 4);
        let mut data = Array3::<f32>::from_elem((nx, ny, nz), 10.0);
        for c in 2..6 {
            for r in 2..6 {
                for k in 1..3 {
                    data[[c, r, k]] = 200.0;
                }
            }
        }
        let geometry = make_sagittal_geometry(nx, ny, nz);
        let dess = SingleVolume {
            data,
            geometry,
            echo_count: 2,
            reference_slice_paths: Vec::new(),
        };

        let seg = segment_dess_onnx(&dess, &model_bytes, KneeLaterality::Left).unwrap();
        assert_eq!(seg.dim(), (nx, ny, nz));
        assert_eq!(seg[[3, 3, 1]], DOSMA_FEMORAL_CARTILAGE);
        assert_eq!(seg[[0, 0, 0]], 0);

        // Verify combined tibia split respects Right vs Left knee laterality.
        let mut tib_left = Array3::<u16>::zeros((nx, ny, nz));
        tib_left[[3, 3, 0]] = DOSMA_MEDIAL_TIBIAL_CARTILAGE; // x = 0.0 (smaller LPS X)
        tib_left[[3, 3, 3]] = DOSMA_MEDIAL_TIBIAL_CARTILAGE; // x = 3.0 (larger LPS X)
        let mut tib_right = tib_left.clone();
        split_combined_tibia_lps(&mut tib_left, &dess.geometry, KneeLaterality::Left);
        assert_eq!(tib_left[[3, 3, 0]], DOSMA_MEDIAL_TIBIAL_CARTILAGE);
        assert_eq!(tib_left[[3, 3, 3]], DOSMA_LATERAL_TIBIAL_CARTILAGE);

        split_combined_tibia_lps(&mut tib_right, &dess.geometry, KneeLaterality::Right);
        assert_eq!(tib_right[[3, 3, 0]], DOSMA_LATERAL_TIBIAL_CARTILAGE);
        assert_eq!(tib_right[[3, 3, 3]], DOSMA_MEDIAL_TIBIAL_CARTILAGE);
    }
}
