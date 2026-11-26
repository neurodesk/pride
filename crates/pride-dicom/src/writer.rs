//! Per-slice source-cloning Classic MR derived DICOM writer.

use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use dicom::core::value::DataSetSequence;
use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
use dicom::dictionary_std::{tags, uids};
use dicom::object::{open_file, FileMetaTable, FileMetaTableBuilder, InMemDicomObject};
use pride_core::publish::derived_filename;

use crate::catalog::{read_fixed_floats, read_trimmed_str};
use crate::encode::{format_ds, label_window, QuantitativeRescale};
use crate::grid::{dot, NiftiVolume, PlaneGeometry};
use crate::philips::update_philips_derived_metadata;
use crate::{DicomError, Result, CLASSIC_MR_IMAGE_STORAGE, DICOM_UID_ROOT};

/// Metadata describing one derived output series to write onto a reference Classic MR stack.
#[derive(Debug, Clone)]
pub enum DerivedOutputMode {
    /// Discrete unsigned 16-bit segmentation label map (`nearest-neighbor` LPS sampling).
    LabelMap {
        series_description: String,
        image_type: String,
        derivation_description: String,
    },
    /// Continuous quantitative map (`trilinear` LPS sampling, RWVM + UCUM + Philips scaling).
    QuantitativeMap {
        series_description: String,
        image_type: String,
        derivation_description: String,
        rescale_type: String,
        lut_label: String,
        lut_explanation: String,
        ucum_code: String,
        ucum_meaning: String,
        /// Optional fixed `(slope, intercept, reserve_zero_for_invalid)`; `None` uses dynamic min/max.
        fixed_rescale: Option<(f64, f64, bool)>,
        /// Optional `(window_center, window_width)` in rescaled units.
        window: Option<(String, String)>,
    },
}

struct ValidatedSourceSlice {
    object: InMemDicomObject,
    sop_instance_uid: String,
    position_lps: [f64; 3],
    projection: f64,
}

const STALE_STANDARD_TAGS: &[Tag] = &[
    tags::ECHO_TIME,
    tags::ECHO_NUMBERS,
    tags::PIXEL_PADDING_VALUE,
    tags::PIXEL_PADDING_RANGE_LIMIT,
    tags::PLANAR_CONFIGURATION,
    tags::WINDOW_CENTER,
    tags::WINDOW_WIDTH,
    tags::WINDOW_CENTER_WIDTH_EXPLANATION,
    tags::VOILUT_SEQUENCE,
    tags::MODALITY_LUT_SEQUENCE,
    tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE,
    tags::ICON_IMAGE_SEQUENCE,
    tags::LOSSY_IMAGE_COMPRESSION,
    tags::LOSSY_IMAGE_COMPRESSION_RATIO,
    tags::LOSSY_IMAGE_COMPRESSION_METHOD,
    tags::NUMBER_OF_FRAMES,
];

/// Write a 3D NIfTI volume as a derived Classic MR series by cloning every validated slice in
/// `reference_slice_paths` and sampling `volume` at each pixel's exact physical LPS coordinate.
///
/// Output files use non-colliding `S{series_index:02}_IM_{slice:04}.dcm` names so multiple
/// derived series can safely coexist in one PRIDE output directory.
///
/// # Errors
/// Returns [`DicomError`] if any source slice fails upfront validation, geometry is inconsistent,
/// or files cannot be written.
pub fn write_derived_classic_series(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<Vec<PathBuf>> {
    if reference_slice_paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }

    let (plane, slices) = load_and_validate_stack(reference_slice_paths)?;

    // Sample all slices before writing anything to disk.
    let (pixel_slices, slope, intercept, rescale_type, rwvm, window) = match mode {
        DerivedOutputMode::LabelMap { .. } => {
            let mut max_label = 0_u16;
            let mut sampled = Vec::with_capacity(slices.len());
            for slice in &slices {
                let mut buf = Vec::with_capacity(plane.rows * plane.columns);
                for row in 0..plane.rows {
                    for col in 0..plane.columns {
                        let lps = plane.pixel_position_lps(slice.position_lps, row, col);
                        let label = volume
                            .sample_nearest_lps(lps)
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .map(|v| v.round().clamp(0.0, f32::from(u16::MAX)) as u16)
                            .unwrap_or(0);
                        max_label = max_label.max(label);
                        buf.push(label);
                    }
                }
                sampled.push(buf);
            }
            let win = label_window(max_label);
            (sampled, 1.0, 0.0, "US".to_string(), None, Some(win))
        }
        DerivedOutputMode::QuantitativeMap {
            rescale_type,
            lut_label,
            lut_explanation,
            ucum_code,
            ucum_meaning,
            fixed_rescale,
            window,
            ..
        } => {
            let mut raw_slices: Vec<Vec<Option<f32>>> = Vec::with_capacity(slices.len());
            for slice in &slices {
                let mut buf = Vec::with_capacity(plane.rows * plane.columns);
                for row in 0..plane.rows {
                    for col in 0..plane.columns {
                        let lps = plane.pixel_position_lps(slice.position_lps, row, col);
                        buf.push(volume.sample_trilinear_lps(lps));
                    }
                }
                raw_slices.push(buf);
            }

            let rescale = match fixed_rescale {
                Some((s, i, reserve_zero)) => QuantitativeRescale::fixed(*s, *i, *reserve_zero)?,
                None => QuantitativeRescale::dynamic_from_finite(
                    raw_slices.iter().flatten().copied().flatten(),
                )?,
            };
            let encoded = raw_slices
                .into_iter()
                .map(|row_vals| row_vals.into_iter().map(|v| rescale.encode(v)).collect())
                .collect::<Vec<Vec<u16>>>();
            let rwvm = rescale.build_rwvm_item(lut_label, lut_explanation, ucum_code, ucum_meaning);
            (
                encoded,
                rescale.slope,
                rescale.intercept,
                rescale_type.clone(),
                Some(rwvm),
                window.clone(),
            )
        }
    };

    fs::create_dir_all(output_dir).map_err(|source| DicomError::Io {
        action: "creating derived DICOM directory",
        path: output_dir.to_path_buf(),
        source,
    })?;

    let new_series_uid = new_uid();
    let total_slices = slices.len();
    let mut written = Vec::with_capacity(total_slices);

    for (idx, (slice, pixels)) in slices.into_iter().zip(pixel_slices).enumerate() {
        let mut object = slice.object;
        for &tag in STALE_STANDARD_TAGS {
            object.remove_element(tag);
        }

        let new_sop_uid = new_uid();
        let (series_description, image_type, derivation_description) = match mode {
            DerivedOutputMode::LabelMap {
                series_description,
                image_type,
                derivation_description,
            }
            | DerivedOutputMode::QuantitativeMap {
                series_description,
                image_type,
                derivation_description,
                ..
            } => (series_description, image_type, derivation_description),
        };

        put_str(
            &mut object,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut object, tags::SOP_INSTANCE_UID, VR::UI, &new_sop_uid);
        put_str(
            &mut object,
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            &new_series_uid,
        );
        put_str(&mut object, tags::IMAGE_TYPE, VR::CS, image_type);
        put_str(
            &mut object,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            series_description,
        );
        put_str(
            &mut object,
            tags::DERIVATION_DESCRIPTION,
            VR::ST,
            derivation_description,
        );
        put_str(
            &mut object,
            tags::INSTANCE_NUMBER,
            VR::IS,
            (idx + 1).to_string(),
        );
        put_str(
            &mut object,
            tags::SLICE_LOCATION,
            VR::DS,
            format_ds(slice.projection),
        );
        put_str(&mut object, tags::ECHO_TIME, VR::DS, "");

        let source_item = InMemDicomObject::from_element_iter([
            DataElement::new(Tag(0x0008, 0x1150), VR::UI, CLASSIC_MR_IMAGE_STORAGE),
            DataElement::new(Tag(0x0008, 0x1155), VR::UI, slice.sop_instance_uid),
        ]);
        object.put_element(DataElement::new(
            tags::SOURCE_IMAGE_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![source_item]),
        ));

        if let Some(ref rwvm_item) = rwvm {
            object.put_element(DataElement::new(
                tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![rwvm_item.clone()]),
            ));
        }

        put_u16(&mut object, tags::BITS_ALLOCATED, 16);
        put_u16(&mut object, tags::BITS_STORED, 16);
        put_u16(&mut object, tags::HIGH_BIT, 15);
        put_u16(&mut object, tags::PIXEL_REPRESENTATION, 0);
        put_u16(&mut object, tags::SAMPLES_PER_PIXEL, 1);
        put_str(
            &mut object,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        put_str(&mut object, tags::RESCALE_SLOPE, VR::DS, format_ds(slope));
        put_str(
            &mut object,
            tags::RESCALE_INTERCEPT,
            VR::DS,
            format_ds(intercept),
        );
        put_str(&mut object, tags::RESCALE_TYPE, VR::LO, &rescale_type);

        if let Some((ref wc, ref ww)) = window {
            put_str(&mut object, tags::WINDOW_CENTER, VR::DS, wc);
            put_str(&mut object, tags::WINDOW_WIDTH, VR::DS, ww);
        }

        let win_pair = window.as_ref().map(|(c, w)| (c.as_str(), w.as_str()));
        update_philips_derived_metadata(
            &mut object,
            idx + 1,
            total_slices,
            slope,
            intercept,
            win_pair,
        )?;

        object.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(pixels.into()),
        ));

        let file = object
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&new_sop_uid),
            )
            .map_err(|err| DicomError::DicomWrite {
                path: output_dir.to_path_buf(),
                detail: err.to_string(),
            })?;

        let out_path = output_dir.join(derived_filename(series_index, idx + 1));
        file.write_to_file(&out_path)
            .map_err(|err| DicomError::DicomWrite {
                path: out_path.clone(),
                detail: err.to_string(),
            })?;
        written.push(out_path);
    }

    Ok(written)
}

fn load_and_validate_stack(
    paths: &[PathBuf],
) -> Result<(PlaneGeometry, Vec<ValidatedSourceSlice>)> {
    let mut loaded = Vec::with_capacity(paths.len());
    let mut expected_plane: Option<PlaneGeometry> = None;
    let mut expected_series: Option<String> = None;

    for path in paths {
        let obj = open_file(path).map_err(|err| DicomError::DicomRead {
            path: path.clone(),
            detail: err.to_string(),
        })?;
        let inner: &InMemDicomObject = &obj;
        let sop_class = read_trimmed_str(inner, tags::SOP_CLASS_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPClassUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        if sop_class != CLASSIC_MR_IMAGE_STORAGE {
            return Err(DicomError::UnsupportedSopClass {
                path: path.clone(),
                sop_class,
            });
        }
        let raw_meta = read_raw_part10_meta(path)?;
        let meta = raw_meta.as_ref().unwrap_or_else(|| obj.meta());
        let meta_class = meta
            .media_storage_sop_class_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_class != sop_class {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPClassUID",
                detail: format!("file meta '{meta_class}' disagrees with dataset '{sop_class}'"),
            });
        }
        let sop_uid = read_trimmed_str(inner, tags::SOP_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let meta_sop = meta
            .media_storage_sop_instance_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_sop != sop_uid {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPInstanceUID",
                detail: format!("file meta '{meta_sop}' disagrees with dataset '{sop_uid}'"),
            });
        }
        let series_uid = read_trimmed_str(inner, tags::SERIES_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SeriesInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        match &expected_series {
            Some(prev) if prev != &series_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "multiple SeriesInstanceUIDs in reference stack: {prev} vs {series_uid}"
                    ),
                });
            }
            None => expected_series = Some(series_uid),
            _ => {}
        }

        let rows = inner
            .element(tags::ROWS)
            .ok()
            .and_then(|el| el.to_int::<u16>().ok())
            .map(usize::from)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Rows",
                detail: "missing".to_string(),
            })?;
        let columns = inner
            .element(tags::COLUMNS)
            .ok()
            .and_then(|el| el.to_int::<u16>().ok())
            .map(usize::from)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Columns",
                detail: "missing".to_string(),
            })?;
        let iop =
            read_fixed_floats::<6>(inner, tags::IMAGE_ORIENTATION_PATIENT).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ImageOrientationPatient",
                    detail: "missing or invalid".to_string(),
                }
            })?;
        let spacing = read_fixed_floats::<2>(inner, tags::PIXEL_SPACING).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PixelSpacing",
                detail: "missing or invalid".to_string(),
            }
        })?;
        let pos = read_fixed_floats::<3>(inner, tags::IMAGE_POSITION_PATIENT).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "ImagePositionPatient",
                detail: "missing or invalid".to_string(),
            }
        })?;

        let plane = PlaneGeometry {
            rows,
            columns,
            row_direction: [iop[0], iop[1], iop[2]],
            column_direction: [iop[3], iop[4], iop[5]],
            row_spacing_mm: spacing[0],
            column_spacing_mm: spacing[1],
        };
        if let Some(prev) = expected_plane {
            let ori_diff = (0..3)
                .map(|i| {
                    (prev.row_direction[i] - plane.row_direction[i])
                        .abs()
                        .max((prev.column_direction[i] - plane.column_direction[i]).abs())
                })
                .fold(0.0_f64, f64::max);
            if prev.rows != plane.rows
                || prev.columns != plane.columns
                || ori_diff > 1e-4
                || (prev.row_spacing_mm - plane.row_spacing_mm).abs() > 1e-3
                || (prev.column_spacing_mm - plane.column_spacing_mm).abs() > 1e-3
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "slice '{}' plane geometry differs from series",
                        path.display()
                    ),
                });
            }
        } else {
            expected_plane = Some(plane);
        }

        let projection = dot(pos, plane.slice_normal());
        loaded.push(ValidatedSourceSlice {
            object: obj.into_inner(),
            sop_instance_uid: sop_uid,
            position_lps: pos,
            projection,
        });
    }

    loaded.sort_by(|a, b| a.projection.total_cmp(&b.projection));
    let plane = expected_plane.ok_or_else(|| DicomError::InvalidGeometry {
        reason: "no valid slices".to_string(),
    })?;
    Ok((plane, loaded))
}

fn read_raw_part10_meta(path: &Path) -> Result<Option<FileMetaTable>> {
    let mut file = File::open(path).map_err(|source| DicomError::Io {
        action: "opening DICOM file for Part 10 meta",
        path: path.to_path_buf(),
        source,
    })?;
    let mut header = [0_u8; 132];
    if file.read_exact(&mut header).is_err() || &header[128..132] != b"DICM" {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(128))
        .map_err(|source| DicomError::Io {
            action: "seeking Part 10 meta",
            path: path.to_path_buf(),
            source,
        })?;
    let meta =
        FileMetaTable::from_reader(BufReader::new(file)).map_err(|err| DicomError::DicomRead {
            path: path.to_path_buf(),
            detail: err.to_string(),
        })?;
    Ok(Some(meta))
}

fn new_uid() -> String {
    format!("{DICOM_UID_ROOT}.{}", uuid::Uuid::new_v4().as_u128())
}

fn put_str(object: &mut InMemDicomObject, tag: Tag, vr: VR, value: impl Into<String>) {
    object.put_element(DataElement::new(
        tag,
        vr,
        PrimitiveValue::from(value.into()),
    ));
}

fn put_u16(object: &mut InMemDicomObject, tag: Tag, value: u16) {
    object.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ndarray::Array3;

    #[test]
    fn writes_quantitative_ms_series_with_per_slice_provenance_and_rwvm() {
        let temp = tempfile::tempdir().unwrap();
        let series_uid = new_uid();
        let study_uid = new_uid();
        let mut src_paths = Vec::new();
        let mut src_sops = Vec::new();

        for (i, z) in [0.0_f64, 3.0_f64].into_iter().enumerate() {
            let sop = new_uid();
            src_sops.push(sop.clone());
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![100_u16; 4].into()),
            ));
            let path = temp.path().join(format!("src_{i}.dcm"));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            src_paths.push(path);
        }

        // T1rho map in ms (LPS x=i, y=j, z=3*k).
        let data = Array3::from_shape_vec(
            (2, 2, 2),
            vec![40.0, 42.0, 44.0, 46.0, 50.0, 52.0, 54.0, 56.0],
        )
        .unwrap();
        let affine = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 3.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let vol = NiftiVolume::from_array(data, affine).unwrap();
        let out_dir = temp.path().join("derived");
        let written = write_derived_classic_series(
            &vol,
            &src_paths,
            &out_dir,
            2,
            &DerivedOutputMode::QuantitativeMap {
                series_description: "MAPSS T1rho (ms)".to_string(),
                image_type: "DERIVED\\PRIMARY\\OTHER\\QUANTITATIVE".to_string(),
                derivation_description: "QIBA MSK MAPSS T1rho map".to_string(),
                rescale_type: "MS".to_string(),
                lut_label: "T1RHO_MS".to_string(),
                lut_explanation: "Cartilage T1rho relaxation time in milliseconds".to_string(),
                ucum_code: "ms".to_string(),
                ucum_meaning: "millisecond".to_string(),
                fixed_rescale: Some((0.01, 0.0, true)),
                window: Some(("45".to_string(), "90".to_string())),
            },
        )
        .unwrap();

        assert_eq!(written.len(), 2);
        assert!(written[0].ends_with("S02_IM_0001.dcm"));
        assert!(written[1].ends_with("S02_IM_0002.dcm"));

        let first = open_file(&written[0]).unwrap();
        let pixels = first
            .element(tags::PIXEL_DATA)
            .unwrap()
            .to_multi_int::<u16>()
            .unwrap();
        assert_eq!(pixels[0], 4000); // 40.00 ms at 0.01 ms/step
        let src_seq = first
            .element(tags::SOURCE_IMAGE_SEQUENCE)
            .unwrap()
            .items()
            .unwrap();
        assert_eq!(
            src_seq[0]
                .element(Tag(0x0008, 0x1155))
                .unwrap()
                .to_str()
                .unwrap()
                .trim_end_matches(['\0', ' ']),
            src_sops[0]
        );
    }
}
