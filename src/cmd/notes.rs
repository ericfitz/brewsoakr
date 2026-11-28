use crate::Error;
use crate::eligibility::DesiredAction;
use crate::inventory::{HiddenTap, Inventory, Pkg};
use crate::origin::{self, OwnTap};
use crate::resolve::PkgKind;
use crate::section::Section;
use std::io::Write;

/// The brew command that bypasses brewsoak for one package. A package that
/// brew knows under its official tap (an anchored formula, or a cask whose
/// receipt names the soak tap) is named by that tap, so brew does not look in
/// brewsoak's own tap; `install` of an installed package becomes `upgrade`.
pub(super) fn bypass_command(
    brew_verb: &str,
    token: &str,
    installed: Option<&Pkg>,
    anchored: bool,
) -> String {
    let verb = crate::nosoak::official_verb(brew_verb);
    match installed {
        Some(p) if p.kind == PkgKind::Formula && anchored => {
            format!("brew {verb} {}/{}", origin::CORE, p.name)
        }
        Some(p) if p.kind == PkgKind::Cask && p.own_tap == Some(OwnTap::Soak) => {
            format!("brew {verb} --cask {}/{}", origin::CASK, p.name)
        }
        _ => format!("brew {brew_verb} {token}"),
    }
}

/// `bypass` is the whole command that skips brewsoak, from `bypass_command`.
pub fn refusal_message(action: DesiredAction, name: &str, bypass: &str) -> Option<String> {
    let why = match action {
        DesiredAction::RefuseTooNew => format!("{name} is too new (born inside the soak window)"),
        DesiredAction::RefuseYanked => format!("{name} is missing at HEAD (yanked)"),
        DesiredAction::RefuseDeprecated => format!("{name} is deprecated or disabled at HEAD"),
        DesiredAction::HoldUnordered => {
            format!("{name}: brew could not compare its installed version with the cutoff")
        }
        DesiredAction::NoOpAlreadySoaked
        | DesiredAction::LeaveAheadOfSoak
        | DesiredAction::LeaveNewerThanCutoff
        | DesiredAction::LeaveSourceChanged
        | DesiredAction::LeaveAutoUpdates
        | DesiredAction::InstallCutoff => return None,
    };
    Some(format!("{why}; use `{bypass}` to bypass brewsoak."))
}

/// brew hides installed formulae of an untrusted tap from brewsoak; say how
/// to let it manage them.
pub(super) fn hidden_tap_note(h: &HiddenTap) -> String {
    format!(
        "brew does not trust tap {tap}, so it hides these installed formulae from brewsoak: {names}; run brew trust {tap} (or brew trust --formula {tap}/<name> for one formula) to let brewsoak manage them.",
        tap = h.tap,
        names = h.names.join(", ")
    )
}

/// The hidden-formula notes for a run that walks `kind` (`None`: every kind).
/// A run that walks casks only never reads a formula, so it has none.
pub(super) fn hidden_notes(inv: &Inventory, kind: Option<PkgKind>) -> Vec<String> {
    if kind == Some(PkgKind::Cask) {
        return Vec::new();
    }
    inv.hidden.iter().map(hidden_tap_note).collect()
}

/// Why the target is held while its closure was walked. `bypass` is the whole
/// command that skips brewsoak, e.g. `brew upgrade wget`.
pub(super) fn by_name_note(name: &str, dep: Option<&str>, why: &str, bypass: &str) -> String {
    let dep = dep.map(|d| format!("dependency {d}: ")).unwrap_or_default();
    format!("{name}: {dep}{why}; use `{bypass}` to bypass brewsoak.")
}

pub fn newer_than_cutoff_note(name: &str, installed: &str, cutoff: &str) -> String {
    format!(
        "{name}: installed {installed} is newer than cutoff {cutoff}; leaving it (upstream may have re-pointed it)"
    )
}

/// An explicit token that names brewsoak's own tap.
pub(super) fn own_tap_token_note(name: &str, tap: &str) -> String {
    format!("{name}: {tap} is brewsoak's own tap; name the package without the tap")
}

/// Why a package cannot be soaked, worded for a note.
pub(super) fn unsoakable_note(name: &str, origin_tap: &str, tapped: bool) -> String {
    if tapped {
        format!(
            "{name}: tap {origin_tap} has no HTTPS remote; not soakable. Use brew, or add it to NO_SOAK"
        )
    } else {
        format!(
            "{name}: tap {origin_tap} is not installed; run brew tap {origin_tap} first, or add it to NO_SOAK"
        )
    }
}

/// Detail text (often git's multi-line stderr) on its own lines, each
/// indented two spaces so it reads as belonging to the line above it.
pub(super) fn indented_detail(detail: &str) -> String {
    detail
        .lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn held_tap_note(name: &str, origin_tap: &str, err: &str) -> String {
    format!(
        "{name}: tap {origin_tap} could not be refreshed; held.\n{}",
        indented_detail(err)
    )
}

/// A named `upgrade` or `install` of a package whose source changed at its version.
pub(super) fn source_changed_note(name: &str, version: &str) -> String {
    format!(
        "{name}: installed {version} is the soaked version with a changed source; brew does not reinstall for that, so brewsoak leaves it (brewsoak reinstall {name} installs the soaked copy)"
    )
}

pub(super) fn hold_why(action: DesiredAction) -> Option<&'static str> {
    match action {
        DesiredAction::RefuseTooNew => Some("too new (born inside the soak window)"),
        DesiredAction::RefuseYanked => Some("missing at HEAD (yanked)"),
        DesiredAction::RefuseDeprecated => Some("deprecated or disabled at HEAD"),
        DesiredAction::HoldUnordered => {
            Some("could not compare the installed version with the cutoff (brew)")
        }
        DesiredAction::NoOpAlreadySoaked
        | DesiredAction::LeaveAheadOfSoak
        | DesiredAction::LeaveNewerThanCutoff
        | DesiredAction::LeaveSourceChanged
        | DesiredAction::LeaveAutoUpdates
        | DesiredAction::InstallCutoff => None,
    }
}

/// Where a deferred note sorts in the `Notes` section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoteKind {
    /// A package brewsoak refused or could not act on.
    Held,
    /// Everything else, listed with no sub-heading.
    Other,
}

/// A note on its own lines: continuation lines sit two spaces deeper.
fn write_note(out: &mut impl Write, indent: &str, note: &str) -> Result<(), Error> {
    for (i, line) in note.lines().enumerate() {
        if i == 0 {
            writeln!(out, "{indent}{line}")?;
        } else {
            writeln!(out, "{indent}  {}", line.trim_start())?;
        }
    }
    Ok(())
}

/// The `Notes` section: one entry per line, grouped by kind. Empty groups,
/// and the whole section when nothing is in it, are omitted.
pub(super) fn write_notes(
    out: &mut impl Write,
    soaking: &[String],
    ahead: &[String],
    notes: &[(NoteKind, String)],
) -> Result<(), Error> {
    let mut sec = Section::new(out, "Notes");
    if !soaking.is_empty() {
        writeln!(sec, "Still soaking (left at the cutoff):")?;
        for entry in soaking {
            writeln!(sec, "  {entry}")?;
        }
    }
    if !ahead.is_empty() {
        writeln!(sec, "Ahead of soak (installed artifact left unchanged):")?;
        for name in ahead {
            writeln!(sec, "  {name}")?;
        }
    }
    if notes.iter().any(|(k, _)| *k == NoteKind::Held) {
        writeln!(sec, "Held:")?;
        for (_, note) in notes.iter().filter(|(k, _)| *k == NoteKind::Held) {
            write_note(&mut sec, "  ", note)?;
        }
    }
    for (_, note) in notes.iter().filter(|(k, _)| *k == NoteKind::Other) {
        write_note(&mut sec, "", note)?;
    }
    Ok(())
}

pub(super) fn write_section(
    out: &mut impl Write,
    header: &str,
    lines: &[String],
) -> Result<(), Error> {
    if lines.is_empty() {
        return Ok(());
    }
    write_section_always(out, header, lines)
}

/// Caveats brew printed and where the raw brew log went.
pub(super) fn write_session_tail(
    report: &crate::brew::SessionReport,
    out: &mut impl Write,
) -> Result<(), Error> {
    let mut caveats = Section::new(&mut *out, "Caveats");
    for line in &report.caveats {
        writeln!(caveats, "{line}")?;
    }
    drop(caveats);
    if let Some(path) = &report.log_path {
        writeln!(out, "Full brew log: {}", path.display())?;
    }
    Ok(())
}

pub(super) fn write_section_always(
    out: &mut impl Write,
    header: &str,
    lines: &[String],
) -> Result<(), Error> {
    writeln!(out, "{header}")?;
    if lines.is_empty() {
        writeln!(out, "(none)")?;
    } else {
        for line in lines {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::eligibility::DesiredAction;

    fn assert_refuse_copy(action: DesiredAction, name: &str, brew_verb: &str) {
        let bypass = format!("brew {brew_verb} {name}");
        let msg = refusal_message(action, name, &bypass).expect("refuse message");
        assert!(
            msg.contains(&format!("brew {brew_verb} {name}")),
            "{action:?} missing `brew {brew_verb} {name}`: {msg}"
        );
        assert!(
            !msg.contains("--now"),
            "{action:?} must not mention --now: {msg}"
        );
    }

    #[test]
    fn session_tail_prints_caveats_section_and_log_path() {
        let report = crate::brew::SessionReport {
            caveats: vec![
                "git-lfs:".to_string(),
                "  Update your git config to finish installation:".to_string(),
                "    $ git lfs install".to_string(),
            ],
            added_bytes: 0,
            freed_bytes: 0,
            log_path: Some(std::path::PathBuf::from("/tmp/brewsoak-1.log")),
        };
        let mut out = Vec::new();
        write_session_tail(&report, &mut out).unwrap();
        let want = "\
Caveats
  git-lfs:
    Update your git config to finish installation:
      $ git lfs install
Full brew log: /tmp/brewsoak-1.log
";
        assert_eq!(String::from_utf8(out).unwrap(), want);
    }

    #[test]
    fn notes_grouped_one_per_line() {
        let soaking = ["awscli 2.38.3".to_string(), "c-ares 1.34.9".to_string()];
        let ahead = ["uv".to_string()];
        let notes = [
            (NoteKind::Other, "plain note".to_string()),
            (
                NoteKind::Held,
                "foo: too new; use `brew upgrade foo`.".to_string(),
            ),
            (
                NoteKind::Other,
                "bar: tap x/y could not be refreshed.\n  git failed\n  fatal".to_string(),
            ),
            (NoteKind::Held, "baz: held".to_string()),
        ];
        let mut out = Vec::new();
        write_notes(&mut out, &soaking, &ahead, &notes).unwrap();
        let want = "\
Notes
  Still soaking (left at the cutoff):
    awscli 2.38.3
    c-ares 1.34.9
  Ahead of soak (installed artifact left unchanged):
    uv
  Held:
    foo: too new; use `brew upgrade foo`.
    baz: held
  plain note
  bar: tap x/y could not be refreshed.
    git failed
    fatal
";
        assert_eq!(String::from_utf8(out).unwrap(), want);
        let mut empty = Vec::new();
        write_notes(&mut empty, &[], &[], &[]).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn refuse_too_new_mentions_brew_verb_not_now() {
        assert_refuse_copy(DesiredAction::RefuseTooNew, "wget", "install");
        assert_refuse_copy(DesiredAction::RefuseTooNew, "wget", "upgrade");
    }

    #[test]
    fn refuse_yanked_mentions_brew_verb_not_now() {
        assert_refuse_copy(DesiredAction::RefuseYanked, "wget", "install");
        assert_refuse_copy(DesiredAction::RefuseYanked, "wget", "upgrade");
    }

    #[test]
    fn refuse_deprecated_mentions_brew_verb_not_now() {
        assert_refuse_copy(DesiredAction::RefuseDeprecated, "wget", "install");
        assert_refuse_copy(DesiredAction::RefuseDeprecated, "wget", "upgrade");
    }

    #[test]
    fn leave_ahead_of_soak_is_not_a_refusal() {
        assert_eq!(
            refusal_message(DesiredAction::LeaveAheadOfSoak, "wget", "brew upgrade wget"),
            None
        );
    }

    fn pkg(kind: PkgKind, own_tap: Option<OwnTap>) -> Pkg {
        Pkg {
            name: "hello".into(),
            kind,
            origin: "homebrew/core".into(),
            class: crate::inventory::PkgClass::Soaked,
            receipt_rb: String::new(),
            receipt_tap: None,
            own_tap,
            pinned: false,
            keg_version: String::new(),
        }
    }

    #[test]
    fn bypass_command_table() {
        let soak = pkg(PkgKind::Formula, Some(OwnTap::Soak));
        let cask = pkg(PkgKind::Cask, Some(OwnTap::Soak));
        assert_eq!(
            bypass_command("upgrade", "wget", None, false),
            "brew upgrade wget"
        );
        assert_eq!(
            bypass_command("install", "acme/tools/wget", None, false),
            "brew install acme/tools/wget"
        );
        for verb in ["upgrade", "install"] {
            assert_eq!(
                bypass_command(verb, "hello", Some(&soak), true),
                "brew upgrade homebrew/core/hello"
            );
            assert_eq!(
                bypass_command(verb, "hello", Some(&cask), false),
                "brew upgrade --cask homebrew/cask/hello"
            );
        }
        assert_eq!(
            bypass_command("reinstall", "hello", Some(&soak), true),
            "brew reinstall homebrew/core/hello"
        );
        assert_eq!(
            bypass_command("reinstall", "hello", Some(&cask), false),
            "brew reinstall --cask homebrew/cask/hello"
        );
        // A legacy receipt, or a soak receipt whose tap file is gone, keeps
        // the bare name.
        let legacy = pkg(PkgKind::Formula, Some(OwnTap::Legacy));
        assert_eq!(
            bypass_command("upgrade", "hello", Some(&legacy), false),
            "brew upgrade hello"
        );
        assert_eq!(
            bypass_command("upgrade", "hello", Some(&soak), false),
            "brew upgrade hello"
        );
        let legacy_cask = pkg(PkgKind::Cask, Some(OwnTap::Legacy));
        assert_eq!(
            bypass_command("upgrade", "hello", Some(&legacy_cask), false),
            "brew upgrade hello"
        );
    }

    #[test]
    fn hidden_tap_note_is_the_spec_text() {
        let h = crate::inventory::HiddenTap {
            tap: "acme/tools".into(),
            names: vec!["alpha".into(), "zeta".into()],
        };
        assert_eq!(
            hidden_tap_note(&h),
            "brew does not trust tap acme/tools, so it hides these installed formulae from brewsoak: alpha, zeta; run brew trust acme/tools (or brew trust --formula acme/tools/<name> for one formula) to let brewsoak manage them."
        );
    }

    #[test]
    fn hidden_notes_are_for_formula_walks_only() {
        let inv = crate::inventory::Inventory {
            hidden: vec![crate::inventory::HiddenTap {
                tap: "acme/tools".into(),
                names: vec!["alpha".into()],
            }],
            ..Default::default()
        };
        assert_eq!(hidden_notes(&inv, None).len(), 1);
        assert_eq!(hidden_notes(&inv, Some(PkgKind::Formula)).len(), 1);
        assert!(hidden_notes(&inv, Some(PkgKind::Cask)).is_empty());
    }
}
