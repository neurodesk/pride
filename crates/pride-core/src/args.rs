//! Validation and parsing of PRIDE command-line arguments.

use std::collections::BTreeMap;

use crate::{PrideError, Result};

/// Parsed PRIDE job invocation: `<job-guid> <comma-separated-SeriesInstanceUIDs> [key=value ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInvocation {
    /// Job GUID identifying the PRIDE input/output directories (never a SeriesInstanceUID).
    pub guid: String,
    /// Raw comma-separated SeriesInstanceUID string forwarded verbatim to `PrideImportExport`.
    pub raw_series_uids: String,
    /// Individual validated SeriesInstanceUIDs in the order supplied by PRIDE.
    pub series_uids: Vec<String>,
    /// Optional `name=value` command arguments forwarded from PRIDE XML.
    pub options: BTreeMap<String, String>,
}

impl JobInvocation {
    /// Parse and strictly validate PRIDE positional arguments and optional `name=value` pairs.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidGuid`], [`PrideError::InvalidSeriesUidList`],
    /// [`PrideError::InvalidCommandOption`], or [`PrideError::DuplicateOption`].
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

        let series_uids = raw_series_uids
            .split(',')
            .map(|uid| {
                if is_valid_dicom_uid(uid) {
                    Ok(uid.to_string())
                } else {
                    Err(PrideError::InvalidSeriesUidList {
                        value: raw_series_uids.to_string(),
                    })
                }
            })
            .collect::<Result<Vec<_>>>()?;

        let mut options = BTreeMap::new();
        for raw in extra_args {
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

        Ok(Self {
            guid: guid.to_string(),
            raw_series_uids: raw_series_uids.to_string(),
            series_uids,
            options,
        })
    }
}

/// Return `true` when `guid` is non-empty ASCII alphanumeric, `_`, or `-`.
pub fn is_valid_guid(guid: &str) -> bool {
    !guid.is_empty()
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
        assert_eq!(parsed.guid, "job_2026-01");
        assert_eq!(parsed.series_uids.len(), 2);
        assert_eq!(parsed.options.get("mode").map(String::as_str), Some("fast"));
    }

    #[test]
    fn rejects_spaces_in_uid_list_and_invalid_guids() {
        assert!(JobInvocation::parse("bad/guid", "1.2.3", &[]).is_err());
        assert!(JobInvocation::parse("ok_guid", "1.2.3, 1.2.4", &[]).is_err());
        assert!(JobInvocation::parse("ok_guid", "1.2.03", &[]).is_err());
        assert!(JobInvocation::parse("ok_guid", "12345", &[]).is_err());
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
}
