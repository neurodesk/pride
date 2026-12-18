# Repository Guidance (`neurodesk-pride`)

## Integration Contract

- Philips PRIDE invokes each package's entry point in one of two syntactically disjoint modes:
  - **Modern GUID mode (R11.1+ / R12.2.2+):** `<job-guid> <comma-separated-SeriesInstanceUIDs> [name=value ...]`. The GUID identifies the job workspace and is never passed to the exporter as a series identifier. Export source DICOM with `C:\Program Files (x86)\PMS\Mipnet91x64\PrideImportExport_win_cs.exe -p <export-directory> -t DICOM <SeriesInstanceUIDs>` using argument vectors (never shell interpolation), passing the SeriesInstanceUID list unchanged as a single comma-separated argument with no spaces; PRIDE auto-imports derived DICOMs from `<PrideInternalOutputseries>\<guid>`.
  - **Legacy ROID mode (R12.2.0 consoles without `Mipnet91x64\PrideImportExport_win_cs.exe`):** `<SeriesInstanceUID[:StudyUID]> [name=value ...]` (no `<job-guid>`; blank `" "` placeholders from `<CommandArguments>" "</CommandArguments>` are skipped). `pride-runner` synthesizes a fresh `legacy-<uuid>` workspace GUID, auto-discovers `G:\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` / `E:\Research\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` (or an absolute `PRIDE_EXPORTER` / `--exporter` override), passes per-series ROID arguments to `-t DICOM`, stamps `ProtocolName` from `SeriesDescription` (<= 58 chars) on private staged copies *before* Classic MR validation, explicitly re-imports via `-t IMPDicom`, verifies import completion (`pride-import.log` + cleared output dir), and removes the empty synthetic output folder.
- Keep all runner intermediates, processing logs, and a retained copy of derived DICOM under `<PrideInternalInputseries>\<guid>\<app>-work` (early trampoline launch logs live at `<PrideInternalInputseries>\<guid>\pride-launch.log` in GUID mode or `<PrideInternalInputseries>\pride-launch-legacy-<timestamp>-<pid>.log` in legacy ROID mode so `pride-launch.pl` never writes to a read-only installation directory or pre-creates `<app>-work`). Copy **only** completed, validated derived DICOM files into `<PrideInternalOutputseries>\<guid>`. Refuse pre-existing work directories and non-empty output directories.
- `perl/pride-launch.pl` is the universal thin PRIDE trampoline stamped into every package bundle. Keep all non-trivial job orchestration, validation, DICOM conversion, and publishing inside the Rust crates (`pride-core`, `pride-dicom`, `pride-runner`).
- Every app under `apps/<name>/` defines a declarative `app.toml` manifest. Generate and CI-check `apps/<name>/<App>.xml` from `app.toml` so PRIDE XML command arguments, accepted options, and defaults cannot drift.
- Run `pride-runner self-check --manifest app.toml` **before** invoking the PRIDE exporter so missing DLLs, broken runtimes, or corrupted model hashes fail fast.
- For scanner-aligned Classic MR outputs, clone the matching source slice (preserving patient/study/Frame of Reference context), sample derived NIfTI volumes in physical LPS coordinates (`LPS -> RAS`), assign fresh `2.25.<uuid>` Series/SOP UIDs, and keep Philips private scaling (`(2005,xx0D/xx0E)`, `(2005,xx09/xx0A)`) and private windows (`(2005,xx0F/xx10)`) consistent with the encoded values.
- For quantitative Philips MR reads (e.g., MAPSS T1rho/T2, DESS RSS), decode per-frame Philips floating-point signal values `FP = (SV * RS + RI) / (RS * SS)` whenever Philips private Scale Slope `(2005,xx0E)` is present. Never silently substitute defaults for missing acquisition timing metadata (such as spin-lock times `TSL`).
- Offline Windows bundles must pin all upstream binaries and model weights by SHA-256 (never unpinned moving branches), emit `BUNDLE-MANIFEST.txt`, and include all third-party license/notice files. GitHub Actions (`windows-2022`) builds, extracts, verifies `BUNDLE-MANIFEST.txt`, and runs `self-check` for the Phase 0 `probe` bundle; Windows Server Core container checks (`none`, `vc2019`, and VC++ DLL-removal negative control) are required before releasing ONNX/VC++-dependent app bundles (Tier 2/3).

## Rust Implementation Practices

- Library crates (`pride-core`, `pride-dicom`) use typed errors (`thiserror`); binary crate (`pride-runner`) uses `anyhow` with context.
- Never introduce `panic!`, `unwrap`, or `expect` in non-test code.
- Extract DICOM UIDs, Philips private creators/offsets, and PRIDE paths into named constants.
- Keep import groups ordered: `std/core/alloc`, external crates, workspace crates, `super::`, `crate::`.
- Document all public items with `///`.
- Minimum quality gates before commit or merge:
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  - `cargo test --workspace --all-features`
  - `perl -c perl/pride-launch.pl`
  - `prove tests/perl_trampoline.t`
  - `python3 -m unittest discover -s tests -p 'test_*.py'`
