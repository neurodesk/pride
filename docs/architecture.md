# Architecture & QIBA MSK Design Record

## 1. Four Runtime Tiers for Neurodesk Apps on Philips PRIDE

| Tier | Mechanism | Target Workloads | Notes |
| :--- | :--- | :--- | :--- |
| **Tier 1: Native CLI** | Statically linked Rust / C++ Windows `.exe` (`+crt-static`) | `probe`, `QSMxT` (`qsmxt.exe`), MAPSS fitting, rigid registration | Lowest operational risk on offline scanner consoles. |
| **Tier 2: Portable CPU ONNX** | Pure-Rust in-process `tract-onnx` (`pride-qiba::onnx`, zero VC++ DLLs) or `neurodesk/webapps` portable CLI (`SynthSeg`) + pinned `.onnx` + app-local VC++ 14.40+ DLLs | `SynthSeg`, **DOSMA `goyal_sagittal` 2D U-Net**, future Neurodesk DL apps | Primary long-term target; shares `.onnx` weights and golden parity fixtures with `neurodesk/webapps`. |
| **Tier 3: Embedded Windows Python** | Relocatable `python-build-standalone` + frozen wheelhouse | Escape hatch only (e.g., `pyMSKT`/VTK meshing if required later) | Avoid for MVP due to offline DLL/size fragility. |
| **Tier 4: Linux Neurocontainer Sidecar** | `pride-runner` keeps PRIDE export/publish on the scanner host and offloads compute over approved LAN | Heavy 3D GPU models (`nnunet_knee`), FreeSurfer, FSL | Opt-in only at sites with approved scanner-VLAN compute appliances. |

## 2. Why PRIDE Uses DICOM Directly (Not MRD) for DOSMA / QIBA MSK

- OpenRecon requires ISMRMRD (MRD) solely because Siemens ICE streams MRD. Inside `neurocontainers/recipes/openmsk/openmsk.py`, the wrapper builds a two-echo RSS NIfTI for segmentation and synthesizes classic two-echo DICOM because DOSMA (`QDess.from_dicom`) consumes DICOM natively.
- Philips PRIDE exports DICOM natively for multiple selected series in one job (`<guid> <UID_DESS,UID_T1rho,UID_T2>`), matching multi-series DESS + MAPSS fusion.
- Because T1rho and T2 come from **MAPSS** rather than qDESS analytical T2, DESS is used strictly for cartilage segmentation, avoiding GE-private `GL_AREA`/`TG` spoiler-tag synthesis entirely.

## 3. QIBA MSK Pipeline & Phase 0 Scanner Verification Checklist

The Phase 2 Rust engine (`crates/pride-qiba` + `crates/pride-runner/src/engines/qiba_msk.rs`) is implemented for Classic MR (`allow_enhanced_mr = false`) with explicit per-role `timing_source` configuration (`trigger_time` / `echo_time` / `inversion_time`), `for-identity` sub-voxel projection, variable-projection 1-D bounded Brent fitting (`[1, 200] ms` T1rho, `[1, 150] ms` T2, `R^2 >= 0.70`, boundary hits mapped to `NaN`), cell-exact `S01..S03` Classic MR export, and burned-in `S04` QC report.

Before releasing an offline Windows `apps/qiba-msk` bundle, run `apps/probe` on one anonymized Philips QIBA MSK exam (DESS + MAPSS T1rho + MAPSS T2) and complete these release gates:

1. **Export format & directory shape:** Confirm Classic MR (`1.2.840.10008.5.1.4.1.1.4`) vs Enhanced MR (`...4.1`) export (Enhanced MR requires a dedicated Enhanced reference writer before enabling `allow_enhanced_mr = true`), and verify multi-UID `PrideImportExport_win_cs.exe` directory layout.
2. **MAPSS timing & scaling metadata:** Confirm which DICOM attributes store spin-lock time (`TSL`) and T2-prep `TE` and update `timing_source` in `apps/qiba-msk/app.toml` accordingly; confirm separate `SeriesInstanceUID`s for T1rho and T2 and whether Philips private `ScaleSlope (2005,xx0E)` varies across contrasts (`distinct_scaling_count > 1`).
3. **ONNX export, label schema parity, & GPL-3.0 licensing:** Upstream DOSMA model weights are published under GPL-3.0-only. Produce a verified ONNX export (`scripts/export-goyal-sagittal-onnx.py`) + reviewed golden parity fixture JSON (`PARITY-FIXTURE.json`, required by `scripts/build-bundle.ps1 -App qiba-msk -ParityFixture` with strict schema: integer `schema_version >= 1`, 64-hex `model_sha256` matching the pinned `.onnx`, literal string `status: "passed"`, literal boolean `rust_tract_onnx_verified: true`, and numeric `min_cartilage_dice` in `[0.99, 1.0]`), pin `file_sha256` / `archive_sha256` / `source_url` for `dosma-goyal-sagittal-onnx` in `apps/qiba-msk/app.toml`, and record the licensing decision in `THIRD_PARTY_NOTICES.txt`. Pure-Rust in-process `tract-onnx` inference (`pride-qiba::onnx`) requires zero external segmenter binaries or VC++ DLLs; `CliCartilageSegmenter` remains supported if a manifest explicitly declares `qiba-seg-cli`.
4. **QIBA MSK §3.7–3.8 alignment & rigid extension:** Phase 2 implements `registration=for-identity` (strict `FrameOfReferenceUID` match + dynamic `ceil(target_spacing / source_spacing)` supersampling using actual inter-slice center step, `>= 50%` occupancy threshold). Rigid registration (`registration=rigid`) is deferred to Phase 2b.
5. **PRIDE multi-series & report import:** Verify that `PrideInternalOutputseries\<guid>` imports fixed-index derived series (`S01` labels, `S02` T1rho, optional `S03` T2, `S04` burned-in 512x512 Classic MR QC report) and confirm Philips console rendering of `RescaleSlope = 0.01`, `(2005,xx0E)`, and `RWVM`.

## 4. Source Integrity, BIDS Provenance, and Classic MR Quantitative Extensions

- **Upfront export integrity (`pride-runner check-source` / `run` preflight):** Every exported `DICOM_<id>` tree is validated before running an app engine to reject mixed-patient exports, mixed-study exports, and Enhanced MR series when `allow_enhanced_mr = false` in `app.toml`, while skipping genuine `DICOMDIR` directory objects.
- **QSMxT / BIDS provenance (`pride_dicom::provenance`):** Native BIDS apps can bind BIDS `sub-` labels against DICOM `PatientID`/`PatientName`, verify paired magnitude/phase NIfTI + JSON sidecars against Classic MR series (supporting both `ImageType` phase markers and QSMxT v9.22.0's `SeriesDescription` phase fallback), select primary `*_Chimap.nii(.gz)` maps while ignoring `desc-*_Chimap` derivatives, and detect overwritten BIDS outputs or primary conversion failures in `dicom-convert` logs.
- **Direct NIfTI-grid export (`write_nifti_grid_classic_series`):** Alongside physical `LPS -> RAS` stack resampling (`write_derived_classic_series`), `pride-dicom` supports direct orthogonal NIfTI-grid export for cropped or axial-working-grid maps, reusing clean source `PixelSpacing`/`SliceThickness`/`SpacingBetweenSlices` DS strings within `1e-4 mm` on matched planes and minting a fresh `FrameOfReferenceUID` (while omitting `SourceImageSequence`) when output planes do not coincide with source slices.
- **Classic MR quantitative extensions (DICOM PS3.3 §A.4.3 / PS3.2 §7.3):** Because Classic MR Image Storage (`1.2.840.10008.5.1.4.1.1.4`) does not require Modality LUT Rescale or `RealWorldValueMappingSequence` in its standard IOD modules, `RescaleSlope`/`RescaleIntercept`, `RealWorldValueMappingSequence`, and Philips private scale tags are encoded as Standard Extended SOP Class quantitative extensions. Philips/PRIDE and RWVM/Rescale-aware readers recover physical `ppm`/`ms` values identically, while generic Classic MR viewers display the linearly rescaled unsigned `0–65535` intensities.
