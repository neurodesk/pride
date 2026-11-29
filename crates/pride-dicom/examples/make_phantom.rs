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

fn generate_phantom(cfg: &GenerateArgs) -> Result<(), Box<dyn Error>> {
    let [nx, ny, nz] = cfg.dims;
    let [dx, dy, dz] = cfg.spacing_mm;
    if dx <= 0.0 || dy <= 0.0 || dz <= 0.0 {
        return Err("spacing values must be positive".into());
    }
    let rows_u16 = u16::try_from(ny).map_err(|_| "rows exceed u16::MAX")?;
    let cols_u16 = u16::try_from(nx).map_err(|_| "columns exceed u16::MAX")?;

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

    let mut from_nifti: Option<PathBuf> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut series_description = "T1W_3D_PHANTOM".to_string();
    let mut study_uid = "2.25.1000000000000000000000000000000000001".to_string();
    let mut series_uid = "2.25.1000000000000000000000000000000000002".to_string();
    let mut frame_uid = "2.25.1000000000000000000000000000000000003".to_string();
    let mut dims = [32usize, 32, 32];
    let mut spacing_mm = [1.0_f64, 1.0, 1.0];
    let mut origin_lps_mm = [-16.0_f64, -16.0, -16.0];
    let mut enhanced_mr = false;
    let mut dwi = false;
    let mut generator_flags_used = false;

    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "--enhanced-mr" {
            enhanced_mr = true;
            generator_flags_used = true;
            i += 1;
            continue;
        }
        if flag == "--dwi" {
            dwi = true;
            generator_flags_used = true;
            i += 1;
            continue;
        }
        let next = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag {
            "--from-nifti" => from_nifti = Some(PathBuf::from(next)),
            "--output-dir" => output_dir = Some(PathBuf::from(next)),
            "--series-description" => series_description = next.clone(),
            "--study-uid" => study_uid = next.clone(),
            "--series-uid" => series_uid = next.clone(),
            "--frame-uid" => frame_uid = next.clone(),
            "--dims" => {
                dims = parse_triple_usize(next)?;
                generator_flags_used = true;
            }
            "--spacing" => {
                spacing_mm = parse_triple_f64(next, 'x')?;
                generator_flags_used = true;
            }
            "--origin" => {
                origin_lps_mm = parse_triple_f64(next, ',')?;
                generator_flags_used = true;
            }
            other => return Err(format!("unknown flag '{other}'").into()),
        }
        i += 2;
    }

    let Some(output_dir) = output_dir else {
        return Err("missing required --output-dir <DIR>".into());
    };
    if let Some(nifti_path) = from_nifti {
        if generator_flags_used {
            return Err(
                "--dims, --spacing, --origin, --enhanced-mr, and --dwi cannot be combined with --from-nifti"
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
    if dwi && enhanced_mr {
        return Err("--dwi and --enhanced-mr cannot be combined".into());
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
    };
    if cfg.dwi {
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
            .find(|a| a.app_id == "dwidenoise")
            .unwrap();
        assert_eq!(
            dwi_compat.status,
            pride_dicom::commission::CommissioningStatus::Ready
        );
    }
}
