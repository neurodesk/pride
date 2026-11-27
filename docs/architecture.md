# Architecture & QIBA MSK Design Record

## 1. Four Runtime Tiers for Neurodesk Apps on Philips PRIDE

| Tier | Mechanism | Target Workloads | Notes |
| :--- | :--- | :--- | :--- |
| **Tier 1: Native CLI** | Statically linked Rust / C++ Windows `.exe` (`+crt-static`) | `probe`, `QSMxT` (`qsmxt.exe`), MAPSS fitting, rigid registration | Lowest operational risk on offline scanner consoles. |
| **Tier 2: Portable CPU ONNX** | In-process Rust `ort` or `neurodesk/webapps` portable CLI + pinned `.onnx` + app-local VC++ 14.40+ DLLs | `SynthSeg`, **DOSMA `goyal_sagittal` 2D U-Net**, future Neurodesk DL apps | Primary long-term target; shares `.onnx` weights and golden parity fixtures with `neurodesk/webapps`. |
| **Tier 3: Embedded Windows Python** | Relocatable `python-build-standalone` + frozen wheelhouse | Escape hatch only (e.g., `pyMSKT`/VTK meshing if required later) | Avoid for MVP due to offline DLL/size fragility. |
| **Tier 4: Linux Neurocontainer Sidecar** | `pride-runner` keeps PRIDE export/publish on the scanner host and offloads compute over approved LAN | Heavy 3D GPU models (`nnunet_knee`), FreeSurfer, FSL | Opt-in only at sites with approved scanner-VLAN compute appliances. |

## 2. Why PRIDE Uses DICOM Directly (Not MRD) for DOSMA / QIBA MSK

- OpenRecon requires ISMRMRD (MRD) solely because Siemens ICE streams MRD. Inside `neurocontainers/recipes/openmsk/openmsk.py`, the wrapper builds a two-echo RSS NIfTI for segmentation and synthesizes classic two-echo DICOM because DOSMA (`QDess.from_dicom`) consumes DICOM natively.
- Philips PRIDE exports DICOM natively for multiple selected series in one job (`<guid> <UID_DESS,UID_T1rho,UID_T2>`), matching multi-series DESS + MAPSS fusion.
- Because T1rho and T2 come from **MAPSS** rather than qDESS analytical T2, DESS is used strictly for cartilage segmentation, avoiding GE-private `GL_AREA`/`TG` spoiler-tag synthesis entirely.

## 3. QIBA MSK Pipeline & Phase 0 Scanner Verification Checklist

Before implementing Phase 2 (`apps/qiba-msk`), run `apps/probe` on one anonymized Philips QIBA MSK exam (DESS + MAPSS T1rho + MAPSS T2) and verify:

1. **Export format & directory shape:** Whether DESS and MAPSS export as Classic MR (`1.2.840.10008.5.1.4.1.1.4`) or Enhanced MR (`...4.1`), and whether multi-UID `PrideImportExport_win_cs.exe` creates one `DICOM_<id>` tree.
2. **MAPSS timing & scaling metadata:** Which DICOM attributes store spin-lock time (`TSL`) and T2-prep `TE`, whether T1rho and T2 live in separate `SeriesInstanceUID`s or one interleaved series, and whether Philips private `ScaleSlope (2005,xx0E)` varies across echoes (`distinct_scaling_count > 1` in `dicom-probe.json`).
3. **Philips DESS domain shift:** `goyal_sagittal` (`sagittal_best_model.h5`) was trained on Siemens and GE qDESS scans (0 Philips scans). Benchmark the ONNX export offline against expert labels on real Philips DESS (Echo 1 vs Echo 2 vs FP-rescaled RSS) before scanner deployment.
4. **QIBA MSK §3.7–3.8 alignment & compartments:** QIBA §3.7 aligns morphology and all T1rho/T2 volumes onto the **first T1rho-weighted volume**. Map thin DESS cartilage masks onto thick MAPSS slices with partial-volume-aware projection (and rigid registration for inter-series knee motion), fit `S(t) = S0 * exp(-t / T)` with bounded NLLS in Philips FP signal space, and partition femoral cartilage into trochlea + medial/lateral femoral condyles alongside patella and medial/lateral tibia.
5. **PRIDE multi-series & report import:** Verify that `PrideInternalOutputseries\<guid>` imports 4 distinct derived `SeriesInstanceUID`s (`S01_IM_*.dcm` .. `S04_IM_*.dcm`), confirm whether Philips console viewers display physical `ms`/`ppm` values from `RescaleSlope`, `(2005,xx0E)`, or `RWVM`, and confirm whether burned-in QC reports must use Classic MR rather than Secondary Capture.

## 4. Source Integrity, BIDS Provenance, and Classic MR Quantitative Extensions

- **Upfront export integrity (`pride-runner check-source` / `run` preflight):** Every exported `DICOM_<id>` tree is validated before running an app engine to reject mixed-patient exports, mixed-study exports, and Enhanced MR series when `allow_enhanced_mr = false` in `app.toml`, while skipping genuine `DICOMDIR` directory objects.
- **QSMxT / BIDS provenance (`pride_dicom::provenance`):** Native BIDS apps can bind BIDS `sub-` labels against DICOM `PatientID`/`PatientName`, verify paired magnitude/phase NIfTI + JSON sidecars against Classic MR series (supporting both `ImageType` phase markers and QSMxT v9.22.0's `SeriesDescription` phase fallback), select primary `*_Chimap.nii(.gz)` maps while ignoring `desc-*_Chimap` derivatives, and detect overwritten BIDS outputs or primary conversion failures in `dicom-convert` logs.
- **Direct NIfTI-grid export (`write_nifti_grid_classic_series`):** Alongside physical `LPS -> RAS` stack resampling (`write_derived_classic_series`), `pride-dicom` supports direct orthogonal NIfTI-grid export for cropped or axial-working-grid maps, reusing clean source `PixelSpacing`/`SliceThickness`/`SpacingBetweenSlices` DS strings within `1e-4 mm` on matched planes and minting a fresh `FrameOfReferenceUID` (while omitting `SourceImageSequence`) when output planes do not coincide with source slices.
- **Classic MR quantitative extensions (DICOM PS3.3 §A.4.3 / PS3.2 §7.3):** Because Classic MR Image Storage (`1.2.840.10008.5.1.4.1.1.4`) does not require Modality LUT Rescale or `RealWorldValueMappingSequence` in its standard IOD modules, `RescaleSlope`/`RescaleIntercept`, `RealWorldValueMappingSequence`, and Philips private scale tags are encoded as Standard Extended SOP Class quantitative extensions. Philips/PRIDE and RWVM/Rescale-aware readers recover physical `ppm`/`ms` values identically, while generic Classic MR viewers display the linearly rescaled unsigned `0–65535` intensities.
