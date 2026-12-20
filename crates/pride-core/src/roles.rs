//! Deterministic one-to-one assignment of exported DICOM series to manifest input roles.

use std::collections::BTreeMap;

use crate::manifest::InputRoleSpec;
use crate::{PrideError, Result};

const MAX_ROLE_SEARCH_SLOTS: usize = 12;
const MAX_ROLE_SEARCH_CANDIDATES: usize = 16;

/// Summary of one exported DICOM series used for declarative input-role matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesRoleCandidate {
    /// DICOM `SeriesInstanceUID`.
    pub series_uid: String,
    /// `SeriesDescription (0008,103E)` when present.
    pub series_description: Option<String>,
    /// `ProtocolName (0018,1030)` when present.
    pub protocol_name: Option<String>,
    /// Distinct contrast/echo/timing count observed in this series.
    pub contrast_count: usize,
}

/// Assign exported `candidates` one-to-one to declared `roles` while ignoring `description_hints`
/// and `exclude_hints`, preserving all structural role checks (required roles, cardinality, and
/// `min_contrasts`).
///
/// # Errors
/// Returns [`PrideError::RoleAssignment`] if structural role constraints cannot be satisfied
/// uniquely.
pub fn assign_input_roles_ignoring_description_hints(
    roles: &[InputRoleSpec],
    candidates: &[SeriesRoleCandidate],
) -> Result<BTreeMap<String, String>> {
    let structural_roles: Vec<InputRoleSpec> = roles
        .iter()
        .cloned()
        .map(|mut role| {
            role.description_hints.clear();
            role.exclude_hints.clear();
            role
        })
        .collect();
    assign_input_roles(&structural_roles, candidates)
}

/// Assign exported `candidates` one-to-one to declared `roles` using hint specificity and
/// `min_contrasts`, returning a map from `role.id` to `candidate.series_uid`.
///
/// Fails closed if:
/// - any required role cannot be matched,
/// - any exported candidate cannot be assigned to a declared role (prevents silently dropping a
///   mismatched or extraneous series), or
/// - two or more distinct one-to-one assignments achieve the same top specificity score.
///
/// # Errors
/// Returns [`PrideError::RoleAssignment`] on missing required roles, extraneous series, or ties.
pub fn assign_input_roles(
    roles: &[InputRoleSpec],
    candidates: &[SeriesRoleCandidate],
) -> Result<BTreeMap<String, String>> {
    if roles.is_empty() {
        return Err(PrideError::RoleAssignment {
            reason: "manifest declares no input roles".to_string(),
        });
    }
    if roles.len() > MAX_ROLE_SEARCH_SLOTS || candidates.len() > MAX_ROLE_SEARCH_CANDIDATES {
        return Err(PrideError::RoleAssignment {
            reason: format!(
                "role matching exceeded supported search bounds (roles={}, candidates={})",
                roles.len(),
                candidates.len()
            ),
        });
    }

    let scores: Vec<Vec<usize>> = roles
        .iter()
        .map(|role| {
            candidates
                .iter()
                .map(|cand| score_candidate_for_role(role, cand))
                .collect()
        })
        .collect();

    let mut current: Vec<Option<usize>> = vec![None; roles.len()];
    let mut used = vec![false; candidates.len()];
    let mut best_key: Option<(usize, usize)> = None;
    let mut best_assignment: Option<Vec<Option<usize>>> = None;
    let mut tied = false;

    let mut search = SearchState {
        roles,
        candidates_len: candidates.len(),
        scores: &scores,
        current: &mut current,
        used: &mut used,
        best_key: &mut best_key,
        best_assignment: &mut best_assignment,
        tied: &mut tied,
    };
    search.visit(0, 0, 0);

    if tied {
        return Err(PrideError::RoleAssignment {
            reason: format!(
                "ambiguous one-to-one role assignment among series [{}]; refine SeriesDescription/ProtocolName or app.toml description_hints",
                format_candidates(candidates)
            ),
        });
    }

    let Some(chosen) = best_assignment else {
        let missing_required: Vec<&str> = roles
            .iter()
            .enumerate()
            .filter(|(idx, role)| role.required && scores[*idx].iter().all(|&score| score == 0))
            .map(|(_, role)| role.id.as_str())
            .collect();
        let detail = if !missing_required.is_empty() {
            format!(
                "no exported series matched required role(s) [{}]; candidates: [{}]",
                missing_required.join(", "),
                format_candidates(candidates)
            )
        } else {
            format!(
                "could not assign all {} exported series uniquely to roles [{}]; candidates: [{}]",
                candidates.len(),
                roles
                    .iter()
                    .map(|r| r.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                format_candidates(candidates)
            )
        };
        return Err(PrideError::RoleAssignment { reason: detail });
    };

    let mut assigned = BTreeMap::new();
    for (role, maybe_cand_idx) in roles.iter().zip(chosen) {
        if let Some(cand_idx) = maybe_cand_idx {
            assigned.insert(role.id.clone(), candidates[cand_idx].series_uid.clone());
        }
    }
    Ok(assigned)
}

struct SearchState<'a> {
    roles: &'a [InputRoleSpec],
    candidates_len: usize,
    scores: &'a [Vec<usize>],
    current: &'a mut [Option<usize>],
    used: &'a mut [bool],
    best_key: &'a mut Option<(usize, usize)>,
    best_assignment: &'a mut Option<Vec<Option<usize>>>,
    tied: &'a mut bool,
}

impl SearchState<'_> {
    fn visit(&mut self, role_idx: usize, matched_count: usize, total_score: usize) {
        if role_idx == self.roles.len() {
            if matched_count != self.candidates_len {
                return;
            }
            let key = (matched_count, total_score);
            match *self.best_key {
                None => {
                    *self.best_key = Some(key);
                    *self.best_assignment = Some(self.current.to_vec());
                    *self.tied = false;
                }
                Some(prev) if key > prev => {
                    *self.best_key = Some(key);
                    *self.best_assignment = Some(self.current.to_vec());
                    *self.tied = false;
                }
                Some(prev) if key == prev => {
                    *self.tied = true;
                }
                Some(_) => {}
            }
            return;
        }

        for cand_idx in 0..self.candidates_len {
            let score = self.scores[role_idx][cand_idx];
            if score == 0 || self.used[cand_idx] {
                continue;
            }
            self.used[cand_idx] = true;
            self.current[role_idx] = Some(cand_idx);
            self.visit(role_idx + 1, matched_count + 1, total_score + score);
            self.current[role_idx] = None;
            self.used[cand_idx] = false;
        }

        if !self.roles[role_idx].required {
            self.current[role_idx] = None;
            self.visit(role_idx + 1, matched_count, total_score);
        }
    }
}

fn score_candidate_for_role(role: &InputRoleSpec, candidate: &SeriesRoleCandidate) -> usize {
    if candidate.contrast_count < role.min_contrasts {
        return 0;
    }

    let desc_lower = candidate
        .series_description
        .as_deref()
        .map(str::to_ascii_lowercase);
    let proto_lower = candidate
        .protocol_name
        .as_deref()
        .map(str::to_ascii_lowercase);

    let matches_any_exclude = |hay: &str| -> bool {
        role.exclude_hints.iter().any(|excl| {
            let needle = excl.trim().to_ascii_lowercase();
            !needle.is_empty() && match_hint_score(hay, &needle) > 0
        })
    };

    let best_hint_score = |hay: &str| -> usize {
        let mut best = 0usize;
        for hint in &role.description_hints {
            let needle = hint.trim().to_ascii_lowercase();
            if needle.is_empty() {
                continue;
            }
            best = best.max(match_hint_score(hay, &needle));
        }
        best
    };

    // SeriesDescription takes precedence over ProtocolName so a shared protocol name such as
    // `TOPUP_AP_PA` does not disqualify series explicitly labeled `ep2d_AP` / `ep2d_PA`.
    if let Some(ref desc) = desc_lower {
        if matches_any_exclude(desc) {
            return 0;
        }
        if !role.description_hints.is_empty() {
            let desc_score = best_hint_score(desc);
            if desc_score > 0 {
                return desc_score;
            }
        }
    }

    if let Some(ref proto) = proto_lower {
        if matches_any_exclude(proto) {
            return 0;
        }
    }

    if role.description_hints.is_empty() {
        return 1;
    }

    proto_lower.as_deref().map_or(0, best_hint_score)
}

fn match_hint_score(haystack: &str, needle: &str) -> usize {
    let mut best = 0usize;
    let needle_chars = needle.chars().count();
    let mut search_start = 0usize;
    while let Some(rel_idx) = haystack[search_start..].find(needle) {
        let start = search_start + rel_idx;
        let end = start + needle.len();
        let left_boundary = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let right_boundary = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if left_boundary && right_boundary {
            best = best.max(needle_chars * 10 + 5);
        } else if needle_chars >= 3 {
            best = best.max(needle_chars * 10);
        }
        let Some(ch) = haystack[start..].chars().next() else {
            break;
        };
        search_start = start + ch.len_utf8();
    }
    best
}

fn format_candidates(candidates: &[SeriesRoleCandidate]) -> String {
    candidates
        .iter()
        .map(|c| {
            format!(
                "uid={} desc={:?} protocol={:?} contrasts={}",
                c.series_uid, c.series_description, c.protocol_name, c.contrast_count
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::TimingSource;

    fn qiba_roles() -> Vec<InputRoleSpec> {
        vec![
            InputRoleSpec {
                id: "dess".to_string(),
                required: true,
                description_hints: vec!["dess".to_string(), "qdess".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 1,
                timing_source: None,
            },
            InputRoleSpec {
                id: "mapss_t1rho".to_string(),
                required: true,
                description_hints: vec!["t1rho".to_string(), "t1_rho".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 3,
                timing_source: Some(TimingSource::TriggerTime),
            },
            InputRoleSpec {
                id: "mapss_t2".to_string(),
                required: false,
                description_hints: vec!["t2".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 3,
                timing_source: Some(TimingSource::EchoTime),
            },
        ]
    }

    #[test]
    fn assigns_dess_t1rho_and_optional_t2_uniquely() {
        let roles = qiba_roles();
        let candidates = vec![
            SeriesRoleCandidate {
                series_uid: "1.2.3.1".to_string(),
                series_description: Some("3D_qDESS_sag".to_string()),
                protocol_name: None,
                contrast_count: 2,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.2".to_string(),
                series_description: Some("MAPSS_T1rho_sag".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.3".to_string(),
                series_description: Some("MAPSS_T2_sag".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
        ];

        let assigned = assign_input_roles(&roles, &candidates).unwrap();
        assert_eq!(assigned.get("dess").map(String::as_str), Some("1.2.3.1"));
        assert_eq!(
            assigned.get("mapss_t1rho").map(String::as_str),
            Some("1.2.3.2")
        );
        assert_eq!(
            assigned.get("mapss_t2").map(String::as_str),
            Some("1.2.3.3")
        );
    }

    #[test]
    fn allows_omitting_optional_mapss_t2() {
        let roles = qiba_roles();
        let candidates = vec![
            SeriesRoleCandidate {
                series_uid: "1.2.3.1".to_string(),
                series_description: Some("SAG_DESS".to_string()),
                protocol_name: None,
                contrast_count: 1,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.2".to_string(),
                series_description: Some("MAPSS_T1_RHO".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
        ];

        let assigned = assign_input_roles(&roles, &candidates).unwrap();
        assert_eq!(assigned.len(), 2);
        assert_eq!(assigned.get("dess").map(String::as_str), Some("1.2.3.1"));
        assert_eq!(
            assigned.get("mapss_t1rho").map(String::as_str),
            Some("1.2.3.2")
        );
        assert!(!assigned.contains_key("mapss_t2"));
    }

    #[test]
    fn short_t2_hint_requires_token_boundaries_and_rejects_ambiguous_collision() {
        let roles = qiba_roles();
        // "sT20" must not match short hint "t2".
        let false_t2 = vec![
            SeriesRoleCandidate {
                series_uid: "1.2.3.1".to_string(),
                series_description: Some("SAG_DESS".to_string()),
                protocol_name: None,
                contrast_count: 2,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.2".to_string(),
                series_description: Some("MAPSS_T1rho".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.3".to_string(),
                series_description: Some("sT20_SCOUT".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
        ];
        assert!(assign_input_roles(&roles, &false_t2).is_err());

        // Two equally matching T1rho candidates must fail as ambiguous rather than picking one.
        let ambiguous = vec![
            SeriesRoleCandidate {
                series_uid: "1.2.3.1".to_string(),
                series_description: Some("SAG_DESS".to_string()),
                protocol_name: None,
                contrast_count: 2,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.2".to_string(),
                series_description: Some("MAPSS_T1rho_A".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.3".to_string(),
                series_description: Some("MAPSS_T1rho_B".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
        ];
        assert!(assign_input_roles(&roles, &ambiguous).is_err());
    }

    #[test]
    fn enforces_min_contrasts_and_rejects_missing_required_role() {
        let roles = qiba_roles();
        let too_few_contrasts = vec![
            SeriesRoleCandidate {
                series_uid: "1.2.3.1".to_string(),
                series_description: Some("SAG_DESS".to_string()),
                protocol_name: None,
                contrast_count: 2,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.2".to_string(),
                series_description: Some("MAPSS_T1rho".to_string()),
                protocol_name: None,
                contrast_count: 2,
            },
        ];
        assert!(assign_input_roles(&roles, &too_few_contrasts).is_err());
    }

    #[test]
    fn handles_multibyte_utf8_hints_and_rejects_equal_score_complete_assignment_tie() {
        let utf8_roles = vec![InputRoleSpec {
            id: "echo_role".to_string(),
            required: true,
            description_hints: vec!["écho".to_string()],
            exclude_hints: Vec::new(),
            min_contrasts: 1,
            timing_source: None,
        }];
        let utf8_cands = vec![SeriesRoleCandidate {
            series_uid: "1.2.3.9".to_string(),
            series_description: Some("MAPSS_écho_écho".to_string()),
            protocol_name: None,
            contrast_count: 1,
        }];
        let assigned = assign_input_roles(&utf8_roles, &utf8_cands).unwrap();
        assert_eq!(
            assigned.get("echo_role").map(String::as_str),
            Some("1.2.3.9")
        );

        // Two complete, valid assignments achieving the exact same top score must fail as ambiguous.
        let tied_roles = vec![
            InputRoleSpec {
                id: "role_a".to_string(),
                required: true,
                description_hints: vec!["mapss".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 1,
                timing_source: None,
            },
            InputRoleSpec {
                id: "role_b".to_string(),
                required: true,
                description_hints: vec!["mapss".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 1,
                timing_source: None,
            },
        ];
        let tied_cands = vec![
            SeriesRoleCandidate {
                series_uid: "1.2.3.10".to_string(),
                series_description: Some("MAPSS_1".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
            SeriesRoleCandidate {
                series_uid: "1.2.3.11".to_string(),
                series_description: Some("MAPSS_2".to_string()),
                protocol_name: None,
                contrast_count: 4,
            },
        ];
        let err = assign_input_roles(&tied_roles, &tied_cands).unwrap_err();
        assert!(err.to_string().contains("ambiguous"), "got {err}");
    }

    #[test]
    fn flair_role_hints_accept_dark_fluid_and_reject_stir_and_t1_flair() {
        let flair_roles = vec![InputRoleSpec {
            id: "flair".to_string(),
            required: true,
            description_hints: vec![
                "flair".to_string(),
                "dark_fluid".to_string(),
                "darkfluid".to_string(),
            ],
            exclude_hints: vec![
                "t1".to_string(),
                "t1w".to_string(),
                "t1_flair".to_string(),
                "t1flair".to_string(),
            ],
            min_contrasts: 1,
            timing_source: None,
        }];

        for accepted in ["3D_Brain_VIEW_FLAIR", "AX_DARK_FLUID", "SAG_DarkFluid_T2"] {
            let cand = vec![SeriesRoleCandidate {
                series_uid: "1.2.3.20".to_string(),
                series_description: Some(accepted.to_string()),
                protocol_name: None,
                contrast_count: 1,
            }];
            assert!(
                assign_input_roles(&flair_roles, &cand).is_ok(),
                "expected '{accepted}' to match FLAIR role"
            );
        }

        for rejected in [
            "fluid_sensitive_STIR",
            "T1W_FLAIR_AX",
            "AX_T1_FLAIR",
            "SAG_T1FLAIR",
            "3D_T1W_MPRAGE",
        ] {
            let cand = vec![SeriesRoleCandidate {
                series_uid: "1.2.3.21".to_string(),
                series_description: Some(rejected.to_string()),
                protocol_name: None,
                contrast_count: 1,
            }];
            assert!(
                assign_input_roles(&flair_roles, &cand).is_err(),
                "expected '{rejected}' to be rejected by FLAIR role"
            );
        }

        // Ignoring description hints admits non-matching series descriptions, but still enforces
        // structural role constraints (`min_contrasts` and multi-role cardinality).
        let single_non_flair = vec![SeriesRoleCandidate {
            series_uid: "1.2.3.22".to_string(),
            series_description: Some("AX_3D_BRAIN".to_string()),
            protocol_name: None,
            contrast_count: 1,
        }];
        assert!(
            assign_input_roles_ignoring_description_hints(&flair_roles, &single_non_flair).is_ok()
        );

        let multi_contrast_roles = vec![InputRoleSpec {
            id: "multi_echo".to_string(),
            required: true,
            description_hints: vec!["flair".to_string()],
            exclude_hints: Vec::new(),
            min_contrasts: 2,
            timing_source: None,
        }];
        assert!(
            assign_input_roles_ignoring_description_hints(&multi_contrast_roles, &single_non_flair)
                .is_err(),
            "min_contrasts must still be enforced when description hints are bypassed"
        );

        let two_required_roles = vec![
            InputRoleSpec {
                id: "role_one".to_string(),
                required: true,
                description_hints: vec!["flair".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 1,
                timing_source: None,
            },
            InputRoleSpec {
                id: "role_two".to_string(),
                required: true,
                description_hints: vec!["t2".to_string()],
                exclude_hints: Vec::new(),
                min_contrasts: 1,
                timing_source: None,
            },
        ];
        assert!(
            assign_input_roles_ignoring_description_hints(&two_required_roles, &single_non_flair)
                .is_err(),
            "multiple required roles must still fail when only one candidate is present"
        );
    }
}
