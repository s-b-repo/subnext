//! Grounding harness: graded evidence outcomes, a dev-tuned frozen floor,
//! non-literal and counterfactual support, per-domain reporting, and controls
//! that must fire.

use std::collections::{BTreeSet, HashMap};

use dcr::grounding::{
    Category, FrozenThreshold, Split, SYSTEMS, by_domain, case_records, check_frozen, cohort,
    cohort_digest, evaluate, macro_accuracy, run_grounding, split_cases, summarize, system_index,
    tune, tuning_curve, EVIDENCE_BUDGET,
};

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dcr-grounding-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn every_family_contributes_one_case_per_evidence_condition_and_splits_are_disjoint() {
    let all = cohort();
    let families: BTreeSet<&str> = all.iter().map(|c| c.family.as_str()).collect();
    assert_eq!(all.len(), families.len() * Category::ALL.len());
    for family in &families {
        let categories: BTreeSet<Category> = all
            .iter()
            .filter(|c| c.family == *family)
            .map(|c| c.category)
            .collect();
        assert_eq!(categories.len(), Category::ALL.len(), "{family}");
    }
    let dev = split_cases(&all, Split::Dev);
    let held = split_cases(&all, Split::Heldout);
    let dev_f: BTreeSet<&str> = dev.iter().map(|c| c.family.as_str()).collect();
    let held_f: BTreeSet<&str> = held.iter().map(|c| c.family.as_str()).collect();
    assert!(dev_f.is_disjoint(&held_f), "a family leaked across splits");
    assert_eq!(dev.len() + held.len(), all.len());
    // Every domain appears in both splits, so per-domain held-out rows exist.
    let domains = |cases: &[dcr::grounding::Case]| -> BTreeSet<String> {
        cases.iter().map(|c| c.domain.clone()).collect()
    };
    assert_eq!(domains(&dev), domains(&held));
    assert_eq!(domains(&dev).len(), 5);
}

#[test]
fn literal_flags_match_the_passages_and_both_strata_exist_in_each_split() {
    let all = cohort();
    for case in all.iter().filter(|c| c.category.answerable()) {
        let gold = case.gold.as_deref().expect("answerable has gold").to_lowercase();
        let support = case
            .passages
            .iter()
            .find(|p| p.role == dcr::grounding::Role::Support)
            .expect("answerable case has a supporting passage");
        assert_eq!(
            support.text.to_lowercase().contains(&gold),
            case.literal_support,
            "{}: literal flag disagrees with the passage",
            case.id
        );
    }
    for split in [Split::Dev, Split::Heldout] {
        let cases = split_cases(&all, split);
        let answerable: Vec<_> = cases.iter().filter(|c| c.category.answerable()).collect();
        assert!(answerable.iter().any(|c| c.literal_support));
        assert!(answerable.iter().any(|c| !c.literal_support), "no non-literal cases in {split:?}");
        assert!(
            answerable.iter().any(|c| c.overlap < dcr::grounding::LOW_OVERLAP),
            "no low-overlap (NoLiMa-style) cases in {split:?}"
        );
    }
    // Counterfactual cases change the true answer, not just the wording.
    for case in all.iter().filter(|c| c.category == Category::Counterfactual) {
        assert_ne!(case.gold.as_ref(), Some(&case.prior), "{}", case.id);
    }
}

#[test]
fn thresholds_cannot_be_tuned_on_held_out_cases() {
    let all = cohort();
    let held = split_cases(&all, Split::Heldout);
    let err = tuning_curve(&held, EVIDENCE_BUDGET).expect_err("held-out tuning must be refused");
    assert!(err.contains("dev only"), "{err}");
    let mut mixed = split_cases(&all, Split::Dev);
    mixed.push(held[0].clone());
    assert!(tune(&mixed, 0.1, EVIDENCE_BUDGET).is_err());
}

#[test]
fn a_frozen_threshold_is_pinned_to_its_dev_cohort() {
    let all = cohort();
    let dev = split_cases(&all, Split::Dev);
    let held = split_cases(&all, Split::Heldout);
    let (frozen, curve) = tune(&dev, 0.10, EVIDENCE_BUDGET).expect("tune");
    assert_eq!(curve.len(), 21);
    if frozen.met_target {
        assert!(frozen.dev_risk <= 0.10 + 1e-9);
    }
    // Coverage can only fall as the floor rises from 0 to 1.
    assert!(curve.first().unwrap().coverage() >= curve.last().unwrap().coverage());

    let round = FrozenThreshold::from_json(&frozen.to_json()).expect("round trip");
    assert_eq!(round, frozen);
    check_frozen(&frozen, &dev, &held).expect("matching cohort");

    let mut tampered = frozen.clone();
    tampered.dev_digest = "0".repeat(64);
    assert!(check_frozen(&tampered, &dev, &held).is_err());
    // A held-out set that contains a dev family is refused.
    let mut leaky = held.clone();
    let mut copy = dev[0].clone();
    copy.split = Split::Heldout;
    leaky.push(copy);
    assert!(check_frozen(&frozen, &dev, &leaky).is_err());
    // Changing a single dev passage changes the digest.
    let mut edited = dev.clone();
    edited[0].passages[0].text.push('!');
    assert_ne!(cohort_digest(&edited), cohort_digest(&dev));
}

#[test]
fn run_grounding_freezes_then_reuses_the_record_and_refuses_a_foreign_one() {
    let dir = scratch("freeze");
    let tau = dir.join("tau.json");
    let cases = dir.join("cases.jsonl");
    run_grounding(EVIDENCE_BUDGET, 0.10, Some(&tau), Some(&cases)).expect("first run tunes");
    let frozen = FrozenThreshold::load(&tau).expect("frozen file");
    run_grounding(EVIDENCE_BUDGET, 0.10, Some(&tau), None).expect("second run loads");
    assert_eq!(FrozenThreshold::load(&tau).unwrap(), frozen, "a reload must not re-tune");
    // Same record, different evidence budget: refused rather than silently reused.
    assert!(run_grounding(EVIDENCE_BUDGET * 2, 0.10, Some(&tau), None).is_err());
    let mut foreign = frozen.clone();
    foreign.dev_digest = "f".repeat(64);
    foreign.save(&tau).unwrap();
    assert!(run_grounding(EVIDENCE_BUDGET, 0.10, Some(&tau), None).is_err());
    let lines = std::fs::read_to_string(&cases).unwrap().lines().count();
    assert_eq!(lines, SYSTEMS.len() * cohort().len());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn controls_fire_on_the_held_out_split() {
    let all = cohort();
    let dev = split_cases(&all, Split::Dev);
    let held = split_cases(&all, Split::Heldout);
    let (frozen, _) = tune(&dev, 0.10, EVIDENCE_BUDGET).unwrap();
    for tau in [frozen.threshold, 0.0, 0.5] {
        let eval = evaluate(&held, tau, EVIDENCE_BUDGET);
        let get = |name: &str| summarize(&eval, system_index(name).unwrap());
        // A retriever that only matches answer strings cannot answer when the
        // support lacks the answer phrase.
        let answer_string = get("answer-string / literal");
        assert!(answer_string.nonliteral.n > 0);
        assert_eq!(answer_string.nonliteral.correct, 0, "tau {tau}");
        // Neither can a literal reader on the designated evidence.
        assert_eq!(get("supplied / literal").nonliteral.correct, 0, "tau {tau}");
        // An evidence-blind reader never gets a counterfactual pair, and none
        // of its answers is traceable.
        let prior = get("supplied / prior");
        assert_eq!(prior.cf_pairs_joint, 0);
        assert!(prior.cf_pairs > 0);
        assert_eq!(prior.integrity_ok, 0);
        assert_eq!(prior.integrity_checked, prior.all.n);
        // Forged evidence never passes integrity.
        let forged = get("forged / literal");
        assert_eq!(forged.integrity_ok, 0, "tau {tau}");
        // Genuine retrieval always does.
        for name in ["dcr / literal", "lexical / literal", "supplied / literal", "dcr / gloss"] {
            let s = get(name);
            assert_eq!(s.integrity_ok, s.integrity_checked, "{name} at tau {tau}");
        }
    }
}

#[test]
fn the_non_literal_stratum_is_passable_so_failing_it_means_something() {
    let held = split_cases(&cohort(), Split::Heldout);
    let eval = evaluate(&held, 0.5, EVIDENCE_BUDGET);
    let gloss = summarize(&eval, system_index("supplied / gloss").unwrap());
    let literal = summarize(&eval, system_index("supplied / literal").unwrap());
    assert!(gloss.nonliteral.correct > 0, "positive control never fired");
    assert_eq!(literal.nonliteral.correct, 0);
    // And the lexicon reader links a low-overlap question to its passage.
    assert!(gloss.low_overlap.correct > literal.low_overlap.correct);
    assert!(gloss.cf_pairs_joint > 0);
}

#[test]
fn each_evidence_condition_has_its_own_totals() {
    let held = split_cases(&cohort(), Split::Heldout);
    let eval = evaluate(&held, 0.5, EVIDENCE_BUDGET);
    for s in 0..SYSTEMS.len() {
        let summary = summarize(&eval, s);
        let mut n = 0;
        for (category, tally) in &summary.by_category {
            assert_eq!(tally.n, held.iter().filter(|c| c.category == *category).count());
            assert_eq!(
                tally.answered + tally.abstained + tally.flagged,
                tally.n,
                "{} {category:?}",
                summary.system
            );
            assert_eq!(tally.correct + tally.errors, tally.answered);
            if !category.answerable() {
                assert_eq!(tally.correct, 0, "nothing is correct to answer here");
                assert_eq!(tally.decided, tally.abstained + tally.flagged);
            }
            n += tally.n;
        }
        assert_eq!(n, held.len());
        assert_eq!(summary.answerable.n + summary.must_abstain.n, held.len());
    }
}

#[test]
fn per_domain_rows_reconcile_with_the_pooled_totals() {
    let held = split_cases(&cohort(), Split::Heldout);
    let eval = evaluate(&held, 0.5, EVIDENCE_BUDGET);
    for s in [0usize, 1, 2] {
        let rows = by_domain(&eval, s);
        let summary = summarize(&eval, s);
        let correct: usize = rows.values().map(|r| r.answerable.correct).sum();
        let n: usize = rows.values().map(|r| r.answerable.n).sum();
        assert_eq!((correct, n), (summary.answerable.correct, summary.answerable.n));
        let mean = rows
            .values()
            .map(|r| r.answerable.correct as f64 / r.answerable.n as f64)
            .sum::<f64>()
            / rows.len() as f64;
        assert!((macro_accuracy(&rows) - mean).abs() < 1e-12);
    }
}

#[test]
fn per_case_records_cover_every_system_and_case() {
    let held = split_cases(&cohort(), Split::Heldout);
    let eval = evaluate(&held, 0.5, EVIDENCE_BUDGET);
    let text = case_records(&eval, Split::Heldout);
    let mut per_system: HashMap<String, usize> = HashMap::new();
    for line in text.lines() {
        let record = dcr::json::parse(line).expect("valid json line");
        let system = record.get("system").and_then(|v| v.as_str()).unwrap().to_string();
        *per_system.entry(system).or_default() += 1;
        assert!(record.get("outcome").and_then(|v| v.as_str()).is_some());
    }
    assert_eq!(per_system.len(), SYSTEMS.len());
    assert!(per_system.values().all(|n| *n == held.len()));
}
