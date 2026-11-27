//! Pure-Rust QIBA MSK quantitative cartilage analysis library.
//!
//! Provides:
//! - [`onnx`]: Pure-Rust CPU ONNX 2D sagittal U-Net cartilage segmentation (`tract-onnx`),
//!   canonical DOSMA sagittal reorientation, bicubic resize-before-whitening, and knee laterality.
//! - [`align`]: Frame-of-Reference identity label projection with dynamic per-axis supersampling.
//! - [`fit`]: Variable-projection 1-D bounded Brent mono-exponential T1rho/T2 relaxation fitting.
//! - [`compartments`]: Configurable label-schema compartment statistics and aggregate cartilage summary.
//! - [`report`]: De-identified JSON metrics report and 512x512 monochrome burned-in QC rasterizer.

pub mod align;
pub mod compartments;
pub mod fit;
pub mod onnx;
pub mod report;

use thiserror::Error;

/// Typed error surface for `pride-qiba`.
#[derive(Debug, Error)]
pub enum QibaError {
    /// ONNX model loading, preflight validation, or inference error.
    #[error("ONNX segmentation error: {detail}")]
    Onnx { detail: String },

    /// Missing or contradictory anatomical knee laterality (`left` vs `right`).
    #[error("knee laterality error: {reason}")]
    Laterality { reason: String },

    /// Invalid relaxation fitting configuration or input timing array.
    #[error("invalid relaxation fit configuration: {reason}")]
    InvalidFitConfig { reason: String },

    /// Input arrays have mismatched 3D or 4D dimensions.
    #[error("volume dimension mismatch: {reason}")]
    DimensionMismatch { reason: String },

    /// DESS and MAPSS stacks do not share the same DICOM `FrameOfReferenceUID`.
    #[error(
        "FrameOfReferenceUID mismatch between DESS ('{dess}') and MAPSS ('{mapss}'); cannot use for-identity alignment"
    )]
    FrameOfReferenceMismatch { dess: String, mapss: String },

    /// Invalid alignment geometry or spacing.
    #[error("invalid alignment geometry: {reason}")]
    InvalidAlignment { reason: String },

    /// Invalid QC report input parameters.
    #[error("invalid QC report input: {reason}")]
    InvalidReport { reason: String },
}

/// Convenience result alias for `pride-qiba`.
pub type Result<T> = std::result::Result<T, QibaError>;
