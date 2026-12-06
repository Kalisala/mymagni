use crate::trigram::pack_trigram;
use magni_core::Query;
use regex_syntax::hir::{Hir, HirKind};
use regex_syntax::ParserBuilder;

/// Boolean trigram execution plan derived from literal terms and regex HIRs.
/// Evaluating this plan against mmap'd trigram bitmaps narrows 500K+ files to a tiny candidate set
/// with zero false negatives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrigramPlan {
    /// Cannot narrow via trigrams (e.g. `< 3` byte literal or wildcard-only regex); scan filtered docs.
    All,
    /// Document must contain this 24-bit ASCII-folded trigram.
    Trigram(u32),
    /// Document must satisfy every child plan.
    And(Vec<TrigramPlan>),
    /// Document must satisfy at least one child plan.
    Or(Vec<TrigramPlan>),
}

impl TrigramPlan {
    pub fn from_query(query: &Query) -> Self {
        let mut factors = Vec::new();

        for term in &query.terms {
            let plan = plan_from_literal(term.as_bytes());
            if plan != TrigramPlan::All {
                factors.push(plan);
            }
        }

        for pat in &query.regex_patterns {
            let plan = plan_from_regex(pat);
            if plan != TrigramPlan::All {
                factors.push(plan);
            }
        }

        simplify_and(factors)
    }
}

pub fn plan_from_literal(bytes: &[u8]) -> TrigramPlan {
    if bytes.len() < 3 {
        return TrigramPlan::All;
    }
    let folded: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
    let mut tris: Vec<u32> = folded
        .windows(3)
        .map(|w| pack_trigram(w[0], w[1], w[2]))
        .collect();
    tris.sort_unstable();
    tris.dedup();
    simplify_and(tris.into_iter().map(TrigramPlan::Trigram).collect())
}

pub fn plan_from_regex(pattern: &str) -> TrigramPlan {
    let Ok(hir) = ParserBuilder::new().build().parse(pattern) else {
        return TrigramPlan::All;
    };
    plan_from_hir(&hir)
}

fn plan_from_hir(hir: &Hir) -> TrigramPlan {
    match hir.kind() {
        HirKind::Literal(lit) => plan_from_literal(&lit.0),
        HirKind::Capture(cap) => plan_from_hir(&cap.sub),
        HirKind::Repetition(rep) => {
            if rep.min >= 1 {
                plan_from_hir(&rep.sub)
            } else {
                TrigramPlan::All
            }
        }
        HirKind::Concat(subs) => {
            // Merge adjacent literal runs (e.g. `a`, `b`, `c` -> `abc`) while preserving non-literal children.
            let mut factors = Vec::new();
            let mut lit_run: Vec<u8> = Vec::new();

            for sub in subs {
                match sub.kind() {
                    HirKind::Literal(lit) => {
                        lit_run.extend_from_slice(&lit.0);
                    }
                    _ => {
                        if lit_run.len() >= 3 {
                            factors.push(plan_from_literal(&lit_run));
                        }
                        lit_run.clear();
                        let p = plan_from_hir(sub);
                        if p != TrigramPlan::All {
                            factors.push(p);
                        }
                    }
                }
            }
            if lit_run.len() >= 3 {
                factors.push(plan_from_literal(&lit_run));
            }
            simplify_and(factors)
        }
        HirKind::Alternation(alts) => {
            if alts.is_empty() || alts.len() > 32 {
                return TrigramPlan::All;
            }
            let mut branches = Vec::with_capacity(alts.len());
            for alt in alts {
                let p = plan_from_hir(alt);
                if p == TrigramPlan::All {
                    // If ANY alternation branch cannot be narrowed, the union is All.
                    return TrigramPlan::All;
                }
                branches.push(p);
            }
            if branches.len() == 1 {
                branches.pop().unwrap()
            } else {
                TrigramPlan::Or(branches)
            }
        }
        HirKind::Empty | HirKind::Look(_) | HirKind::Class(_) => TrigramPlan::All,
    }
}

fn simplify_and(mut factors: Vec<TrigramPlan>) -> TrigramPlan {
    let mut flat = Vec::new();
    for f in factors.drain(..) {
        match f {
            TrigramPlan::All => {}
            TrigramPlan::And(inner) => flat.extend(inner),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => TrigramPlan::All,
        1 => flat.pop().unwrap(),
        _ => TrigramPlan::And(flat),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_trigrams_from_regex_concat() {
        let plan = plan_from_regex(r"fn\s+parse_\w+");
        // Must require trigrams from `parse_` (par, ars, rse, se_)
        match plan {
            TrigramPlan::And(nodes) => {
                assert_eq!(nodes.len(), 4);
                assert!(nodes.contains(&TrigramPlan::Trigram(pack_trigram(b'p', b'a', b'r'))));
                assert!(nodes.contains(&TrigramPlan::Trigram(pack_trigram(b's', b'e', b'_'))));
            }
            other => panic!("expected And of 4 trigrams, got {other:?}"),
        }
    }

    #[test]
    fn extracts_or_plan_from_alternation() {
        let plan = plan_from_regex(r"(refresh_token|access_key)");
        assert!(matches!(plan, TrigramPlan::Or(ref b) if b.len() == 2));
    }

    #[test]
    fn falls_back_to_all_when_optional_branch_is_unindexed() {
        assert_eq!(plan_from_regex(r"(foo|a)"), TrigramPlan::All);
        assert_eq!(plan_from_regex(r"(foobar)?"), TrigramPlan::All);
    }
}
