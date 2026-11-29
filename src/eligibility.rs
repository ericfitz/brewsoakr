use crate::identity::{self, HostPlatform, PkgIdentity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamStatus {
    Eligible,
    TooNew,
    Yanked,
    Deprecated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesiredAction {
    NoOpAlreadySoaked,
    LeaveAheadOfSoak,
    /// An installed cask with `auto_updates true`, whether behind, newer
    /// than, or unordered against the cutoff. The app updates itself; brew
    /// skips it on a bare `upgrade`/`outdated` without `--greedy`. Set only
    /// by bare runs, never by `desired_action`.
    LeaveAutoUpdates,
    /// Installed and strictly newer than the cutoff by brew's version order,
    /// and not at HEAD: upstream re-pointed the formula at an older line.
    /// Installing the cutoff would downgrade, so it is never installed. Set
    /// only by `cmd::resolve_view`, which can ask brew for the order.
    LeaveNewerThanCutoff,
    /// brew could not order the installed version against the cutoff, so
    /// installing the cutoff might downgrade. Set only by `cmd::resolve_view`.
    HoldUnordered,
    /// Installed at the cutoff's version (the `report::identity_version` strings
    /// are equal, revision included) from a different source (`sha256`, or a
    /// cask's `url`). brew ignores such a change, so nothing is installed (issue
    /// #30). Not a `:latest` cask, which stays `InstallCutoff`. Set only by
    /// `cmd::resolve_view`.
    LeaveSourceChanged,
    InstallCutoff,
    RefuseTooNew,
    RefuseYanked,
    RefuseDeprecated,
}

/// `InstallCutoff` here means "differs from the cutoff"; it is not yet known
/// to be an upgrade. `cmd::resolve_view` orders the versions with brew and
/// turns a would-be downgrade into `LeaveNewerThanCutoff` and a same-version
/// source change into `LeaveSourceChanged`.
///
/// `cutoff_blob` / `head_blob` are raw git bytes. `today` is `YYYY-MM-DD`.
/// `installed` is parsed receipt identity.
pub fn upstream_status(
    cutoff_blob: Option<&[u8]>,
    head_blob: Option<&[u8]>,
    today: &str,
    host: Option<&HostPlatform>,
) -> UpstreamStatus {
    let Some(head) = head_blob else {
        return UpstreamStatus::Yanked;
    };
    let deprecated = std::str::from_utf8(head)
        .is_ok_and(|rb| identity::is_deprecated_or_disabled(rb, today, host));
    if deprecated {
        UpstreamStatus::Deprecated
    } else if cutoff_blob.is_none() {
        UpstreamStatus::TooNew
    } else {
        UpstreamStatus::Eligible
    }
}

pub fn desired_action(
    status: UpstreamStatus,
    installed: Option<&PkgIdentity>,
    cutoff_id: Option<&PkgIdentity>,
    head_id: Option<&PkgIdentity>,
) -> DesiredAction {
    match status {
        UpstreamStatus::Yanked => DesiredAction::RefuseYanked,
        // Nothing to install when the keg already is the cutoff or HEAD: leave
        // it, and let the caller warn that it is deprecated.
        UpstreamStatus::Deprecated if identities_match(installed, cutoff_id) => {
            DesiredAction::NoOpAlreadySoaked
        }
        UpstreamStatus::Deprecated if identities_match(installed, head_id) => {
            DesiredAction::LeaveAheadOfSoak
        }
        UpstreamStatus::Deprecated => DesiredAction::RefuseDeprecated,
        UpstreamStatus::TooNew => DesiredAction::RefuseTooNew,
        UpstreamStatus::Eligible => {
            if installed.is_none() {
                DesiredAction::InstallCutoff
            } else if identities_match(installed, cutoff_id) {
                DesiredAction::NoOpAlreadySoaked
            } else if identities_match(installed, head_id) && !identities_match(cutoff_id, head_id)
            {
                DesiredAction::LeaveAheadOfSoak
            } else {
                DesiredAction::InstallCutoff
            }
        }
    }
}

/// Installed at the cutoff while HEAD has moved on to a different artifact
/// that is still inside the soak window. Nothing is installed; the caller
/// says so, because brew itself would call the package outdated. A
/// deprecated HEAD is not soaking: it will never be installed.
pub fn newer_soaking(
    status: UpstreamStatus,
    action: DesiredAction,
    cutoff_id: Option<&PkgIdentity>,
    head_id: Option<&PkgIdentity>,
) -> bool {
    status == UpstreamStatus::Eligible
        && action == DesiredAction::NoOpAlreadySoaked
        && cutoff_id.is_some()
        && head_id.is_some()
        && !identities_match(cutoff_id, head_id)
}

pub(crate) fn identities_match(a: Option<&PkgIdentity>, b: Option<&PkgIdentity>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_artifact(b),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{PkgIdentity, parse_formula};

    const CUTOFF_RB: &str = r#"
class Wget < Formula
  url "https://example.com/wget-1.21.4.tar.gz"
  sha256 "aaa111"
  revision 1
  bottle do
    rebuild 2
    sha256 cellar: :any, arm64_sequoia: "bbb222"
  end
end
"#;

    const HEAD_RB: &str = r#"
class Wget < Formula
  url "https://example.com/wget-1.21.4.tar.gz"
  sha256 "zzz999"
  revision 1
  bottle do
    rebuild 2
    sha256 cellar: :any, arm64_sequoia: "bbb222"
  end
end
"#;

    const OLD_BOTTLE_RB: &str = r#"
class Wget < Formula
  url "https://example.com/wget-1.21.4.tar.gz"
  sha256 "old000"
  revision 1
  bottle do
    rebuild 1
    sha256 cellar: :any, arm64_sequoia: "bbb222"
  end
end
"#;

    const DEPRECATED_HEAD_RB: &str = r#"
class Wget < Formula
  url "https://example.com/wget-1.21.4.tar.gz"
  sha256 "zzz999"
  deprecate! date: "2024-01-01", because: :unmaintained
end
"#;

    const TODAY: &str = "2026-08-13";

    fn formula_id(rb: &str) -> PkgIdentity {
        PkgIdentity::Formula(parse_formula(rb, None).unwrap())
    }

    #[test]
    fn too_new() {
        let head = formula_id(HEAD_RB);
        let status = upstream_status(None, Some(HEAD_RB.as_bytes()), TODAY, None);
        assert_eq!(status, UpstreamStatus::TooNew);
        assert_eq!(
            desired_action(status, None, None, Some(&head)),
            DesiredAction::RefuseTooNew
        );
    }

    #[test]
    fn yanked() {
        let cutoff = formula_id(CUTOFF_RB);
        let status = upstream_status(Some(CUTOFF_RB.as_bytes()), None, TODAY, None);
        assert_eq!(status, UpstreamStatus::Yanked);
        assert_eq!(
            desired_action(status, None, Some(&cutoff), None),
            DesiredAction::RefuseYanked
        );
    }

    #[test]
    fn deprecated() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(DEPRECATED_HEAD_RB);
        let status = upstream_status(
            Some(CUTOFF_RB.as_bytes()),
            Some(DEPRECATED_HEAD_RB.as_bytes()),
            TODAY,
            None,
        );
        assert_eq!(status, UpstreamStatus::Deprecated);
        assert_eq!(
            desired_action(status, None, Some(&cutoff), Some(&head)),
            DesiredAction::RefuseDeprecated
        );
    }

    #[test]
    fn deprecated_keg_already_at_cutoff_or_head_is_left_not_refused() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(DEPRECATED_HEAD_RB);
        let old = formula_id(OLD_BOTTLE_RB);
        let status = UpstreamStatus::Deprecated;
        assert_eq!(
            desired_action(status, Some(&cutoff), Some(&cutoff), Some(&head)),
            DesiredAction::NoOpAlreadySoaked
        );
        assert_eq!(
            desired_action(status, Some(&head), Some(&cutoff), Some(&head)),
            DesiredAction::LeaveAheadOfSoak
        );
        assert_eq!(
            desired_action(status, Some(&old), Some(&cutoff), Some(&head)),
            DesiredAction::RefuseDeprecated
        );
        assert_eq!(
            desired_action(status, Some(&old), None, Some(&head)),
            DesiredAction::RefuseDeprecated
        );
    }

    #[test]
    fn deprecation_in_a_foreign_platform_block_is_not_refused() {
        let host = HostPlatform::parse("sequoia 15\nHOST sequoia arm64\n").unwrap();
        let head = "class Wget < Formula\n  on_linux do\n    deprecate! date: \"2020-01-01\", because: :x\n  end\nend\n";
        let cutoff = Some(CUTOFF_RB.as_bytes());
        assert_eq!(
            upstream_status(cutoff, Some(head.as_bytes()), TODAY, Some(&host)),
            UpstreamStatus::Eligible
        );
        assert_eq!(
            upstream_status(cutoff, Some(head.as_bytes()), TODAY, None),
            UpstreamStatus::Deprecated
        );
    }

    #[test]
    fn newer_soaking_only_when_head_differs_from_an_installed_cutoff() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(HEAD_RB);
        let soaked = DesiredAction::NoOpAlreadySoaked;
        let eligible = UpstreamStatus::Eligible;
        assert!(newer_soaking(eligible, soaked, Some(&cutoff), Some(&head)));
        assert!(!newer_soaking(
            eligible,
            soaked,
            Some(&cutoff),
            Some(&cutoff)
        ));
        assert!(!newer_soaking(eligible, soaked, Some(&cutoff), None));
        assert!(!newer_soaking(
            UpstreamStatus::Deprecated,
            soaked,
            Some(&cutoff),
            Some(&head)
        ));
        assert!(!newer_soaking(
            eligible,
            DesiredAction::InstallCutoff,
            Some(&cutoff),
            Some(&head)
        ));
    }

    #[test]
    fn already_soaked() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(HEAD_RB);
        let status = upstream_status(
            Some(CUTOFF_RB.as_bytes()),
            Some(HEAD_RB.as_bytes()),
            TODAY,
            None,
        );
        assert_eq!(status, UpstreamStatus::Eligible);
        assert_eq!(
            desired_action(status, Some(&cutoff), Some(&cutoff), Some(&head)),
            DesiredAction::NoOpAlreadySoaked
        );
    }

    #[test]
    fn receipt_without_bottle_matches_cutoff_rebuild() {
        // Homebrew Cellar receipts omit the bottle block. Missing rebuild is
        // not rebuild 0; version/revision/sha256 still identify the artifact.
        const RECEIPT_RB: &str = r#"
class Wget < Formula
  url "https://example.com/wget-1.21.4.tar.gz"
  sha256 "aaa111"
  revision 1
end
"#;
        let installed = formula_id(RECEIPT_RB);
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(HEAD_RB);
        assert_ne!(
            installed, cutoff,
            "exact identity still sees missing rebuild"
        );
        let status = upstream_status(
            Some(CUTOFF_RB.as_bytes()),
            Some(HEAD_RB.as_bytes()),
            TODAY,
            None,
        );
        assert_eq!(
            desired_action(status, Some(&installed), Some(&cutoff), Some(&head)),
            DesiredAction::NoOpAlreadySoaked
        );
    }

    #[test]
    fn ahead_of_soak() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(HEAD_RB);
        assert_eq!(
            match (&cutoff, &head) {
                (PkgIdentity::Formula(c), PkgIdentity::Formula(h)) =>
                    (c.version.as_str(), h.version.as_str()),
                _ => unreachable!(),
            },
            ("1.21.4", "1.21.4")
        );
        assert_ne!(cutoff, head);
        let status = upstream_status(
            Some(CUTOFF_RB.as_bytes()),
            Some(HEAD_RB.as_bytes()),
            TODAY,
            None,
        );
        assert_eq!(status, UpstreamStatus::Eligible);
        assert_eq!(
            desired_action(status, Some(&head), Some(&cutoff), Some(&head)),
            DesiredAction::LeaveAheadOfSoak
        );
    }

    #[test]
    fn behind_soak_other_identity() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(HEAD_RB);
        let installed = formula_id(OLD_BOTTLE_RB);
        assert_eq!(
            match (&cutoff, &head, &installed) {
                (PkgIdentity::Formula(c), PkgIdentity::Formula(h), PkgIdentity::Formula(i)) =>
                    (c.version.as_str(), h.version.as_str(), i.version.as_str()),
                _ => unreachable!(),
            },
            ("1.21.4", "1.21.4", "1.21.4")
        );
        assert_ne!(installed, cutoff);
        assert_ne!(installed, head);
        let status = upstream_status(
            Some(CUTOFF_RB.as_bytes()),
            Some(HEAD_RB.as_bytes()),
            TODAY,
            None,
        );
        assert_eq!(status, UpstreamStatus::Eligible);
        assert_eq!(
            desired_action(status, Some(&installed), Some(&cutoff), Some(&head)),
            DesiredAction::InstallCutoff
        );
    }

    #[test]
    fn future_deprecate_date_is_eligible() {
        let rb = r#"
class Wget < Formula
  url "https://example.com/wget-1.21.4.tar.gz"
  sha256 "zzz999"
  deprecate! date: "2030-11-01", because: :deprecated_upstream
end
"#;
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(rb);
        let status = upstream_status(Some(CUTOFF_RB.as_bytes()), Some(rb.as_bytes()), TODAY, None);
        assert_eq!(status, UpstreamStatus::Eligible);
        assert_eq!(
            desired_action(status, None, Some(&cutoff), Some(&head)),
            DesiredAction::InstallCutoff
        );
    }

    /// A moved url (same version and sha) differs in `derived_from` only; it
    /// is the same artifact, so cutoff and HEAD are not "different" and an
    /// installed copy of it is soaked, not ahead of the soak.
    #[test]
    fn cutoff_and_head_at_different_urls_are_the_same_artifact() {
        let at = |host: &str| {
            let rb = format!(
                "class Wget < Formula\n  url \"https://{host}/wget-1.21.4.tar.gz\"\n  sha256 \"aaa111\"\nend\n"
            );
            formula_id(&rb)
        };
        let (cutoff, head) = (at("old.example.com"), at("new.example.com"));
        assert_ne!(cutoff, head, "derived_from differs");
        assert_eq!(
            desired_action(
                UpstreamStatus::Eligible,
                Some(&head),
                Some(&cutoff),
                Some(&head)
            ),
            DesiredAction::NoOpAlreadySoaked
        );
    }

    #[test]
    fn not_installed_eligible() {
        let cutoff = formula_id(CUTOFF_RB);
        let head = formula_id(HEAD_RB);
        let status = upstream_status(
            Some(CUTOFF_RB.as_bytes()),
            Some(HEAD_RB.as_bytes()),
            TODAY,
            None,
        );
        assert_eq!(status, UpstreamStatus::Eligible);
        assert_eq!(
            desired_action(status, None, Some(&cutoff), Some(&head)),
            DesiredAction::InstallCutoff
        );
    }
}
