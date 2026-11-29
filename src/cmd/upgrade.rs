use super::RunResult;
use super::apply::apply_many;
use super::bare::plan_size;
use crate::Error;
use crate::brew::Brew;
use crate::config::Config;
use crate::flags;
use crate::git::GitStore;
use crate::inventory::Inventory;
use crate::lock::RunLock;
use crate::snapshot::Snapshots;
use crate::soaktap::TapRootSource;
use std::io::Write;
use std::path::Path;

#[allow(clippy::too_many_arguments)]
pub fn upgrade(
    lock: &RunLock,
    brew: &impl Brew,
    git: &impl GitStore,
    snaps: &Snapshots,
    cache: &Path,
    tap_root: &(impl TapRootSource + ?Sized),
    inv: &Inventory,
    cfg: &Config,
    names: &[String],
    user_flags: &[String],
    out: &mut impl Write,
) -> Result<RunResult, Error> {
    // A bare `brew soak upgrade` walks everything installed, so say up front
    // how many will actually change and count them off as they go.
    let only = if names.is_empty() {
        flags::kind_filter(user_flags)?
    } else {
        None
    };
    let plan_total = (names.is_empty()).then(|| {
        plan_size(
            brew,
            git,
            snaps,
            cache,
            inv,
            flags::greedy_mode(user_flags),
            only,
        )
    });
    apply_many(
        lock,
        brew,
        git,
        snaps,
        cache,
        tap_root,
        inv,
        cfg,
        names,
        names.is_empty(),
        "upgrade",
        false,
        false,
        user_flags,
        plan_total,
        out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::test_support::summary_has;

    use crate::brew::MockBrew;

    use crate::git::InMemoryGit;

    use crate::origin::OriginRecords;
    use crate::resolve::PkgKind;

    use std::path::Path;

    use crate::cmd::test_support::{
        cask_pkg_from, cask_rb, cfg_with, cfg24, core_snaps, formula_pkg, formula_pkg_from,
        formula_pkg_pinned, formula_rb, git_empty, inv_from, lock_runs, run_has_token,
        run_is_name_install, tap_cask_world, tap_snaps, tapped, test_cache,
    };

    #[test]
    fn upgrade_installs_the_cutoff_from_the_soak_tap() {
        let (brew, git) = crate::cmd::test_support::local_tap_world();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &core_snaps(),
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["alpha".to_string()],
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        let visible = brew.visible_runs.lock().unwrap().clone();
        assert_eq!(
            visible,
            vec![
                vec!["update"],
                vec!["upgrade", "--formula", "ericfitz/brewsoak/alpha"]
            ]
        );
    }

    #[test]
    fn upgrade_mixed_applies_eligible_and_refuses_too_new() {
        let ok_old = formula_rb("ok", "1.0.0", "oldsha");
        let ok_mid = formula_rb("ok", "1.1.0", "midsha");
        let ok_new = formula_rb("ok", "1.2.0", "newsha");
        let new_old = formula_rb("new", "1.0.0", "oldsha");
        let new_head = formula_rb("new", "1.2.0", "newsha");

        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/o/ok.rb", ok_mid);
        git.insert_blob("headsha", "Formula/o/ok.rb", ok_new);
        git.insert_blob("headsha", "Formula/n/new.rb", new_head);

        let brew = MockBrew {
            installed: vec![formula_pkg("ok", ok_old), formula_pkg("new", new_old)],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        let runs = lock_runs(&brew);
        assert!(
            run_is_name_install(&runs, "ok"),
            "expected soaked by-name install of ok without --ignore-dependencies: {runs:?}"
        );
        assert!(
            !run_has_token(&runs, "new") && !run_has_token(&runs, "brewsoakr/soaked/new"),
            "must not install too-new package: {runs:?}"
        );
        assert!(result.refused, "mixed upgrade must refuse the too-new pkg");
    }

    #[test]
    fn upgrade_ahead_of_soak_is_not_a_refusal() {
        let ahead_mid = formula_rb("ahead", "1.1.0", "midsha");
        let ahead_new = formula_rb("ahead", "1.2.0", "newsha");

        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/a/ahead.rb", ahead_mid);
        git.insert_blob("headsha", "Formula/a/ahead.rb", ahead_new.clone());

        let brew = MockBrew {
            installed: vec![formula_pkg("ahead", ahead_new)],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        let text = String::from_utf8(out).expect("utf8");
        let runs = lock_runs(&brew);
        assert!(!result.refused, "ahead of soak is not a refusal");
        assert!(
            !runs
                .iter()
                .any(|args| args.first().map(String::as_str) == Some("install")),
            "ahead of soak must not install: {runs:?}"
        );
        assert!(
            text.contains(
                "\nNotes\n  Ahead of soak (installed artifact left unchanged):\n    ahead\n"
            ),
            "missing ahead entry: {text}"
        );
    }

    /// Installed at the cutoff while HEAD is newer: brew calls it outdated,
    /// so brewsoak must say a newer version is soaking instead of calling it
    /// plain "already soaked".
    fn soaking_upgrade(names: &[String]) -> String {
        let wget_mid = formula_rb("wget", "1.1.0", "midsha");
        let wget_new = formula_rb("wget", "1.2.0", "newsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/w/wget.rb", wget_mid.clone());
        git.insert_blob("headsha", "Formula/w/wget.rb", wget_new);
        let brew = MockBrew {
            installed: vec![formula_pkg("wget", wget_mid)],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            names,
            &[],
            &mut out,
        )
        .expect("upgrade");
        // A bare run with an empty plan has no soaked work; a named run of a
        // soaked package updates once and runs nothing else.
        let expected: Vec<Vec<String>> = if names.is_empty() {
            Vec::new()
        } else {
            vec![vec!["update".to_string()]]
        };
        assert_eq!(
            lock_runs(&brew),
            expected,
            "soaking runs at most the update"
        );
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn named_upgrade_says_a_newer_version_is_soaking() {
        let text = soaking_upgrade(&["wget".to_string()]);
        assert!(summary_has(&text, "soaking", "1"), "{text}");
        assert!(summary_has(&text, "already soaked", "0"), "{text}");
        assert!(
            text.contains(
                "wget: 1.2.0 is still in the 24h soak window; installed 1.1.0 is the newest soaked version"
            ),
            "{text}"
        );
        assert!(!text.contains("already soaked: "), "{text}");
    }

    #[test]
    fn bare_upgrade_zero_plan_prints_header() {
        let text = soaking_upgrade(&[]);
        assert!(
            text.starts_with("Upgrading soaked packages (0 of 1)\n"),
            "{text}"
        );
    }

    #[test]
    fn named_run_nothing_to_do_no_soaked_header() {
        let text = soaking_upgrade(&["wget".to_string()]);
        assert!(!text.contains("soaked packages"), "{text}");
        assert!(text.starts_with("Updating Homebrew\nSummary\n"), "{text}");
    }

    #[test]
    fn bare_upgrade_names_soaking_packages_in_one_note() {
        let text = soaking_upgrade(&[]);
        assert!(summary_has(&text, "soaking", "1"), "{text}");
        assert!(
            text.contains("\nNotes\n  Still soaking (left at the cutoff):\n    wget 1.2.0\n"),
            "{text}"
        );
    }

    #[test]
    fn upgrade_already_soaked_is_silent_by_default() {
        let wget_mid = formula_rb("wget", "1.1.0", "midsha");
        let wget_new = formula_rb("wget", "1.2.0", "newsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/w/wget.rb", wget_mid.clone());
        git.insert_blob("headsha", "Formula/w/wget.rb", wget_new);
        let brew = MockBrew {
            installed: vec![formula_pkg("wget", wget_mid)],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            !text.contains("wget is already soaked"),
            "already soaked must be silent without -v: {text}"
        );
        assert!(
            text.contains("already soaked"),
            "summary must mention already soaked: {text}"
        );
        assert!(
            lock_runs(&brew).is_empty(),
            "already soaked must not invoke brew"
        );
    }

    fn deprecated_rb(name: &str, version: &str, sha: &str) -> String {
        format!(
            "{}\n  deprecate! date: \"2024-01-01\", because: :unmaintained\n",
            formula_rb(name, version, sha).trim_end()
        )
    }

    fn bare_upgrade(git: &InMemoryGit, brew: &MockBrew) -> (RunResult, String) {
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(brew, &cfg);
        let result = upgrade(
            &crate::lock::RunLock::for_tests(),
            brew,
            git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        (result, String::from_utf8(out).expect("utf8"))
    }

    #[test]
    fn upgrade_deprecated_but_current_warns_without_refusing() {
        let tcl = deprecated_rb("tcl", "8.6.18", "tclsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/t/tcl.rb", tcl.clone());
        git.insert_blob("headsha", "Formula/t/tcl.rb", tcl.clone());
        let brew = MockBrew {
            installed: vec![formula_pkg("tcl", tcl)],
            ..MockBrew::new()
        };
        let (result, text) = bare_upgrade(&git, &brew);
        assert!(!result.refused, "nothing to upgrade is not a refusal");
        assert!(!text.contains("bypass brewsoak"), "{text}");
        assert!(
            text.contains("warning: tcl is deprecated upstream; consider replacing it"),
            "{text}"
        );
        assert!(lock_runs(&brew).is_empty(), "must not invoke brew");
    }

    #[test]
    fn upgrade_deprecated_ahead_of_soak_warns_without_refusing() {
        let mid = formula_rb("tcl", "8.6.17", "midsha");
        let head = deprecated_rb("tcl", "8.6.18", "newsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/t/tcl.rb", mid);
        git.insert_blob("headsha", "Formula/t/tcl.rb", head.clone());
        let brew = MockBrew {
            installed: vec![formula_pkg("tcl", head)],
            ..MockBrew::new()
        };
        let (result, text) = bare_upgrade(&git, &brew);
        assert!(!result.refused, "{text}");
        assert!(
            text.contains("Ahead of soak (installed artifact left unchanged):\n    tcl\n"),
            "{text}"
        );
        assert!(
            text.contains("warning: tcl is deprecated upstream"),
            "{text}"
        );
    }

    #[test]
    fn upgrade_deprecated_and_outdated_is_still_refused() {
        let old = formula_rb("tcl", "8.6.16", "oldsha");
        let mid = deprecated_rb("tcl", "8.6.17", "midsha");
        let head = deprecated_rb("tcl", "8.6.18", "newsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/t/tcl.rb", mid);
        git.insert_blob("headsha", "Formula/t/tcl.rb", head);
        let brew = MockBrew {
            installed: vec![formula_pkg("tcl", old)],
            ..MockBrew::new()
        };
        let (result, text) = bare_upgrade(&git, &brew);
        assert!(result.refused, "{text}");
        assert!(
            text.contains(
                "tcl is deprecated or disabled at HEAD; use `brew upgrade tcl` to bypass brewsoak."
            ),
            "{text}"
        );
        assert!(
            !text.contains("consider replacing"),
            "the refusal already says why: {text}"
        );
        assert!(
            !lock_runs(&brew)
                .iter()
                .any(|args| args.first().map(String::as_str) == Some("install")),
            "must not install a deprecated package"
        );
    }

    #[test]
    fn upgrade_already_soaked_prints_when_verbose() {
        let wget_mid = formula_rb("wget", "1.1.0", "midsha");
        let wget_new = formula_rb("wget", "1.2.0", "newsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/w/wget.rb", wget_mid.clone());
        git.insert_blob("headsha", "Formula/w/wget.rb", wget_new);
        let brew = MockBrew {
            installed: vec![formula_pkg("wget", wget_mid)],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &["--verbose".to_string()],
            &mut out,
        )
        .expect("upgrade");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("wget:") && text.contains("soaked"),
            "verbose upgrade must print already soaked: {text}"
        );
    }

    #[test]
    fn upgrade_nameless_skips_unparseable_and_continues() {
        let ok_old = formula_rb("ok", "1.0.0", "oldsha");
        let ok_mid = formula_rb("ok", "1.1.0", "midsha");
        let ok_new = formula_rb("ok", "1.2.0", "newsha");
        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/o/ok.rb", ok_mid);
        git.insert_blob("headsha", "Formula/o/ok.rb", ok_new);
        git.insert_blob("cutoffsha", "Formula/b/bad.rb", "class Bad; end\n");
        git.insert_blob("headsha", "Formula/b/bad.rb", "class Bad; end\n");

        let brew = MockBrew {
            installed: vec![
                formula_pkg("bad", "class Bad; end\n".into()),
                formula_pkg("ok", ok_old),
            ],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        let runs = lock_runs(&brew);
        assert!(
            run_is_name_install(&runs, "ok"),
            "parse failure must not abort remaining upgrades: {runs:?}"
        );
        assert!(
            !run_has_token(&runs, "brewsoakr/soaked/bad"),
            "unparseable must not install: {runs:?}"
        );
        assert!(!result.refused, "unparseable skip is not a soak refusal");
    }

    #[test]
    fn upgrade_nameless_skips_pinned_formula() {
        let pin_old = formula_rb("pin", "1.0.0", "oldsha");
        let pin_mid = formula_rb("pin", "1.1.0", "midsha");
        let pin_new = formula_rb("pin", "1.2.0", "newsha");
        let ok_old = formula_rb("ok", "1.0.0", "oldsha");
        let ok_mid = formula_rb("ok", "1.1.0", "midsha");
        let ok_new = formula_rb("ok", "1.2.0", "newsha");

        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/p/pin.rb", pin_mid);
        git.insert_blob("headsha", "Formula/p/pin.rb", pin_new);
        git.insert_blob("cutoffsha", "Formula/o/ok.rb", ok_mid);
        git.insert_blob("headsha", "Formula/o/ok.rb", ok_new);

        let brew = MockBrew {
            installed: vec![
                formula_pkg_pinned("pin", pin_old),
                formula_pkg("ok", ok_old),
            ],
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        let runs = lock_runs(&brew);
        assert!(
            run_is_name_install(&runs, "ok"),
            "unpinned must still upgrade: {runs:?}"
        );
        assert!(
            !run_has_token(&runs, "brewsoakr/soaked/pin"),
            "pinned must be skipped: {runs:?}"
        );
        assert!(!result.refused);
    }

    #[test]
    fn upgrade_bare_soaks_tap_package_from_its_tap_snapshot() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "tapcut",
            "Formula/terraform.rb",
            formula_rb("terraform", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "taphead",
            "Formula/terraform.rb",
            formula_rb("terraform", "1.2.0", "newsha"),
        );
        let brew = MockBrew {
            installed: vec![formula_pkg_from(
                "terraform",
                "hashicorp/tap",
                formula_rb("terraform", "1.0.0", "oldsha"),
            )],
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("upgrading terraform 1.0.0 -> 1.1.0"),
            "{text}"
        );
        assert!(
            run_is_name_install(&lock_runs(&brew), "terraform"),
            "{:?}",
            lock_runs(&brew)
        );
        assert!(!r.refused);
        assert!(
            !run_has_token(&lock_runs(&brew), "hashicorp/tap/terraform"),
            "soaked tap packages are never brew tokens"
        );
    }

    #[test]
    fn tap_upgrade_by_name_leaves_no_origin_record_despite_outdated_notice() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "tapcut",
            "Formula/terraform.rb",
            formula_rb("terraform", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "taphead",
            "Formula/terraform.rb",
            formula_rb("terraform", "1.2.0", "newsha"),
        );
        let brew = MockBrew {
            installed: vec![formula_pkg_from(
                "terraform",
                "hashicorp/tap",
                formula_rb("terraform", "1.0.0", "oldsha"),
            )],
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            // What brew prints on every upgrade of an outdated keg.
            next_stdout: b"Warning: terraform 1.0.0 is already installed but outdated (so it will be upgraded).\n"
                .to_vec(),
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            OriginRecords::load(cache.path()).get(PkgKind::Formula, "terraform"),
            None,
            "a by-name install writes a receipt that names the tap"
        );
    }

    #[test]
    fn upgrade_bare_soaks_tap_cask_from_its_tap_snapshot() {
        let (brew, git, snaps) = tap_cask_world();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &["-v".into()],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("ant: origin anthropics/tap; soak 24h"),
            "{text}"
        );
        assert!(text.contains("upgrading ant 1.37.0 -> 1.38.0"), "{text}");
        let runs = lock_runs(&brew);
        assert!(run_is_name_install(&runs, "ant"), "{runs:?}");
        assert!(
            runs.contains(&vec![
                "install".to_string(),
                "--cask".to_string(),
                "-v".to_string(),
                "ant".to_string()
            ]),
            "installed by bare name: {runs:?}"
        );
        assert!(!r.refused);
    }

    /// Installed core formula `vacuum` and tap cask `daveshanley/vacuum/vacuum`,
    /// both behind their cutoffs.
    fn same_name_world() -> (MockBrew, InMemoryGit, Snapshots) {
        let git = InMemoryGit::new();
        git.insert_blob(
            "cutoffsha",
            "Formula/v/vacuum.rb",
            formula_rb("vacuum", "0.30.6", "s"),
        );
        git.insert_blob(
            "headsha",
            "Formula/v/vacuum.rb",
            formula_rb("vacuum", "0.30.6", "s"),
        );
        git.insert_blob("tapcut", "Casks/vacuum.rb", cask_rb("vacuum", "0.31.0"));
        git.insert_blob("taphead", "Casks/vacuum.rb", cask_rb("vacuum", "0.31.0"));
        let brew = MockBrew {
            installed: vec![
                formula_pkg_from(
                    "vacuum",
                    "homebrew/core",
                    formula_rb("vacuum", "0.30.0", "old"),
                ),
                cask_pkg_from(
                    "vacuum",
                    "daveshanley/vacuum",
                    crate::brew::version_only_cask_receipt("vacuum", "0.30.0"),
                ),
            ],
            taps: vec![tapped(
                "daveshanley/vacuum",
                Some("https://github.com/daveshanley/homebrew-vacuum"),
            )],
            ..MockBrew::new()
        };
        let snaps = tap_snaps(&git, "daveshanley/vacuum", Some("tapcut"), "taphead");
        git.insert_tree("tapcut", &["Casks/vacuum.rb"]);
        git.insert_tree("taphead", &["Casks/vacuum.rb"]);
        (brew, git, snaps)
    }

    #[test]
    fn upgrade_bare_evaluates_same_name_formula_and_tap_cask_once_each() {
        let (brew, git, snaps) = same_name_world();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("upgrading vacuum 0.30.0 -> 0.30.6"),
            "formula: {text}"
        );
        assert!(
            text.contains("upgrading vacuum 0.30.0 -> 0.31.0"),
            "cask: {text}"
        );
        assert_eq!(text.matches("upgrading vacuum").count(), 2, "{text}");
        let runs = lock_runs(&brew);
        let installs: Vec<&Vec<String>> = runs
            .iter()
            .filter(|a| matches!(a.first().map(String::as_str), Some("install" | "upgrade")))
            .collect();
        assert_eq!(installs.len(), 2, "{runs:?}");
        assert!(
            installs.contains(&&vec![
                "install".to_string(),
                "--cask".to_string(),
                "vacuum".to_string()
            ]),
            "cask installed by bare name: {runs:?}"
        );
        assert!(
            installs.contains(&&vec![
                "upgrade".to_string(),
                "--formula".to_string(),
                "ericfitz/brewsoak/vacuum".to_string()
            ]),
            "formula upgraded from the soak tap: {runs:?}"
        );
    }

    #[test]
    fn a_formula_poured_earlier_does_not_mark_a_same_name_cask_done() {
        let (mut brew, git, snaps) = same_name_world();
        // brew pours formula `vacuum` at the cask's cutoff version.
        brew.next_stdout = "\u{1f37a}  /opt/homebrew/Cellar/vacuum/0.31.0: 5 files, 1MB\n"
            .as_bytes()
            .to_vec();
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert!(
            lock_runs(&brew)
                .iter()
                .any(|a| a.iter().any(|x| x == "--cask")),
            "the cask must still be installed"
        );
    }

    #[test]
    fn upgrade_bare_header_total_equals_announced_steps() {
        let git = InMemoryGit::new();
        for name in ["left", "right"] {
            let dir = &name[..1];
            git.insert_blob(
                "cutoffsha",
                &format!("Formula/{dir}/{name}.rb"),
                formula_rb(name, "1.1.0", "midsha"),
            );
            git.insert_blob(
                "headsha",
                &format!("Formula/{dir}/{name}.rb"),
                formula_rb(name, "1.1.0", "midsha"),
            );
        }
        let auto = format!("{}  auto_updates true\n", cask_rb("alt-tab", "11.8.0"));
        git.insert_blob("caskcut", "Casks/a/alt-tab.rb", auto.clone());
        git.insert_blob("caskhead", "Casks/a/alt-tab.rb", auto);
        let (vbrew, vgit, snaps) = same_name_world();
        for (sha, path, body) in [
            (
                "cutoffsha",
                "Formula/v/vacuum.rb",
                formula_rb("vacuum", "0.30.6", "s"),
            ),
            (
                "headsha",
                "Formula/v/vacuum.rb",
                formula_rb("vacuum", "0.30.6", "s"),
            ),
            ("tapcut", "Casks/vacuum.rb", cask_rb("vacuum", "0.31.0")),
            ("taphead", "Casks/vacuum.rb", cask_rb("vacuum", "0.31.0")),
        ] {
            git.insert_blob(sha, path, body);
        }
        drop(vgit);
        git.insert_tree("tapcut", &["Casks/vacuum.rb"]);
        git.insert_tree("taphead", &["Casks/vacuum.rb"]);
        let mut installed = vec![
            formula_pkg("left", formula_rb("left", "1.0.0", "oldsha")),
            formula_pkg("right", formula_rb("right", "1.0.0", "oldsha")),
            cask_pkg_from(
                "alt-tab",
                "homebrew/cask",
                crate::brew::version_only_cask_receipt("alt-tab", "7.38.1"),
            ),
        ];
        installed.extend(vbrew.installed.clone());
        // brew pours `right` while installing `left`: it is already at cutoff
        // when its turn comes.
        let brew = MockBrew {
            installed,
            taps: vbrew.taps.clone(),
            next_stdout: "\u{1f37a}  /opt/homebrew/Cellar/right/1.1.0: 5 files, 1MB\n"
                .as_bytes()
                .to_vec(),
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let header = text
            .lines()
            .find_map(|l| {
                l.strip_prefix("Upgrading soaked packages (")?
                    .split(' ')
                    .next()?
                    .parse::<usize>()
                    .ok()
            })
            .expect("header");
        let announced = text
            .lines()
            .filter(|l| l.trim_start().starts_with('[') && l.contains(&format!("/{header}] ")))
            .count();
        assert_eq!(header, 4, "{text}");
        assert_eq!(announced, header, "{text}");
        assert!(!text.contains("alt-tab 7.38.1 ->"), "{text}");
    }

    #[test]
    fn tap_without_cutoff_holds_its_packages_as_too_new() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "taphead",
            "Formula/terraform.rb",
            formula_rb("terraform", "1.2.0", "newsha"),
        );
        let brew = MockBrew {
            installed: vec![formula_pkg_from(
                "terraform",
                "hashicorp/tap",
                formula_rb("terraform", "1.0.0", "oldsha"),
            )],
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", None, "taphead");
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(r.refused);
        assert!(text.contains("terraform is too new"), "{text}");
        assert!(
            lock_runs(&brew)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "nothing installed"
        );
    }

    #[test]
    fn held_tap_holds_only_its_packages_with_git_note() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "cutoffsha",
            "Formula/a/alpha.rb",
            formula_rb("alpha", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "headsha",
            "Formula/a/alpha.rb",
            formula_rb("alpha", "1.2.0", "newsha"),
        );
        let brew = MockBrew {
            installed: vec![
                formula_pkg("alpha", formula_rb("alpha", "1.0.0", "oldsha")),
                formula_pkg_from(
                    "terraform",
                    "hashicorp/tap",
                    formula_rb("terraform", "1.0.0", "oldsha"),
                ),
            ],
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = core_snaps();
        snaps.held_taps.insert(
            "hashicorp/tap".into(),
            "while fetching history from origin, git failed:\nfatal: boom".into(),
        );
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            run_is_name_install(&lock_runs(&brew), "alpha"),
            "core package still upgraded"
        );
        assert!(r.refused);
        assert!(
            text.contains("terraform: tap hashicorp/tap could not be refreshed")
                && text.contains("fatal: boom"),
            "{text}"
        );
    }

    #[test]
    fn unsoakable_tap_package_is_noted_in_bare_upgrade_and_refused_when_named() {
        let brew = MockBrew {
            installed: vec![formula_pkg_from(
                "thing",
                "local/tap",
                formula_rb("thing", "1.0.0", "oldsha"),
            )],
            taps: vec![tapped("local/tap", None)],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = core_snaps();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git_empty(),
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!r.refused, "bare upgrade only notes unsoakable packages");
        assert!(text.contains("thing: tap local/tap has no HTTPS remote; not soakable. Use brew, or add it to NO_SOAK"), "{text}");
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git_empty(),
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &["local/tap/thing".into()],
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(r.refused, "explicit unsoakable is a refusal");
        assert!(
            text.contains("use `brew upgrade local/tap/thing`"),
            "{text}"
        );
        assert!(lock_runs(&brew).is_empty());
    }

    #[test]
    fn upgrade_summary_golden() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "cutoffsha",
            "Formula/a/alpha.rb",
            formula_rb("alpha", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "headsha",
            "Formula/a/alpha.rb",
            formula_rb("alpha", "1.2.0", "newsha"),
        );
        let brew = MockBrew {
            installed: vec![
                formula_pkg("alpha", formula_rb("alpha", "1.0.0", "oldsha")),
                formula_pkg_from(
                    "brewsoak",
                    "ericfitz/tap",
                    formula_rb("brewsoak", "1.0.0", "b"),
                ),
                formula_pkg_from("thing", "local/tap", formula_rb("thing", "1.0.0", "t")),
                formula_pkg_from(
                    "terraform",
                    "hashicorp/tap",
                    formula_rb("terraform", "1.0.0", "t"),
                ),
                formula_pkg_pinned("curl", formula_rb("curl", "1.0.0", "c")),
            ],
            taps: vec![
                tapped(
                    "ericfitz/tap",
                    Some("https://github.com/ericfitz/homebrew-tap"),
                ),
                tapped("local/tap", None),
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
            ],
            next_stdout: b"\xf0\x9f\x8d\xba  /opt/homebrew/Cellar/alpha/1.1.0: 5 files, 1MB\n"
                .to_vec(),
            receipt_taps: [(
                (PkgKind::Formula, "alpha".to_string(), "1.1.0".to_string()),
                "ericfitz/brewsoak".to_string(),
            )]
            .into(),
            ..MockBrew::new()
        };
        brew.answer_tap(PkgKind::Formula, "brewsoak", Ok("ericfitz/tap".into()));
        let cfg = cfg_with("NO_SOAK = [\"ericfitz/tap\"]\n");
        let inv = inv_from(&brew, &cfg);
        let mut snaps = core_snaps();
        snaps.held_taps.insert(
            "hashicorp/tap".into(),
            "while fetching history from origin to find the tap's soak cutoff, git failed:\nfatal: unable to access".into(),
        );
        let tap = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .unwrap();
        let got = String::from_utf8(out).unwrap();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/upgrade_summary.txt");
        if std::env::var_os("BREWSOAK_BLESS").is_some() {
            std::fs::write(&path, &got).unwrap();
        }
        let want = std::fs::read_to_string(&path)
            .expect("fixture missing; run with BREWSOAK_BLESS=1 to create it");
        assert_eq!(
            got, want,
            "upgrade summary changed; rerun with BREWSOAK_BLESS=1 if intended"
        );
        assert!(summary_has(&got, "no-soak", "1"), "{got}");
        assert!(got.contains("\nNotes\n"), "{got}");
        assert!(
            got.contains("thing: tap local/tap has no HTTPS remote"),
            "{got}"
        );
        assert!(
            got.contains("terraform: tap hashicorp/tap could not be refreshed"),
            "{got}"
        );
    }

    #[test]
    fn target_not_at_brew_current_is_held_and_the_next_package_installs() {
        // A third-party package keeps the by-name gate; a core one installs
        // from the soak tap and never asks by name.
        let git = InMemoryGit::new();
        git.insert_blob(
            "cutoffsha",
            "Formula/g/gamma.rb",
            formula_rb("gamma", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "headsha",
            "Formula/g/gamma.rb",
            formula_rb("gamma", "1.2.0", "newsha"),
        );
        git.insert_blob(
            "tapcut",
            "Formula/alpha.rb",
            formula_rb("alpha", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "taphead",
            "Formula/alpha.rb",
            formula_rb("alpha", "1.2.0", "newsha"),
        );
        let snaps = tap_snaps(&git, "acme/tools", Some("tapcut"), "taphead");
        git.insert_tree("tapcut", &["Formula/alpha.rb"]);
        git.insert_tree("taphead", &["Formula/alpha.rb"]);
        let mut by_name = std::collections::BTreeMap::new();
        by_name.insert(
            "alpha".to_string(),
            Ok(crate::brew::ByName {
                tap: "acme/tools".into(),
                version: "1.2.0".into(),
                same_source: false,
                installed_current: false,
                satisfied: false,
            }),
        );
        let brew = MockBrew {
            installed: vec![
                formula_pkg_from(
                    "alpha",
                    "acme/tools",
                    formula_rb("alpha", "1.0.0", "oldsha"),
                ),
                formula_pkg("gamma", formula_rb("gamma", "1.0.0", "oldsha")),
            ],
            taps: vec![tapped("acme/tools", Some("https://example.com/acme/tools"))],
            by_name,
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("a held target must not fail the run");
        let text = String::from_utf8(out).expect("utf8");
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held alpha: brew would install 1.2.0, which is not the soaked cutoff"),
            "{text}"
        );
        assert!(
            text.contains("it installs once that change soaks"),
            "{text}"
        );
        assert!(!text.contains("#17"), "{text}");
        assert!(
            text.contains("use `brew upgrade acme/tools/alpha` to bypass brewsoak."),
            "{text}"
        );
        let runs = lock_runs(&brew);
        assert!(run_is_name_install(&runs, "gamma"), "{runs:?}");
        assert!(!run_is_name_install(&runs, "alpha"), "{runs:?}");
    }

    fn upgrade_with(
        brew: &MockBrew,
        git: &InMemoryGit,
        tap: &Path,
        cfg: &crate::config::Config,
        names: &[&str],
        user_flags: &[&str],
    ) -> Result<(RunResult, String), Error> {
        let inv = inv_from(brew, cfg);
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let user_flags: Vec<String> = user_flags.iter().map(|n| n.to_string()).collect();
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            brew,
            git,
            &core_snaps(),
            test_cache(),
            tap,
            &inv,
            cfg,
            &names,
            &user_flags,
            &mut out,
        )?;
        Ok((r, String::from_utf8(out).expect("utf8")))
    }

    fn visible_runs(brew: &MockBrew) -> Vec<Vec<String>> {
        brew.visible_runs.lock().expect("visible").clone()
    }

    fn ran(runs: &[Vec<String>], args: &[&str]) -> bool {
        runs.iter()
            .any(|r| r.iter().map(String::as_str).eq(args.iter().copied()))
    }

    fn kind_run(flags: &[&str]) -> (MockBrew, String) {
        let tap = tempfile::tempdir().unwrap();
        let (brew, git) = crate::cmd::test_support::formula_and_cask_world(tap.path());
        let (_, text) = upgrade_with(&brew, &git, tap.path(), &cfg24(), &[], flags).unwrap();
        (brew, text)
    }

    #[test]
    fn bare_upgrade_without_a_kind_flag_takes_both_kinds() {
        let (brew, text) = kind_run(&[]);
        assert!(
            text.contains("Upgrading soaked packages (2 of 3)"),
            "{text}"
        );
        let runs = visible_runs(&brew);
        assert!(
            ran(&runs, &["upgrade", "--formula", "ericfitz/brewsoak/alpha"]),
            "{runs:?}"
        );
        assert!(
            ran(&runs, &["install", "--cask", "ericfitz/brewsoak/docker"]),
            "{runs:?}"
        );
    }

    #[test]
    fn bare_upgrade_with_cask_takes_only_casks() {
        let (brew, text) = kind_run(&["--cask"]);
        assert!(
            text.contains("Upgrading soaked packages (1 of 1)"),
            "{text}"
        );
        assert!(text.contains("[1/1] upgrading docker 4.0 -> 4.1"), "{text}");
        let runs = visible_runs(&brew);
        assert!(!run_has_token(&runs, "ericfitz/brewsoak/alpha"), "{runs:?}");
        assert!(
            ran(&runs, &["install", "--cask", "ericfitz/brewsoak/docker"]),
            "{runs:?}"
        );
        assert!(!text.contains("thing"), "{text}");
    }

    #[test]
    fn bare_upgrade_with_formulae_takes_only_formulae() {
        let (brew, text) = kind_run(&["--formulae"]);
        assert!(
            text.contains("Upgrading soaked packages (1 of 2)"),
            "{text}"
        );
        let runs = visible_runs(&brew);
        assert!(
            ran(&runs, &["upgrade", "--formula", "ericfitz/brewsoak/alpha"]),
            "{runs:?}"
        );
        assert!(
            !run_has_token(&runs, "ericfitz/brewsoak/docker"),
            "{runs:?}"
        );
        assert!(text.contains("thing"), "{text}");
    }

    #[test]
    fn bare_upgrade_with_both_kind_flags_is_a_usage_error() {
        let tap = tempfile::tempdir().unwrap();
        let (brew, git) = crate::cmd::test_support::formula_and_cask_world(tap.path());
        let r = upgrade_with(
            &brew,
            &git,
            tap.path(),
            &cfg24(),
            &[],
            &["--formula", "--cask"],
        );
        assert!(matches!(r, Err(Error::Usage(_))));
        assert!(lock_runs(&brew).is_empty());
        assert!(visible_runs(&brew).is_empty());
    }

    #[test]
    fn verbose_bare_upgrade_names_the_kind() {
        let (_, text) = kind_run(&["-v", "--cask"]);
        assert!(
            text.contains("upgrading installed casks; soak window"),
            "{text}"
        );
        let (_, text) = kind_run(&["-v", "--formula"]);
        assert!(
            text.contains("upgrading installed formulae; soak window"),
            "{text}"
        );
    }

    #[test]
    fn bare_cask_upgrade_does_not_prune_an_installed_formulas_tap_file() {
        let tap = tempfile::tempdir().unwrap();
        let (brew, git, _) = crate::cmd::test_support::hello_world(tap.path(), true, "1.1.0");
        std::fs::create_dir_all(tap.path().join("Formula")).unwrap();
        std::fs::write(
            tap.path().join("Formula/hello.rb"),
            formula_rb("hello", "1.1.0", "midsha"),
        )
        .unwrap();
        upgrade_with(&brew, &git, tap.path(), &cfg24(), &[], &["--cask"]).unwrap();
        assert!(
            crate::cmd::test_support::tap_file(tap.path(), "Formula/hello.rb").is_some(),
            "the start-of-run prune must see every installed package"
        );
    }

    #[test]
    fn bare_cask_upgrade_hands_only_no_soak_casks_to_brew() {
        let tap = tempfile::tempdir().unwrap();
        let (brew, git) = crate::cmd::test_support::formula_and_cask_world(tap.path());
        let cfg = cfg_with("NO_SOAK = [\"alpha\", \"docker\"]\n");
        upgrade_with(&brew, &git, tap.path(), &cfg, &[], &["--cask"]).unwrap();
        let runs = lock_runs(&brew);
        let mut all = runs.clone();
        all.extend(visible_runs(&brew));
        assert!(ran(&all, &["upgrade", "--cask", "docker"]), "{all:?}");
        assert!(!run_has_token(&all, "alpha"), "{all:?}");
    }

    #[test]
    fn named_upgrade_ignores_the_kind_filter() {
        let tap = tempfile::tempdir().unwrap();
        let (brew, git) = crate::cmd::test_support::formula_and_cask_world(tap.path());
        upgrade_with(&brew, &git, tap.path(), &cfg24(), &["alpha"], &["--cask"]).unwrap();
        let runs = visible_runs(&brew);
        assert!(
            ran(&runs, &["upgrade", "--formula", "ericfitz/brewsoak/alpha"]),
            "{runs:?}"
        );
    }

    #[test]
    fn bare_formula_upgrade_leaves_cask_no_soak_names_alone() {
        let tap = tempfile::tempdir().unwrap();
        let (brew, git) = crate::cmd::test_support::formula_and_cask_world(tap.path());
        let cfg = cfg_with("NO_SOAK = [\"docker\"]\n");
        upgrade_with(&brew, &git, tap.path(), &cfg, &[], &["--formula"]).unwrap();
        let mut all = lock_runs(&brew);
        all.extend(visible_runs(&brew));
        assert!(!run_has_token(&all, "docker"), "{all:?}");
        assert!(!run_has_token(&all, "ericfitz/brewsoak/docker"), "{all:?}");
    }
}
