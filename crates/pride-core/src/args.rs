//! Validation and parsing of PRIDE command-line arguments.

use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use crate::{PrideError, Result, MAX_GUID_LEN};

/// Prefix used for synthetic workspace GUIDs generated in [`InvocationMode::LegacyRoid`].
const LEGACY_GUID_PREFIX: &str = "legacy-";

/// Philips PRIDE invocation protocol detected from CLI arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationMode {
    /// Modern PRIDE (R11.1+ / R12.2.2+): `<job-guid> <comma-separated-SeriesInstanceUIDs> [key=value ...]`.
    /// Uses a single comma-separated exporter argument and PRIDE framework auto-import from
    /// `PrideInternalOutputseries\<guid>`.
    Guid,
    /// Legacy / R12.2.0 Inline PRIDE: `<SeriesInstanceUID[:OtherUID]> [key=value ...]` without a
    /// framework-provided `<job-guid>`. Synthesizes an isolated workspace GUID, passes per-series
    /// exporter arguments, and explicitly re-imports derived DICOMs via `-t IMPDicom`.
    LegacyRoid,
}

impl InvocationMode {
    /// Stable lowercase identifier serialized into `job-summary.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Guid => "guid",
            Self::LegacyRoid => "legacy_roid",
        }
    }
}

/// Parsed PRIDE job invocation in either [`InvocationMode::Guid`] or [`InvocationMode::LegacyRoid`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInvocation {
    /// PRIDE invocation protocol detected from CLI arguments.
    pub mode: InvocationMode,
    /// Job GUID identifying the PRIDE input/output directories (never a SeriesInstanceUID).
    pub guid: String,
    /// Raw comma-separated SeriesInstanceUID string forwarded verbatim to `PrideImportExport` in
    /// [`InvocationMode::Guid`].
    pub raw_series_uids: String,
    /// Raw per-series identifiers forwarded to `PrideImportExport` in [`InvocationMode::LegacyRoid`]
    /// (preserving `<SeriesInstanceUID>:<SecondaryUID>` ROIDs verbatim when supplied).
    pub export_identifiers: Vec<String>,
    /// Individual validated SeriesInstanceUIDs in the order supplied by PRIDE.
    pub series_uids: Vec<String>,
    /// Optional `name=value` command arguments forwarded from PRIDE XML.
    pub options: BTreeMap<String, String>,
}

impl JobInvocation {
    /// Parse and strictly validate modern GUID-mode PRIDE positional arguments and optional
    /// `name=value` pairs.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidGuid`], [`PrideError::InvalidSeriesUidList`],
    /// [`PrideError::DuplicateSeriesUid`], [`PrideError::InvalidCommandOption`], or
    /// [`PrideError::DuplicateOption`].
    pub fn parse(guid: &str, raw_series_uids: &str, extra_args: &[String]) -> Result<Self> {
        if !is_valid_guid(guid) {
            return Err(PrideError::InvalidGuid {
                value: guid.to_string(),
            });
        }

        if raw_series_uids.is_empty() || raw_series_uids.chars().any(char::is_whitespace) {
            return Err(PrideError::InvalidSeriesUidList {
                value: raw_series_uids.to_string(),
            });
        }

        let mut seen_uids = BTreeSet::new();
        let mut series_uids = Vec::new();
        for uid in raw_series_uids.split(',') {
            if !is_valid_dicom_uid(uid) {
                return Err(PrideError::InvalidSeriesUidList {
                    value: raw_series_uids.to_string(),
                });
            }
            if !seen_uids.insert(uid) {
                return Err(PrideError::DuplicateSeriesUid {
                    uid: uid.to_string(),
                });
            }
            series_uids.push(uid.to_string());
        }

        let options = parse_options(extra_args, false)?;

        Ok(Self {
            mode: InvocationMode::Guid,
            guid: guid.to_string(),
            raw_series_uids: raw_series_uids.to_string(),
            export_identifiers: series_uids.clone(),
            series_uids,
            options,
        })
    }

    /// Parse raw positional arguments received from `perl/pride-launch.pl`, automatically detecting
    /// modern [`InvocationMode::Guid`] (`<job-guid> <uid[,uid...]> [k=v ...]`) versus legacy
    /// R12.2.0 [`InvocationMode::LegacyRoid`] (`<SeriesUID[:OtherUID]> [k=v ...]`).
    ///
    /// Because valid GUIDs never contain `.` or `:` and valid DICOM UIDs always contain `.`, the
    /// two formats are syntactically disjoint.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidGuid`], [`PrideError::InvalidSeriesUidList`],
    /// [`PrideError::DuplicateSeriesUid`], [`PrideError::InvalidCommandOption`], or
    /// [`PrideError::DuplicateOption`].
    pub fn parse_cli_args(args: &[String]) -> Result<Self> {
        let Some(first) = args.first() else {
            return Err(PrideError::InvalidGuid {
                value: String::new(),
            });
        };

        if is_valid_legacy_roid_list(first) {
            return Self::parse_legacy_roid(args);
        }

        if !is_valid_guid(first) {
            if first.contains('.') || first.contains(':') {
                return Err(PrideError::InvalidSeriesUidList {
                    value: first.clone(),
                });
            }
            return Err(PrideError::InvalidGuid {
                value: first.clone(),
            });
        }

        let Some(second) = args.get(1) else {
            return Err(PrideError::InvalidSeriesUidList {
                value: String::new(),
            });
        };

        Self::parse(first, second, &args[2..])
    }

    fn parse_legacy_roid(args: &[String]) -> Result<Self> {
        let mut seen_uids = BTreeSet::new();
        let mut series_uids = Vec::new();
        let mut export_identifiers = Vec::new();
        let mut option_start = 0usize;

        while let Some(arg) = args.get(option_start) {
            if !is_valid_legacy_roid_list(arg) {
                break;
            }
            for token in arg.split(',') {
                let series_uid = token.split(':').next().unwrap_or(token);
                if !seen_uids.insert(series_uid.to_string()) {
                    return Err(PrideError::DuplicateSeriesUid {
                        uid: series_uid.to_string(),
                    });
                }
                series_uids.push(series_uid.to_string());
                export_identifiers.push(token.to_string());
            }
            option_start += 1;
        }

        if series_uids.is_empty() {
            return Err(PrideError::InvalidSeriesUidList {
                value: args.first().cloned().unwrap_or_default(),
            });
        }

        // Legacy R12.2.0 PRIDE XML files often ship `<CommandArguments>" "</CommandArguments>`,
        // which passes a whitespace-only placeholder token after the ROID.
        let options = parse_options(&args[option_start..], true)?;
        let guid = format!("{LEGACY_GUID_PREFIX}{}", Uuid::new_v4().simple());
        let raw_series_uids = series_uids.join(",");

        Ok(Self {
            mode: InvocationMode::LegacyRoid,
            guid,
            raw_series_uids,
            export_identifiers,
            series_uids,
            options,
        })
    }
}

fn parse_options(
    extra_args: &[String],
    skip_whitespace_only: bool,
) -> Result<BTreeMap<String, String>> {
    let mut options = BTreeMap::new();
    for raw in extra_args {
        if skip_whitespace_only && raw.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = raw.split_once('=') else {
            return Err(PrideError::InvalidCommandOption { raw: raw.clone() });
        };
        if !is_valid_option_key(key) {
            return Err(PrideError::InvalidCommandOption { raw: raw.clone() });
        }
        if options.insert(key.to_string(), value.to_string()).is_some() {
            return Err(PrideError::DuplicateOption {
                key: key.to_string(),
            });
        }
    }
    Ok(options)
}

/// Return `true` when `guid` is `1..=64` ASCII alphanumeric, `_`, or `-` characters
/// (matching `perl/pride-launch.pl`).
pub fn is_valid_guid(guid: &str) -> bool {
    !guid.is_empty()
        && guid.len() <= MAX_GUID_LEN
        && guid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Return `true` when `uid` is a syntactically valid DICOM numeric OID (`1..=64` chars, at least two arcs).
pub fn is_valid_dicom_uid(uid: &str) -> bool {
    if uid.is_empty() || uid.len() > 64 {
        return false;
    }
    let mut arc_count = 0usize;
    for arc in uid.split('.') {
        if arc.is_empty() || !arc.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if arc.len() > 1 && arc.starts_with('0') {
            return false;
        }
        arc_count += 1;
    }
    arc_count >= 2
}

/// Return `true` when `raw` is a non-empty, whitespace-free, comma-separated list of legacy
/// Philips PRIDE series identifiers (`<SeriesInstanceUID>` or `<SeriesInstanceUID>:<SecondaryUID>`).
pub fn is_valid_legacy_roid_list(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return false;
    }
    for token in raw.split(',') {
        if !is_valid_legacy_roid_token(token) {
            return false;
        }
    }
    true
}

fn is_valid_legacy_roid_token(token: &str) -> bool {
    let mut parts = token.split(':');
    let Some(first) = parts.next() else {
        return false;
    };
    if !is_valid_dicom_uid(first) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(second) => is_valid_dicom_uid(second) && parts.next().is_none(),
    }
}

fn is_valid_option_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_series_invocation_and_options() {
        let parsed = JobInvocation::parse(
            "job_2026-01",
            "1.2.840.113619.2.1,1.3.46.670589.11.42",
            &["mode=fast".to_string(), "register=true".to_string()],
        )
        .unwrap();
        assert_eq!(parsed.mode, InvocationMode::Guid);
        assert_eq!(parsed.guid, "job_2026-01");
        assert_eq!(parsed.series_uids.len(), 2);
        assert_eq!(parsed.export_identifiers, parsed.series_uids);
        assert_eq!(parsed.options.get("mode").map(String::as_str), Some("fast"));
    }

    #[test]
    fn rejects_spaces_in_uid_list_and_invalid_guids() {
        assert!(JobInvocation::parse("bad/guid", "1.2.3", &[]).is_err());
        assert!(JobInvocation::parse("ok_guid", "1.2.3, 1.2.4", &[]).is_err());
        assert!(JobInvocation::parse("ok_guid", "1.2.03", &[]).is_err());
        assert!(JobInvocation::parse("ok_guid", "12345", &[]).is_err());

        // GUIDs > 64 chars must be rejected to stay aligned with perl/pride-launch.pl.
        let max_guid = "a".repeat(MAX_GUID_LEN);
        assert!(JobInvocation::parse(&max_guid, "1.2.3", &[]).is_ok());
        let too_long = "a".repeat(MAX_GUID_LEN + 1);
        assert!(matches!(
            JobInvocation::parse(&too_long, "1.2.3", &[]),
            Err(PrideError::InvalidGuid { .. })
        ));

        // Duplicate SeriesInstanceUIDs must fail fast before PRIDE export.
        assert!(matches!(
            JobInvocation::parse("ok_guid", "1.2.3,1.2.3", &[]),
            Err(PrideError::DuplicateSeriesUid { .. })
        ));
    }

    #[test]
    fn rejects_malformed_or_duplicate_options() {
        assert!(JobInvocation::parse("job1", "1.2.3", &["missing_equals".to_string()]).is_err());
        assert!(JobInvocation::parse(
            "job1",
            "1.2.3",
            &["mode=fast".to_string(), "mode=default".to_string()]
        )
        .is_err());
    }

    #[test]
    fn parse_cli_args_detects_guid_and_legacy_roid_modes() {
        let guid_inv = JobInvocation::parse_cli_args(&[
            "ed5086f5-518a-48db-95ed-e6e41170edd2".to_string(),
            "1.3.46.670589.11.45236.5.0.25020.20261117145047461".to_string(),
            "mode=fast".to_string(),
        ])
        .unwrap();
        assert_eq!(guid_inv.mode, InvocationMode::Guid);
        assert_eq!(guid_inv.guid, "ed5086f5-518a-48db-95ed-e6e41170edd2");
        assert_eq!(
            guid_inv.options.get("mode").map(String::as_str),
            Some("fast")
        );

        // Single R12.2.0 ROID with no CommandArguments.
        let roid = "1.3.46.670589.11.23033.5.0.22960.20260805095057901:1.3.46.670589.54.2.31538524814160961356.27538523734151655651";
        let legacy_single = JobInvocation::parse_cli_args(&[roid.to_string()]).unwrap();
        assert_eq!(legacy_single.mode, InvocationMode::LegacyRoid);
        assert!(is_valid_guid(&legacy_single.guid));
        assert!(legacy_single.guid.starts_with("legacy-"));
        assert_eq!(
            legacy_single.series_uids,
            vec!["1.3.46.670589.11.23033.5.0.22960.20260805095057901"]
        );
        assert_eq!(legacy_single.export_identifiers, vec![roid]);
        assert!(legacy_single.options.is_empty());

        // Single R12.2.0 ROID with `" "` CommandArguments placeholder produces a distinct GUID.
        let legacy_blank =
            JobInvocation::parse_cli_args(&[roid.to_string(), " ".to_string()]).unwrap();
        assert_eq!(legacy_blank.mode, InvocationMode::LegacyRoid);
        assert_ne!(legacy_blank.guid, legacy_single.guid);
        assert!(legacy_blank.options.is_empty());

        // Multi-series space-separated ROIDs + option.
        let legacy_multi = JobInvocation::parse_cli_args(&[
            "1.3.46.1:1.3.46.99".to_string(),
            "1.3.46.2:1.3.46.99".to_string(),
            " ".to_string(),
            "mode=fast".to_string(),
        ])
        .unwrap();
        assert_eq!(legacy_multi.mode, InvocationMode::LegacyRoid);
        assert_eq!(legacy_multi.series_uids, vec!["1.3.46.1", "1.3.46.2"]);
        assert_eq!(
            legacy_multi.export_identifiers,
            vec!["1.3.46.1:1.3.46.99", "1.3.46.2:1.3.46.99"]
        );
        assert_eq!(legacy_multi.raw_series_uids, "1.3.46.1,1.3.46.2");
        assert_eq!(
            legacy_multi.options.get("mode").map(String::as_str),
            Some("fast")
        );

        // Multi-series comma-separated ROIDs.
        let legacy_comma =
            JobInvocation::parse_cli_args(&["1.3.46.1:1.3.46.99,1.3.46.2:1.3.46.99".to_string()])
                .unwrap();
        assert_eq!(legacy_comma.series_uids, vec!["1.3.46.1", "1.3.46.2"]);
        assert_eq!(
            legacy_comma.export_identifiers,
            vec!["1.3.46.1:1.3.46.99", "1.3.46.2:1.3.46.99"]
        );
    }

    #[test]
    fn parse_cli_args_rejects_malformed_legacy_and_incomplete_guid_invocations() {
        assert!(JobInvocation::parse_cli_args(&[]).is_err());
        assert!(matches!(
            JobInvocation::parse_cli_args(&["only-guid".to_string()]),
            Err(PrideError::InvalidSeriesUidList { .. })
        ));
        assert!(matches!(
            JobInvocation::parse_cli_args(&["1.2.3:bad".to_string()]),
            Err(PrideError::InvalidSeriesUidList { .. })
        ));
        assert!(matches!(
            JobInvocation::parse_cli_args(&["1.2.3:1.2.4:1.2.5".to_string()]),
            Err(PrideError::InvalidSeriesUidList { .. })
        ));
        assert!(matches!(
            JobInvocation::parse_cli_args(&["../bad".to_string()]),
            Err(PrideError::InvalidSeriesUidList { .. })
        ));
        // Duplicate SeriesInstanceUID across distinct secondary UIDs must be rejected.
        assert!(matches!(
            JobInvocation::parse_cli_args(&[
                "1.3.46.1:1.3.46.99".to_string(),
                "1.3.46.1:1.3.46.100".to_string()
            ]),
            Err(PrideError::DuplicateSeriesUid { .. })
        ));
        // Trailing malformed option in legacy mode must still be rejected.
        assert!(matches!(
            JobInvocation::parse_cli_args(&[
                "1.3.46.1:1.3.46.99".to_string(),
                "not_an_option".to_string()
            ]),
            Err(PrideError::InvalidCommandOption { .. })
        ));
    }
}
