use crate::SoakHours;
use crate::eligibility::DesiredAction;
use crate::identity::PkgIdentity;
use crate::inventory::PkgClass;
use crate::quiet;
use crate::snapshot::TapSnapshot;
use time::OffsetDateTime;

pub fn format_utc(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute()
    )
}

pub fn short_sha(sha: &str) -> &str {
    if sha.len() > 8 { &sha[..8] } else { sha }
}

pub fn format_cutoff(sha: &str, time: Option<OffsetDateTime>) -> String {
    match time {
        Some(t) => format!("{} ({})", short_sha(sha), format_utc(t)),
        None => short_sha(sha).to_string(),
    }
}

pub fn soak_banner(doing: &str, hours: u32, core: &TapSnapshot, cask: &TapSnapshot) -> String {
    format!(
        "{doing}; soak window {hours}h; core cutoff {}; cask cutoff {}",
        format_cutoff(&core.cutoff_sha, core.cutoff_time),
        format_cutoff(&cask.cutoff_sha, cask.cutoff_time),
    )
}

/// The version as brew names it, in messages and in the Cellar path: `1.0.0`,
/// or `1.0.0_2` when the formula carries a revision. Showing the revision
/// keeps a revision-only upgrade from reading `1.0.0 -> 1.0.0`.
pub fn identity_version(id: &PkgIdentity) -> String {
    match id {
        PkgIdentity::Formula(f) if f.revision > 0 => format!("{}_{}", f.version, f.revision),
        PkgIdentity::Formula(f) => f.version.clone(),
        PkgIdentity::Cask(c) => c.version.clone(),
    }
}

/// What is soaking above an installed cutoff: HEAD's version, or a new build
/// of the same version when only the artifact changed (a rebuilt bottle, a
/// re-tagged source), so the note never reads `1.0.0 -> 1.0.0`.
pub fn soaking_label(cutoff: &PkgIdentity, head: &PkgIdentity) -> String {
    let (cut, hd) = (identity_version(cutoff), identity_version(head));
    if latest_redefined(Some(&cut), Some(&hd)) {
        "a new :latest definition".to_string()
    } else if cut == hd {
        format!("a new build of {hd}")
    } else {
        hd
    }
}

/// A named package left at its cutoff while a newer artifact soaks.
pub fn soaking_note(name: &str, installed: &str, label: &str, hours: SoakHours) -> String {
    format!(
        "{name}: {label} is still in the {}h soak window; installed {installed} is the newest soaked version",
        hours.get()
    )
}

/// A `:latest` cask has no version to order, so installed and cutoff both
/// reading `:latest` while the action is to install means the cask definition
/// (url or sha) changed, not that the installed one is "behind".
pub fn latest_redefined(installed: Option<&str>, cutoff: Option<&str>) -> bool {
    installed == Some(":latest") && cutoff == Some(":latest")
}

/// Installed and cutoff read as the same version while an install is planned:
/// the identity differs in its source (a formula's `sha256`; a cask's `sha256`
/// or `url`). A `:latest` pair has its own wording and is not this.
pub fn source_changed(installed: Option<&str>, cutoff: Option<&str>) -> bool {
    installed.is_some() && installed == cutoff && !latest_redefined(installed, cutoff)
}

pub fn human_action(action: DesiredAction) -> &'static str {
    match action {
        DesiredAction::InstallCutoff => "would upgrade",
        DesiredAction::NoOpAlreadySoaked => "up to date (soaked)",
        DesiredAction::LeaveAheadOfSoak => "ahead of soak (leave installed)",
        DesiredAction::LeaveAutoUpdates => "auto-updates (left to the app; name it to upgrade)",
        DesiredAction::LeaveNewerThanCutoff => "ahead of soak (newer than cutoff; leave installed)",
        DesiredAction::LeaveSourceChanged => "up to date (source changed; leave installed)",
        DesiredAction::HoldUnordered => "held: could not compare versions",
        DesiredAction::RefuseTooNew => "held: too new",
        DesiredAction::RefuseYanked => "held: yanked",
        DesiredAction::RefuseDeprecated => "held: deprecated",
    }
}

pub fn compact_info_line(
    name: &str,
    installed: Option<&PkgIdentity>,
    cutoff: Option<&PkgIdentity>,
    action: DesiredAction,
) -> String {
    let inst = installed
        .map(identity_version)
        .unwrap_or_else(|| "-".into());
    match action {
        DesiredAction::InstallCutoff => {
            let cut = cutoff.map(identity_version).unwrap_or_else(|| "?".into());
            if latest_redefined(Some(&inst), Some(&cut)) {
                return format!("{name}  {inst}  definition changed; would reinstall");
            }
            format!("{name}  {inst}  would upgrade to {cut}")
        }
        _ => format!("{name}  {inst}  {}", human_action(action)),
    }
}

pub fn evaluate_line(
    name: &str,
    action: DesiredAction,
    installed: Option<&PkgIdentity>,
    cutoff: Option<&PkgIdentity>,
    head: Option<&PkgIdentity>,
    soaking: bool,
    did: &str,
) -> String {
    let soaking_head = match (soaking, cutoff, head) {
        (true, Some(c), Some(h)) => Some(soaking_label(c, h)),
        _ => None,
    };
    let inst = installed.map(identity_version);
    let cut = cutoff.map(identity_version);
    let hd = head.map(identity_version);
    let (inst, cut, hd) = (inst.as_deref(), cut.as_deref(), hd.as_deref());
    let why = match action {
        DesiredAction::NoOpAlreadySoaked => match soaking_head {
            Some(label) => format!(
                "up to date (soaked); installed {} matches cutoff; HEAD {label} still soaking; {did}",
                inst.unwrap_or("?")
            ),
            None => format!(
                "up to date (soaked); installed {} matches cutoff; {did}",
                inst.unwrap_or("?")
            ),
        },
        DesiredAction::InstallCutoff if latest_redefined(inst, cut) => {
            format!("installed :latest definition differs from cutoff; reinstalling; {did}")
        }
        DesiredAction::InstallCutoff if source_changed(inst, cut) => format!(
            "installing cutoff {}; installed {} has the same version and a changed source; {did}",
            cut.unwrap_or("?"),
            inst.unwrap_or("?")
        ),
        DesiredAction::InstallCutoff => {
            let state = match inst {
                Some(v) => format!("installed {v} is behind soak"),
                None => "not installed".to_string(),
            };
            format!("installing cutoff {}; {state}; {did}", cut.unwrap_or("?"))
        }
        DesiredAction::LeaveAheadOfSoak => format!(
            "ahead of soak; installed {} matches HEAD {}; {did}",
            inst.unwrap_or("?"),
            hd.unwrap_or("?")
        ),
        DesiredAction::LeaveNewerThanCutoff => format!(
            "ahead of soak; installed {} is newer than cutoff {}; {did}",
            inst.unwrap_or("?"),
            cut.unwrap_or("?")
        ),
        DesiredAction::LeaveSourceChanged => match soaking_head {
            Some(label) => format!(
                "up to date; installed {} has the cutoff's version and a changed source, which brew leaves alone; HEAD {label} still soaking; {did}",
                inst.unwrap_or("?")
            ),
            None => format!(
                "up to date; installed {} has the cutoff's version and a changed source, which brew leaves alone; {did}",
                inst.unwrap_or("?")
            ),
        },
        DesiredAction::HoldUnordered => format!(
            "held; could not compare installed {} with cutoff {}; {did}",
            inst.unwrap_or("?"),
            cut.unwrap_or("?")
        ),
        DesiredAction::LeaveAutoUpdates => format!(
            "auto-updates; installed {} is left to the app, cutoff {}; {did}",
            inst.unwrap_or("?"),
            cut.unwrap_or("?")
        ),
        DesiredAction::RefuseTooNew => {
            format!("held; too new (born inside the soak window); {did}")
        }
        DesiredAction::RefuseYanked => {
            format!("held; missing at HEAD (yanked); {did}")
        }
        DesiredAction::RefuseDeprecated => {
            format!("held; deprecated or disabled at HEAD; {did}")
        }
    };
    format!("{name}: {why}")
}

/// What a run is doing to its packages; picks the section header wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Upgrade,
    Install,
    Reinstall,
}

impl Verb {
    pub fn parse(s: &str) -> Option<Verb> {
        match s {
            "upgrade" => Some(Verb::Upgrade),
            "install" => Some(Verb::Install),
            "reinstall" => Some(Verb::Reinstall),
            _ => None,
        }
    }

    /// `Upgrading`, or `Would upgrade` on a dry run.
    fn heading(self, dry_run: bool) -> &'static str {
        match (self, dry_run) {
            (Verb::Upgrade, false) => "Upgrading",
            (Verb::Install, false) => "Installing",
            (Verb::Reinstall, false) => "Reinstalling",
            (Verb::Upgrade, true) => "Would upgrade",
            (Verb::Install, true) => "Would install",
            (Verb::Reinstall, true) => "Would reinstall",
        }
    }
}

/// `Upgrading soaked packages (2 of 179)`; the count is for a bare upgrade.
pub fn soaked_header(verb: Verb, dry_run: bool, plan: Option<(usize, usize)>) -> String {
    let head = verb.heading(dry_run);
    match plan {
        Some((n, of)) => format!("{head} soaked packages ({n} of {of})"),
        None => format!("{head} soaked packages"),
    }
}

pub fn nosoak_header(verb: Verb, dry_run: bool) -> String {
    format!("{} no-soak packages (brew decides)", verb.heading(dry_run))
}

/// `nosoak_header` for a step whose brew commands are not all the verb the
/// user gave brewsoak (`brewsoak install` runs `brew upgrade` over a formula
/// that is anchored in brewsoak's tap): it names the verbs brew runs.
pub fn nosoak_header_running(verb: Verb, dry_run: bool, brew_verbs: &[&str]) -> String {
    let runs: Vec<String> = brew_verbs.iter().map(|v| format!("brew {v}")).collect();
    format!(
        "{} no-soak packages (brew decides; runs {})",
        verb.heading(dry_run),
        runs.join(" and ")
    )
}

/// One `label  value` row per count, values right-aligned in one column and
/// zero rows kept. The caller's `Section` supplies the indent.
pub fn summary_lines(verb: Verb, c: &Counts, added_bytes: u64, freed_bytes: u64) -> Vec<String> {
    let upgraded = if c.dry_run {
        "would upgrade"
    } else {
        "upgraded"
    };
    let mut rows: Vec<(&str, String)> = vec![(upgraded, c.upgraded.to_string())];
    // Only a reinstall run reinstalls; it has no dry run (`apply::reinstall`
    // refuses one), so the row has no "would" form (#36).
    if verb == Verb::Reinstall {
        rows.push(("reinstalled", c.reinstalled.to_string()));
    }
    rows.extend([
        ("already soaked", c.soaked.to_string()),
        ("soaking", c.soaking.to_string()),
        ("held", c.held.to_string()),
        ("ahead", c.ahead.to_string()),
        ("pinned", c.pinned.to_string()),
        ("skipped", c.skipped.to_string()),
        ("no-soak", c.no_soak.to_string()),
        ("auto-updates", c.auto_updates.to_string()),
        ("installed", quiet::human_size(added_bytes)),
        ("freed", quiet::human_size(freed_bytes)),
    ]);
    let lw = rows.iter().map(|(l, _)| l.len()).max().unwrap_or(0);
    let vw = rows.iter().map(|(_, v)| v.len()).max().unwrap_or(0);
    rows.drain(..)
        .map(|(label, value)| {
            let mut line = format!("{label:<lw$} {value:>vw$}");
            if label == "no-soak" && c.no_soak > 0 {
                let did = match (c.dry_run, verb) {
                    (true, _) => "would upgrade",
                    // The no-soak pass of a reinstall runs `brew reinstall`.
                    (false, Verb::Reinstall) => "reinstalled",
                    (false, Verb::Upgrade | Verb::Install) => "upgraded",
                };
                line.push_str(&format!(
                    "  ({} {did}, {} already up-to-date",
                    c.no_soak_upgraded, c.no_soak_current
                ));
                if c.no_soak_no_result > 0 {
                    line.push_str(&format!(", {} no result", c.no_soak_no_result));
                }
                line.push(')');
            }
            line
        })
        .collect()
}

pub fn origin_line(name: &str, origin: &str, hours: SoakHours, class: PkgClass) -> String {
    match class {
        PkgClass::Soaked => format!("{name}: origin {origin}; soak {}h", hours.get()),
        PkgClass::NoSoak => format!("{name}: origin {origin}; no-soak"),
        PkgClass::Unsoakable => format!("{name}: origin {origin}; unsoakable"),
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Counts {
    /// Installs that moved a package to a different version (targets and
    /// dependencies alike).
    pub upgraded: usize,
    /// Same-version `brew reinstall`s of a named reinstall: a source change
    /// or a true repair. Shown only in a reinstall run's summary.
    pub reinstalled: usize,
    pub soaked: usize,
    /// At the cutoff with a newer artifact still soaking; not in `soaked`.
    pub soaking: usize,
    pub held: usize,
    pub ahead: usize,
    pub pinned: usize,
    pub skipped: usize,
    pub no_soak: usize,
    /// Of `no_soak`, how brew's single pass came out for each package.
    pub no_soak_upgraded: usize,
    pub no_soak_current: usize,
    pub no_soak_no_result: usize,
    /// Self-updating casks a bare run left to the app (brew's `--greedy` skip).
    pub auto_updates: usize,
    /// A dry run: nothing was upgraded, so `upgraded` reads "would upgrade".
    pub dry_run: bool,
}

impl Counts {
    /// `soaking` is `eligibility::newer_soaking` for this package.
    pub fn note(&mut self, action: DesiredAction, soaking: bool) {
        match action {
            DesiredAction::InstallCutoff => self.upgraded += 1,
            DesiredAction::NoOpAlreadySoaked | DesiredAction::LeaveSourceChanged if soaking => {
                self.soaking += 1
            }
            DesiredAction::NoOpAlreadySoaked | DesiredAction::LeaveSourceChanged => {
                self.soaked += 1
            }
            DesiredAction::LeaveAheadOfSoak | DesiredAction::LeaveNewerThanCutoff => {
                self.ahead += 1
            }
            DesiredAction::LeaveAutoUpdates => self.auto_updates += 1,
            DesiredAction::RefuseTooNew
            | DesiredAction::RefuseYanked
            | DesiredAction::RefuseDeprecated
            | DesiredAction::HoldUnordered => self.held += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_counts() -> Counts {
        Counts {
            upgraded: 2,
            soaked: 162,
            soaking: 8,
            ahead: 1,
            no_soak: 4,
            no_soak_upgraded: 1,
            no_soak_current: 3,
            auto_updates: 2,
            ..Counts::default()
        }
    }

    #[test]
    fn summary_lines_table() {
        let mb = 1024 * 1024;
        let got = summary_lines(
            Verb::Upgrade,
            &sample_counts(),
            31 * mb + mb / 5,
            28 * mb + mb / 2,
        );
        let want = [
            "upgraded            2",
            "already soaked    162",
            "soaking             8",
            "held                0",
            "ahead               1",
            "pinned              0",
            "skipped             0",
            "no-soak             4  (1 upgraded, 3 already up-to-date)",
            "auto-updates        2",
            "installed      31.2MB",
            "freed          28.5MB",
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn summary_no_soak_suffix_variants() {
        let mut c = sample_counts();
        c.no_soak_no_result = 1;
        assert!(
            summary_lines(Verb::Upgrade, &c, 0, 0)[7]
                .ends_with("  (1 upgraded, 3 already up-to-date, 1 no result)")
        );
        c.dry_run = true;
        let lines = summary_lines(Verb::Upgrade, &c, 0, 0);
        assert!(lines[0].starts_with("would upgrade"), "{lines:?}");
        assert!(lines[7].contains("(1 would upgrade, "), "{lines:?}");
        c.no_soak = 0;
        assert!(
            summary_lines(Verb::Upgrade, &c, 0, 0)[7].ends_with("0"),
            "no suffix at zero"
        );
    }

    #[test]
    fn summary_of_a_reinstall_counts_reinstalls_apart_from_upgrades() {
        let c = Counts {
            reinstalled: 3,
            ..sample_counts()
        };
        let lines = summary_lines(Verb::Reinstall, &c, 0, 0);
        assert!(
            lines[0].starts_with("upgraded ") && lines[0].ends_with(" 2"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("reinstalled ") && lines[1].ends_with(" 3"),
            "{lines:?}"
        );
        assert!(lines[8].contains("(1 reinstalled, "), "{lines:?}");
        assert_eq!(lines.len(), 12, "{lines:?}");
        for verb in [Verb::Upgrade, Verb::Install] {
            let lines = summary_lines(verb, &c, 0, 0);
            assert!(
                lines.iter().all(|l| !l.starts_with("reinstalled")),
                "{lines:?}"
            );
            assert_eq!(lines.len(), 11, "{lines:?}");
        }
    }

    #[test]
    fn summary_keeps_zero_rows() {
        let got = summary_lines(Verb::Upgrade, &Counts::default(), 0, 0);
        assert_eq!(got.len(), 11, "{got:?}");
        assert!(
            got[9].starts_with("installed") && got[9].ends_with(" 0B"),
            "{got:?}"
        );
        assert!(
            got[10].starts_with("freed") && got[10].ends_with(" 0B"),
            "{got:?}"
        );
    }

    #[test]
    fn headers_by_verb() {
        assert_eq!(
            soaked_header(Verb::Upgrade, false, Some((2, 179))),
            "Upgrading soaked packages (2 of 179)"
        );
        assert_eq!(
            soaked_header(Verb::Install, true, None),
            "Would install soaked packages"
        );
        assert_eq!(
            soaked_header(Verb::Reinstall, false, None),
            "Reinstalling soaked packages"
        );
        assert_eq!(
            nosoak_header(Verb::Reinstall, false),
            "Reinstalling no-soak packages (brew decides)"
        );
        assert_eq!(
            nosoak_header(Verb::Upgrade, true),
            "Would upgrade no-soak packages (brew decides)"
        );
    }

    #[test]
    fn verb_parse_rejects_unknown() {
        assert_eq!(Verb::parse("upgrade"), Some(Verb::Upgrade));
        assert_eq!(Verb::parse("install"), Some(Verb::Install));
        assert_eq!(Verb::parse("reinstall"), Some(Verb::Reinstall));
        assert_eq!(Verb::parse("frobnicate"), None);
        assert_eq!(Verb::parse(""), None);
    }

    #[test]
    fn soaking_label_names_a_new_build_of_the_same_version() {
        let cut = formula_id("1.0.0", 0);
        assert_eq!(soaking_label(&cut, &formula_id("1.1.0", 0)), "1.1.0");
        assert_eq!(
            soaking_label(&cut, &formula_id("1.0.0", 0)),
            "a new build of 1.0.0"
        );
        let latest = |url: &str| {
            PkgIdentity::Cask(crate::identity::CaskIdentity {
                version: ":latest".into(),
                sha256: Some(":no_check".into()),
                url: Some(url.into()),
            })
        };
        assert_eq!(
            soaking_label(&latest("https://a/1.dmg"), &latest("https://a/2.dmg")),
            "a new :latest definition"
        );
    }

    #[test]
    fn evaluate_line_names_the_soaking_head() {
        let cut = formula_id("14.0.0", 0);
        let head = formula_id("15.0.0", 0);
        let line = evaluate_line(
            "cats",
            DesiredAction::NoOpAlreadySoaked,
            Some(&cut),
            Some(&cut),
            Some(&head),
            true,
            "left unchanged",
        );
        assert_eq!(
            line,
            "cats: up to date (soaked); installed 14.0.0 matches cutoff; HEAD 15.0.0 still soaking; left unchanged"
        );
    }

    #[test]
    fn evaluate_line_names_the_soaking_head_of_a_same_version_change() {
        let (a, b) = (formula_sha("2.50", 0, "a"), formula_sha("2.50", 0, "b"));
        let head = formula_id("2.51", 0);
        let line = evaluate_line(
            "liblinear",
            DesiredAction::LeaveSourceChanged,
            Some(&a),
            Some(&b),
            Some(&head),
            true,
            "left unchanged",
        );
        assert_eq!(
            line,
            "liblinear: up to date; installed 2.50 has the cutoff's version and a changed source, which brew leaves alone; HEAD 2.51 still soaking; left unchanged"
        );
    }

    #[test]
    fn counts_note_a_soaking_same_version_change_as_soaking() {
        let mut counts = Counts::default();
        counts.note(DesiredAction::LeaveSourceChanged, true);
        assert_eq!(
            counts,
            Counts {
                soaking: 1,
                ..Counts::default()
            }
        );
    }

    #[test]
    fn origin_line_shows_hours_or_class() {
        use crate::inventory::PkgClass;
        let h = crate::SoakHours::new(72).unwrap();
        assert_eq!(
            origin_line("terraform", "hashicorp/tap", h, PkgClass::Soaked),
            "terraform: origin hashicorp/tap; soak 72h"
        );
        assert_eq!(
            origin_line("brewsoak", "ericfitz/tap", h, PkgClass::NoSoak),
            "brewsoak: origin ericfitz/tap; no-soak"
        );
        assert_eq!(
            origin_line("x", "local/tap", h, PkgClass::Unsoakable),
            "x: origin local/tap; unsoakable"
        );
    }

    #[test]
    fn compact_line_for_upgrade() {
        let inst = PkgIdentity::Formula(crate::identity::FormulaIdentity {
            version: "1.0.0".into(),
            revision: 0,
            rebuild: None,
            sha256: "aaa".into(),
            derived_from: None,
        });
        let cut = PkgIdentity::Formula(crate::identity::FormulaIdentity {
            version: "1.1.0".into(),
            revision: 0,
            rebuild: None,
            sha256: "bbb".into(),
            derived_from: None,
        });
        let line = compact_info_line(
            "wget",
            Some(&inst),
            Some(&cut),
            DesiredAction::InstallCutoff,
        );
        assert_eq!(line, "wget  1.0.0  would upgrade to 1.1.0");
    }

    #[test]
    fn evaluate_line_says_not_installed_instead_of_installed_not_installed() {
        let cut = PkgIdentity::Formula(crate::identity::FormulaIdentity {
            version: "1.16.1".into(),
            revision: 0,
            rebuild: None,
            sha256: "bbb".into(),
            derived_from: None,
        });
        let line = evaluate_line(
            "packer",
            DesiredAction::InstallCutoff,
            None,
            Some(&cut),
            None,
            false,
            "installing cutoff",
        );
        assert_eq!(
            line,
            "packer: installing cutoff 1.16.1; not installed; installing cutoff"
        );
    }

    fn formula_id(version: &str, revision: u32) -> PkgIdentity {
        PkgIdentity::Formula(crate::identity::FormulaIdentity {
            version: version.into(),
            revision,
            rebuild: None,
            sha256: "s".into(),
            derived_from: None,
        })
    }

    fn formula_sha(version: &str, revision: u32, sha: &str) -> PkgIdentity {
        PkgIdentity::Formula(crate::identity::FormulaIdentity {
            version: version.into(),
            revision,
            rebuild: None,
            sha256: sha.into(),
            derived_from: None,
        })
    }

    #[test]
    fn source_changed_needs_equal_versions_and_an_installed_package() {
        assert!(source_changed(Some("2.50"), Some("2.50")));
        assert!(!source_changed(Some("2.49"), Some("2.50")));
        assert!(!source_changed(None, Some("2.50")));
        assert!(!source_changed(None, None));
        assert!(!source_changed(Some(":latest"), Some(":latest")));
    }

    #[test]
    fn compact_info_line_shows_a_same_version_change_as_up_to_date() {
        let line = compact_info_line(
            "liblinear",
            Some(&formula_sha("2.50", 0, "a")),
            Some(&formula_sha("2.50", 0, "b")),
            DesiredAction::LeaveSourceChanged,
        );
        assert_eq!(
            line,
            "liblinear  2.50  up to date (source changed; leave installed)"
        );
        let line = compact_info_line(
            "liblinear",
            Some(&formula_sha("2.49", 0, "a")),
            Some(&formula_sha("2.50", 0, "b")),
            DesiredAction::InstallCutoff,
        );
        assert_eq!(line, "liblinear  2.49  would upgrade to 2.50");
    }

    #[test]
    fn compact_info_line_leaves_a_revision_bump_unlabeled() {
        let line = compact_info_line(
            "x",
            Some(&formula_sha("1.0", 0, "a")),
            Some(&formula_sha("1.0", 1, "b")),
            DesiredAction::InstallCutoff,
        );
        assert_eq!(line, "x  1.0  would upgrade to 1.0_1");
    }

    #[test]
    fn evaluate_line_labels_a_same_version_change() {
        let line = evaluate_line(
            "liblinear",
            DesiredAction::InstallCutoff,
            Some(&formula_sha("2.50", 0, "a")),
            Some(&formula_sha("2.50", 0, "b")),
            None,
            false,
            "classified for info",
        );
        assert_eq!(
            line,
            "liblinear: installing cutoff 2.50; installed 2.50 has the same version and a changed source; classified for info"
        );
    }

    #[test]
    fn evaluate_line_says_a_same_version_change_is_left() {
        let (a, b) = (formula_sha("2.50", 0, "a"), formula_sha("2.50", 0, "b"));
        let line = evaluate_line(
            "liblinear",
            DesiredAction::LeaveSourceChanged,
            Some(&a),
            Some(&b),
            None,
            false,
            "left unchanged",
        );
        assert_eq!(
            line,
            "liblinear: up to date; installed 2.50 has the cutoff's version and a changed source, which brew leaves alone; left unchanged"
        );
    }

    #[test]
    fn counts_note_a_same_version_change_as_already_soaked() {
        let mut counts = Counts::default();
        counts.note(DesiredAction::LeaveSourceChanged, false);
        assert_eq!(
            counts,
            Counts {
                soaked: 1,
                ..Counts::default()
            }
        );
    }

    #[test]
    fn a_latest_cask_never_gets_the_source_changed_label() {
        let latest = |url: &str| {
            PkgIdentity::Cask(crate::identity::CaskIdentity {
                version: ":latest".into(),
                sha256: Some(":no_check".into()),
                url: Some(url.into()),
            })
        };
        let (a, b) = (latest("https://e.com/a"), latest("https://e.com/b"));
        let line = compact_info_line("moved", Some(&a), Some(&b), DesiredAction::InstallCutoff);
        assert!(!line.contains("source changed"), "{line}");
        let line = evaluate_line(
            "moved",
            DesiredAction::InstallCutoff,
            Some(&a),
            Some(&b),
            None,
            false,
            "did",
        );
        assert!(!line.contains("source changed"), "{line}");
    }

    #[test]
    fn evaluate_line_shows_the_revision_when_only_the_revision_differs() {
        let inst = formula_id("26.10.0", 1);
        let cut = formula_id("26.10.0", 2);
        let line = evaluate_line(
            "node",
            DesiredAction::InstallCutoff,
            Some(&inst),
            Some(&cut),
            None,
            false,
            "installing cutoff",
        );
        assert_eq!(
            line,
            "node: installing cutoff 26.10.0_2; installed 26.10.0_1 is behind soak; installing cutoff"
        );
    }

    #[test]
    fn compact_line_says_a_moved_latest_definition_changed() {
        let latest = || {
            PkgIdentity::Cask(crate::identity::CaskIdentity {
                version: ":latest".into(),
                sha256: Some(":no_check".into()),
                url: Some("https://example.com/new.dmg".into()),
            })
        };
        let line = compact_info_line(
            "moved",
            Some(&latest()),
            Some(&latest()),
            DesiredAction::InstallCutoff,
        );
        assert_eq!(line, "moved  :latest  definition changed; would reinstall");
    }

    #[test]
    fn compact_line_shows_the_revision() {
        let line = compact_info_line(
            "node",
            Some(&formula_id("26.10.0", 1)),
            Some(&formula_id("26.10.0", 2)),
            DesiredAction::InstallCutoff,
        );
        assert_eq!(line, "node  26.10.0_1  would upgrade to 26.10.0_2");
    }

    #[test]
    fn banner_includes_hours_and_cutoff() {
        let core = TapSnapshot {
            cutoff_sha: "abcdef012345".into(),
            head_sha: "ffff".into(),
            cutoff_time: None,
        };
        let line = soak_banner("upgrading", 24, &core, &core);
        assert!(line.contains("soak window 24h"), "{line}");
        assert!(line.contains("abcdef01"), "{line}");
    }
}
