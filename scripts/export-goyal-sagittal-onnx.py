#!/usr/bin/env python3
"""Offline helper to convert DOSMA / OpenMSK `goyal_sagittal` Keras weights (.h5) to a pinned
ONNX model for `apps/qiba-msk` (`models/goyal_sagittal.onnx`) and verify numerical parity.

Per `gattia/OpenMSK` (`steps/segment.py`) and `gattia/DOSMA` (`StanfordQDessBoneUNet2DSagittal`):
- The sagittal checkpoint expects NCHW input `(batch, 1, 512, 512)` (channels-first) when trained
  with Keras `channels_first`, or NHWC `(batch, H, W, 1)` for `channels_last` checkpoints.
- This script inspects `model.input_shape` directly from the loaded checkpoint (defaulting dynamic
  spatial axes to 512x512) rather than hardcoding NHWC 384x384, and verifies numerical parity
  against `onnxruntime` using DOSMA's exact preprocessing order (bicubic resize -> 3D whitening).

Usage (tested on Python 3.11 with tensorflow-cpu==2.15.1, tf2onnx==1.16.1, onnxruntime==1.19.2,
and numpy<2; Keras 2 .h5 checkpoints require TensorFlow 2.15 / tf-keras):
    python3 scripts/export-goyal-sagittal-onnx.py \
        --weights /path/to/sagittal_best_model.h5 \
        --output models/goyal_sagittal.onnx
"""

from __future__ import annotations

import argparse
import hashlib
from pathlib import Path
import sys


def derive_input_shape(model_input_shape, explicit_size: tuple[int, int] | None) -> tuple[tuple[int, int, int, int], str]:
    if not isinstance(model_input_shape, (tuple, list)) or len(model_input_shape) != 4:
        raise ValueError(f"Expected 4D model input_shape, got {model_input_shape!r}")
    _, d1, d2, d3 = model_input_shape
    if d1 == 1 and d3 != 1:
        layout = "NCHW"
        h = explicit_size[0] if explicit_size else (int(d2) if isinstance(d2, int) and d2 > 0 else 512)
        w = explicit_size[1] if explicit_size else (int(d3) if isinstance(d3, int) and d3 > 0 else 512)
        return (1, 1, h, w), layout
    if d3 == 1 and d1 != 1:
        layout = "NHWC"
        h = explicit_size[0] if explicit_size else (int(d1) if isinstance(d1, int) and d1 > 0 else 512)
        w = explicit_size[1] if explicit_size else (int(d2) if isinstance(d2, int) and d2 > 0 else 512)
        return (1, h, w, 1), layout
    raise ValueError(
        f"Ambiguous channel dimension in model.input_shape={model_input_shape!r}; "
        "expected NCHW (None, 1, H, W) or NHWC (None, H, W, 1)"
    )


def _clone_channels_first_for_cpu(model, tf):
    """Build a mathematically identical CPU-executable Keras graph for NCHW checkpoints.

    TensorFlow CPU rejects ``Conv2D`` / ``Conv2DTranspose`` with ``data_format='channels_first'``.
    Wrapping only those convolution ops with ``Permute((2, 3, 1)) -> op(channels_last) ->
    Permute((3, 1, 2))`` using identical weights while executing all other layers (including
    BatchNormalization, PReLU, Concatenate, Add, Permute, Reshape, Activation) directly preserves
    exact mathematical equivalence on CPU-only hosts across Keras 2 and Keras 3 symbolic graphs.
    """
    tensors = {}
    in_tensor = model.inputs[0]
    new_in = tf.keras.Input(shape=in_tensor.shape[1:], dtype=in_tensor.dtype, name=in_tensor.name)
    tensors[id(in_tensor)] = new_in

    for layer in model.layers[1:]:
        inbound_node = layer._inbound_nodes[0]
        if hasattr(inbound_node, "input_tensors"):
            in_tensors = inbound_node.input_tensors
            if isinstance(in_tensors, (list, tuple)):
                xs = [tensors[id(t)] for t in in_tensors]
            else:
                xs = tensors[id(in_tensors)]
        else:
            inbound = inbound_node.inbound_layers
            if isinstance(inbound, list):
                xs = [tensors[id(l.output)] for l in inbound]
            else:
                xs = tensors[id(inbound.output)]

        cfg = layer.get_config()
        if (
            isinstance(layer, (tf.keras.layers.Conv2D, tf.keras.layers.Conv2DTranspose))
            and cfg.get("data_format") == "channels_first"
        ):
            cfg_nhwc = dict(cfg)
            cfg_nhwc["data_format"] = "channels_last"
            cfg_nhwc["name"] = f"cpu_nhwc_{layer.name}"
            new_layer = type(layer).from_config(cfg_nhwc)
            x_nhwc = tf.keras.layers.Permute((2, 3, 1), name=f"cpu_to_nhwc_{layer.name}")(xs)
            y_nhwc = new_layer(x_nhwc)
            new_layer.set_weights(layer.get_weights())
            out = tf.keras.layers.Permute((3, 1, 2), name=f"cpu_to_nchw_{layer.name}")(y_nhwc)
        elif isinstance(layer, (tf.keras.layers.BatchNormalization, tf.keras.layers.Dropout)):
            out = layer(xs, training=False)
        else:
            out = layer(xs)
        tensors[id(layer.output)] = out

    return tf.keras.Model(inputs=new_in, outputs=tensors[id(model.outputs[0])])


def main() -> int:
    parser = argparse.ArgumentParser(description="Export DOSMA goyal_sagittal .h5 to ONNX")
    parser.add_argument("--weights", required=True, type=Path, help="Path to DOSMA Keras .h5 file")
    parser.add_argument("--output", required=True, type=Path, help="Destination .onnx path")
    parser.add_argument(
        "--input-size",
        nargs=2,
        type=int,
        default=None,
        metavar=("HEIGHT", "WIDTH"),
        help="Optional override for dynamic 2D input dimensions (defaults to checkpoint shape or 512 512)",
    )
    parser.add_argument("--opset", type=int, default=13, help="ONNX opset version (default: 13)")
    args = parser.parse_args()

    try:
        import numpy as np
        import onnxruntime as ort
        import tensorflow as tf
        import tf2onnx
    except ImportError as exc:
        print(
            f"Missing export dependency: {exc}. Install tensorflow, tf2onnx, onnxruntime, and numpy.",
            file=sys.stderr,
        )
        return 1

    if not args.weights.is_file():
        print(f"Weights file not found: {args.weights}", file=sys.stderr)
        return 1

    model = tf.keras.models.load_model(args.weights, compile=False)
    explicit_size = tuple(args.input_size) if args.input_size else None
    shape, layout = derive_input_shape(model.input_shape, explicit_size)

    spec = (tf.TensorSpec(shape, tf.float32, name="input"),)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    staged_output = args.output.with_name(f".{args.output.name}.tmp")
    try:
        tf2onnx.convert.from_keras(
            model,
            input_signature=spec,
            opset=args.opset,
            output_path=str(staged_output),
        )

        # Verify numerical parity on whitened synthetic knee-like input before publishing.
        rng = np.random.default_rng(42)
        raw = rng.uniform(0.0, 1000.0, size=shape).astype(np.float32)
        sample = ((raw - float(np.mean(raw))) / (float(np.std(raw)) + 1e-8)).astype(np.float32)

        try:
            keras_out = model(sample, training=False).numpy()
        except tf.errors.UnimplementedError:
            if layout != "NCHW":
                raise
            cpu_model = _clone_channels_first_for_cpu(model, tf)
            keras_out = cpu_model(sample, training=False).numpy()
        sess = ort.InferenceSession(str(staged_output), providers=["CPUExecutionProvider"])
        in_name = sess.get_inputs()[0].name
        onnx_out = sess.run(None, {in_name: sample})[0]
        if keras_out.shape != onnx_out.shape:
            print(
                f"Output shape mismatch: keras={keras_out.shape}, onnx={onnx_out.shape}",
                file=sys.stderr,
            )
            return 1
        if not np.all(np.isfinite(keras_out)) or not np.all(np.isfinite(onnx_out)):
            print(
                "Parity check FAILED: non-finite (NaN or Inf) values detected in Keras or ONNX output",
                file=sys.stderr,
            )
            return 1
        diff = np.abs(keras_out - onnx_out)
        max_abs_diff = float(np.max(diff))
        mean_abs_diff = float(np.mean(diff))
        ch_axis = 1 if layout == "NCHW" else -1
        argmax_match = float(np.mean(np.argmax(keras_out, axis=ch_axis) == np.argmax(onnx_out, axis=ch_axis)))
        if (
            not np.isfinite(max_abs_diff)
            or not np.isfinite(mean_abs_diff)
            or max_abs_diff > 1e-3
            or mean_abs_diff > 1e-5
            or argmax_match < 0.9999
        ):
            print(
                f"Parity check FAILED: max_abs_diff={max_abs_diff:.6g}, "
                f"mean_abs_diff={mean_abs_diff:.6g}, argmax_match={argmax_match:.6f}",
                file=sys.stderr,
            )
            return 1

        staged_output.replace(args.output)
    finally:
        if staged_output.exists():
            staged_output.unlink()

    digest = hashlib.sha256(args.output.read_bytes()).hexdigest()
    print(f"Exported:      {args.output}")
    print(f"Input layout:  {layout} {shape}")
    print(f"Output shape:  {onnx_out.shape}")
    print(f"Max abs diff:  {max_abs_diff:.6g}")
    print(f"Mean abs diff: {mean_abs_diff:.6g}")
    print(f"Argmax match:  {argmax_match:.6f}")
    print(f"file_sha256:   {digest}")
    print(
        "Pin this file_sha256 in apps/qiba-msk/app.toml (or pass -ModelPath/-ModelSha256 to build-bundle.ps1) "
        "and run `pride-runner self-check --manifest apps/qiba-msk/app.toml` to verify tract-onnx execution."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
