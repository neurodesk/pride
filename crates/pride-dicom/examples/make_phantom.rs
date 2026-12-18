//! Deterministic asymmetric Classic MR DICOM phantom generator for offline replay & E2E verification.
//!
//! Generates an off-center brain-like ellipsoid with a bright asymmetric landmark sphere in the
//! `+L, +P, +S` octant and a dark opposite-octant cavity so left/right flips, anterior/posterior
//! flips, axis permutations, and coordinate shifts measurably displace the physical LPS centroid.

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use dicom::core::value::DataSetSequence;
use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
use dicom::dictionary_std::{tags, uids};
use dicom::object::{open_file, FileMetaTableBuilder, InMemDicomObject};
use pride_dicom::encode::{format_ds, QuantitativeRescale};
use pride_dicom::grid::{cross, dot, norm, NiftiVolume};
use pride_dicom::philips::{
    private_tag, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001, PHILIPS_MR_SCALE_INTERCEPT,
    PHILIPS_MR_SCALE_SLOPE,
};
use pride_dicom::{CLASSIC_MR_IMAGE_STORAGE, ENHANCED_MR_IMAGE_STORAGE};

fn read_trimmed_str(object: &InMemDicomObject, tag: Tag) -> Option<String> {
    let raw = object.element(tag).ok()?.to_str().ok()?;
    let trimmed = raw.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_fixed_floats<const N: usize>(object: &InMemDicomObject, tag: Tag) -> Option<[f64; N]> {
    let raw = read_trimmed_str(object, tag)?;
    let parts: Vec<&str> = raw.split('\\').collect();
    if parts.len() != N {
        return None;
    }
    let mut out = [0.0_f64; N];
    for (dst, part) in out.iter_mut().zip(parts) {
        let v: f64 = part.trim().parse().ok()?;
        if !v.is_finite() {
            return None;
        }
        *dst = v;
    }
    Some(out)
}

struct GenerateArgs {
    output_dir: PathBuf,
    series_description: String,
    study_uid: String,
    series_uid: String,
    frame_uid: String,
    dims: [usize; 3],
    spacing_mm: [f64; 3],
    origin_lps_mm: [f64; 3],
    enhanced_mr: bool,
    dwi: bool,
    qiba_msk: bool,
    qiba_msk_enhanced_rigid: bool,
}

fn parse_triple_usize(raw: &str) -> Result<[usize; 3], String> {
    let parts: Vec<&str> = raw.split('x').collect();
    if parts.len() != 3 {
        return Err(format!("expected NX x NY x NZ, got '{raw}'"));
    }
    let nx = parts[0].parse::<usize>().map_err(|e| e.to_string())?;
    let ny = parts[1].parse::<usize>().map_err(|e| e.to_string())?;
    let nz = parts[2].parse::<usize>().map_err(|e| e.to_string())?;
    if nx == 0 || ny == 0 || nz == 0 {
        return Err("all dimensions must be > 0".to_string());
    }
    Ok([nx, ny, nz])
}

fn parse_triple_f64(raw: &str, sep: char) -> Result<[f64; 3], String> {
    let parts: Vec<&str> = raw.split(sep).collect();
    if parts.len() != 3 {
        return Err(format!(
            "expected 3 numbers separated by '{sep}', got '{raw}'"
        ));
    }
    let a = parts[0].parse::<f64>().map_err(|e| e.to_string())?;
    let b = parts[1].parse::<f64>().map_err(|e| e.to_string())?;
    let c = parts[2].parse::<f64>().map_err(|e| e.to_string())?;
    if !a.is_finite() || !b.is_finite() || !c.is_finite() {
        return Err(format!("non-finite numeric triple '{raw}'"));
    }
    Ok([a, b, c])
}

fn put_str(obj: &mut InMemDicomObject, tag: dicom::core::Tag, vr: VR, val: impl Into<String>) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val.into())));
}

fn put_u16(obj: &mut InMemDicomObject, tag: dicom::core::Tag, val: u16) {
    obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
}

/// Validate a DICOM UID per DICOM PS3.5 Chapter 9 and ITU-T X.660 (`1..=64` ASCII digits and
/// dots, at least two non-empty numeric components without leading zeros on multi-digit
/// components, root arc in `0..=2`, and second arc in `0..=39` when root is `0` or `1`).
fn validate_dicom_uid(uid: &str, label: &str) -> Result<(), Box<dyn Error>> {
    if uid.is_empty() || uid.len() > 64 {
        return Err(format!(
            "invalid DICOM {label} '{uid}': length {} must be in 1..=64",
            uid.len()
        )
        .into());
    }
    let comps: Vec<&str> = uid.split('.').collect();
    if comps.len() < 2 {
        return Err(format!(
            "invalid DICOM {label} '{uid}': OID must have at least two components"
        )
        .into());
    }
    for comp in &comps {
        if comp.is_empty() || !comp.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid DICOM {label} '{uid}': empty or non-numeric component '{comp}'"
            )
            .into());
        }
        if comp.len() > 1 && comp.starts_with('0') {
            return Err(format!(
                "invalid DICOM {label} '{uid}': component '{comp}' has leading zero"
            )
            .into());
        }
    }
    let root: u8 = comps[0].parse().map_err(|_| {
        format!(
            "invalid DICOM {label} '{uid}': OID root arc '{}' must be 0, 1, or 2",
            comps[0]
        )
    })?;
    if root > 2 {
        return Err(format!(
            "invalid DICOM {label} '{uid}': OID root arc '{root}' must be 0, 1, or 2"
        )
        .into());
    }
    if root < 2 {
        let second: u8 = comps[1].parse().map_err(|_| {
            format!(
                "invalid DICOM {label} '{uid}': second arc '{}' must be in 0..=39 for root '{root}'",
                comps[1]
            )
        })?;
        if second > 39 {
            return Err(format!(
                "invalid DICOM {label} '{uid}': second arc '{second}' must be in 0..=39 for root '{root}'"
            )
            .into());
        }
    }
    Ok(())
}

fn generate_phantom(cfg: &GenerateArgs) -> Result<(), Box<dyn Error>> {
    let [nx, ny, nz] = cfg.dims;
    let [dx, dy, dz] = cfg.spacing_mm;
    if dx <= 0.0 || dy <= 0.0 || dz <= 0.0 {
        return Err("spacing values must be positive".into());
    }
    let rows_u16 = u16::try_from(ny).map_err(|_| "rows exceed u16::MAX")?;
    let cols_u16 = u16::try_from(nx).map_err(|_| "columns exceed u16::MAX")?;
    validate_dicom_uid(&cfg.study_uid, "StudyInstanceUID")?;
    validate_dicom_uid(&cfg.series_uid, "SeriesInstanceUID")?;
    validate_dicom_uid(&cfg.frame_uid, "FrameOfReferenceUID")?;
    let max_sop_suffix = if cfg.enhanced_mr { 1 } else { nz };
    validate_dicom_uid(
        &format!("{}.{}", cfg.series_uid, max_sop_suffix),
        "SOPInstanceUID",
    )?;

    fs::create_dir_all(&cfg.output_dir)?;

    // Multi-compartment asymmetric brain-like phantom:
    // - Off-center cerebrum ellipsoid (cortical GM shell + inner WM core)
    // - Bilateral asymmetric dark CSF ventricles inside the WM core
    // - Inferior-posterior cerebellum/brainstem lobe (creates strong S/I & A/P asymmetry)
    // - Bright asymmetric landmark sphere in the +L, +P, +S octant
    // Any L/R, A/P, or S/I flip, axis permutation, or shift measurably moves the LPS centroid.
    let cx_ell = 0.54 * (nx as f64 - 1.0);
    let cy_ell = 0.47 * (ny as f64 - 1.0);
    let cz_ell = 0.56 * (nz as f64 - 1.0);
    let rx = (0.34 * nx as f64).max(2.0);
    let ry = (0.40 * ny as f64).max(2.0);
    let rz = (0.34 * nz as f64).max(2.0);

    // Cerebellum / brainstem inferior-posterior lobe
    let cb_x = 0.52 * (nx as f64 - 1.0);
    let cb_y = 0.65 * (ny as f64 - 1.0);
    let cb_z = 0.25 * (nz as f64 - 1.0);
    let cb_rx = (0.24 * nx as f64).max(1.5);
    let cb_ry = (0.18 * ny as f64).max(1.5);
    let cb_rz = (0.16 * nz as f64).max(1.5);

    // Bilateral dark lateral ventricles (slightly asymmetric left vs right)
    let vl_x = 0.43 * (nx as f64 - 1.0);
    let vr_x = 0.62 * (nx as f64 - 1.0);
    let v_y = 0.48 * (ny as f64 - 1.0);
    let v_z = 0.57 * (nz as f64 - 1.0);
    let v_rx = (0.06 * nx as f64).max(1.0);
    let v_ry = (0.16 * ny as f64).max(1.2);
    let v_rz = (0.09 * nz as f64).max(1.0);

    // Bright asymmetric landmark in the +L, +P, +S octant
    let lx = 0.69 * (nx as f64 - 1.0);
    let ly = 0.66 * (ny as f64 - 1.0);
    let lz = 0.68 * (nz as f64 - 1.0);
    let lrad = (0.12 * (nx.min(ny).min(nz) as f64)).max(1.5);

    let mut weight_sum = 0.0_f64;
    let mut centroid_num = [0.0_f64; 3];
    let mut nonzero_voxels = 0usize;

    let pixel_spacing_str = format!("{}\\{}", format_ds(dy), format_ds(dx));
    let slice_thickness_str = format_ds(dz);
    let mut enhanced_pixels: Vec<u16> = if cfg.enhanced_mr {
        Vec::with_capacity(nx * ny * nz)
    } else {
        Vec::new()
    };
    let mut enhanced_per_frame: Vec<InMemDicomObject> = if cfg.enhanced_mr {
        Vec::with_capacity(nz)
    } else {
        Vec::new()
    };

    for k in 0..nz {
        let mut pixels = Vec::with_capacity(nx * ny);
        let z_lps = cfg.origin_lps_mm[2] + (k as f64) * dz;
        for r in 0..ny {
            let y_lps = cfg.origin_lps_mm[1] + (r as f64) * dy;
            for c in 0..nx {
                let x_lps = cfg.origin_lps_mm[0] + (c as f64) * dx;

                let ex = (c as f64 - cx_ell) / rx;
                let ey = (r as f64 - cy_ell) / ry;
                let ez = (k as f64 - cz_ell) / rz;
                let ell_r2 = ex * ex + ey * ey + ez * ez;

                let cbx = (c as f64 - cb_x) / cb_rx;
                let cby = (r as f64 - cb_y) / cb_ry;
                let cbz = (k as f64 - cb_z) / cb_rz;
                let cb_r2 = cbx * cbx + cby * cby + cbz * cbz;

                let in_left_vent = ((c as f64 - vl_x) / v_rx).powi(2)
                    + ((r as f64 - v_y) / v_ry).powi(2)
                    + ((k as f64 - v_z) / v_rz).powi(2)
                    <= 1.0;
                let in_right_vent = ((c as f64 - vr_x) / v_rx).powi(2)
                    + ((r as f64 - v_y) / v_ry).powi(2)
                    + ((k as f64 - v_z) / v_rz).powi(2)
                    <= 1.0;

                let ldx = c as f64 - lx;
                let ldy = r as f64 - ly;
                let ldz = k as f64 - lz;
                let landmark_r2 = ldx * ldx + ldy * ldy + ldz * ldz;

                let val: u16 = if landmark_r2 <= lrad * lrad {
                    // Distinct +55% bright landmark in +L,+P,+S octant (top ~3.4% of nonzero voxels)
                    1400
                } else if in_left_vent || in_right_vent {
                    120
                } else if ell_r2 <= 0.56 {
                    // Inner white matter core
                    900
                } else if ell_r2 <= 0.88 {
                    // Cortical gray matter ribbon
                    580
                } else if ell_r2 <= 1.0 {
                    // Subarachnoid CSF rim
                    180
                } else if cb_r2 <= 1.0 {
                    // Cerebellum / brainstem
                    650
                } else {
                    0
                };
                if val > 0 {
                    nonzero_voxels += 1;
                    let w = f64::from(val);
                    weight_sum += w;
                    centroid_num[0] += w * x_lps;
                    centroid_num[1] += w * y_lps;
                    centroid_num[2] += w * z_lps;
                }
                pixels.push(val);
            }
        }

        if cfg.enhanced_mr {
            enhanced_pixels.extend_from_slice(&pixels);
            let mut pf = InMemDicomObject::new_empty();
            let mut pos_item = InMemDicomObject::new_empty();
            put_str(
                &mut pos_item,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!(
                    "{}\\{}\\{}",
                    format_ds(cfg.origin_lps_mm[0]),
                    format_ds(cfg.origin_lps_mm[1]),
                    format_ds(z_lps)
                ),
            );
            pf.put_element(DataElement::new(
                tags::PLANE_POSITION_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![pos_item]),
            ));
            let mut fc_item = InMemDicomObject::new_empty();
            put_str(&mut fc_item, tags::STACK_ID, VR::SH, "1");
            fc_item.put_element(DataElement::new(
                tags::IN_STACK_POSITION_NUMBER,
                VR::UL,
                PrimitiveValue::from((k + 1) as u32),
            ));
            fc_item.put_element(DataElement::new(
                tags::TEMPORAL_POSITION_INDEX,
                VR::UL,
                PrimitiveValue::from(1_u32),
            ));
            pf.put_element(DataElement::new(
                tags::FRAME_CONTENT_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![fc_item]),
            ));
            enhanced_per_frame.push(pf);
            continue;
        }

        let sop_uid = format!("{}.{}", cfg.series_uid, k + 1);
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &cfg.study_uid);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &cfg.series_uid);
        put_str(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            &cfg.frame_uid,
        );
        put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PHANTOM_01");
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "PHANTOM^ASYMMETRIC");
        put_str(&mut obj, tags::PATIENT_BIRTH_DATE, VR::DA, "");
        put_str(&mut obj, tags::PATIENT_SEX, VR::CS, "O");
        put_str(&mut obj, tags::PATIENT_POSITION, VR::CS, "HFS");
        put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20260101");
        put_str(&mut obj, tags::STUDY_TIME, VR::TM, "120000");
        put_str(&mut obj, tags::STUDY_ID, VR::SH, "PHANTOM01");
        put_str(&mut obj, tags::ACCESSION_NUMBER, VR::SH, "");
        put_str(&mut obj, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
        put_str(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
        );
        put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
        put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
        put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
        put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
        put_str(&mut obj, tags::REPETITION_TIME, VR::DS, "8.0");
        put_str(&mut obj, tags::ECHO_TIME, VR::DS, "3.7");
        put_str(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1");
        put_str(
            &mut obj,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            &cfg.series_description,
        );
        put_str(
            &mut obj,
            tags::PROTOCOL_NAME,
            VR::LO,
            &cfg.series_description,
        );
        put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "1");
        put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, (k + 1).to_string());
        put_str(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            format!(
                "{}\\{}\\{}",
                format_ds(cfg.origin_lps_mm[0]),
                format_ds(cfg.origin_lps_mm[1]),
                format_ds(z_lps)
            ),
        );
        put_str(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put_str(&mut obj, tags::SLICE_LOCATION, VR::DS, format_ds(z_lps));
        put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, &pixel_spacing_str);
        put_str(
            &mut obj,
            tags::SLICE_THICKNESS,
            VR::DS,
            &slice_thickness_str,
        );
        put_str(
            &mut obj,
            tags::SPACING_BETWEEN_SLICES,
            VR::DS,
            &slice_thickness_str,
        );
        put_u16(&mut obj, tags::ROWS, rows_u16);
        put_u16(&mut obj, tags::COLUMNS, cols_u16);
        put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
        put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
        put_u16(&mut obj, tags::BITS_STORED, 16);
        put_u16(&mut obj, tags::HIGH_BIT, 15);
        put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
        put_str(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");
        put_str(&mut obj, tags::RESCALE_TYPE, VR::LO, "US");
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "600");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "1200");
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(pixels.into()),
        ));

        let out_path = cfg.output_dir.join(format!("IM_{:04}.dcm", k + 1));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(&sop_uid),
        )?
        .write_to_file(&out_path)?;
    }

    if cfg.enhanced_mr {
        let sop_uid = format!("{}.1", cfg.series_uid);
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &cfg.study_uid);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &cfg.series_uid);
        put_str(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            &cfg.frame_uid,
        );
        put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PHANTOM_01");
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "PHANTOM^ASYMMETRIC");
        put_str(&mut obj, tags::PATIENT_BIRTH_DATE, VR::DA, "");
        put_str(&mut obj, tags::PATIENT_SEX, VR::CS, "O");
        put_str(&mut obj, tags::PATIENT_POSITION, VR::CS, "HFS");
        put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20260101");
        put_str(&mut obj, tags::STUDY_TIME, VR::TM, "120000");
        put_str(&mut obj, tags::STUDY_ID, VR::SH, "PHANTOM01");
        put_str(&mut obj, tags::ACCESSION_NUMBER, VR::SH, "");
        put_str(&mut obj, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
        put_str(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\NONE",
        );
        put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
        put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
        put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
        put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
        put_str(
            &mut obj,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            &cfg.series_description,
        );
        put_str(
            &mut obj,
            tags::PROTOCOL_NAME,
            VR::LO,
            &cfg.series_description,
        );
        put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "1");
        put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1");
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, nz.to_string());
        put_u16(&mut obj, tags::ROWS, rows_u16);
        put_u16(&mut obj, tags::COLUMNS, cols_u16);
        put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
        put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
        put_u16(&mut obj, tags::BITS_STORED, 16);
        put_u16(&mut obj, tags::HIGH_BIT, 15);
        put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
        put_str(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );

        let mut shared = InMemDicomObject::new_empty();
        let mut ori_item = InMemDicomObject::new_empty();
        put_str(
            &mut ori_item,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        shared.put_element(DataElement::new(
            tags::PLANE_ORIENTATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![ori_item]),
        ));
        let mut pm_item = InMemDicomObject::new_empty();
        put_str(
            &mut pm_item,
            tags::PIXEL_SPACING,
            VR::DS,
            &pixel_spacing_str,
        );
        put_str(
            &mut pm_item,
            tags::SLICE_THICKNESS,
            VR::DS,
            &slice_thickness_str,
        );
        put_str(
            &mut pm_item,
            tags::SPACING_BETWEEN_SLICES,
            VR::DS,
            &slice_thickness_str,
        );
        shared.put_element(DataElement::new(
            tags::PIXEL_MEASURES_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![pm_item]),
        ));
        let mut echo_item = InMemDicomObject::new_empty();
        echo_item.put_element(DataElement::new(
            tags::EFFECTIVE_ECHO_TIME,
            VR::FD,
            PrimitiveValue::from(3.7_f64),
        ));
        shared.put_element(DataElement::new(
            tags::MR_ECHO_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![echo_item]),
        ));
        let mut timing_item = InMemDicomObject::new_empty();
        timing_item.put_element(DataElement::new(
            tags::REPETITION_TIME,
            VR::FD,
            PrimitiveValue::from(8.0_f64),
        ));
        put_u16(&mut timing_item, tags::ECHO_TRAIN_LENGTH, 1);
        shared.put_element(DataElement::new(
            tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![timing_item]),
        ));
        let mut xform_item = InMemDicomObject::new_empty();
        put_str(&mut xform_item, tags::RESCALE_SLOPE, VR::DS, "1");
        put_str(&mut xform_item, tags::RESCALE_INTERCEPT, VR::DS, "0");
        put_str(&mut xform_item, tags::RESCALE_TYPE, VR::LO, "US");
        shared.put_element(DataElement::new(
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![xform_item]),
        ));
        obj.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![shared]),
        ));
        obj.put_element(DataElement::new(
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(enhanced_per_frame),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(enhanced_pixels.into()),
        ));

        let out_path = cfg.output_dir.join("ENHANCED_0001.dcm");
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(&sop_uid),
        )?
        .write_to_file(&out_path)?;
    }

    let centroid = if weight_sum > 0.0 {
        [
            centroid_num[0] / weight_sum,
            centroid_num[1] / weight_sum,
            centroid_num[2] / weight_sum,
        ]
    } else {
        [0.0, 0.0, 0.0]
    };

    let summary = serde_json::json!({
        "output_dir": cfg.output_dir,
        "dims": cfg.dims,
        "spacing_mm": cfg.spacing_mm,
        "origin_lps_mm": cfg.origin_lps_mm,
        "nonzero_voxels": nonzero_voxels,
        "centroid_lps_mm": centroid,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn generate_dwi_phantom(cfg: &GenerateArgs) -> Result<(), Box<dyn Error>> {
    let [nx, ny, nz] = cfg.dims;
    let [dx, dy, dz] = cfg.spacing_mm;
    if dx <= 0.0 || dy <= 0.0 || dz <= 0.0 {
        return Err("spacing values must be positive".into());
    }
    let rows_u16 = u16::try_from(ny).map_err(|_| "rows exceed u16::MAX")?;
    let cols_u16 = u16::try_from(nx).map_err(|_| "columns exceed u16::MAX")?;
    validate_dicom_uid(&cfg.study_uid, "StudyInstanceUID")?;
    validate_dicom_uid(&cfg.series_uid, "SeriesInstanceUID")?;
    validate_dicom_uid(&cfg.frame_uid, "FrameOfReferenceUID")?;
    validate_dicom_uid(&format!("{}.8.{nz}", cfg.series_uid), "SOPInstanceUID")?;

    fs::create_dir_all(&cfg.output_dir)?;

    let s = std::f64::consts::FRAC_1_SQRT_2;
    let directions: [(f64, [f64; 3]); 8] = [
        (0.0, [0.0, 0.0, 0.0]),
        (0.0, [0.0, 0.0, 0.0]),
        (1000.0, [1.0, 0.0, 0.0]),
        (1000.0, [0.0, 1.0, 0.0]),
        (1000.0, [0.0, 0.0, 1.0]),
        (1000.0, [s, s, 0.0]),
        (1000.0, [s, 0.0, s]),
        (1000.0, [0.0, s, s]),
    ];

    let cx = 0.5 * (nx as f64 - 1.0);
    let cy = 0.5 * (ny as f64 - 1.0);
    let cz = 0.5 * (nz as f64 - 1.0);
    let rx = (0.38 * nx as f64).max(2.0);
    let ry = (0.42 * ny as f64).max(2.0);
    let rz = (0.38 * nz as f64).max(2.0);

    let pixel_spacing_str = format!("{}\\{}", format_ds(dy), format_ds(dx));
    let slice_thickness_str = format_ds(dz);
    let mut inst = 1usize;

    for (t, &(bval, grad)) in directions.iter().enumerate() {
        for k in 0..nz {
            let z_lps = cfg.origin_lps_mm[2] + (k as f64) * dz;
            let mut pixels = Vec::with_capacity(nx * ny);
            for r in 0..ny {
                for c in 0..nx {
                    let ex = (c as f64 - cx) / rx;
                    let ey = (r as f64 - cy) / ry;
                    let ez = (k as f64 - cz) / rz;
                    let r2 = ex * ex + ey * ey + ez * ez;
                    let val: u16 = if r2 <= 1.0 {
                        let s0 = if r2 <= 0.55 { 1200.0 } else { 850.0 };
                        let (d_xx, d_yy, d_zz, d_xy, d_xz, d_yz) = if ex >= 0.0 {
                            (1.6e-3, 0.5e-3, 0.6e-3, 0.25e-3, -0.15e-3, 0.1e-3)
                        } else if ey >= 0.0 {
                            (0.5e-3, 1.5e-3, 0.6e-3, -0.2e-3, 0.1e-3, 0.25e-3)
                        } else {
                            (0.6e-3, 0.5e-3, 1.7e-3, 0.1e-3, 0.25e-3, -0.2e-3)
                        };
                        let adc = d_xx * grad[0] * grad[0]
                            + d_yy * grad[1] * grad[1]
                            + d_zz * grad[2] * grad[2]
                            + 2.0 * d_xy * grad[0] * grad[1]
                            + 2.0 * d_xz * grad[0] * grad[2]
                            + 2.0 * d_yz * grad[1] * grad[2];
                        let atten = (-bval * adc).exp();
                        let hash = ((c as u64).wrapping_mul(73856093)
                            ^ (r as u64).wrapping_mul(19349663)
                            ^ (k as u64).wrapping_mul(83492791)
                            ^ ((t + 1) as u64).wrapping_mul(2654435761))
                            % 25;
                        let noise = (hash as f64) - 12.0;
                        (s0 * atten + noise).clamp(20.0, 4000.0).round() as u16
                    } else {
                        0
                    };
                    pixels.push(val);
                }
            }

            let sop_uid = format!("{}.{}.{}", cfg.series_uid, t + 1, k + 1);
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &cfg.study_uid);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &cfg.series_uid);
            put_str(
                &mut obj,
                tags::FRAME_OF_REFERENCE_UID,
                VR::UI,
                &cfg.frame_uid,
            );
            put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
            put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PHANTOM_DWI");
            put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "PHANTOM^DWI");
            put_str(&mut obj, tags::PATIENT_BIRTH_DATE, VR::DA, "");
            put_str(&mut obj, tags::PATIENT_SEX, VR::CS, "O");
            put_str(&mut obj, tags::PATIENT_POSITION, VR::CS, "HFS");
            put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20260101");
            put_str(&mut obj, tags::STUDY_TIME, VR::TM, "120000");
            put_str(&mut obj, tags::STUDY_ID, VR::SH, "PHANTOMDWI");
            put_str(&mut obj, tags::ACCESSION_NUMBER, VR::SH, "");
            put_str(&mut obj, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
            put_str(&mut obj, tags::MANUFACTURER, VR::LO, "Philips");
            put_str(
                &mut obj,
                tags::IMAGE_TYPE,
                VR::CS,
                "ORIGINAL\\PRIMARY\\DIFFUSION",
            );
            put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "EP");
            put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SK");
            put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
            put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "2D");
            put_str(&mut obj, tags::REPETITION_TIME, VR::DS, "4500");
            put_str(&mut obj, tags::ECHO_TIME, VR::DS, "82");
            put_str(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1");
            put_str(
                &mut obj,
                tags::SERIES_DESCRIPTION,
                VR::LO,
                &cfg.series_description,
            );
            put_str(
                &mut obj,
                tags::PROTOCOL_NAME,
                VR::LO,
                &cfg.series_description,
            );
            put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "1");
            put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, inst.to_string());
            put_str(
                &mut obj,
                tags::TEMPORAL_POSITION_IDENTIFIER,
                VR::IS,
                (t + 1).to_string(),
            );
            put_str(
                &mut obj,
                tags::NUMBER_OF_TEMPORAL_POSITIONS,
                VR::IS,
                directions.len().to_string(),
            );
            put_str(
                &mut obj,
                tags::ACQUISITION_NUMBER,
                VR::IS,
                (t + 1).to_string(),
            );
            obj.put_element(DataElement::new(
                tags::DIFFUSION_B_VALUE,
                VR::FD,
                PrimitiveValue::from(bval),
            ));
            put_str(
                &mut obj,
                tags::DIFFUSION_DIRECTIONALITY,
                VR::CS,
                if bval == 0.0 { "NONE" } else { "DIRECTIONAL" },
            );
            obj.put_element(DataElement::new(
                tags::DIFFUSION_GRADIENT_ORIENTATION,
                VR::FD,
                PrimitiveValue::F64(grad.to_vec().into()),
            ));
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!(
                    "{}\\{}\\{}",
                    format_ds(cfg.origin_lps_mm[0]),
                    format_ds(cfg.origin_lps_mm[1]),
                    format_ds(z_lps)
                ),
            );
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(&mut obj, tags::SLICE_LOCATION, VR::DS, format_ds(z_lps));
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, &pixel_spacing_str);
            put_str(
                &mut obj,
                tags::SLICE_THICKNESS,
                VR::DS,
                &slice_thickness_str,
            );
            put_str(
                &mut obj,
                tags::SPACING_BETWEEN_SLICES,
                VR::DS,
                &slice_thickness_str,
            );
            put_u16(&mut obj, tags::ROWS, rows_u16);
            put_u16(&mut obj, tags::COLUMNS, cols_u16);
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
            put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");
            put_str(&mut obj, tags::RESCALE_TYPE, VR::LO, "US");
            put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "600");
            put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "1200");
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));

            let out_path = cfg.output_dir.join(format!("IM_{inst:04}.dcm"));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop_uid),
            )?
            .write_to_file(&out_path)?;
            inst += 1;
        }
    }

    println!(
        "Generated 4D DWI Classic MR phantom ({} volumes x {} slices = {} files, {}x{}x{}, spacing={}x{}x{} mm) in {}",
        directions.len(),
        nz,
        directions.len() * nz,
        nx,
        ny,
        nz,
        dx,
        dy,
        dz,
        cfg.output_dir.display()
    );
    Ok(())
}

/// Evaluate a deterministic synthetic sagittal knee qDESS intensity (0..1000) at normalized
/// coordinates `u` (A->P column fraction in `[0, 1]`) and `v` (S->I row fraction in `[0, 1]`).
///
/// Models a realistic sagittal knee silhouette (dark fat-suppressed distal femur, proximal tibia,
/// and patella marrow + cortical rim surrounded by bright articular cartilage ribbons, meniscal
/// wedges, Hoffa's fat pad, and muscle) so real DOSMA `goyal_sagittal` U-Net weights predict
/// deterministic non-empty cartilage ROIs.
fn synthetic_sagittal_knee_dess_signal(u: f64, v: f64) -> f64 {
    // Soft tissue leg silhouette (anterior-to-posterior band tapering slightly at joint).
    let ant_edge = 0.16 + 0.04 * ((v - 0.45) * std::f64::consts::PI).cos().max(0.0);
    let post_edge = 0.84 - 0.03 * ((v - 0.50) * std::f64::consts::PI).cos().max(0.0);
    if u < ant_edge || u > post_edge {
        return 8.0;
    }

    // Distal femur shaft + rounded posterior femoral condyle.
    let femur_shaft = v <= 0.44 && (0.37..=0.61).contains(&u);
    let fc_du = (u - 0.52) / 0.145;
    let fc_dv = (v - 0.455) / 0.115;
    let fc_r2 = fc_du * fc_du + fc_dv * fc_dv;
    let in_femur_bone = femur_shaft || fc_r2 <= 1.0;

    // Proximal tibia shaft + flat tibial plateau.
    let tibia_shaft = v >= 0.635 && (0.39..=0.60).contains(&u);
    let tp_du = (u - 0.50) / 0.145;
    let tp_dv = (v - 0.635) / 0.055;
    let tp_r2 = tp_du * tp_du + tp_dv * tp_dv;
    let in_tibia_bone = tibia_shaft || (tp_r2 <= 1.0 && v >= 0.59);

    // Patella anterior to femoral trochlea.
    let pat_du = (u - 0.255) / 0.045;
    let pat_dv = (v - 0.37) / 0.085;
    let pat_r2 = pat_du * pat_du + pat_dv * pat_dv;
    let in_patella_bone = pat_r2 <= 1.0;

    // Bright articular cartilage ribbons hugging bone surfaces.
    let in_femoral_cartilage =
        !in_femur_bone && (1.0 < fc_r2 && fc_r2 <= 1.32) && v >= 0.36 && u >= 0.34;
    let in_tibial_cartilage =
        !in_tibia_bone && (0.562..=0.592).contains(&v) && (0.37..=0.63).contains(&u);
    let in_patellar_cartilage = !in_patella_bone
        && (1.0 < pat_r2 && pat_r2 <= 1.55)
        && u >= 0.275
        && (0.29..=0.45).contains(&v);

    // Dark cortical bone rim right inside marrow boundary.
    let femur_cortex =
        (femur_shaft && (u < 0.388 || u > 0.592)) || ((0.84..=1.0).contains(&fc_r2) && v >= 0.35);
    let tibia_cortex = (tibia_shaft && (u < 0.408 || u > 0.582))
        || (tp_r2 <= 1.0 && (v <= 0.605 || tp_r2 >= 0.82));
    let patella_cortex = (0.72..=1.0).contains(&pat_r2);

    // Dark meniscal wedges at anterior and posterior joint line.
    let ant_meniscus = (0.545..=0.585).contains(&v) && (0.34..=0.41).contains(&u);
    let post_meniscus = (0.545..=0.585).contains(&v) && (0.59..=0.67).contains(&u);

    if in_femoral_cartilage || in_tibial_cartilage || in_patellar_cartilage {
        780.0
    } else if femur_cortex || tibia_cortex || patella_cortex {
        28.0
    } else if in_femur_bone || in_tibia_bone || in_patella_bone {
        75.0
    } else if ant_meniscus || post_meniscus {
        35.0
    } else if u < 0.35 && (0.45..=0.62).contains(&v) {
        // Hoffa's infrapatellar fat pad
        360.0
    } else if u < ant_edge + 0.045 || u > post_edge - 0.045 {
        // Subcutaneous fat rim
        310.0
    } else {
        // Surrounding muscle / soft tissue
        220.0
    }
}

#[allow(clippy::too_many_arguments)]
fn write_philips_sagittal_slice(
    path: &Path,
    study_uid: &str,
    series_uid: &str,
    series_desc: &str,
    series_number: u32,
    frame_uid: &str,
    sop_uid: &str,
    instance_number: u32,
    nx: usize,
    ny: usize,
    pixel_spacing_mm: f64,
    ipp_lps: [f64; 3],
    slice_thickness_mm: f64,
    trigger_time_ms: Option<f64>,
    echo_time_ms: f64,
    scale_slope: f64,
    pixels: Vec<u16>,
) -> Result<(), Box<dyn Error>> {
    let rows_u16 = u16::try_from(ny).map_err(|_| "rows exceed u16::MAX")?;
    let cols_u16 = u16::try_from(nx).map_err(|_| "columns exceed u16::MAX")?;
    let mut obj = InMemDicomObject::new_empty();
    put_str(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        CLASSIC_MR_IMAGE_STORAGE,
    );
    put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, frame_uid);
    put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
    put_str(&mut obj, tags::MANUFACTURER, VR::LO, "Philips");
    put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PHANTOM_QIBA_KNEE");
    put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "PHANTOM^KNEE^QIBA");
    put_str(&mut obj, tags::PATIENT_BIRTH_DATE, VR::DA, "");
    put_str(&mut obj, tags::PATIENT_SEX, VR::CS, "O");
    put_str(&mut obj, tags::PATIENT_POSITION, VR::CS, "FFS");
    put_str(&mut obj, tags::IMAGE_LATERALITY, VR::CS, "R");
    put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20260101");
    put_str(&mut obj, tags::STUDY_TIME, VR::TM, "120000");
    put_str(&mut obj, tags::STUDY_ID, VR::SH, "QIBAKNEE");
    put_str(&mut obj, tags::ACCESSION_NUMBER, VR::SH, "");
    put_str(&mut obj, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
    put_str(
        &mut obj,
        tags::IMAGE_TYPE,
        VR::CS,
        "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
    );
    put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
    put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
    put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
    put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
    put_str(&mut obj, tags::REPETITION_TIME, VR::DS, "18.0");
    put_str(&mut obj, tags::ECHO_TIME, VR::DS, format_ds(echo_time_ms));
    put_str(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1");
    if let Some(tt) = trigger_time_ms {
        put_str(&mut obj, tags::TRIGGER_TIME, VR::DS, format_ds(tt));
    }
    put_str(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, series_desc);
    put_str(&mut obj, tags::PROTOCOL_NAME, VR::LO, series_desc);
    put_str(
        &mut obj,
        tags::SERIES_NUMBER,
        VR::IS,
        series_number.to_string(),
    );
    put_str(
        &mut obj,
        tags::INSTANCE_NUMBER,
        VR::IS,
        instance_number.to_string(),
    );
    put_str(
        &mut obj,
        tags::IMAGE_POSITION_PATIENT,
        VR::DS,
        format!(
            "{}\\{}\\{}",
            format_ds(ipp_lps[0]),
            format_ds(ipp_lps[1]),
            format_ds(ipp_lps[2])
        ),
    );
    // Canonical sagittal IOP: col = A->P (0, 1, 0), row = S->I (0, 0, -1), normal = L->R (-1, 0, 0).
    put_str(
        &mut obj,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        "0\\1\\0\\0\\0\\-1",
    );
    put_str(
        &mut obj,
        tags::SLICE_LOCATION,
        VR::DS,
        format_ds(ipp_lps[0]),
    );
    let ps = format!(
        "{}\\{}",
        format_ds(pixel_spacing_mm),
        format_ds(pixel_spacing_mm)
    );
    put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, &ps);
    let st = format_ds(slice_thickness_mm);
    put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, &st);
    put_str(&mut obj, tags::SPACING_BETWEEN_SLICES, VR::DS, &st);
    put_u16(&mut obj, tags::ROWS, rows_u16);
    put_u16(&mut obj, tags::COLUMNS, cols_u16);
    put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
    put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
    put_u16(&mut obj, tags::BITS_STORED, 16);
    put_u16(&mut obj, tags::HIGH_BIT, 15);
    put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
    put_str(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");
    put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
    put_str(&mut obj, tags::RESCALE_TYPE, VR::LO, "US");
    put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "450");
    put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "900");
    // Philips private FP scaling (`FP = (SV * RS + RI) / (RS * SS)`).
    put_str(
        &mut obj,
        Tag(PHILIPS_MR_GROUP, 0x0010),
        VR::LO,
        PHILIPS_MR_IMAGING_DD_001,
    );
    put_str(
        &mut obj,
        Tag(
            PHILIPS_MR_GROUP,
            0x1000 | u16::from(PHILIPS_MR_SCALE_INTERCEPT),
        ),
        VR::DS,
        "0",
    );
    put_str(
        &mut obj,
        Tag(PHILIPS_MR_GROUP, 0x1000 | u16::from(PHILIPS_MR_SCALE_SLOPE)),
        VR::DS,
        format_ds(scale_slope),
    );
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::U16(pixels.into()),
    ));
    obj.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
            .media_storage_sop_instance_uid(sop_uid),
    )?
    .write_to_file(path)?;
    Ok(())
}

fn in_synthetic_knee_joint_zone(u: f64, v: f64) -> bool {
    (0.22..=0.72).contains(&u) && (0.26..=0.64).contains(&v)
}

fn generate_qiba_msk_phantom(cfg: &GenerateArgs) -> Result<(), Box<dyn Error>> {
    let dess_nx = 128usize;
    let dess_ny = 128usize;
    let dess_nz = 4usize;
    let dess_px_mm = 1.25_f64; // 160 mm FOV
    let dess_dz_mm = 1.5_f64;

    let mapss_nx = 64usize;
    let mapss_ny = 64usize;
    let mapss_nz = 2usize;
    let mapss_px_mm = 2.5_f64; // matching 160 mm FOV
    let mapss_dz_mm = 3.0_f64; // matching 6 mm slab thickness

    let dess_uid = format!("{}.10", cfg.series_uid);
    let t1rho_uid = format!("{}.20", cfg.series_uid);
    let t2_uid = format!("{}.30", cfg.series_uid);

    // Validate every base and derived DICOM UID per PS3.5 Chapter 9 before writing any files.
    validate_dicom_uid(&cfg.study_uid, "StudyInstanceUID")?;
    validate_dicom_uid(&cfg.frame_uid, "FrameOfReferenceUID")?;
    validate_dicom_uid(&cfg.series_uid, "SeriesInstanceUID base")?;
    validate_dicom_uid(&dess_uid, "DESS SeriesInstanceUID")?;
    validate_dicom_uid(&t1rho_uid, "MAPSS T1rho SeriesInstanceUID")?;
    validate_dicom_uid(&t2_uid, "MAPSS T2 SeriesInstanceUID")?;
    for (label, base_uid, max_c, max_s) in [
        ("DESS SOPInstanceUID", &dess_uid, 2usize, dess_nz),
        ("MAPSS T1rho SOPInstanceUID", &t1rho_uid, 4usize, mapss_nz),
        ("MAPSS T2 SOPInstanceUID", &t2_uid, 4usize, mapss_nz),
    ] {
        validate_dicom_uid(&format!("{base_uid}.{max_c}.{}", max_s - 1), label)?;
    }

    fs::create_dir_all(&cfg.output_dir)?;

    // 1. 2-echo Philips 3D qDESS sagittal series.
    let mut inst = 1_u32;
    for (ei, &(te_ms, echo_scale, ss)) in [(7.5_f64, 1.0_f64, 2.0_f64), (42.5, 0.55, 1.5)]
        .iter()
        .enumerate()
    {
        for k in 0..dess_nz {
            let x_lps = 2.25 - (k as f64) * dess_dz_mm;
            let mut pixels = Vec::with_capacity(dess_nx * dess_ny);
            for r in 0..dess_ny {
                let v = (r as f64 + 0.5) / (dess_ny as f64);
                for c in 0..dess_nx {
                    let u = (c as f64 + 0.5) / (dess_nx as f64);
                    let fp = synthetic_sagittal_knee_dess_signal(u, v) * echo_scale;
                    pixels.push((fp * ss).clamp(0.0, 65000.0).round() as u16);
                }
            }
            write_philips_sagittal_slice(
                &cfg.output_dir.join(format!("dess_e{ei}_s{k:02}.dcm")),
                &cfg.study_uid,
                &dess_uid,
                "3D_qDESS_sag",
                1,
                &cfg.frame_uid,
                &format!("{dess_uid}.{}.{k}", ei + 1),
                inst,
                dess_nx,
                dess_ny,
                dess_px_mm,
                [x_lps, -80.0, 80.0],
                dess_dz_mm,
                None,
                te_ms,
                ss,
                pixels,
            )?;
            inst += 1;
        }
    }

    // 2. 4-TSL Philips MAPSS T1rho sagittal series.
    //    - Spatially localized: 42.0 ms inside the knee joint zone, 110.0 ms outside, so a
    //      displaced cartilage mask visibly shifts the fitted relaxation time.
    //    - Non-monotonic Philips ScaleSlope (1.0 -> 3.0 -> 1.5 -> 4.0) so skipping private FP
    //      decoding breaks mono-exponential decay and fails both R^2 and mean-ms checks.
    let mut t1rho_inst = 1_u32;
    for (ti, &(tsl_ms, ss)) in [(0.0_f64, 1.0_f64), (10.0, 3.0), (40.0, 1.5), (80.0, 4.0)]
        .iter()
        .enumerate()
    {
        for k in 0..mapss_nz {
            let x_lps = 1.5 - (k as f64) * mapss_dz_mm;
            let mut pixels = Vec::with_capacity(mapss_nx * mapss_ny);
            for r in 0..mapss_ny {
                let v = (r as f64 + 0.5) / (mapss_ny as f64);
                for c in 0..mapss_nx {
                    let u = (c as f64 + 0.5) / (mapss_nx as f64);
                    let base = synthetic_sagittal_knee_dess_signal(u, v).max(120.0);
                    let t1rho_ms = if in_synthetic_knee_joint_zone(u, v) {
                        42.0_f64
                    } else {
                        110.0_f64
                    };
                    let fp = (base + 200.0) * (-tsl_ms / t1rho_ms).exp();
                    pixels.push((fp * ss).clamp(1.0, 65000.0).round() as u16);
                }
            }
            write_philips_sagittal_slice(
                &cfg.output_dir.join(format!("t1rho_c{ti}_s{k:02}.dcm")),
                &cfg.study_uid,
                &t1rho_uid,
                "MAPSS_T1rho_sag",
                2,
                &cfg.frame_uid,
                &format!("{t1rho_uid}.{}.{k}", ti + 1),
                t1rho_inst,
                mapss_nx,
                mapss_ny,
                mapss_px_mm,
                [x_lps, -79.375, 79.375],
                mapss_dz_mm,
                Some(tsl_ms),
                6.0,
                ss,
                pixels,
            )?;
            t1rho_inst += 1;
        }
    }

    // 3. 4-TE Philips MAPSS T2 sagittal series (32.0 ms inside joint zone, 95.0 ms outside;
    //    non-monotonic ScaleSlope 1.0 -> 3.0 -> 1.5 -> 4.0).
    let mut t2_inst = 1_u32;
    for (ti, &(te_ms, ss)) in [(0.0_f64, 1.0_f64), (12.0, 3.0), (24.0, 1.5), (48.0, 4.0)]
        .iter()
        .enumerate()
    {
        for k in 0..mapss_nz {
            let x_lps = 1.5 - (k as f64) * mapss_dz_mm;
            let mut pixels = Vec::with_capacity(mapss_nx * mapss_ny);
            for r in 0..mapss_ny {
                let v = (r as f64 + 0.5) / (mapss_ny as f64);
                for c in 0..mapss_nx {
                    let u = (c as f64 + 0.5) / (mapss_nx as f64);
                    let base = synthetic_sagittal_knee_dess_signal(u, v).max(120.0);
                    let t2_ms = if in_synthetic_knee_joint_zone(u, v) {
                        32.0_f64
                    } else {
                        95.0_f64
                    };
                    let fp = (base + 180.0) * (-te_ms / t2_ms).exp();
                    pixels.push((fp * ss).clamp(1.0, 65000.0).round() as u16);
                }
            }
            write_philips_sagittal_slice(
                &cfg.output_dir.join(format!("t2_c{ti}_s{k:02}.dcm")),
                &cfg.study_uid,
                &t2_uid,
                "MAPSS_T2_sag",
                3,
                &cfg.frame_uid,
                &format!("{t2_uid}.{}.{k}", ti + 1),
                t2_inst,
                mapss_nx,
                mapss_ny,
                mapss_px_mm,
                [x_lps, -79.375, 79.375],
                mapss_dz_mm,
                None,
                te_ms,
                ss,
                pixels,
            )?;
            t2_inst += 1;
        }
    }

    println!(
        "Generated QIBA MSK sagittal knee phantom (DESS {}x{}x{}x2 + MAPSS T1rho/T2 {}x{}x{}x4 = {} files) in {}",
        dess_nx,
        dess_ny,
        dess_nz,
        mapss_nx,
        mapss_ny,
        mapss_nz,
        dess_nz * 2 + mapss_nz * 4 * 2,
        cfg.output_dir.display()
    );
    Ok(())
}

struct EnhancedSagittalFrame {
    ipp_lps: [f64; 3],
    echo_time_ms: f64,
    echo_number: Option<i64>,
    trigger_time_ms: Option<f64>,
    in_stack_pos: u32,
    temporal_idx: u32,
    scale_slope: f64,
    pixels: Vec<u16>,
}

/// Write a minimal synthetic multi-frame Enhanced MR (`1.2.840.10008.5.1.4.1.1.4.1`) E2E fixture
/// series with dimension organization, MR image frame type, per-frame plane/echo/timing groups,
/// and Philips private `ScaleSlope` tags.
#[allow(clippy::too_many_arguments)]
fn write_philips_enhanced_sagittal_series(
    path: &Path,
    study_uid: &str,
    series_uid: &str,
    series_desc: &str,
    series_number: u32,
    frame_uid: &str,
    sop_uid: &str,
    nx: usize,
    ny: usize,
    pixel_spacing_mm: f64,
    slice_thickness_mm: f64,
    frames: &[EnhancedSagittalFrame],
) -> Result<(), Box<dyn Error>> {
    let rows_u16 = u16::try_from(ny).map_err(|_| "rows exceed u16::MAX")?;
    let cols_u16 = u16::try_from(nx).map_err(|_| "columns exceed u16::MAX")?;
    let dim_org_uid = format!("{series_uid}.9");
    validate_dicom_uid(&dim_org_uid, "DimensionOrganizationUID")?;
    let mut obj = InMemDicomObject::new_empty();
    put_str(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        ENHANCED_MR_IMAGE_STORAGE,
    );
    put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, frame_uid);
    put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
    put_str(&mut obj, tags::MANUFACTURER, VR::LO, "Philips");
    put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PHANTOM_QIBA_ENH");
    put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "PHANTOM^KNEE^ENH");
    put_str(&mut obj, tags::PATIENT_BIRTH_DATE, VR::DA, "");
    put_str(&mut obj, tags::PATIENT_SEX, VR::CS, "O");
    put_str(&mut obj, tags::PATIENT_POSITION, VR::CS, "FFS");
    put_str(&mut obj, tags::IMAGE_LATERALITY, VR::CS, "R");
    put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20260101");
    put_str(&mut obj, tags::STUDY_TIME, VR::TM, "120000");
    put_str(&mut obj, tags::STUDY_ID, VR::SH, "QIBAENH");
    put_str(&mut obj, tags::ACCESSION_NUMBER, VR::SH, "");
    put_str(&mut obj, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
    put_str(
        &mut obj,
        tags::IMAGE_TYPE,
        VR::CS,
        "ORIGINAL\\PRIMARY\\M_FFE\\NONE",
    );
    put_str(&mut obj, tags::PIXEL_PRESENTATION, VR::CS, "MONOCHROME");
    put_str(&mut obj, tags::VOLUMETRIC_PROPERTIES, VR::CS, "VOLUME");
    put_str(
        &mut obj,
        tags::VOLUME_BASED_CALCULATION_TECHNIQUE,
        VR::CS,
        "NONE",
    );
    put_str(&mut obj, tags::COMPLEX_IMAGE_COMPONENT, VR::CS, "MAGNITUDE");
    put_str(&mut obj, tags::ACQUISITION_CONTRAST, VR::CS, "UNKNOWN");
    put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
    put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
    put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
    put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
    put_str(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, series_desc);
    put_str(&mut obj, tags::PROTOCOL_NAME, VR::LO, series_desc);
    put_str(
        &mut obj,
        tags::SERIES_NUMBER,
        VR::IS,
        series_number.to_string(),
    );
    put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1");
    put_str(
        &mut obj,
        tags::NUMBER_OF_FRAMES,
        VR::IS,
        frames.len().to_string(),
    );
    put_u16(&mut obj, tags::ROWS, rows_u16);
    put_u16(&mut obj, tags::COLUMNS, cols_u16);
    put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
    put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
    put_u16(&mut obj, tags::BITS_STORED, 16);
    put_u16(&mut obj, tags::HIGH_BIT, 15);
    put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
    put_str(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );

    // Multi-frame Dimension Module (PS3.3 C.7.6.17): index InStackPositionNumber & TemporalPositionIndex.
    let mut dim_org = InMemDicomObject::new_empty();
    put_str(
        &mut dim_org,
        tags::DIMENSION_ORGANIZATION_UID,
        VR::UI,
        &dim_org_uid,
    );
    obj.put_element(DataElement::new(
        tags::DIMENSION_ORGANIZATION_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![dim_org]),
    ));
    let mut dim_slice = InMemDicomObject::new_empty();
    put_str(
        &mut dim_slice,
        tags::DIMENSION_ORGANIZATION_UID,
        VR::UI,
        &dim_org_uid,
    );
    dim_slice.put_element(DataElement::new(
        tags::DIMENSION_INDEX_POINTER,
        VR::AT,
        PrimitiveValue::Tags(vec![tags::IN_STACK_POSITION_NUMBER].into()),
    ));
    dim_slice.put_element(DataElement::new(
        tags::FUNCTIONAL_GROUP_POINTER,
        VR::AT,
        PrimitiveValue::Tags(vec![tags::FRAME_CONTENT_SEQUENCE].into()),
    ));
    let mut dim_temp = InMemDicomObject::new_empty();
    put_str(
        &mut dim_temp,
        tags::DIMENSION_ORGANIZATION_UID,
        VR::UI,
        &dim_org_uid,
    );
    dim_temp.put_element(DataElement::new(
        tags::DIMENSION_INDEX_POINTER,
        VR::AT,
        PrimitiveValue::Tags(vec![tags::TEMPORAL_POSITION_INDEX].into()),
    ));
    dim_temp.put_element(DataElement::new(
        tags::FUNCTIONAL_GROUP_POINTER,
        VR::AT,
        PrimitiveValue::Tags(vec![tags::FRAME_CONTENT_SEQUENCE].into()),
    ));
    obj.put_element(DataElement::new(
        tags::DIMENSION_INDEX_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![dim_slice, dim_temp]),
    ));

    let mut shared = InMemDicomObject::new_empty();
    let mut frame_type = InMemDicomObject::new_empty();
    put_str(
        &mut frame_type,
        tags::FRAME_TYPE,
        VR::CS,
        "ORIGINAL\\PRIMARY\\M_FFE\\NONE",
    );
    put_str(
        &mut frame_type,
        tags::PIXEL_PRESENTATION,
        VR::CS,
        "MONOCHROME",
    );
    put_str(
        &mut frame_type,
        tags::VOLUMETRIC_PROPERTIES,
        VR::CS,
        "VOLUME",
    );
    put_str(
        &mut frame_type,
        tags::VOLUME_BASED_CALCULATION_TECHNIQUE,
        VR::CS,
        "NONE",
    );
    put_str(
        &mut frame_type,
        tags::COMPLEX_IMAGE_COMPONENT,
        VR::CS,
        "MAGNITUDE",
    );
    put_str(
        &mut frame_type,
        tags::ACQUISITION_CONTRAST,
        VR::CS,
        "UNKNOWN",
    );
    shared.put_element(DataElement::new(
        tags::MR_IMAGE_FRAME_TYPE_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![frame_type]),
    ));
    let mut ori = InMemDicomObject::new_empty();
    put_str(
        &mut ori,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        "0\\1\\0\\0\\0\\-1",
    );
    shared.put_element(DataElement::new(
        tags::PLANE_ORIENTATION_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![ori]),
    ));
    let mut pm = InMemDicomObject::new_empty();
    let ps = format!(
        "{}\\{}",
        format_ds(pixel_spacing_mm),
        format_ds(pixel_spacing_mm)
    );
    let st = format_ds(slice_thickness_mm);
    put_str(&mut pm, tags::PIXEL_SPACING, VR::DS, &ps);
    put_str(&mut pm, tags::SLICE_THICKNESS, VR::DS, &st);
    put_str(&mut pm, tags::SPACING_BETWEEN_SLICES, VR::DS, &st);
    shared.put_element(DataElement::new(
        tags::PIXEL_MEASURES_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![pm]),
    ));
    let mut timing = InMemDicomObject::new_empty();
    timing.put_element(DataElement::new(
        tags::REPETITION_TIME,
        VR::FD,
        PrimitiveValue::from(18.0_f64),
    ));
    put_u16(&mut timing, tags::ECHO_TRAIN_LENGTH, 1);
    shared.put_element(DataElement::new(
        tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![timing]),
    ));
    obj.put_element(DataElement::new(
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![shared]),
    ));

    let mut all_pixels = Vec::with_capacity(nx * ny * frames.len());
    let mut per_frames = Vec::with_capacity(frames.len());
    for frame in frames {
        all_pixels.extend_from_slice(&frame.pixels);
        let mut pf = InMemDicomObject::new_empty();
        let mut pos = InMemDicomObject::new_empty();
        put_str(
            &mut pos,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            format!(
                "{}\\{}\\{}",
                format_ds(frame.ipp_lps[0]),
                format_ds(frame.ipp_lps[1]),
                format_ds(frame.ipp_lps[2])
            ),
        );
        pf.put_element(DataElement::new(
            tags::PLANE_POSITION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![pos]),
        ));
        let mut fc = InMemDicomObject::new_empty();
        put_str(&mut fc, tags::STACK_ID, VR::SH, "1");
        fc.put_element(DataElement::new(
            tags::IN_STACK_POSITION_NUMBER,
            VR::UL,
            PrimitiveValue::from(frame.in_stack_pos),
        ));
        fc.put_element(DataElement::new(
            tags::TEMPORAL_POSITION_INDEX,
            VR::UL,
            PrimitiveValue::from(frame.temporal_idx),
        ));
        fc.put_element(DataElement::new(
            tags::DIMENSION_INDEX_VALUES,
            VR::UL,
            PrimitiveValue::U32(vec![frame.in_stack_pos, frame.temporal_idx].into()),
        ));
        pf.put_element(DataElement::new(
            tags::FRAME_CONTENT_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![fc]),
        ));
        let mut me = InMemDicomObject::new_empty();
        me.put_element(DataElement::new(
            tags::EFFECTIVE_ECHO_TIME,
            VR::FD,
            PrimitiveValue::from(frame.echo_time_ms),
        ));
        if let Some(en) = frame.echo_number {
            put_str(&mut me, tags::ECHO_NUMBERS, VR::IS, en.to_string());
        }
        pf.put_element(DataElement::new(
            tags::MR_ECHO_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![me]),
        ));
        if let Some(tsl) = frame.trigger_time_ms {
            let mut cs = InMemDicomObject::new_empty();
            cs.put_element(DataElement::new(
                tags::NOMINAL_CARDIAC_TRIGGER_DELAY_TIME,
                VR::FD,
                PrimitiveValue::from(tsl),
            ));
            pf.put_element(DataElement::new(
                tags::CARDIAC_SYNCHRONIZATION_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![cs]),
            ));
        }
        let mut xform = InMemDicomObject::new_empty();
        put_str(&mut xform, tags::RESCALE_SLOPE, VR::DS, "1");
        put_str(&mut xform, tags::RESCALE_INTERCEPT, VR::DS, "0");
        put_str(&mut xform, tags::RESCALE_TYPE, VR::LO, "US");
        pf.put_element(DataElement::new(
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![xform]),
        ));
        // Per-frame Philips private FP scaling (`FP = (SV * RS + RI) / (RS * SS)`).
        put_str(
            &mut pf,
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        );
        pf.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(0.0_f32),
        ));
        pf.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(frame.scale_slope as f32),
        ));
        per_frames.push(pf);
    }
    obj.put_element(DataElement::new(
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(per_frames),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::U16(all_pixels.into()),
    ));

    obj.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
            .media_storage_sop_instance_uid(sop_uid),
    )?
    .write_to_file(path)?;
    Ok(())
}

/// Generate a 3-series multi-frame Enhanced MR (`1.2.840.10008.5.1.4.1.1.4.1`) sagittal knee
/// phantom with distinct `FrameOfReferenceUID`s between DESS and MAPSS and a `+6.0 mm` AP shift
/// on DESS so `registration=for-identity` fails closed and `registration=rigid` recovers the
/// alignment back onto the unshifted MAPSS knee coordinates.
fn generate_qiba_msk_enhanced_rigid_phantom(cfg: &GenerateArgs) -> Result<(), Box<dyn Error>> {
    let dess_nx = 128usize;
    let dess_ny = 128usize;
    let dess_nz = 4usize;
    let dess_px_mm = 1.25_f64;
    let dess_dz_mm = 1.5_f64;
    let dess_ap_shift_mm = 6.0_f64;

    let mapss_nx = 64usize;
    let mapss_ny = 64usize;
    let mapss_nz = 2usize;
    let mapss_px_mm = 2.5_f64;
    let mapss_dz_mm = 3.0_f64;

    let dess_uid = format!("{}.10", cfg.series_uid);
    let t1rho_uid = format!("{}.20", cfg.series_uid);
    let t2_uid = format!("{}.30", cfg.series_uid);
    let dess_sop = format!("{dess_uid}.1");
    let t1rho_sop = format!("{t1rho_uid}.1");
    let t2_sop = format!("{t2_uid}.1");
    let dess_for_uid = format!("{}.1", cfg.frame_uid);
    let mapss_for_uid = format!("{}.2", cfg.frame_uid);

    validate_dicom_uid(&cfg.study_uid, "StudyInstanceUID")?;
    validate_dicom_uid(&cfg.frame_uid, "FrameOfReferenceUID base")?;
    validate_dicom_uid(&dess_for_uid, "DESS FrameOfReferenceUID")?;
    validate_dicom_uid(&mapss_for_uid, "MAPSS FrameOfReferenceUID")?;
    validate_dicom_uid(&cfg.series_uid, "SeriesInstanceUID base")?;
    validate_dicom_uid(&dess_uid, "DESS SeriesInstanceUID")?;
    validate_dicom_uid(&t1rho_uid, "MAPSS T1rho SeriesInstanceUID")?;
    validate_dicom_uid(&t2_uid, "MAPSS T2 SeriesInstanceUID")?;
    validate_dicom_uid(&dess_sop, "DESS SOPInstanceUID")?;
    validate_dicom_uid(&t1rho_sop, "MAPSS T1rho SOPInstanceUID")?;
    validate_dicom_uid(&t2_sop, "MAPSS T2 SOPInstanceUID")?;

    fs::create_dir_all(&cfg.output_dir)?;

    // 1. Multi-frame Enhanced MR 2-echo DESS (shifted +6.0 mm AP in LPS, distinct FoR).
    let mut dess_frames = Vec::with_capacity(dess_nz * 2);
    for (ei, &(te_ms, echo_scale, ss)) in [(7.5_f64, 1.0_f64, 2.0_f64), (42.5, 0.55, 1.5)]
        .iter()
        .enumerate()
    {
        for k in 0..dess_nz {
            let x_lps = 2.25 - (k as f64) * dess_dz_mm;
            let mut pixels = Vec::with_capacity(dess_nx * dess_ny);
            for r in 0..dess_ny {
                let v = (r as f64 + 0.5) / (dess_ny as f64);
                for c in 0..dess_nx {
                    let u = (c as f64 + 0.5) / (dess_nx as f64);
                    let fp = synthetic_sagittal_knee_dess_signal(u, v) * echo_scale;
                    pixels.push((fp * ss).clamp(0.0, 65000.0).round() as u16);
                }
            }
            dess_frames.push(EnhancedSagittalFrame {
                ipp_lps: [x_lps, -80.0 + dess_ap_shift_mm, 80.0],
                echo_time_ms: te_ms,
                echo_number: Some((ei + 1) as i64),
                trigger_time_ms: None,
                in_stack_pos: (k + 1) as u32,
                temporal_idx: (ei + 1) as u32,
                scale_slope: ss,
                pixels,
            });
        }
    }
    write_philips_enhanced_sagittal_series(
        &cfg.output_dir.join("dess_enhanced.dcm"),
        &cfg.study_uid,
        &dess_uid,
        "3D_qDESS_sag",
        1,
        &dess_for_uid,
        &dess_sop,
        dess_nx,
        dess_ny,
        dess_px_mm,
        dess_dz_mm,
        &dess_frames,
    )?;

    // 2. Multi-frame Enhanced MR 4-TSL MAPSS T1rho (unshifted knee geometry, distinct FoR).
    let mut t1rho_frames = Vec::with_capacity(mapss_nz * 4);
    for (ti, &(tsl_ms, ss)) in [(0.0_f64, 1.0_f64), (10.0, 3.0), (40.0, 1.5), (80.0, 4.0)]
        .iter()
        .enumerate()
    {
        for k in 0..mapss_nz {
            let x_lps = 1.5 - (k as f64) * mapss_dz_mm;
            let mut pixels = Vec::with_capacity(mapss_nx * mapss_ny);
            for r in 0..mapss_ny {
                let v = (r as f64 + 0.5) / (mapss_ny as f64);
                for c in 0..mapss_nx {
                    let u = (c as f64 + 0.5) / (mapss_nx as f64);
                    // Preserve background/foreground contrast for NCC rigid registration while
                    // keeping non-zero decay inside the leg silhouette.
                    let raw = synthetic_sagittal_knee_dess_signal(u, v);
                    let base = if raw <= 10.0 { raw } else { raw + 120.0 };
                    let t1rho_ms = if in_synthetic_knee_joint_zone(u, v) {
                        42.0_f64
                    } else {
                        110.0_f64
                    };
                    let fp = base * (-tsl_ms / t1rho_ms).exp();
                    pixels.push((fp * ss).clamp(0.0, 65000.0).round() as u16);
                }
            }
            t1rho_frames.push(EnhancedSagittalFrame {
                ipp_lps: [x_lps, -79.375, 79.375],
                echo_time_ms: 6.0,
                echo_number: None,
                trigger_time_ms: Some(tsl_ms),
                in_stack_pos: (k + 1) as u32,
                temporal_idx: (ti + 1) as u32,
                scale_slope: ss,
                pixels,
            });
        }
    }
    write_philips_enhanced_sagittal_series(
        &cfg.output_dir.join("t1rho_enhanced.dcm"),
        &cfg.study_uid,
        &t1rho_uid,
        "MAPSS_T1rho_sag",
        2,
        &mapss_for_uid,
        &t1rho_sop,
        mapss_nx,
        mapss_ny,
        mapss_px_mm,
        mapss_dz_mm,
        &t1rho_frames,
    )?;

    // 3. Multi-frame Enhanced MR 4-TE MAPSS T2 (unshifted knee geometry, distinct FoR).
    let mut t2_frames = Vec::with_capacity(mapss_nz * 4);
    for (ti, &(te_ms, ss)) in [(0.0_f64, 1.0_f64), (12.0, 3.0), (24.0, 1.5), (48.0, 4.0)]
        .iter()
        .enumerate()
    {
        for k in 0..mapss_nz {
            let x_lps = 1.5 - (k as f64) * mapss_dz_mm;
            let mut pixels = Vec::with_capacity(mapss_nx * mapss_ny);
            for r in 0..mapss_ny {
                let v = (r as f64 + 0.5) / (mapss_ny as f64);
                for c in 0..mapss_nx {
                    let u = (c as f64 + 0.5) / (mapss_nx as f64);
                    let raw = synthetic_sagittal_knee_dess_signal(u, v);
                    let base = if raw <= 10.0 { raw } else { raw + 120.0 };
                    let t2_ms = if in_synthetic_knee_joint_zone(u, v) {
                        32.0_f64
                    } else {
                        95.0_f64
                    };
                    let fp = base * (-te_ms / t2_ms).exp();
                    pixels.push((fp * ss).clamp(0.0, 65000.0).round() as u16);
                }
            }
            t2_frames.push(EnhancedSagittalFrame {
                ipp_lps: [x_lps, -79.375, 79.375],
                echo_time_ms: te_ms,
                echo_number: None,
                trigger_time_ms: None,
                in_stack_pos: (k + 1) as u32,
                temporal_idx: (ti + 1) as u32,
                scale_slope: ss,
                pixels,
            });
        }
    }
    write_philips_enhanced_sagittal_series(
        &cfg.output_dir.join("t2_enhanced.dcm"),
        &cfg.study_uid,
        &t2_uid,
        "MAPSS_T2_sag",
        3,
        &mapss_for_uid,
        &t2_sop,
        mapss_nx,
        mapss_ny,
        mapss_px_mm,
        mapss_dz_mm,
        &t2_frames,
    )?;

    println!(
        "Generated QIBA MSK Enhanced MR rigid-registration phantom (3 multi-frame Enhanced MR files, DESS shifted +{dess_ap_shift_mm:.1} mm AP with distinct FrameOfReferenceUID) in {}",
        cfg.output_dir.display()
    );
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct MeasuredGeometry {
    centroid_lps_mm: [f64; 3],
    landmark_lps_mm: [f64; 3],
}

fn measure_dicom_dir(dir: &Path) -> Result<MeasuredGeometry, Box<dyn Error>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no files found in {}", dir.display()).into());
    }

    let mut weight_sum = 0.0_f64;
    let mut centroid_num = [0.0_f64; 3];
    let mut positive_samples: Vec<(f64, [f64; 3])> = Vec::new();
    let mut total_slices = 0usize;
    let mut nonzero_voxels = 0usize;
    let mut image_comments: Option<String> = None;
    let mut slice_projections: Vec<f64> = Vec::with_capacity(files.len());
    let mut expected_normal: Option<[f64; 3]> = None;

    for path in &files {
        let obj = open_file(path)?;
        let rows = usize::from(obj.element(tags::ROWS)?.to_int::<u16>()?);
        let cols = usize::from(obj.element(tags::COLUMNS)?.to_int::<u16>()?);
        let ipp = read_fixed_floats::<3>(&obj, tags::IMAGE_POSITION_PATIENT)
            .ok_or("missing ImagePositionPatient")?;
        let iop = read_fixed_floats::<6>(&obj, tags::IMAGE_ORIENTATION_PATIENT)
            .ok_or("missing ImageOrientationPatient")?;
        let ps = read_fixed_floats::<2>(&obj, tags::PIXEL_SPACING).ok_or("missing PixelSpacing")?;
        let rs = read_trimmed_str(&obj, tags::RESCALE_SLOPE)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.0);
        let ri = read_trimmed_str(&obj, tags::RESCALE_INTERCEPT)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let pad = obj
            .element(tags::PIXEL_PADDING_VALUE)
            .ok()
            .and_then(|e| e.to_int::<u16>().ok());
        if image_comments.is_none() {
            image_comments = read_trimmed_str(&obj, tags::IMAGE_COMMENTS);
        }

        let rdir = [iop[0], iop[1], iop[2]];
        let cdir = [iop[3], iop[4], iop[5]];
        let normal = cross(rdir, cdir);
        if norm(rdir) <= 0.0
            || norm(cdir) <= 0.0
            || (norm(normal) - 1.0).abs() > 1e-3
            || dot(rdir, cdir).abs() > 1e-3
        {
            return Err(format!("invalid IOP in {}", path.display()).into());
        }
        match expected_normal {
            None => expected_normal = Some(normal),
            Some(exp_n) => {
                if dot(exp_n, normal) < 0.999 {
                    return Err(format!(
                        "inconsistent slice normal in {}: expected {exp_n:?}, got {normal:?}",
                        path.display()
                    )
                    .into());
                }
            }
        }
        slice_projections.push(dot(ipp, normal));

        let bytes = obj.element(tags::PIXEL_DATA)?.to_bytes()?;
        if bytes.len() != rows * cols * 2 {
            return Err(format!(
                "unexpected PixelData length {} in {}",
                bytes.len(),
                path.display()
            )
            .into());
        }
        total_slices += 1;
        for r in 0..rows {
            for c in 0..cols {
                let idx = (r * cols + c) * 2;
                let sv = u16::from_le_bytes([bytes[idx], bytes[idx + 1]]);
                if pad == Some(sv) {
                    continue;
                }
                let val = f64::from(sv) * rs + ri;
                if val > 0.0 {
                    nonzero_voxels += 1;
                    let x = ipp[0] + (c as f64) * ps[1] * rdir[0] + (r as f64) * ps[0] * cdir[0];
                    let y = ipp[1] + (c as f64) * ps[1] * rdir[1] + (r as f64) * ps[0] * cdir[1];
                    let z = ipp[2] + (c as f64) * ps[1] * rdir[2] + (r as f64) * ps[0] * cdir[2];
                    weight_sum += val;
                    centroid_num[0] += val * x;
                    centroid_num[1] += val * y;
                    centroid_num[2] += val * z;
                    positive_samples.push((val, [x, y, z]));
                }
            }
        }
    }

    if slice_projections.len() >= 2 {
        for pair in slice_projections.windows(2) {
            if pair[1] <= pair[0] + 1e-4 {
                return Err(format!(
                    "non-monotonic slice progression along normal in {}: {} -> {}",
                    dir.display(),
                    pair[0],
                    pair[1]
                )
                .into());
            }
        }
    }

    if weight_sum <= 0.0 || positive_samples.is_empty() {
        return Err(format!("zero positive intensity mass in {}", dir.display()).into());
    }
    let centroid = [
        centroid_num[0] / weight_sum,
        centroid_num[1] / weight_sum,
        centroid_num[2] / weight_sum,
    ];

    // Isolate the complete bright asymmetric landmark sphere (`val >= 0.85 * max_val`, strictly
    // above the WM core at 900 vs landmark at 1400) with zero iteration-order tie bias so smooth
    // N4 bias-field shading leaves the landmark centroid stable (< 1 mm) while any L/R, A/P, or S/I
    // voxel reversal shifts it by > 35 mm.
    let max_val = positive_samples
        .iter()
        .map(|(v, _)| *v)
        .fold(0.0_f64, f64::max);
    let lm_threshold = 0.85 * max_val;
    let mut lm_weight = 0.0_f64;
    let mut lm_num = [0.0_f64; 3];
    for &(val, pos) in &positive_samples {
        if val >= lm_threshold {
            lm_weight += val;
            lm_num[0] += val * pos[0];
            lm_num[1] += val * pos[1];
            lm_num[2] += val * pos[2];
        }
    }
    let landmark = [
        lm_num[0] / lm_weight,
        lm_num[1] / lm_weight,
        lm_num[2] / lm_weight,
    ];

    let summary = serde_json::json!({
        "dir": dir,
        "slices": total_slices,
        "nonzero_voxels": nonzero_voxels,
        "centroid_lps_mm": centroid,
        "landmark_lps_mm": landmark,
        "image_comments": image_comments,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(MeasuredGeometry {
        centroid_lps_mm: centroid,
        landmark_lps_mm: landmark,
    })
}

fn verify_geometry_match(
    src_dir: &Path,
    dst_dir: &Path,
    tol_mm: f64,
) -> Result<(f64, f64), Box<dyn Error>> {
    let src = measure_dicom_dir(src_dir)?;
    let dst = measure_dicom_dir(dst_dir)?;
    let centroid_dist = norm([
        dst.centroid_lps_mm[0] - src.centroid_lps_mm[0],
        dst.centroid_lps_mm[1] - src.centroid_lps_mm[1],
        dst.centroid_lps_mm[2] - src.centroid_lps_mm[2],
    ]);
    let landmark_dist = norm([
        dst.landmark_lps_mm[0] - src.landmark_lps_mm[0],
        dst.landmark_lps_mm[1] - src.landmark_lps_mm[1],
        dst.landmark_lps_mm[2] - src.landmark_lps_mm[2],
    ]);
    if !centroid_dist.is_finite() || centroid_dist > tol_mm {
        return Err(format!(
            "physical LPS centroid mismatch: src={:?}, dst={:?}, dist={centroid_dist:.3} mm > tol={tol_mm:.3} mm",
            src.centroid_lps_mm, dst.centroid_lps_mm
        )
        .into());
    }
    if !landmark_dist.is_finite() || landmark_dist > tol_mm {
        return Err(format!(
            "physical LPS bright-landmark mismatch: src={:?}, dst={:?}, dist={landmark_dist:.3} mm > tol={tol_mm:.3} mm",
            src.landmark_lps_mm, dst.landmark_lps_mm
        )
        .into());
    }
    Ok((centroid_dist, landmark_dist))
}

/// Measure the physical LPS centroid of nonzero cartilage label voxels across `S01_IM_*.dcm`
/// files in a published `qiba-msk` output directory and verify it lies within `tol_mm` of
/// `expected_lps`.
fn verify_qiba_mask_centroid(
    derived_dir: &Path,
    expected_lps: [f64; 3],
    tol_mm: f64,
) -> Result<([f64; 3], usize, f64), Box<dyn Error>> {
    if !tol_mm.is_finite() || tol_mm < 0.0 {
        return Err(format!("invalid tolerance {tol_mm} mm").into());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(derived_dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("S01_IM_") && n.ends_with(".dcm"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!(
            "no S01_IM_*.dcm label files found in {}",
            derived_dir.display()
        )
        .into());
    }

    let mut count = 0usize;
    let mut sum_lps = [0.0_f64; 3];
    for path in &files {
        let obj = open_file(path)?;
        let rows = usize::from(obj.element(tags::ROWS)?.to_int::<u16>()?);
        let cols = usize::from(obj.element(tags::COLUMNS)?.to_int::<u16>()?);
        let ipp = read_fixed_floats::<3>(&obj, tags::IMAGE_POSITION_PATIENT)
            .ok_or_else(|| format!("missing ImagePositionPatient in {}", path.display()))?;
        let iop = read_fixed_floats::<6>(&obj, tags::IMAGE_ORIENTATION_PATIENT)
            .ok_or_else(|| format!("missing ImageOrientationPatient in {}", path.display()))?;
        let ps = read_fixed_floats::<2>(&obj, tags::PIXEL_SPACING)
            .ok_or_else(|| format!("missing PixelSpacing in {}", path.display()))?;
        let row_dir = [iop[0], iop[1], iop[2]];
        let col_dir = [iop[3], iop[4], iop[5]];
        let raw_bytes = obj.element(tags::PIXEL_DATA)?.to_bytes()?;
        if raw_bytes.len() != rows * cols * 2 {
            return Err(format!("unexpected PixelData byte length in {}", path.display()).into());
        }
        for r in 0..rows {
            for c in 0..cols {
                let idx = (r * cols + c) * 2;
                let sv = u16::from_le_bytes([raw_bytes[idx], raw_bytes[idx + 1]]);
                if sv > 0 {
                    count += 1;
                    for a in 0..3 {
                        sum_lps[a] += ipp[a]
                            + (c as f64) * ps[1] * row_dir[a]
                            + (r as f64) * ps[0] * col_dir[a];
                    }
                }
            }
        }
    }
    if count == 0 {
        return Err(format!(
            "S01_IM_*.dcm cartilage label mask in {} contains 0 nonzero voxels",
            derived_dir.display()
        )
        .into());
    }
    let actual = [
        sum_lps[0] / (count as f64),
        sum_lps[1] / (count as f64),
        sum_lps[2] / (count as f64),
    ];
    let dist = norm([
        actual[0] - expected_lps[0],
        actual[1] - expected_lps[1],
        actual[2] - expected_lps[2],
    ]);
    if !dist.is_finite() || dist > tol_mm {
        return Err(format!(
            "QIBA MSK S01 cartilage mask physical LPS centroid mismatch: actual={actual:?}, expected={expected_lps:?}, dist={dist:.3} mm > tol={tol_mm:.3} mm ({count} voxels)"
        )
        .into());
    }
    Ok((actual, count, dist))
}

fn generate_from_nifti(
    nifti_path: &Path,
    output_dir: &Path,
    series_description: &str,
    study_uid: &str,
    series_uid: &str,
    frame_uid: &str,
) -> Result<(), Box<dyn Error>> {
    let vol = NiftiVolume::read(nifti_path)?;
    let (nx, ny, nz) = vol.shape();
    let rows_u16 = u16::try_from(ny).map_err(|_| "rows exceed u16::MAX")?;
    validate_dicom_uid(study_uid, "StudyInstanceUID")?;
    validate_dicom_uid(series_uid, "SeriesInstanceUID")?;
    validate_dicom_uid(frame_uid, "FrameOfReferenceUID")?;
    validate_dicom_uid(&format!("{series_uid}.{nz}"), "SOPInstanceUID")?;
    let cols_u16 = u16::try_from(nx).map_err(|_| "columns exceed u16::MAX")?;
    let aff = vol.affine_ras_mm();

    // Convert RAS NIfTI voxel-to-world affine into DICOM LPS basis vectors (L=-R, P=-A, S=+S).
    let col_step_lps = [-aff[0][0], -aff[1][0], aff[2][0]];
    let row_step_lps = [-aff[0][1], -aff[1][1], aff[2][1]];
    let slice_step_lps = [-aff[0][2], -aff[1][2], aff[2][2]];
    let origin_lps = [-aff[0][3], -aff[1][3], aff[2][3]];

    let col_spacing = norm(col_step_lps);
    let row_spacing = norm(row_step_lps);
    let slice_spacing = norm(slice_step_lps);
    if !col_spacing.is_finite()
        || !row_spacing.is_finite()
        || !slice_spacing.is_finite()
        || col_spacing <= 0.0
        || row_spacing <= 0.0
        || slice_spacing <= 0.0
    {
        return Err("NIfTI affine has degenerate voxel spacing".into());
    }
    let row_dir = [
        col_step_lps[0] / col_spacing,
        col_step_lps[1] / col_spacing,
        col_step_lps[2] / col_spacing,
    ];
    let col_dir = [
        row_step_lps[0] / row_spacing,
        row_step_lps[1] / row_spacing,
        row_step_lps[2] / row_spacing,
    ];
    if dot(row_dir, col_dir).abs() > 1e-3 {
        return Err("NIfTI in-plane axes are not orthogonal for Classic MR export".into());
    }
    let slice_normal = cross(row_dir, col_dir);
    let slice_step_unit = [
        slice_step_lps[0] / slice_spacing,
        slice_step_lps[1] / slice_spacing,
        slice_step_lps[2] / slice_spacing,
    ];
    let normal_alignment = dot(slice_step_unit, slice_normal);
    if normal_alignment.abs() < 0.999 {
        return Err("NIfTI slice axis is sheared relative to the in-plane normal".into());
    }

    let mut all_voxels = Vec::with_capacity(nx * ny * nz);
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for k in 0..nz {
        for r in 0..ny {
            for c in 0..nx {
                let raw = vol.voxel(c, r, k);
                if !raw.is_finite() {
                    return Err(format!(
                        "NIfTI contains non-finite voxel value ({raw}) at ({c}, {r}, {k})"
                    )
                    .into());
                }
                let v = f64::from(raw);
                min_v = min_v.min(v);
                max_v = max_v.max(v);
                all_voxels.push(raw);
            }
        }
    }
    let scale = QuantitativeRescale::dynamic_from_finite(all_voxels)?;
    let wc = (min_v + max_v) * 0.5;
    let ww = (max_v - min_v).max(scale.slope);

    fs::create_dir_all(output_dir)?;

    let iop_str = [
        row_dir[0], row_dir[1], row_dir[2], col_dir[0], col_dir[1], col_dir[2],
    ]
    .iter()
    .map(|v| format_ds(*v))
    .collect::<Vec<_>>()
    .join("\\");
    let pixel_spacing_str = format!("{}\\{}", format_ds(row_spacing), format_ds(col_spacing));
    let slice_thickness_str = format_ds(slice_spacing);
    let slope_str = format_ds(scale.slope);
    let intercept_str = format_ds(scale.intercept);
    let wc_str = format_ds(wc);
    let ww_str = format_ds(ww);

    let slice_indices: Vec<usize> = if normal_alignment < 0.0 {
        (0..nz).rev().collect()
    } else {
        (0..nz).collect()
    };

    for (out_idx, &k) in slice_indices.iter().enumerate() {
        let mut pixels = Vec::with_capacity(nx * ny);
        for r in 0..ny {
            for c in 0..nx {
                let sv = scale.encode(Some(vol.voxel(c, r, k)))?;
                pixels.push(sv);
            }
        }
        let ipp = [
            origin_lps[0] + (k as f64) * slice_step_lps[0],
            origin_lps[1] + (k as f64) * slice_step_lps[1],
            origin_lps[2] + (k as f64) * slice_step_lps[2],
        ];
        let slice_loc = dot(ipp, slice_normal);
        let sop_uid = format!("{series_uid}.{}", out_idx + 1);
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
        put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, frame_uid);
        put_str(&mut obj, tags::POSITION_REFERENCE_INDICATOR, VR::LO, "");
        put_str(&mut obj, tags::MANUFACTURER, VR::LO, "");
        put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "REF_MR_01");
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "REFERENCE^MRI");
        put_str(&mut obj, tags::PATIENT_BIRTH_DATE, VR::DA, "");
        put_str(&mut obj, tags::PATIENT_SEX, VR::CS, "O");
        put_str(&mut obj, tags::PATIENT_POSITION, VR::CS, "HFS");
        put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20260101");
        put_str(&mut obj, tags::STUDY_TIME, VR::TM, "120000");
        put_str(&mut obj, tags::STUDY_ID, VR::SH, "REFMR01");
        put_str(&mut obj, tags::ACCESSION_NUMBER, VR::SH, "");
        put_str(&mut obj, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
        put_str(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
        );
        put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
        put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
        put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
        put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
        put_str(&mut obj, tags::REPETITION_TIME, VR::DS, "8.0");
        put_str(&mut obj, tags::ECHO_TIME, VR::DS, "3.7");
        put_str(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1");
        put_str(
            &mut obj,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            series_description,
        );
        put_str(&mut obj, tags::PROTOCOL_NAME, VR::LO, series_description);
        put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "1");
        put_str(
            &mut obj,
            tags::INSTANCE_NUMBER,
            VR::IS,
            (out_idx + 1).to_string(),
        );
        put_str(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            format!(
                "{}\\{}\\{}",
                format_ds(ipp[0]),
                format_ds(ipp[1]),
                format_ds(ipp[2])
            ),
        );
        put_str(&mut obj, tags::IMAGE_ORIENTATION_PATIENT, VR::DS, &iop_str);
        put_str(&mut obj, tags::SLICE_LOCATION, VR::DS, format_ds(slice_loc));
        put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, &pixel_spacing_str);
        put_str(
            &mut obj,
            tags::SLICE_THICKNESS,
            VR::DS,
            &slice_thickness_str,
        );
        put_str(
            &mut obj,
            tags::SPACING_BETWEEN_SLICES,
            VR::DS,
            &slice_thickness_str,
        );
        put_u16(&mut obj, tags::ROWS, rows_u16);
        put_u16(&mut obj, tags::COLUMNS, cols_u16);
        put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
        put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
        put_u16(&mut obj, tags::BITS_STORED, 16);
        put_u16(&mut obj, tags::HIGH_BIT, 15);
        put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
        put_str(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, &slope_str);
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, &intercept_str);
        put_str(&mut obj, tags::RESCALE_TYPE, VR::LO, "US");
        put_u16(&mut obj, tags::PIXEL_PADDING_VALUE, 0);
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, &wc_str);
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, &ww_str);
        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "LINEAR_EXACT");
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(pixels.into()),
        ));

        let out_path = output_dir.join(format!("IM_{:04}.dcm", out_idx + 1));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(&sop_uid),
        )?
        .write_to_file(&out_path)?;
    }

    let summary = serde_json::json!({
        "source_nifti": nifti_path,
        "output_dir": output_dir,
        "dims": [nx, ny, nz],
        "spacing_mm": [col_spacing, row_spacing, slice_spacing],
        "slices": nz,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--verify-centroid") {
        if args.len() != 4 {
            return Err(
                "usage: make_phantom --verify-centroid <src-dir> <derived-dir> <max-delta-mm>"
                    .into(),
            );
        }
        let tol: f64 = args[3].parse()?;
        let (centroid_dist, landmark_dist) =
            verify_geometry_match(Path::new(&args[1]), Path::new(&args[2]), tol)?;
        println!(
            "Verified LPS geometry: centroid delta {centroid_dist:.3} mm, landmark delta {landmark_dist:.3} mm (tol {tol:.3} mm)"
        );
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--verify-qiba-mask") {
        if args.len() != 4 {
            return Err(
                "usage: make_phantom --verify-qiba-mask <derived-dir> <expected-x,y,z> <max-delta-mm>"
                    .into(),
            );
        }
        let expected_lps = parse_triple_f64(&args[2], ',')?;
        let tol: f64 = args[3].parse()?;
        let (actual, count, dist) =
            verify_qiba_mask_centroid(Path::new(&args[1]), expected_lps, tol)?;
        println!(
            "Verified QIBA MSK S01 cartilage LPS centroid: actual=({:.2}, {:.2}, {:.2}) mm, expected=({:.2}, {:.2}, {:.2}) mm, delta={dist:.3} mm <= tol={tol:.3} mm ({count} voxels)",
            actual[0], actual[1], actual[2], expected_lps[0], expected_lps[1], expected_lps[2]
        );
        return Ok(());
    }

    let mut from_nifti: Option<PathBuf> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut series_description = "T1W_3D_PHANTOM".to_string();
    let mut study_uid: Option<String> = None;
    let mut series_uid: Option<String> = None;
    let mut frame_uid: Option<String> = None;
    let mut dims = [32usize, 32, 32];
    let mut spacing_mm = [1.0_f64, 1.0, 1.0];
    let mut origin_lps_mm = [-16.0_f64, -16.0, -16.0];
    let mut enhanced_mr = false;
    let mut dwi = false;
    let mut qiba_msk = false;
    let mut qiba_msk_enhanced_rigid = false;
    let mut geom_flags_used = false;
    let mut series_desc_used = false;

    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "--enhanced-mr" {
            enhanced_mr = true;
            i += 1;
            continue;
        }
        if flag == "--dwi" {
            dwi = true;
            i += 1;
            continue;
        }
        if flag == "--qiba-msk" {
            qiba_msk = true;
            i += 1;
            continue;
        }
        if flag == "--qiba-msk-enhanced-rigid" {
            qiba_msk_enhanced_rigid = true;
            i += 1;
            continue;
        }
        let next = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag {
            "--from-nifti" => from_nifti = Some(PathBuf::from(next)),
            "--output-dir" => output_dir = Some(PathBuf::from(next)),
            "--series-description" => {
                series_description = next.clone();
                series_desc_used = true;
            }
            "--study-uid" => study_uid = Some(next.clone()),
            "--series-uid" => series_uid = Some(next.clone()),
            "--frame-uid" => frame_uid = Some(next.clone()),
            "--dims" => {
                dims = parse_triple_usize(next)?;
                geom_flags_used = true;
            }
            "--spacing" => {
                spacing_mm = parse_triple_f64(next, 'x')?;
                geom_flags_used = true;
            }
            "--origin" => {
                origin_lps_mm = parse_triple_f64(next, ',')?;
                geom_flags_used = true;
            }
            other => return Err(format!("unknown flag '{other}'").into()),
        }
        i += 2;
    }

    // Use distinct default Study/Series/FoR UIDs for `--qiba-msk-enhanced-rigid` so Classic and
    // Enhanced fixtures never collide on UIDs if loaded into the same PACS/archive.
    let (default_study, default_series, default_frame) = if qiba_msk_enhanced_rigid {
        (
            "2.25.1000000000000000000000000000000000011",
            "2.25.1000000000000000000000000000000000012",
            "2.25.1000000000000000000000000000000000013",
        )
    } else {
        (
            "2.25.1000000000000000000000000000000000001",
            "2.25.1000000000000000000000000000000000002",
            "2.25.1000000000000000000000000000000000003",
        )
    };
    let study_uid = study_uid.unwrap_or_else(|| default_study.to_string());
    let series_uid = series_uid.unwrap_or_else(|| default_series.to_string());
    let frame_uid = frame_uid.unwrap_or_else(|| default_frame.to_string());

    let Some(output_dir) = output_dir else {
        return Err("missing required --output-dir <DIR>".into());
    };
    if let Some(nifti_path) = from_nifti {
        if geom_flags_used || enhanced_mr || dwi || qiba_msk || qiba_msk_enhanced_rigid {
            return Err(
                "--dims, --spacing, --origin, --enhanced-mr, --dwi, --qiba-msk, and --qiba-msk-enhanced-rigid cannot be combined with --from-nifti"
                    .into(),
            );
        }
        return generate_from_nifti(
            &nifti_path,
            &output_dir,
            &series_description,
            &study_uid,
            &series_uid,
            &frame_uid,
        );
    }
    if usize::from(dwi)
        + usize::from(enhanced_mr)
        + usize::from(qiba_msk)
        + usize::from(qiba_msk_enhanced_rigid)
        > 1
    {
        return Err(
            "--dwi, --enhanced-mr, --qiba-msk, and --qiba-msk-enhanced-rigid are mutually exclusive"
                .into(),
        );
    }
    if (qiba_msk || qiba_msk_enhanced_rigid) && (geom_flags_used || series_desc_used) {
        return Err(
            "--dims, --spacing, --origin, and --series-description cannot be combined with --qiba-msk or --qiba-msk-enhanced-rigid"
                .into(),
        );
    }
    let cfg = GenerateArgs {
        output_dir,
        series_description,
        study_uid,
        series_uid,
        frame_uid,
        dims,
        spacing_mm,
        origin_lps_mm,
        enhanced_mr,
        dwi,
        qiba_msk,
        qiba_msk_enhanced_rigid,
    };
    if cfg.qiba_msk_enhanced_rigid {
        generate_qiba_msk_enhanced_rigid_phantom(&cfg)
    } else if cfg.qiba_msk {
        generate_qiba_msk_phantom(&cfg)
    } else if cfg.dwi {
        generate_dwi_phantom(&cfg)
    } else {
        generate_phantom(&cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_geometry_accepts_identical_and_rejects_ap_lr_and_si_pixel_flips() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let cfg = GenerateArgs {
            output_dir: src.clone(),
            series_description: "T1W_3D_PHANTOM".to_string(),
            study_uid: "2.25.1000000000000000000000000000000000001".to_string(),
            series_uid: "2.25.1000000000000000000000000000000000002".to_string(),
            frame_uid: "2.25.1000000000000000000000000000000000003".to_string(),
            dims: [32, 32, 32],
            spacing_mm: [5.0, 5.0, 5.0],
            origin_lps_mm: [-80.0, -80.0, -80.0],
            enhanced_mr: false,
            dwi: false,
            qiba_msk: false,
            qiba_msk_enhanced_rigid: false,
        };
        generate_phantom(&cfg).unwrap();

        let (c_dist, l_dist) = verify_geometry_match(&src, &src, 4.0).unwrap();
        assert!(c_dist < 1e-9);
        assert!(l_dist < 1e-9);

        let mut src_files: Vec<PathBuf> = fs::read_dir(&src)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        src_files.sort();

        for flip in ["ap_rows", "lr_cols", "si_slices"] {
            let flipped = dir.path().join(flip);
            fs::create_dir_all(&flipped).unwrap();
            let raw_slices: Vec<Vec<u16>> = src_files
                .iter()
                .map(|p| {
                    let obj = open_file(p).unwrap();
                    let bytes = obj.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
                        .collect()
                })
                .collect();

            for (k, path) in src_files.iter().enumerate() {
                let mut obj = open_file(path).unwrap();
                let mut pix = match flip {
                    "si_slices" => raw_slices[src_files.len() - 1 - k].clone(),
                    _ => raw_slices[k].clone(),
                };
                if flip == "ap_rows" {
                    // Reverse rows while keeping DICOM IOP/IPP unchanged.
                    let mut out = vec![0_u16; 32 * 32];
                    for r in 0..32 {
                        let dst_r = 31 - r;
                        out[dst_r * 32..(dst_r + 1) * 32]
                            .copy_from_slice(&pix[r * 32..(r + 1) * 32]);
                    }
                    pix = out;
                } else if flip == "lr_cols" {
                    // Reverse columns while keeping DICOM IOP/IPP unchanged.
                    for r in 0..32 {
                        pix[r * 32..(r + 1) * 32].reverse();
                    }
                }
                obj.put_element(DataElement::new(
                    tags::PIXEL_DATA,
                    VR::OW,
                    PrimitiveValue::U16(pix.into()),
                ));
                let dst_path = flipped.join(path.file_name().unwrap());
                obj.write_to_file(&dst_path).unwrap();
            }

            let err = verify_geometry_match(&src, &flipped, 4.0).unwrap_err();
            assert!(
                err.to_string().contains("mismatch"),
                "expected {flip} flip to fail geometry verification, got {err}"
            );
        }
    }

    #[test]
    fn from_nifti_writes_valid_classic_mr_series_preserving_lps_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let nii_path = dir.path().join("ref.nii.gz");
        let mut arr = ndarray::Array3::<f32>::zeros((4, 3, 2));
        arr[[3, 2, 1]] = 800.0;
        arr[[1, 0, 0]] = 200.0;
        let affine_ras = [
            [-3.0, 0.0, 0.0, 12.0],
            [0.0, -3.0, 0.0, 9.0],
            [0.0, 0.0, 4.0, -4.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        NiftiVolume::write_f32(&nii_path, &arr, affine_ras).unwrap();

        let out_dir = dir.path().join("dcm");
        generate_from_nifti(
            &nii_path,
            &out_dir,
            "ABDOMEN_MR",
            "2.25.88881",
            "2.25.88882",
            "2.25.88883",
        )
        .unwrap();

        let summary = pride_dicom::provenance::check_source_directory(&out_dir, false).unwrap();
        assert_eq!(summary.classic_mr_count, 2);
        assert_eq!(summary.enhanced_mr_count, 0);

        let geom = measure_dicom_dir(&out_dir).unwrap();
        // Voxel (3,2,1) in LPS = (-(12 - 9), -(9 - 6), -4 + 4) = (-3, -3, 0); weight 800 vs 200.
        assert!((geom.landmark_lps_mm[0] - (-3.0)).abs() < 1e-3);
        assert!((geom.landmark_lps_mm[1] - (-3.0)).abs() < 1e-3);
        assert!(geom.landmark_lps_mm[2].abs() < 1e-3);
    }

    #[test]
    fn from_nifti_handles_reversed_slices_tiny_signal_range_and_rejects_non_finite() {
        let dir = tempfile::tempdir().unwrap();
        let nii_path = dir.path().join("lpi_tiny.nii.gz");
        let mut arr = ndarray::Array3::<f32>::zeros((3, 3, 3));
        arr[[1, 1, 0]] = 7e-13_f32;
        arr[[2, 2, 2]] = 3.5e-13_f32;
        // Negative-determinant affine (LPI: +k runs toward -S, so normal_alignment < 0).
        let affine_ras = [
            [-2.0, 0.0, 0.0, 6.0],
            [0.0, -2.0, 0.0, 6.0],
            [0.0, 0.0, -5.0, 10.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        NiftiVolume::write_f32(&nii_path, &arr, affine_ras).unwrap();

        let out_dir = dir.path().join("dcm_lpi");
        generate_from_nifti(
            &nii_path,
            &out_dir,
            "LPI_TINY",
            "2.25.99991",
            "2.25.99992",
            "2.25.99993",
        )
        .unwrap();

        let mut prev_z = f64::NEG_INFINITY;
        let mut max_sv = 0_u16;
        let mut min_sv = u16::MAX;
        for idx in 1..=3 {
            let obj = open_file(out_dir.join(format!("IM_{idx:04}.dcm"))).unwrap();
            assert!(obj.element(tags::MANUFACTURER).is_ok());
            assert!(obj.element(tags::POSITION_REFERENCE_INDICATOR).is_ok());
            assert_eq!(
                read_trimmed_str(&obj, tags::VOILUT_FUNCTION).as_deref(),
                Some("LINEAR_EXACT")
            );
            let ww: f64 = read_trimmed_str(&obj, tags::WINDOW_WIDTH)
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                ww.is_finite() && ww > 0.0,
                "expected positive WindowWidth with LINEAR_EXACT, got {ww}"
            );
            assert_eq!(
                obj.element(tags::INSTANCE_NUMBER)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim(),
                idx.to_string()
            );
            let ipp = read_fixed_floats::<3>(&obj, tags::IMAGE_POSITION_PATIENT).unwrap();
            assert!(
                ipp[2] > prev_z,
                "expected monotonic increasing IPP z along slice normal: {prev_z} -> {}",
                ipp[2]
            );
            prev_z = ipp[2];
            let bytes = obj.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
            for &[lo, hi] in bytes.as_chunks::<2>().0 {
                let sv = u16::from_le_bytes([lo, hi]);
                min_sv = min_sv.min(sv);
                max_sv = max_sv.max(sv);
            }
        }
        assert!(
            max_sv > min_sv + 1000,
            "tiny 0..7e-13 signal range must retain full dynamic range, got min={min_sv} max={max_sv}"
        );

        // Non-finite voxel must be rejected cleanly.
        let bad_nii = dir.path().join("nan.nii.gz");
        arr[[0, 0, 0]] = f32::NAN;
        NiftiVolume::write_f32(&bad_nii, &arr, affine_ras).unwrap();
        let err = generate_from_nifti(
            &bad_nii,
            &dir.path().join("dcm_nan"),
            "NAN_TEST",
            "2.25.99994",
            "2.25.99995",
            "2.25.99996",
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-finite"), "got: {err}");
    }

    #[test]
    fn generate_enhanced_mr_phantom_passes_catalog_and_stack_validation() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("enhanced");
        let cfg = GenerateArgs {
            output_dir: out_dir.clone(),
            series_description: "T1W_ENHANCED_PHANTOM".to_string(),
            study_uid: "2.25.2000000000000000000000000000000000001".to_string(),
            series_uid: "2.25.2000000000000000000000000000000000002".to_string(),
            frame_uid: "2.25.2000000000000000000000000000000000003".to_string(),
            dims: [12, 12, 6],
            spacing_mm: [1.5, 1.5, 2.0],
            origin_lps_mm: [-9.0, -9.0, -6.0],
            enhanced_mr: true,
            dwi: false,
            qiba_msk: false,
            qiba_msk_enhanced_rigid: false,
        };
        generate_phantom(&cfg).unwrap();

        let summary = pride_dicom::provenance::check_source_directory(&out_dir, true).unwrap();
        assert_eq!(summary.classic_mr_count, 0);
        assert_eq!(summary.enhanced_mr_count, 1);

        let catalog = pride_dicom::catalog::DicomCatalog::scan(&out_dir).unwrap();
        assert_eq!(catalog.series.len(), 1);
        let frames = catalog.series.values().next().unwrap();
        assert_eq!(frames.len(), 6);
        let path = out_dir.join("ENHANCED_0001.dcm");
        let validated = pride_dicom::writer::validate_reference_stack(&[path], true).unwrap();
        assert_eq!(validated, 6);
    }

    #[test]
    fn generate_dwi_phantom_passes_4d_validation_and_commissioning_ready() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("dwi");
        let cfg = GenerateArgs {
            output_dir: out_dir.clone(),
            series_description: "DWI_4D_PHANTOM".to_string(),
            study_uid: "2.25.3000000000000000000000000000000000001".to_string(),
            series_uid: "2.25.3000000000000000000000000000000000002".to_string(),
            frame_uid: "2.25.3000000000000000000000000000000000003".to_string(),
            dims: [12, 12, 6],
            spacing_mm: [2.0, 2.0, 2.0],
            origin_lps_mm: [-12.0, -12.0, -6.0],
            enhanced_mr: false,
            dwi: true,
            qiba_msk: false,
            qiba_msk_enhanced_rigid: false,
        };
        generate_dwi_phantom(&cfg).unwrap();

        let summary = pride_dicom::provenance::check_source_directory(&out_dir, false).unwrap();
        assert_eq!(summary.classic_mr_count, 48);

        let mut paths: Vec<PathBuf> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        let (nz, nt) = pride_dicom::writer::validate_reference_4d_dwi_stack(&paths, false).unwrap();
        assert_eq!((nz, nt), (6, 8));

        let (_, probe) = pride_dicom::probe::probe_directory(&out_dir, false).unwrap();
        let comm = pride_dicom::commission::analyze_probe_report(&probe);
        let dwi_compat = comm
            .app_compatibility
            .iter()
            .find(|a| a.app_id == "webapp-4d-dwi")
            .unwrap();
        assert_eq!(
            dwi_compat.status,
            pride_dicom::commission::CommissioningStatus::Ready
        );
    }

    #[test]
    fn generate_qiba_msk_phantom_passes_commissioning_ready() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("qiba-knee");
        let cfg = GenerateArgs {
            output_dir: out_dir.clone(),
            series_description: String::new(),
            study_uid: "2.25.4000000000000000000000000000000000001".to_string(),
            series_uid: "2.25.4000000000000000000000000000000000002".to_string(),
            frame_uid: "2.25.4000000000000000000000000000000000003".to_string(),
            dims: [32, 32, 32],
            spacing_mm: [1.0, 1.0, 1.0],
            origin_lps_mm: [0.0, 0.0, 0.0],
            enhanced_mr: false,
            dwi: false,
            qiba_msk: true,
            qiba_msk_enhanced_rigid: false,
        };
        generate_qiba_msk_phantom(&cfg).unwrap();

        let summary = pride_dicom::provenance::check_source_directory(&out_dir, true).unwrap();
        assert_eq!(summary.classic_mr_count, 24);
        assert_eq!(summary.enhanced_mr_count, 0);

        let (_, probe) = pride_dicom::probe::probe_directory(&out_dir, false).unwrap();
        let comm = pride_dicom::commission::analyze_probe_report(&probe);
        assert_eq!(comm.recommended_qiba_registration, "for-identity");
        let qiba_compat = comm
            .app_compatibility
            .iter()
            .find(|a| a.app_id == "qiba-msk")
            .unwrap();
        assert_eq!(
            qiba_compat.status,
            pride_dicom::commission::CommissioningStatus::Ready
        );
    }

    #[test]
    fn qiba_msk_rejects_overlong_series_uid_before_writing_files() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("overlong");
        // Valid 64-char base UID would overflow 64 chars once `.10` / `.1.0` suffixes are appended.
        let uid64 = format!("2.25.{}", "1".repeat(59));
        assert_eq!(uid64.len(), 64);
        assert!(validate_dicom_uid(&uid64, "base").is_ok());
        assert!(validate_dicom_uid("2.25.01", "leading_zero").is_err());
        assert!(validate_dicom_uid("2.25..1", "empty_comp").is_err());
        // ITU-T X.660 / DICOM PS3.5 Chapter 9 OID root checks.
        assert!(validate_dicom_uid("9", "single_component").is_err());
        assert!(validate_dicom_uid("3.40", "bad_root").is_err());
        assert!(validate_dicom_uid("1.40", "bad_second_root1").is_err());
        assert!(validate_dicom_uid("0.40", "bad_second_root0").is_err());
        assert!(validate_dicom_uid("1.39", "valid_root1_max").is_ok());
        assert!(validate_dicom_uid("2.999.1", "valid_root2_large_second").is_ok());

        // Enhanced MR writes a single `.1` SOP UID, so a 62-char Series UID with 10 frames fits in 64 chars.
        let uid62 = format!("2.25.{}", "1".repeat(57));
        assert_eq!(uid62.len(), 62);
        let enh_dir = dir.path().join("enh62");
        let enh_cfg = GenerateArgs {
            output_dir: enh_dir.clone(),
            series_description: "T1W_ENH62".to_string(),
            study_uid: "2.25.4000000000000000000000000000000000001".to_string(),
            series_uid: uid62,
            frame_uid: "2.25.4000000000000000000000000000000000003".to_string(),
            dims: [8, 8, 10],
            spacing_mm: [1.0, 1.0, 1.0],
            origin_lps_mm: [0.0, 0.0, 0.0],
            enhanced_mr: true,
            dwi: false,
            qiba_msk: false,
            qiba_msk_enhanced_rigid: false,
        };
        generate_phantom(&enh_cfg).unwrap();
        assert!(enh_dir.join("ENHANCED_0001.dcm").is_file());

        let cfg = GenerateArgs {
            output_dir: out_dir.clone(),
            series_description: String::new(),
            study_uid: "2.25.4000000000000000000000000000000000001".to_string(),
            series_uid: uid64,
            frame_uid: "2.25.4000000000000000000000000000000000003".to_string(),
            dims: [32, 32, 32],
            spacing_mm: [1.0, 1.0, 1.0],
            origin_lps_mm: [0.0, 0.0, 0.0],
            enhanced_mr: false,
            dwi: false,
            qiba_msk: true,
            qiba_msk_enhanced_rigid: false,
        };
        let err = generate_qiba_msk_phantom(&cfg).unwrap_err();
        assert!(err.to_string().contains("length"), "got: {err}");
        assert!(
            !out_dir.exists(),
            "output directory must not be created when UID validation fails"
        );
    }

    #[test]
    fn verify_qiba_mask_centroid_accepts_match_and_rejects_displaced_mask() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("derived");
        fs::create_dir_all(&out_dir).unwrap();
        // 8x8 sagittal slice with a single labeled voxel at (r=2, c=4):
        // IPP=(1.5, -10.0, 20.0), IOP=(0,1,0, 0,0,-1), spacing=2.0 mm -> LPS=(1.5, -2.0, 16.0).
        let mut pixels = vec![0_u16; 64];
        pixels[2 * 8 + 4] = 2;
        write_philips_sagittal_slice(
            &out_dir.join("S01_IM_0001.dcm"),
            "2.25.5001",
            "2.25.5002",
            "QIBA MSK Cartilage Labels",
            101,
            "2.25.5003",
            "2.25.5002.1",
            1,
            8,
            8,
            2.0,
            [1.5, -10.0, 20.0],
            3.0,
            None,
            0.0,
            1.0,
            pixels,
        )
        .unwrap();

        let (actual, count, dist) =
            verify_qiba_mask_centroid(&out_dir, [1.5, -2.0, 16.0], 1.0).unwrap();
        assert_eq!(count, 1);
        assert!(dist < 1e-6, "actual={actual:?}");

        let err = verify_qiba_mask_centroid(&out_dir, [1.5, 48.0, 16.0], 4.0).unwrap_err();
        assert!(err.to_string().contains("centroid mismatch"), "got: {err}");
    }

    #[test]
    fn generate_qiba_msk_enhanced_rigid_phantom_passes_commissioning_rigid() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("qiba-enh-rigid");
        let cfg = GenerateArgs {
            output_dir: out_dir.clone(),
            series_description: String::new(),
            study_uid: "2.25.6000000000000000000000000000000000001".to_string(),
            series_uid: "2.25.6000000000000000000000000000000000002".to_string(),
            frame_uid: "2.25.6000000000000000000000000000000000003".to_string(),
            dims: [32, 32, 32],
            spacing_mm: [1.0, 1.0, 1.0],
            origin_lps_mm: [0.0, 0.0, 0.0],
            enhanced_mr: false,
            dwi: false,
            qiba_msk: false,
            qiba_msk_enhanced_rigid: true,
        };
        generate_qiba_msk_enhanced_rigid_phantom(&cfg).unwrap();

        let summary = pride_dicom::provenance::check_source_directory(&out_dir, true).unwrap();
        assert_eq!(summary.classic_mr_count, 0);
        assert_eq!(summary.enhanced_mr_count, 3);

        // Verify required multi-frame dimension and MR frame-type metadata on Enhanced MR output.
        for name in ["dess_enhanced.dcm", "t1rho_enhanced.dcm", "t2_enhanced.dcm"] {
            let obj = open_file(out_dir.join(name)).unwrap();
            assert_eq!(
                read_trimmed_str(&obj, tags::COMPLEX_IMAGE_COMPONENT).as_deref(),
                Some("MAGNITUDE")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::ACQUISITION_CONTRAST).as_deref(),
                Some("UNKNOWN")
            );
            assert!(obj.element(tags::DIMENSION_ORGANIZATION_SEQUENCE).is_ok());
            assert!(obj.element(tags::DIMENSION_INDEX_SEQUENCE).is_ok());
            let shared = obj
                .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
                .unwrap()
                .items()
                .unwrap();
            let frame_type_items = shared[0]
                .element(tags::MR_IMAGE_FRAME_TYPE_SEQUENCE)
                .unwrap()
                .items()
                .unwrap();
            assert_eq!(
                read_trimmed_str(&frame_type_items[0], tags::COMPLEX_IMAGE_COMPONENT).as_deref(),
                Some("MAGNITUDE")
            );
            assert_eq!(
                read_trimmed_str(&frame_type_items[0], tags::ACQUISITION_CONTRAST).as_deref(),
                Some("UNKNOWN")
            );
            let per_frames = obj
                .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
                .unwrap()
                .items()
                .unwrap();
            assert_eq!(per_frames.len(), 8);
            for pf in per_frames {
                let fc = &pf
                    .element(tags::FRAME_CONTENT_SEQUENCE)
                    .unwrap()
                    .items()
                    .unwrap()[0];
                let in_stack = fc
                    .element(tags::IN_STACK_POSITION_NUMBER)
                    .unwrap()
                    .to_int::<u32>()
                    .unwrap();
                let temp_idx = fc
                    .element(tags::TEMPORAL_POSITION_INDEX)
                    .unwrap()
                    .to_int::<u32>()
                    .unwrap();
                let dim_vals: Vec<u32> = fc
                    .element(tags::DIMENSION_INDEX_VALUES)
                    .unwrap()
                    .to_multi_int::<u32>()
                    .unwrap();
                assert_eq!(dim_vals, vec![in_stack, temp_idx]);
            }
        }

        let (_, probe) = pride_dicom::probe::probe_directory(&out_dir, false).unwrap();
        let comm = pride_dicom::commission::analyze_probe_report(&probe);
        // Distinct FrameOfReferenceUIDs recommend `registration=rigid` with Caution status.
        assert_eq!(comm.recommended_qiba_registration, "rigid");
        let qiba_compat = comm
            .app_compatibility
            .iter()
            .find(|a| a.app_id == "qiba-msk")
            .unwrap();
        assert_eq!(
            qiba_compat.status,
            pride_dicom::commission::CommissioningStatus::Caution
        );
    }
}
