//! `bench --baselines --paired`: per-case outcomes and paired uncertainty.

use dcr::bench::{BASELINE_SYSTEMS, baseline_outcomes, build_adversarial_corpus, build_corpus};
use dcr::paired::{SEED, compare, mcnemar_exact};

#[test]
fn per_case_outcomes_cover_every_probe_and_system_deterministically() {
    let corpus = build_corpus(60);
    let first = baseline_outcomes(&corpus, 1200).unwrap();
    let second = baseline_outcomes(&corpus, 1200).unwrap();
    assert_eq!(first.len(), corpus.probes.len());
    assert_eq!(BASELINE_SYSTEMS.len(), first[0].outcomes.len());
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.label, b.label);
        assert_eq!(a.outcomes, b.outcomes, "{}", a.label);
    }
    let adversarial = build_adversarial_corpus(60);
    assert_eq!(
        baseline_outcomes(&adversarial, 1200).unwrap().len(),
        adversarial.probes.len()
    );
}

#[test]
fn paired_comparison_counts_only_discordant_cases() {
    let corpus = build_corpus(60);
    let cases = baseline_outcomes(&corpus, 1200).unwrap();
    let dcr: Vec<bool> = cases.iter().map(|c| c.outcomes[4].0).collect();
    for b in 0..4 {
        let other: Vec<bool> = cases.iter().map(|c| c.outcomes[b].0).collect();
        let cmp = compare(&dcr, &other, 2000, SEED);
        assert_eq!(cmp.both + cmp.only_a + cmp.only_b + cmp.neither, cases.len());
        assert_eq!(cmp.p_value, mcnemar_exact(cmp.only_a, cmp.only_b));
        assert!(cmp.ci_low <= cmp.diff + 1e-12 && cmp.diff <= cmp.ci_high + 1e-12);
        // Seven probes cannot establish much: two discordant cases never do.
        if cmp.only_a + cmp.only_b <= 2 {
            assert!(cmp.p_value >= 0.5);
        }
    }
}
