use super::view::{cutoff_blob_exists, natural_kind, resolve_pkg_blobs, resolve_view};
use crate::Error;
use crate::brew::{Brew, ByName, NameQuery};
use crate::config::Config;
use crate::digest::sha256_hex;
use crate::eligibility::DesiredAction;
use crate::git::GitStore;
use crate::inventory::{self, Inventory, Pkg, PkgClass};
use crate::lock::RunLock;
use crate::origin::{self, OwnTap};
use crate::resolve::{PkgKind, PkgRef};
use crate::snapshot::Snapshots;
use crate::soaktap::{self, DepRule, NotReady, SoakTap, Staged, TapState};
use crate::tap;
use crate::taps;
use std::collections::HashSet;
use std::path::Path;

/// A dependency in a tap that could not be refreshed this run.
pub(super) struct HeldDep {
    pub(super) dep: String,
    /// Why the dep's tap cannot be used, e.g. `tap acme/tools could not be
    /// refreshed`; git detail follows on its own lines.
    pub(super) reason: String,
}

/// Why the closure walk holds a member, other than a tap problem (see
/// `GateFail`): the reasons of the by-name gate (third-party packages) and of
/// the soak-tap member checks.
pub(super) enum GateWhy {
    /// brew's own definition of the name is not the soaked cutoff.
    NotCutoff { brew_version: String },
    /// brew's current version is the cutoff's version but the file differs:
    /// the change has not soaked yet. `what` is `formula` or `cask`.
    ChangedSinceCutoff { what: &'static str, version: String },
    /// A bare install would load the name from another tap.
    OtherTap { tap: String, origin: String },
    /// brew's loaders could not describe the name (first line of its text).
    Lookup(String),
    /// brew could not list the member's dependencies (first line of its text).
    Deps(String),
    /// The member has no soaked cutoff to compare against.
    NoCutoff,
    /// brew could not load the tap file or list its dependencies (first line).
    SoakedCopy(String),
    /// brew would replace an installed dependency with a version that has not
    /// soaked.
    WouldReplace {
        dep: String,
        installed: String,
        brew_version: String,
        target: String,
    },
    /// brew cannot replace an installed dependency as a dependency.
    CannotReplace { dep: String, installed: String },
}

impl GateWhy {
    /// The reason as it reads in a hold line and a note.
    pub(super) fn text(&self) -> String {
        match self {
            Self::NotCutoff { brew_version } => format!(
                "brew would install {brew_version}, which is not the soaked cutoff; it installs once that change soaks"
            ),
            Self::ChangedSinceCutoff { what, version } => format!(
                "brew's {version} {what} changed since the soaked cutoff; it installs once the change soaks"
            ),
            Self::OtherTap { tap, origin } => format!(
                "brew resolves the name to {tap}, not {origin}; brewsoak cannot install it by name"
            ),
            Self::Lookup(first) => format!("brew could not describe it by name ({first})"),
            Self::Deps(first) => format!("brew could not read its dependencies ({first})"),
            Self::NoCutoff => "it has no soaked cutoff yet".to_string(),
            Self::SoakedCopy(first) => format!("brew could not load its soaked copy ({first})"),
            Self::WouldReplace {
                dep,
                installed,
                brew_version,
                target,
            } => format!(
                "brew would replace installed {} with {brew_version}, which has not soaked; {target} installs once it has",
                with_version(dep, installed)
            ),
            Self::CannotReplace { dep, installed } => format!(
                "brew cannot replace installed {} as a dependency; run brew upgrade {dep} first",
                with_version(dep, installed)
            ),
        }
    }
}

/// `dep` and its installed version, or just `dep` when the version is empty
/// (no double space in the hold text).
fn with_version(dep: &str, version: &str) -> String {
    if version.is_empty() {
        dep.to_string()
    } else {
        format!("{dep} {version}")
    }
}

/// A gate failure of the by-name gate or a soak-tap member check: a tap
/// problem, which keeps its own hold, or one of the reasons above.
pub(super) enum GateFail {
    /// brew refuses to load the name from this untrusted tap.
    Untrusted(String),
    /// brewsoak's own tap cannot be used this run.
    TapNotReady(NotReady),
    /// An earlier run left an undo entry for this package.
    Interrupted,
    Why(GateWhy),
}

impl GateFail {
    /// Classify brew's error text for a lookup or dependency failure. Its
    /// untrusted-tap refusal of brewsoak's own tap is a tap that is not
    /// ready, whichever package brew was loading.
    fn from_brew(text: &str, soak_refusal: NotReady, why: impl FnOnce(String) -> GateWhy) -> Self {
        match taps::blocking_untrusted_tap(text) {
            Some(tap) if tap.eq_ignore_ascii_case(origin::SOAK_TAP) => {
                Self::TapNotReady(soak_refusal)
            }
            Some(tap) => Self::Untrusted(tap),
            None => Self::Why(why(first_line(text))),
        }
    }
}

/// The member of the closure that holds the target, and why (by-name or
/// soak-tap). `dep` is None when the member is the target itself.
pub(super) struct GateHold {
    pub(super) dep: Option<String>,
    pub(super) why: GateFail,
}

pub(super) struct CutoffDeps {
    /// (origin, name, kind), dependencies first.
    pub(super) deps: Vec<(String, String, PkgKind)>,
    pub(super) held: Option<HeldDep>,
    pub(super) gate_hold: Option<GateHold>,
}

/// What a member of the closure is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// The target: must pass the gate.
    Root,
    /// Brewsoak installs it, dependencies first: must pass the gate.
    Install,
    /// Installed and left alone by this run: passes when brew has its
    /// latest version installed or the gate passes.
    Check,
}

pub(super) struct CutoffDepWalk<'a, 's, B, G> {
    pub(super) brew: &'a B,
    pub(super) git: &'a G,
    pub(super) snaps: &'a Snapshots,
    pub(super) cache: &'a Path,
    pub(super) inv: &'a Inventory,
    pub(super) cfg: &'a Config,
    pub(super) lock: &'a RunLock,
    pub(super) soak: &'a mut SoakTap<'s>,
    /// The package the walk was started for; named in dependency holds.
    pub(super) target: &'a str,
    pub(super) visiting: HashSet<String>,
    pub(super) visited: HashSet<String>,
    pub(super) out: Vec<(String, String, PkgKind)>,
    pub(super) held: Option<HeldDep>,
    pub(super) gate_hold: Option<GateHold>,
}

pub(super) use crate::error::first_line;

fn kind_word(kind: PkgKind) -> &'static str {
    match kind {
        PkgKind::Formula => "formula",
        PkgKind::Cask => "cask",
    }
}

impl<B: Brew, G: GitStore> CutoffDepWalk<'_, '_, B, G> {
    fn hold(&mut self, role: Role, name: &str, why: GateFail) {
        let dep = (role != Role::Root).then(|| name.to_string());
        self.gate_hold = Some(GateHold { dep, why });
    }

    fn failed(&self) -> bool {
        self.held.is_some() || self.gate_hold.is_some()
    }

    /// Why brew refused brewsoak's tap: the tap's own state, else untrusted
    /// (a tap created in this run has no inventory entry).
    fn soak_refusal(&self) -> NotReady {
        soaktap::unusable(self.inv.soak_tap.as_ref()).unwrap_or(NotReady::Untrusted)
    }

    pub(super) fn visit(
        &mut self,
        origin_tap: &str,
        name: &str,
        kind: PkgKind,
        role: Role,
    ) -> Result<(), Error> {
        let key = format!("{origin_tap}/{name}");
        if self.visiting.contains(&key) || self.visited.contains(&key) {
            return Ok(());
        }
        self.visiting.insert(key.clone());
        let gated = if origin::is_core_or_cask(origin_tap) {
            self.gate_soak_member(origin_tap, name, kind, role)?
        } else {
            self.gate_by_name(origin_tap, name, kind, role)?
        };
        let Some((role, listed)) = gated else {
            return Ok(());
        };
        for dep in listed {
            // Already installed, from any origin. One this run upgrades goes
            // first, so the dependent never links against a library the
            // dependency has not yet shipped; any other is walked through,
            // because brew expands the dependencies of a dependency it skips.
            let installed_name = inventory::parse_token(&dep)
                .map(|t| t.name)
                .unwrap_or_else(|_| dep.clone());
            if let Some(pkg) = self.inv.find(&installed_name) {
                if pkg.kind == PkgKind::Cask
                    || self.inv.class_for(&pkg.origin, &pkg.name, self.cfg) != PkgClass::Soaked
                {
                    continue; // brew's, as today
                }
                // Its cutoff is unknown this run: brew's own test decides
                // whether it needs anything.
                let held_err = self.snaps.held_taps.get(&pkg.origin);
                if held_err.is_some()
                    || (!origin::is_core_or_cask(&pkg.origin)
                        && self.snaps.tap(&pkg.origin).is_none())
                {
                    // brew's own dependency test, with its text kept when it
                    // cannot answer.
                    let query = NameQuery {
                        kind: pkg.kind,
                        name: pkg.name.clone(),
                        origin: pkg.origin.to_ascii_lowercase(),
                        cutoff_sha256: None,
                    };
                    let Some(answer) = self.ask_by_name(Role::Check, &installed_name, &query)?
                    else {
                        return Ok(());
                    };
                    if answer.satisfied {
                        continue;
                    }
                    let reason = match held_err {
                        Some(err) => format!(
                            "tap {} could not be refreshed, and brew does not count the installed {} as up to date;\n  {}",
                            pkg.origin,
                            pkg.name,
                            err.replace('\n', "\n  ")
                        ),
                        None => format!(
                            "tap {} has no soak snapshot this run, and brew does not count the installed {} as up to date",
                            pkg.origin, pkg.name
                        ),
                    };
                    self.held = Some(HeldDep {
                        dep: installed_name,
                        reason,
                    });
                    return Ok(());
                }
                let child = if self.upgrades_this_run(pkg)? {
                    Role::Install
                } else {
                    Role::Check
                };
                let (o, k) = (pkg.origin.clone(), pkg.kind);
                self.visit(&o, &installed_name, k, child)?;
                if self.failed() {
                    return Ok(());
                }
                continue;
            }
            let Some((dep_origin, dep_name)) = self.dep_origin(&dep)? else {
                continue;
            };
            if self.inv.class_for(&dep_origin, &dep_name, self.cfg) != PkgClass::Soaked {
                continue; // no-soak or unsoakable deps are brew's
            }
            if let Some(err) = self.snaps.held_taps.get(&dep_origin) {
                // Its cutoff is unknown: refuse before asking brew anything.
                self.held = Some(HeldDep {
                    dep: dep_name,
                    reason: format!(
                        "tap {dep_origin} could not be refreshed;\n  {}",
                        err.replace('\n', "\n  ")
                    ),
                });
                return Ok(());
            }
            if !origin::is_core_or_cask(&dep_origin) && self.snaps.tap(&dep_origin).is_none() {
                self.held = Some(HeldDep {
                    dep: dep_name,
                    reason: format!("tap {dep_origin} has no soak snapshot this run"),
                });
                return Ok(());
            }
            let dep_kind = natural_kind(
                self.git,
                self.snaps,
                self.cache,
                self.inv,
                &dep_origin,
                &dep_name,
            )?;
            if !cutoff_blob_exists(
                self.git,
                self.snaps,
                self.cache,
                &dep_origin,
                &dep_name,
                dep_kind,
            )? {
                // Nothing to compare or install: install_missing_dep refuses
                // the target from the dep's upstream status (too new, not
                // found).
                self.out.push((dep_origin, dep_name, dep_kind));
                continue;
            }
            self.visit(&dep_origin, &dep_name, dep_kind, Role::Install)?;
            if self.failed() {
                return Ok(());
            }
        }
        self.visiting.remove(&key);
        self.visited.insert(key);
        if role == Role::Install {
            self.out
                .push((origin_tap.to_string(), name.to_string(), kind));
        }
        Ok(())
    }

    /// A member of a third-party tap keeps the by-name gate: brew's own
    /// definition of the bare name must be the soaked cutoff. Returns the
    /// member's role (a passing installed dependency becomes a check) and its
    /// dependencies, or None when it was held.
    fn gate_by_name(
        &mut self,
        origin_tap: &str,
        name: &str,
        kind: PkgKind,
        role: Role,
    ) -> Result<Option<(Role, Vec<String>)>, Error> {
        // A third-party root asks for its dependencies first, so brew's
        // refusal to load an untrusted tap keeps its own note. The list is
        // used only after the gate below passes.
        let early = if role == Role::Root {
            Some(self.brew.deps(kind, name)?)
        } else {
            None
        };
        let blobs = resolve_pkg_blobs(self.git, self.snaps, self.cache, origin_tap, name, kind)?;
        let query = NameQuery {
            kind,
            name: name.to_string(),
            origin: origin_tap.to_ascii_lowercase(),
            cutoff_sha256: blobs.cutoff.as_deref().map(sha256_hex),
        };
        let has_cutoff = query.cutoff_sha256.is_some();
        let Some(answer) = self.ask_by_name(role, name, &query)? else {
            return Ok(None);
        };
        let installs = answer.installs_cutoff(origin_tap);
        // brew leaves an installed dependency at its current version alone,
        // so one this run would upgrade only needs the gate when brew would
        // change it.
        let role = if role == Role::Install
            && answer.installed_current
            && !installs
            && self.inv.find(name).is_some()
        {
            Role::Check
        } else {
            role
        };
        let passes = installs || (role == Role::Check && answer.installed_current);
        if !passes {
            let why = if !answer.tap.eq_ignore_ascii_case(origin_tap) {
                GateWhy::OtherTap {
                    tap: answer.tap,
                    origin: origin_tap.to_ascii_lowercase(),
                }
            } else if !has_cutoff {
                GateWhy::NoCutoff
            } else if blobs
                .cutoff
                .as_deref()
                .and_then(|b| soaktap::file_version(kind, b))
                .as_deref()
                .map(|v| soaktap::brew_version(kind, v))
                == Some(answer.version.as_str())
            {
                GateWhy::ChangedSinceCutoff {
                    what: kind_word(kind),
                    version: answer.version,
                }
            } else {
                GateWhy::NotCutoff {
                    brew_version: answer.version,
                }
            };
            self.hold(role, name, GateFail::Why(why));
            return Ok(None);
        }
        let listed = match early {
            Some(list) => list,
            None => match self.brew.deps(kind, name) {
                Ok(list) => list,
                Err(Error::Brew { message, .. })
                    if role != Role::Root && !taps::ambiguous_formula(&message) =>
                {
                    self.hold(
                        role,
                        name,
                        GateFail::from_brew(&message, self.soak_refusal(), GateWhy::Deps),
                    );
                    return Ok(None);
                }
                Err(e) => return Err(e),
            },
        };
        Ok(Some((role, listed)))
    }

    /// Ask brew what a bare name is. A failure is a hold (None).
    fn ask_by_name(
        &mut self,
        role: Role,
        name: &str,
        query: &NameQuery,
    ) -> Result<Option<ByName>, Error> {
        let asked = match self.brew.by_name(std::slice::from_ref(query)) {
            Ok(rows) => rows.into_iter().next(),
            // The whole call failed: the same as brew failing for this name.
            Err(Error::Brew { message, .. }) => Some(Err(message)),
            Err(e) => return Err(e),
        };
        match asked.unwrap_or_else(|| Err("brew gave no answer for this name".into())) {
            Ok(a) => Ok(Some(a)),
            Err(text) => {
                self.hold(
                    role,
                    name,
                    GateFail::from_brew(&text, self.soak_refusal(), GateWhy::Lookup),
                );
                Ok(None)
            }
        }
    }

    /// A member of homebrew/core or homebrew/cask installs from brewsoak's
    /// tap. The root and every package this run installs get their cutoff
    /// file staged; an installed dependency this run leaves alone is judged by
    /// `installed_dep_rule`. Returns the member's role and its dependencies,
    /// or None when it was held.
    fn gate_soak_member(
        &mut self,
        origin_tap: &str,
        name: &str,
        kind: PkgKind,
        role: Role,
    ) -> Result<Option<(Role, Vec<String>)>, Error> {
        let blobs = resolve_pkg_blobs(self.git, self.snaps, self.cache, origin_tap, name, kind)?;
        let cutoff = blobs.cutoff.as_deref();
        let token = if role == Role::Check {
            let Some(token) = self.gate_installed_dep(origin_tap, name, kind, cutoff)? else {
                return Ok(None);
            };
            token
        } else {
            // Staged for brew to install; nothing to stage without a cutoff.
            let Some(cutoff) = cutoff else {
                self.hold(role, name, GateFail::Why(GateWhy::NoCutoff));
                return Ok(None);
            };
            if !self.stage_cutoff(role, name, kind, cutoff)? {
                return Ok(None);
            }
            tap::soak_token(name)
        };
        match self.brew.deps(kind, &token) {
            Ok(list) => Ok(Some((role, list))),
            Err(Error::Brew { message, .. }) if !taps::ambiguous_formula(&message) => {
                self.hold(
                    role,
                    name,
                    GateFail::from_brew(&message, self.soak_refusal(), GateWhy::SoakedCopy),
                );
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Stage the member's cutoff file; false when that held the walk.
    fn stage_cutoff(
        &mut self,
        role: Role,
        name: &str,
        kind: PkgKind,
        cutoff: &[u8],
    ) -> Result<bool, Error> {
        let pkg = PkgRef {
            name: name.to_string(),
            kind,
        };
        let version = soaktap::file_version(kind, cutoff);
        match self
            .soak
            .stage(self.lock, self.brew, &pkg, cutoff, version.as_deref())?
        {
            Staged::Unchanged | Staged::Written => Ok(true),
            Staged::NotReady(n) => {
                self.hold(role, name, GateFail::TapNotReady(n));
                Ok(false)
            }
            Staged::Leftover => {
                self.hold(role, name, GateFail::Interrupted);
                Ok(false)
            }
        }
    }

    /// An installed formula dependency this run does not upgrade. Returns the
    /// token to list its dependencies with, or None when it was held.
    fn gate_installed_dep(
        &mut self,
        origin_tap: &str,
        name: &str,
        kind: PkgKind,
        cutoff: Option<&[u8]>,
    ) -> Result<Option<String>, Error> {
        let Some(pkg) = self.inv.find_in(origin_tap, name) else {
            // Not installed after all: nothing to leave alone.
            return Ok(Some(name.to_string()));
        };
        let query = NameQuery {
            kind,
            name: name.to_string(),
            origin: origin_tap.to_ascii_lowercase(),
            cutoff_sha256: cutoff.map(sha256_hex),
        };
        let Some(answer) = self.ask_by_name(Role::Check, name, &query)? else {
            return Ok(None);
        };
        let installed = soaktap::file_version(kind, pkg.receipt_rb.as_bytes());
        let rule = soaktap::installed_dep_rule(
            answer.satisfied,
            pkg.own_tap,
            installed.as_deref(),
            cutoff
                .and_then(|c| soaktap::file_version(kind, c))
                .as_deref(),
            answer.installs_cutoff(origin_tap),
        );
        // Said as brew reads it: the keg's directory name (`Keg#version`),
        // which always exists, not a version parsed from the install record.
        let installed_text = pkg.keg_version.clone();
        match rule {
            DepRule::Pass => {}
            DepRule::WriteCutoff => {
                let Some(cutoff) = cutoff else {
                    self.hold(Role::Check, name, GateFail::Why(GateWhy::NoCutoff));
                    return Ok(None);
                };
                if !self.stage_cutoff(Role::Check, name, kind, cutoff)? {
                    return Ok(None);
                }
            }
            DepRule::WouldReplace => {
                let why = GateWhy::WouldReplace {
                    dep: name.to_string(),
                    installed: installed_text,
                    brew_version: answer.version,
                    target: self.target.to_string(),
                };
                self.hold(Role::Check, name, GateFail::Why(why));
                return Ok(None);
            }
            DepRule::CannotReplace => {
                let why = GateWhy::CannotReplace {
                    dep: name.to_string(),
                    installed: installed_text,
                };
                self.hold(Role::Check, name, GateFail::Why(why));
                return Ok(None);
            }
        }
        // Its dependencies are listed through the tap only while brew would
        // load that file: the receipt names the tap, the file is there and
        // the tap is local and trusted. `tap_state` reads the state without
        // creating the tap. A tap directory that cannot be resolved counts as
        // "not through the tap" (the bare name): this only chooses how the
        // dependency list is asked for. The same `brew --repository` failure
        // fails a real run in `maintain`; on a dry run the later `stage` of
        // this target returns it and the walk holds the target.
        let through_tap = pkg.own_tap == Some(OwnTap::Soak)
            && soaktap::tap_state(self.inv.soak_tap.as_ref()) == TapState::Ready
            && self
                .soak
                .dir()
                .is_ok_and(|dir| soaktap::tap_file(&dir, kind, name).exists());
        Ok(Some(if through_tap {
            tap::soak_token(name)
        } else {
            name.to_string()
        }))
    }

    /// True when an installed dependency would be upgraded to its cutoff by
    /// its own plan entry: the same view the apply loop resolves, so a dep that
    /// is held, ahead, newer than its cutoff or pinned stays brew's.
    fn upgrades_this_run(&self, pkg: &Pkg) -> Result<bool, Error> {
        if pkg.pinned
            || pkg.kind != PkgKind::Formula
            || self.inv.class_for(&pkg.origin, &pkg.name, self.cfg) != PkgClass::Soaked
            || self.snaps.held_taps.contains_key(&pkg.origin)
            || (!origin::is_core_or_cask(&pkg.origin) && self.snaps.tap(&pkg.origin).is_none())
        {
            return Ok(false);
        }
        let view = resolve_view(
            self.brew,
            self.git,
            self.snaps,
            self.cache,
            &pkg.origin,
            &pkg.name,
            pkg.kind,
            Some(&pkg.receipt_rb),
        )?;
        Ok(view
            .is_some_and(|v| v.action == DesiredAction::InstallCutoff && v.cutoff_blob.is_some()))
    }

    /// (origin, name) a `brew deps --full-name` token resolves to, or None
    /// when brew keeps it. brew has already resolved bare names (core first,
    /// then a unique installed tap) and prints `user/repo/name` for a tap
    /// package, so a full name is that tap and a bare name is core or cask.
    fn dep_origin(&self, dep: &str) -> Result<Option<(String, String)>, Error> {
        if let Ok(tok) = inventory::parse_token(dep)
            && let Some(o) = tok.origin
        {
            return Ok(Some((o, tok.name)));
        }
        // At cutoff or HEAD: a dep born inside the window still resolves to
        // its origin, so the walk refuses the target instead of leaving the
        // name for brew to install unsoaked from HEAD.
        let exists = |o: &str, kind| -> Result<bool, Error> {
            let blobs = resolve_pkg_blobs(self.git, self.snaps, self.cache, o, dep, kind)?;
            Ok(blobs.cutoff.is_some() || blobs.head.is_some())
        };
        if exists(origin::CORE, PkgKind::Formula)? {
            return Ok(Some((origin::CORE.to_string(), dep.to_string())));
        }
        if exists(origin::CASK, PkgKind::Cask)? {
            return Ok(Some((origin::CASK.to_string(), dep.to_string())));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SoakHours;

    use crate::brew::{InstalledPkg, MockBrew};
    use crate::cmd::test_support::summary_has;
    use crate::flags;
    use std::collections::BTreeMap;

    use crate::git::InMemoryGit;

    use crate::origin::OriginRecords;
    use crate::resolve::PkgKind;
    use crate::snapshot::TapState;
    use crate::taps::TapInfo;
    use std::path::Path;

    use crate::cmd::RunResult;
    use crate::cmd::install::install;

    use crate::cmd::test_support::{
        PACKER_REFUSAL, cask_rb, cfg_with, cfg24, core_snaps, formula_pkg_from, formula_rb,
        hashicorp_tap, inv_from, lock_runs, packer_world, run_has_token, run_is_name_install,
        strip_soak_prefix, tap_snaps, tapped, test_cache,
    };

    #[test]
    fn replace_reasons_omit_an_empty_installed_version() {
        let would = |installed: &str| {
            GateWhy::WouldReplace {
                dep: "dep".into(),
                installed: installed.into(),
                brew_version: "2.0".into(),
                target: "t".into(),
            }
            .text()
        };
        let cannot = |installed: &str| {
            GateWhy::CannotReplace {
                dep: "dep".into(),
                installed: installed.into(),
            }
            .text()
        };
        for text in [would(""), cannot("")] {
            assert!(!text.contains("  "), "{text}");
            assert!(text.contains("installed dep "), "{text}");
        }
        assert!(would("1.0_1").contains("installed dep 1.0_1 with 2.0"));
        assert!(cannot("1.0_1").contains("installed dep 1.0_1 as a dependency"));
        assert!(would("").contains("installed dep with 2.0"));
        assert!(cannot("").contains("installed dep as a dependency"));
    }

    #[test]
    fn dep_closure_crosses_taps_and_core() {
        // terraform (hashicorp/tap) depends on `hashicorp/tap/helper` (brew prints a
        // tap package by full name) and bare `zlib` (core);
        // helper depends on `acme/tools/widget` (another soakable tap).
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
        git.insert_blob(
            "tapcut",
            "Formula/helper.rb",
            formula_rb("helper", "0.1.0", "h1"),
        );
        git.insert_blob(
            "taphead",
            "Formula/helper.rb",
            formula_rb("helper", "0.1.0", "h1"),
        );
        git.insert_blob(
            "acmecut",
            "Formula/widget.rb",
            formula_rb("widget", "2.0.0", "w1"),
        );
        git.insert_blob(
            "acmehead",
            "Formula/widget.rb",
            formula_rb("widget", "2.0.0", "w1"),
        );
        git.insert_tree("acmecut", &["Formula/widget.rb"]);
        git.insert_tree("acmehead", &["Formula/widget.rb"]);
        git.insert_blob(
            "cutoffsha",
            "Formula/z/zlib.rb",
            formula_rb("zlib", "1.3", "z1"),
        );
        git.insert_blob(
            "headsha",
            "Formula/z/zlib.rb",
            formula_rb("zlib", "1.3", "z1"),
        );
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["hashicorp/tap/helper".to_string(), "zlib".to_string()],
        );
        deps.insert("helper".to_string(), vec!["acme/tools/widget".to_string()]);
        let brew = MockBrew {
            deps,
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        git.insert_tree("tapcut", &["Formula/terraform.rb", "Formula/helper.rb"]);
        git.insert_tree("taphead", &["Formula/terraform.rb", "Formula/helper.rb"]);
        snaps.taps.insert(
            "acme/tools".into(),
            TapState {
                hours: SoakHours::new(24).unwrap(),
                cutoff_sha: Some("acmecut".into()),
                head_sha: "acmehead".into(),
                cutoff_time: None,
            },
        );
        let cache = tempfile::tempdir().unwrap();
        install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        let runs = lock_runs(&brew);
        let installs: Vec<&str> = runs
            .iter()
            .filter(|a| a.first().map(String::as_str) == Some("install"))
            .map(|a| a.last().unwrap().as_str())
            .collect();
        assert_eq!(
            installs,
            vec!["widget", "helper", "ericfitz/brewsoak/zlib", "terraform"],
            "deps first; core's zlib from the soak tap, the rest by bare name: {runs:?}"
        );
        let records = OriginRecords::load(cache.path());
        for name in ["widget", "helper", "zlib", "terraform"] {
            assert_eq!(records.get(PkgKind::Formula, name), None, "{name}");
        }
    }

    #[test]
    fn no_soak_and_unsoakable_deps_are_left_to_brew() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec![
                "ericfitz/tap/brewsoak".to_string(),
                "local/tap/thing".to_string(),
            ],
        );
        let brew = MockBrew {
            deps,
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped(
                    "ericfitz/tap",
                    Some("https://github.com/ericfitz/homebrew-tap"),
                ),
                tapped("local/tap", None),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg_with("NO_SOAK = [\"ericfitz/tap\"]\n");
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!r.refused);
        let runs = lock_runs(&brew);
        let installs: Vec<&Vec<String>> = runs
            .iter()
            .filter(|a| a.first().map(String::as_str) == Some("install"))
            .collect();
        assert_eq!(installs.len(), 1, "only the target: {runs:?}");
        assert!(!run_has_token(&runs, "ericfitz/tap/brewsoak"));
    }

    #[test]
    fn untrusted_tap_refusal_on_a_dep_holds_the_dep() {
        let (git, snaps) = packer_world();
        git.insert_blob(
            "tapcut",
            "Formula/widget.rb",
            formula_rb("widget", "1.0.0", "w"),
        );
        git.insert_blob(
            "taphead",
            "Formula/widget.rb",
            formula_rb("widget", "1.0.0", "w"),
        );
        git.insert_tree("tapcut", &["Formula/packer.rb", "Formula/widget.rb"]);
        git.insert_tree("taphead", &["Formula/packer.rb", "Formula/widget.rb"]);
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "packer".to_string(),
            vec!["hashicorp/tap/widget".to_string()],
        );
        let widget_refusal = String::from_utf8_lossy(PACKER_REFUSAL).replace("packer", "widget");
        let brew = MockBrew {
            deps,
            taps: hashicorp_tap(),
            next_outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
                (0, Vec::new()),
                (1, widget_refusal.into_bytes()),
                (1, PACKER_REFUSAL.to_vec()),
            ])),
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/packer".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(r.refused);
        assert_eq!(r.brew_status, None);
        assert_eq!(
            text.matches("brew does not trust tap").count(),
            2,
            "one inline line and one note, not one per package: {text}"
        );
        assert_eq!(
            text.matches("held packer: dependency widget: brew does not trust tap hashicorp/tap")
                .count(),
            1,
            "{text}"
        );
        assert!(text.contains("Held:"), "{text}");
        assert!(
            text.find("Held:")
                < text.find(
                    "packer: dependency widget: brew does not trust tap hashicorp/tap; run brew trust"
                ),
            "the note sits under Held: {text}"
        );
        assert!(
            text.contains(
                "packer: dependency widget: brew does not trust tap hashicorp/tap; run brew trust hashicorp/tap, or add it to NO_SOAK"
            ),
            "{text}"
        );
        assert!(
            summary_has(&text, "held", "1"),
            "the target is held once: {text}"
        );
        assert!(summary_has(&text, "upgraded", "0"), "{text}");
    }

    #[test]
    fn deps_failure_on_tap_formula_holds_with_note() {
        struct FailDepsBrew(MockBrew);
        impl Brew for FailDepsBrew {
            fn brew_bin(&self) -> &Path {
                self.0.brew_bin()
            }
            fn run(&self, a: &[String]) -> Result<std::process::Output, Error> {
                self.0.run(a)
            }
            fn run_visible_in(
                &self,
                a: &[String],
                t: &mut dyn std::io::Write,
                ctx: &crate::quiet::RunContext,
            ) -> Result<std::process::Output, Error> {
                self.0.run_visible_in(a, t, ctx)
            }
            fn installed_packages(&self) -> Result<Vec<InstalledPkg>, Error> {
                self.0.installed_packages()
            }
            fn tap_info(&self) -> Result<Vec<TapInfo>, Error> {
                self.0.tap_info()
            }
            fn tap_new(&self, tap: &str) -> Result<(), String> {
                self.0.tap_new(tap)
            }
            fn receipt_tap(&self, kind: PkgKind, name: &str, version: &str) -> Option<String> {
                self.0.receipt_tap(kind, name, version)
            }
            fn soak_tap_keg_files(&self, name: &str) -> Vec<String> {
                self.0.soak_tap_keg_files(name)
            }
            fn lock_formula(
                &self,
                name: &str,
            ) -> Result<crate::lock::BrewLock, crate::lock::BrewLockError> {
                self.0.lock_formula(name)
            }
            fn outdated_names(&self, greedy: flags::Greedy) -> Result<Vec<String>, Error> {
                self.0.outdated_names(greedy)
            }
            fn by_name(
                &self,
                q: &[crate::brew::NameQuery],
            ) -> Result<Vec<Result<crate::brew::ByName, String>>, Error> {
                self.0.by_name(q)
            }
            fn deps(&self, _k: PkgKind, token: &str) -> Result<Vec<String>, Error> {
                Err(Error::Brew {
                    status: 1,
                    message: format!(
                        "Error: No available formula with the name \"helper\" ({token})"
                    ),
                })
            }
        }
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
        let brew = FailDepsBrew(MockBrew {
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        });
        let cfg = cfg24();
        let inv = inv_from(&brew.0, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        let text = String::from_utf8(out).unwrap();
        // The error text carries the token the walk asked about: the bare name.
        assert!(
            text.contains(
                "held terraform: brew could not read its dependencies (Error: No available formula with the name \"helper\" (terraform))"
            ),
            "{text}"
        );
        assert!(
            text.contains("use `brew install hashicorp/tap/terraform` to bypass brewsoak."),
            "{text}"
        );
        assert!(
            lock_runs(&brew.0)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("install"))
        );
    }

    /// Run `install hashicorp/tap/terraform` with a dependency listing that
    /// fails with `message`; returns the result and the text.
    fn install_with_deps_failure(message: &str) -> (RunResult, String) {
        struct FailDepsBrew(MockBrew, String);
        impl Brew for FailDepsBrew {
            fn brew_bin(&self) -> &Path {
                self.0.brew_bin()
            }
            fn run(&self, a: &[String]) -> Result<std::process::Output, Error> {
                self.0.run(a)
            }
            fn run_visible_in(
                &self,
                a: &[String],
                t: &mut dyn std::io::Write,
                ctx: &crate::quiet::RunContext,
            ) -> Result<std::process::Output, Error> {
                self.0.run_visible_in(a, t, ctx)
            }
            fn installed_packages(&self) -> Result<Vec<InstalledPkg>, Error> {
                self.0.installed_packages()
            }
            fn tap_info(&self) -> Result<Vec<TapInfo>, Error> {
                self.0.tap_info()
            }
            fn tap_new(&self, tap: &str) -> Result<(), String> {
                self.0.tap_new(tap)
            }
            fn receipt_tap(&self, kind: PkgKind, name: &str, version: &str) -> Option<String> {
                self.0.receipt_tap(kind, name, version)
            }
            fn soak_tap_keg_files(&self, name: &str) -> Vec<String> {
                self.0.soak_tap_keg_files(name)
            }
            fn lock_formula(
                &self,
                name: &str,
            ) -> Result<crate::lock::BrewLock, crate::lock::BrewLockError> {
                self.0.lock_formula(name)
            }
            fn outdated_names(&self, greedy: flags::Greedy) -> Result<Vec<String>, Error> {
                self.0.outdated_names(greedy)
            }
            fn by_name(
                &self,
                q: &[crate::brew::NameQuery],
            ) -> Result<Vec<Result<crate::brew::ByName, String>>, Error> {
                self.0.by_name(q)
            }
            fn deps(&self, _k: PkgKind, token: &str) -> Result<Vec<String>, Error> {
                Err(Error::Brew {
                    status: 1,
                    message: format!("{} ({token})", self.1),
                })
            }
        }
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
        let brew = FailDepsBrew(
            MockBrew {
                taps: vec![tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                )],
                ..MockBrew::new()
            },
            message.to_string(),
        );
        let cfg = cfg24();
        let inv = inv_from(&brew.0, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let tap = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(
            lock_runs(&brew.0)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("install"))
        );
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn deps_untrusted_tap_refusal_holds_with_trust_note() {
        let (r, text) = install_with_deps_failure(
            "Error: terraform: Refusing to load formula hashicorp/tap/terraform from untrusted tap hashicorp/tap.",
        );
        assert!(r.refused);
        assert!(
            text.contains(
                "terraform: brew does not trust tap hashicorp/tap; run brew trust hashicorp/tap, or add it to NO_SOAK"
            ),
            "{text}"
        );
        assert!(!text.contains("staged copy"), "{text}");
    }

    #[test]
    fn soak_tap_refusal_after_another_taps_in_a_deps_failure_is_the_tap_not_ready_hold() {
        let (r, text) = install_with_deps_failure(
            "Error: terraform: Refusing to load formula hashicorp/tap/terraform from untrusted tap hashicorp/tap.\nError: dep: Refusing to load formula ericfitz/brewsoak/dep from untrusted tap ericfitz/brewsoak.",
        );
        assert!(r.refused);
        assert!(
            text.contains("held terraform: brewsoak's tap is not ready"),
            "{text}"
        );
        assert!(!text.contains("NO_SOAK"), "{text}");
    }

    #[test]
    fn dep_in_held_tap_refuses_the_target() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps.held_taps.insert(
            "acme/tools".into(),
            "while fetching history from origin, git failed:\nfatal: boom".into(),
        );
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("cannot install terraform: dependency widget")
                && text.contains("acme/tools could not be refreshed"),
            "{text}"
        );
        assert!(
            summary_has(&text, "upgraded", "0") && summary_has(&text, "held", "1"),
            "a held dependency holds the target, it does not upgrade it: {text}"
        );
    }

    #[test]
    fn dep_in_tap_without_snapshot_refuses_target_and_run_continues() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into(), "alpha".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(r.refused);
        assert!(
            text.contains("cannot install terraform: dependency widget")
                && text.contains("acme/tools has no soak snapshot"),
            "{text}"
        );
        assert!(
            run_is_name_install(&lock_runs(&brew), "alpha"),
            "run continued"
        );
        assert!(!run_is_name_install(&lock_runs(&brew), "terraform"));
    }

    #[test]
    fn explicit_tap_dep_too_new_refuses_target_as_too_new() {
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
        git.insert_blob(
            "acmehead",
            "Formula/widget.rb",
            formula_rb("widget", "2.0.0", "w1"),
        );
        git.insert_tree("acmecut", &["README.md"]);
        git.insert_tree("acmehead", &["Formula/widget.rb"]);
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps.taps.insert(
            "acme/tools".into(),
            TapState {
                hours: SoakHours::new(24).unwrap(),
                cutoff_sha: Some("acmecut".into()),
                head_sha: "acmehead".into(),
                cutoff_time: None,
            },
        );
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            tempfile::tempdir().unwrap().path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(r.refused);
        assert!(
            text.contains("cannot install terraform: dependency widget is too new"),
            "{text}"
        );
        assert!(
            lock_runs(&brew)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("install"))
        );
    }

    /// A tap target with one bare dep `helper`; `setup` stages the git side.
    fn bare_dep_refusal(
        dep: &str,
        setup: impl FnOnce(&InMemoryGit),
    ) -> (String, RunResult, MockBrew) {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert("terraform".to_string(), vec![dep.to_string()]);
        let brew = MockBrew {
            deps,
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        setup(&git);
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            tempfile::tempdir().unwrap().path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        (String::from_utf8(out).unwrap(), r, brew)
    }

    fn assert_dep_too_new_refusal(text: &str, r: &RunResult, brew: &MockBrew) {
        assert!(r.refused, "{text}");
        assert!(
            text.contains("cannot install terraform: dependency helper is too new"),
            "{text}"
        );
        assert!(
            lock_runs(brew)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "nothing may be installed: {:?}",
            lock_runs(brew)
        );
        assert!(
            summary_has(text, "upgraded", "0") && summary_has(text, "held", "1"),
            "a dep refusal holds the target, it does not upgrade it: {text}"
        );
    }

    #[test]
    fn tap_dep_by_full_name_only_at_tap_head_refuses_target_as_too_new() {
        let (text, r, brew) = bare_dep_refusal("hashicorp/tap/helper", |git| {
            git.insert_blob(
                "taphead",
                "Formula/helper.rb",
                formula_rb("helper", "0.1.0", "h1"),
            );
            git.insert_tree("taphead", &["Formula/terraform.rb", "Formula/helper.rb"]);
        });
        assert_dep_too_new_refusal(&text, &r, &brew);
    }

    #[test]
    fn bare_dep_only_at_core_head_refuses_target_as_too_new() {
        let (text, r, brew) = bare_dep_refusal("helper", |git| {
            git.insert_blob(
                "headsha",
                "Formula/h/helper.rb",
                formula_rb("helper", "0.1.0", "h1"),
            );
        });
        assert_dep_too_new_refusal(&text, &r, &brew);
    }

    #[test]
    fn bare_dep_name_is_core_even_when_the_dependents_tap_has_it() {
        // brew resolves a bare dep name core first and prints a tap package
        // by full name, so a bare `zlib` is core's, never the dependent's tap's.
        let git = InMemoryGit::new();
        for sha in ["tapcut", "taphead"] {
            git.insert_blob(
                sha,
                "Formula/terraform.rb",
                formula_rb("terraform", "1.1.0", "midsha"),
            );
            git.insert_blob(sha, "Formula/zlib.rb", formula_rb("zlib", "9.9", "tapz"));
        }
        for sha in ["cutoffsha", "headsha"] {
            git.insert_blob(sha, "Formula/z/zlib.rb", formula_rb("zlib", "1.3", "z1"));
        }
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert("terraform".to_string(), vec!["zlib".to_string()]);
        let brew = MockBrew {
            deps,
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        git.insert_tree("tapcut", &["Formula/terraform.rb", "Formula/zlib.rb"]);
        git.insert_tree("taphead", &["Formula/terraform.rb", "Formula/zlib.rb"]);
        let cache = tempfile::tempdir().unwrap();
        install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        let installs: Vec<String> = lock_runs(&brew)
            .iter()
            .filter(|a| a.first().map(String::as_str) == Some("install"))
            .map(|a| a.last().unwrap().clone())
            .collect();
        assert_eq!(installs.len(), 2, "{installs:?}");
        assert_eq!(
            installs,
            ["ericfitz/brewsoak/zlib", "terraform"],
            "the bare dep is core's, installed from the soak tap"
        );
    }

    #[test]
    fn ambiguous_dep_name_holds_the_target_with_brews_message() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps_errors = BTreeMap::new();
        deps_errors.insert(
            "terraform".to_string(),
            "Error: Formulae found in multiple taps:\n       * a/tap/cats\n       * b/tap/cats\n\nPlease use the fully-qualified name (e.g. a/tap/cats) to refer to a specific formula.".to_string(),
        );
        let brew = MockBrew {
            deps_errors,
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
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("cannot install terraform: a dependency name is ambiguous")
                && text.contains("Formulae found in multiple taps")
                && text.contains("a/tap/cats")
                && summary_has(&text, "upgraded", "0")
                && summary_has(&text, "held", "1"),
            "{text}"
        );
        assert!(
            lock_runs(&brew)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("install"))
        );
    }

    #[test]
    fn installed_dep_from_a_held_tap_that_brew_counts_as_satisfied_does_not_refuse_the_target() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let mut by_name = BTreeMap::new();
        by_name.insert(
            "widget".to_string(),
            Ok(ByName {
                tap: "acme/tools".into(),
                version: "2.0.0".into(),
                same_source: false,
                installed_current: true,
                satisfied: true,
            }),
        );
        let brew = MockBrew {
            by_name,
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!r.refused);
        assert!(run_is_name_install(&lock_runs(&brew), "terraform"));
        let seen = brew.by_name_queries.lock().unwrap().clone();
        let widget: Vec<_> = seen.iter().filter(|q| q.name == "widget").collect();
        assert_eq!(widget.len(), 1, "{seen:?}");
        assert_eq!(widget[0].cutoff_sha256, None);
        assert!(!widget[0].name.contains('/'));
    }

    #[test]
    fn installed_dep_from_a_tap_without_a_snapshot_that_brew_counts_as_satisfied_does_not_refuse_the_target()
     {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let mut by_name = BTreeMap::new();
        by_name.insert(
            "widget".to_string(),
            Ok(ByName {
                tap: "acme/tools".into(),
                version: "2.0.0".into(),
                same_source: false,
                installed_current: true,
                satisfied: true,
            }),
        );
        let brew = MockBrew {
            by_name,
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!r.refused);
        assert!(run_is_name_install(&lock_runs(&brew), "terraform"));
        let seen = brew.by_name_queries.lock().unwrap().clone();
        let widget: Vec<_> = seen.iter().filter(|q| q.name == "widget").collect();
        assert_eq!(widget.len(), 1, "{seen:?}");
        assert_eq!(widget[0].cutoff_sha256, None);
        assert!(!widget[0].name.contains('/'));
    }

    #[test]
    fn installed_dep_from_a_held_tap_that_brew_would_upgrade_refuses_the_target() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        assert!(
            lock_runs(&brew)
                .iter()
                .chain(brew.visible_runs.lock().unwrap().iter())
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "no install ran"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "cannot install terraform: dependency widget: tap acme/tools could not be refreshed, and brew does not count the installed widget as up to date;"
            ) && text.contains("fatal: boom"),
            "{text}"
        );
    }

    #[test]
    fn installed_dep_brew_cannot_answer_for_refuses_the_target() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let mut by_name = BTreeMap::new();
        by_name.insert("widget".to_string(), Err("Error: boom".to_string()));
        let brew = MockBrew {
            by_name,
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        assert!(
            lock_runs(&brew)
                .iter()
                .chain(brew.visible_runs.lock().unwrap().iter())
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "no install ran"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "held terraform: dependency widget: brew could not describe it by name (Error: boom)"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "terraform: dependency widget: brew could not describe it by name (Error: boom); use `brew install hashicorp/tap/terraform` to bypass brewsoak."
            ),
            "{text}"
        );
        assert!(
            !text.contains("does not count the installed widget"),
            "{text}"
        );
        assert!(summary_has(&text, "held", "1"), "{text}");
    }

    #[test]
    fn installed_dep_brew_refuses_for_an_untrusted_tap_keeps_that_hold() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let mut by_name = BTreeMap::new();
        by_name.insert("widget".to_string(), Err("Error: widget: Refusing to load formula acme/tools/widget from untrusted tap acme/tools.".to_string()));
        let brew = MockBrew {
            by_name,
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        assert!(
            lock_runs(&brew)
                .iter()
                .chain(brew.visible_runs.lock().unwrap().iter())
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "no install ran"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("held terraform: dependency widget: brew does not trust tap acme/tools"),
            "{text}"
        );
        assert!(
            text.contains(
                "terraform: dependency widget: brew does not trust tap acme/tools; run brew trust acme/tools, or add it to NO_SOAK"
            ),
            "{text}"
        );
    }

    #[test]
    fn installed_dep_brew_refuses_for_the_soak_tap_is_the_tap_not_ready_hold() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let mut by_name = BTreeMap::new();
        by_name.insert("widget".to_string(), Err("Error: Refusing to load formula ericfitz/brewsoak/widget from untrusted tap ericfitz/brewsoak.".to_string()));
        let brew = MockBrew {
            by_name,
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        assert!(
            lock_runs(&brew)
                .iter()
                .chain(brew.visible_runs.lock().unwrap().iter())
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "no install ran"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("held terraform: brewsoak's tap is not ready"),
            "{text}"
        );
        assert!(
            text.contains("brew does not trust it yet; run brew trust ericfitz/brewsoak once"),
            "{text}"
        );
    }

    #[test]
    fn installed_dep_from_a_tap_without_a_snapshot_refuses_the_target() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        assert!(
            lock_runs(&brew)
                .iter()
                .chain(brew.visible_runs.lock().unwrap().iter())
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "no install ran"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "tap acme/tools has no soak snapshot this run, and brew does not count the installed widget as up to date"
            ),
            "{text}"
        );
    }

    #[test]
    fn installed_no_soak_dep_in_a_held_tap_is_still_left_to_brew() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg_with("NO_SOAK = [\"acme/tools\"]\n");
        let inv = inv_from(&brew, &cfg);
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!r.refused);
        assert!(run_is_name_install(&lock_runs(&brew), "terraform"));
        assert!(
            brew.by_name_queries
                .lock()
                .unwrap()
                .iter()
                .all(|q| q.name != "widget"),
            "a no-soak dependency is brew's: no query"
        );
    }

    #[test]
    fn dependency_cycle_terminates_and_installs_dep_first() {
        let git = InMemoryGit::new();
        for (sha, ver) in [("tapcut", "1.1.0"), ("taphead", "1.2.0")] {
            git.insert_blob(
                sha,
                "Formula/terraform.rb",
                formula_rb("terraform", ver, "s1"),
            );
            git.insert_blob(
                sha,
                "Formula/helper.rb",
                formula_rb("helper", "0.1.0", "h1"),
            );
        }
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["hashicorp/tap/helper".to_string()],
        );
        deps.insert(
            "helper".to_string(),
            vec!["hashicorp/tap/terraform".to_string()],
        );
        let brew = MockBrew {
            deps,
            taps: vec![tapped(
                "hashicorp/tap",
                Some("https://github.com/hashicorp/homebrew-tap"),
            )],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        git.insert_tree("tapcut", &["Formula/terraform.rb", "Formula/helper.rb"]);
        git.insert_tree("taphead", &["Formula/terraform.rb", "Formula/helper.rb"]);
        let cache = tempfile::tempdir().unwrap();
        install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        let installs: Vec<String> = lock_runs(&brew)
            .iter()
            .filter(|a| a.first().map(String::as_str) == Some("install"))
            .map(|a| a.last().unwrap().clone())
            .collect();
        assert_eq!(installs.len(), 2, "{installs:?}");
        assert_eq!(installs, ["helper", "terraform"]);
    }

    #[test]
    fn install_refuses_target_when_dep_yanked() {
        let fresh_mid = formula_rb("fresh", "1.1.0", "midsha");
        let fresh_new = formula_rb("fresh", "1.2.0", "newsha");
        let lib_mid = formula_rb("lib", "1.0.0", "libsha");

        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/f/fresh.rb", fresh_mid);
        git.insert_blob("headsha", "Formula/f/fresh.rb", fresh_new);
        git.insert_blob("cutoffsha", "Formula/lib/lib.rb", lib_mid);

        let mut deps = std::collections::BTreeMap::new();
        deps.insert("fresh".into(), vec!["lib".into()]);
        let brew = MockBrew {
            deps,
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let names = ["fresh".to_string()];
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &names,
            false,
            false,
            &[],
            &mut out,
        )
        .expect("install");
        let runs = lock_runs(&brew);
        assert!(
            !run_has_token(&runs, "brewsoakr/soaked/fresh"),
            "yanked dep must refuse target install: {runs:?}"
        );
        assert!(result.refused, "missing yanked dep refuses the target");
    }

    #[test]
    fn missing_dep_is_installed_by_name_before_the_target() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "cutoffsha",
            "Formula/f/fresh.rb",
            formula_rb("fresh", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "headsha",
            "Formula/f/fresh.rb",
            formula_rb("fresh", "1.2.0", "newsha"),
        );
        git.insert_blob(
            "cutoffsha",
            "Formula/lib/lib.rb",
            formula_rb("lib", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "headsha",
            "Formula/lib/lib.rb",
            formula_rb("lib", "1.2.0", "newsha"),
        );
        let mut deps = std::collections::BTreeMap::new();
        deps.insert("fresh".into(), vec!["lib".into()]);
        let brew = MockBrew {
            deps,
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let tap = tempfile::tempdir().expect("tap");
        install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &core_snaps(),
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &["fresh".to_string()],
            false,
            false,
            &[],
            &mut Vec::new(),
        )
        .expect("install");
        let visible = brew.visible_runs.lock().unwrap().clone();
        assert_eq!(
            visible,
            vec![
                vec!["update"],
                vec!["install", "--formula", "ericfitz/brewsoak/lib"],
                vec!["install", "--formula", "ericfitz/brewsoak/fresh"]
            ]
        );
    }

    fn run_is_soaked_dep_install(runs: &[Vec<String>], name: &str, kind_flag: &str) -> bool {
        runs.iter().any(|args| {
            matches!(
                args.first().map(String::as_str),
                Some("install" | "upgrade")
            ) && args.last().map(|a| strip_soak_prefix(a)) == Some(name)
                && args.iter().any(|a| a == kind_flag)
                && !args.iter().any(|a| a == "--ignore-dependencies")
        })
    }

    struct FailShowGit {
        inner: InMemoryGit,
        fail_substr: &'static str,
    }

    impl GitStore for FailShowGit {
        fn init_bare(&self, dir: &Path) -> Result<(), Error> {
            self.inner.init_bare(dir)
        }

        fn fetch_depth1(
            &self,
            dir: &Path,
            remote: &str,
            sha: &str,
            ref_name: &str,
        ) -> Result<(), Error> {
            self.inner.fetch_depth1(dir, remote, sha, ref_name)
        }

        fn show(&self, dir: &Path, sha: &str, path: &str) -> Result<Option<Vec<u8>>, Error> {
            if path.contains(self.fail_substr) {
                return Err(Error::Other(format!("git show failed: {path}")));
            }
            self.inner.show(dir, sha, path)
        }

        fn rev_parse(&self, dir: &Path, rev: &str) -> Result<Option<String>, Error> {
            self.inner.rev_parse(dir, rev)
        }

        fn gc_prune(&self, dir: &Path) -> Result<(), Error> {
            self.inner.gc_prune(dir)
        }
    }

    #[test]
    fn install_uses_cutoff_tap_deps_not_head_graph() {
        let fresh_mid = formula_rb("fresh", "1.1.0", "midsha");
        let fresh_new = formula_rb("fresh", "1.2.0", "newsha");
        let lib_mid = formula_rb("lib", "1.0.0", "libmid");
        let lib_new = formula_rb("lib", "1.1.0", "libnew");
        let head_mid = formula_rb("headonly", "1.0.0", "hmid");
        let head_new = formula_rb("headonly", "1.1.0", "hnew");

        let git = InMemoryGit::new();
        git.insert_blob("cutoffsha", "Formula/f/fresh.rb", fresh_mid);
        git.insert_blob("headsha", "Formula/f/fresh.rb", fresh_new);
        git.insert_blob("cutoffsha", "Formula/lib/lib.rb", lib_mid);
        git.insert_blob("headsha", "Formula/lib/lib.rb", lib_new);
        git.insert_blob("cutoffsha", "Formula/h/headonly.rb", head_mid);
        git.insert_blob("headsha", "Formula/h/headonly.rb", head_new);

        let mut deps = std::collections::BTreeMap::new();
        deps.insert("fresh".into(), vec!["headonly".into()]);
        deps.insert("fresh".into(), vec!["lib".into()]);
        let brew = MockBrew {
            deps,
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let names = ["fresh".to_string()];
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &names,
            false,
            false,
            &[],
            &mut out,
        )
        .expect("install");
        let runs = lock_runs(&brew);
        assert!(
            run_is_soaked_dep_install(&runs, "lib", "--formula"),
            "cutoff dep lib must be installed from tap: {runs:?}"
        );
        assert!(
            run_is_name_install(&runs, "fresh"),
            "target must still install: {runs:?}"
        );
        assert!(
            !run_has_token(&runs, "brewsoakr/soaked/headonly"),
            "HEAD-only dep must not enter soak path: {runs:?}"
        );
        assert!(!result.refused);
    }

    #[test]
    fn install_cask_installs_formula_dep() {
        let app_mid = cask_rb("app", "1.0.0");
        let app_new = cask_rb("app", "1.1.0");
        let lib_mid = formula_rb("lib", "1.0.0", "libmid");
        let lib_new = formula_rb("lib", "1.1.0", "libnew");

        let git = InMemoryGit::new();
        git.insert_blob("caskcut", "Casks/a/app.rb", app_mid);
        git.insert_blob("caskhead", "Casks/a/app.rb", app_new);
        git.insert_blob("cutoffsha", "Formula/lib/lib.rb", lib_mid);
        git.insert_blob("headsha", "Formula/lib/lib.rb", lib_new);

        let mut deps = std::collections::BTreeMap::new();
        deps.insert("app".into(), vec!["lib".into()]);
        let brew = MockBrew {
            deps,
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let names = ["app".to_string()];
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let result = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &names,
            true,
            false,
            &[],
            &mut out,
        )
        .expect("install");
        let runs = lock_runs(&brew);
        assert!(
            run_is_soaked_dep_install(&runs, "lib", "--formula"),
            "cask must soak-install formula dep: {runs:?}"
        );
        assert!(
            run_is_name_install(&runs, "app"),
            "cask target must install by bare name without --ignore-dependencies: {runs:?}"
        );
        assert!(!result.refused);
    }

    #[test]
    fn install_git_show_error_aborts_before_target() {
        let fresh_mid = formula_rb("fresh", "1.1.0", "midsha");
        let fresh_new = formula_rb("fresh", "1.2.0", "newsha");
        let lib_mid = formula_rb("lib", "1.0.0", "libmid");
        let lib_new = formula_rb("lib", "1.1.0", "libnew");

        let inner = InMemoryGit::new();
        inner.insert_blob("cutoffsha", "Formula/f/fresh.rb", fresh_mid);
        inner.insert_blob("headsha", "Formula/f/fresh.rb", fresh_new);
        inner.insert_blob("cutoffsha", "Formula/lib/lib.rb", lib_mid);
        inner.insert_blob("headsha", "Formula/lib/lib.rb", lib_new);
        let git = FailShowGit {
            inner,
            fail_substr: "Formula/lib/lib.rb",
        };

        let mut deps = std::collections::BTreeMap::new();
        deps.insert("fresh".into(), vec!["lib".into()]);
        deps.insert("fresh".into(), vec!["lib".into()]);
        let brew = MockBrew {
            deps,
            ..MockBrew::new()
        };
        let snaps = core_snaps();
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        let names = ["fresh".to_string()];
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let err = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &names,
            false,
            false,
            &[],
            &mut out,
        )
        .expect_err("git show failure must abort the command");
        assert!(
            matches!(err, Error::Other(ref msg) if msg.contains("git show failed")),
            "{err}"
        );
        let runs = lock_runs(&brew);
        assert!(
            !run_has_token(&runs, "brewsoakr/soaked/fresh"),
            "must not install the target after git failure: {runs:?}"
        );
    }
}

#[cfg(test)]
mod gate_tests {
    use crate::Error;
    use crate::brew::{Brew, ByName, InstalledPkg, MockBrew, NameQuery};
    use crate::cmd::RunResult;
    use crate::cmd::install::install;
    use crate::cmd::test_support::{
        cask_rb, cfg24, core_snaps, formula_pkg_from, formula_rb, inv_from, lock_runs,
        run_is_name_install, tap_snaps, tapped, test_cache,
    };
    use crate::cmd::upgrade::upgrade;
    use crate::digest::sha256_hex;
    use crate::flags;
    use crate::git::InMemoryGit;
    use crate::resolve::PkgKind;
    use crate::taps::TapInfo;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;

    const CORE: &str = "homebrew/core";
    /// The tap every package here comes from. A package of homebrew/core or
    /// homebrew/cask installs from brewsoak's tap and is never gated by name;
    /// these tests pin the gate that third-party packages keep.
    const ACME: &str = "acme/tools";

    /// Formulae of `acme/tools` with a 1.1.0 cutoff and a 1.2.0 head each.
    fn tap_git(names: &[&str]) -> InMemoryGit {
        let git = InMemoryGit::new();
        let files: Vec<String> = names.iter().map(|n| format!("Formula/{n}.rb")).collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        for name in names {
            git.insert_blob(
                "tapcut",
                &format!("Formula/{name}.rb"),
                formula_rb(name, "1.1.0", "midsha"),
            );
            git.insert_blob(
                "taphead",
                &format!("Formula/{name}.rb"),
                formula_rb(name, "1.2.0", "newsha"),
            );
        }
        git.insert_tree("tapcut", &files);
        git.insert_tree("taphead", &files);
        git
    }

    /// Core and cask plus `acme/tools` at `tapcut`/`taphead`.
    fn acme_snaps() -> crate::snapshot::Snapshots {
        let mut snaps = core_snaps();
        snaps.taps.insert(
            ACME.into(),
            crate::snapshot::TapState {
                hours: crate::SoakHours::new(24).expect("hours"),
                cutoff_sha: Some("tapcut".into()),
                head_sha: "taphead".into(),
                cutoff_time: None,
            },
        );
        snaps
    }

    fn acme_brew() -> MockBrew {
        MockBrew {
            taps: vec![tapped(ACME, Some("https://example.com/acme/tools"))],
            ..MockBrew::new()
        }
    }

    fn outdated(name: &str) -> InstalledPkg {
        formula_pkg_from(name, ACME, formula_rb(name, "1.0.0", "oldsha"))
    }

    fn at_cutoff(name: &str) -> InstalledPkg {
        formula_pkg_from(name, ACME, formula_rb(name, "1.1.0", "midsha"))
    }

    fn answer(tap: &str, version: &str, same_source: bool, installed_current: bool) -> ByName {
        ByName {
            tap: tap.into(),
            version: version.into(),
            same_source,
            installed_current,
            satisfied: false,
        }
    }

    fn deps_of(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    (*k).to_string(),
                    v.iter().map(|d| format!("{ACME}/{d}")).collect(),
                )
            })
            .collect()
    }

    fn run(
        brew: &MockBrew,
        git: &InMemoryGit,
        names: &[&str],
        user_flags: &[&str],
    ) -> (RunResult, String) {
        run_on(brew, brew, git, names, user_flags)
    }

    fn run_on(
        brew: &impl Brew,
        inner: &MockBrew,
        git: &InMemoryGit,
        names: &[&str],
        user_flags: &[&str],
    ) -> (RunResult, String) {
        let names: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        let user_flags: Vec<String> = user_flags.iter().map(|s| (*s).to_string()).collect();
        let tap = tempfile::tempdir().expect("tap");
        let cfg = cfg24();
        let inv = inv_from(inner, &cfg);
        let mut out = Vec::new();
        let r = upgrade(
            &crate::lock::RunLock::for_tests(),
            brew,
            git,
            &acme_snaps(),
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &names,
            &user_flags,
            &mut out,
        )
        .expect("a brew failure holds the target; the call must not fail");
        (r, String::from_utf8(out).expect("utf8"))
    }

    fn installs(brew: &MockBrew) -> Vec<Vec<String>> {
        lock_runs(brew)
            .into_iter()
            .chain(brew.visible_runs.lock().expect("visible").clone())
            .filter(|a| matches!(a.first().map(String::as_str), Some("install" | "upgrade")))
            .collect()
    }

    fn summary(text: &str, label: &str, value: &str) -> bool {
        crate::cmd::test_support::summary_has(text, label, value)
    }

    struct RecordBrew {
        inner: MockBrew,
        tokens: Mutex<Vec<String>>,
        /// `by_name` fails as a whole call for a query with this name.
        fail_by_name: Option<&'static str>,
    }

    impl Brew for RecordBrew {
        fn brew_bin(&self) -> &Path {
            self.inner.brew_bin()
        }
        fn run(&self, a: &[String]) -> Result<std::process::Output, Error> {
            self.inner.run(a)
        }
        fn run_visible_in(
            &self,
            a: &[String],
            t: &mut dyn std::io::Write,
            ctx: &crate::quiet::RunContext,
        ) -> Result<std::process::Output, Error> {
            self.inner.run_visible_in(a, t, ctx)
        }
        fn installed_packages(&self) -> Result<Vec<InstalledPkg>, Error> {
            self.inner.installed_packages()
        }
        fn tap_info(&self) -> Result<Vec<TapInfo>, Error> {
            self.inner.tap_info()
        }
        fn tap_new(&self, tap: &str) -> Result<(), String> {
            self.inner.tap_new(tap)
        }
        fn receipt_tap(&self, kind: PkgKind, name: &str, version: &str) -> Option<String> {
            self.inner.receipt_tap(kind, name, version)
        }
        fn soak_tap_keg_files(&self, name: &str) -> Vec<String> {
            self.inner.soak_tap_keg_files(name)
        }
        fn lock_formula(
            &self,
            name: &str,
        ) -> Result<crate::lock::BrewLock, crate::lock::BrewLockError> {
            self.inner.lock_formula(name)
        }
        fn outdated_names(&self, greedy: flags::Greedy) -> Result<Vec<String>, Error> {
            self.inner.outdated_names(greedy)
        }
        fn by_name(&self, q: &[NameQuery]) -> Result<Vec<Result<ByName, String>>, Error> {
            if q.iter().any(|q| Some(q.name.as_str()) == self.fail_by_name) {
                return Err(Error::Brew {
                    status: 1,
                    message: "Error: brew ruby crashed\nbacktrace".into(),
                });
            }
            self.inner.by_name(q)
        }
        fn deps(&self, kind: PkgKind, token: &str) -> Result<Vec<String>, Error> {
            self.tokens.lock().expect("tokens").push(token.to_string());
            self.inner.deps(kind, token)
        }
    }

    #[test]
    fn walk_asks_deps_by_bare_name() {
        let git = tap_git(&["alpha", "libx"]);
        let brew = RecordBrew {
            inner: MockBrew {
                installed: vec![outdated("alpha")],
                deps: deps_of(&[("alpha", &["libx"])]),
                ..acme_brew()
            },
            tokens: Mutex::new(Vec::new()),
            fail_by_name: None,
        };
        let cfg = cfg24();
        let inv = inv_from(&brew.inner, &cfg);
        let tap = tempfile::tempdir().expect("tap");
        let mut out = Vec::new();
        upgrade(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &acme_snaps(),
            test_cache(),
            tap.path(),
            &inv,
            &cfg,
            &[],
            &[],
            &mut out,
        )
        .expect("upgrade");
        let tokens = brew.tokens.lock().expect("tokens").clone();
        assert!(!tokens.is_empty(), "the walk asked brew nothing");
        for t in &tokens {
            assert!(!t.contains('/') && !t.ends_with(".rb"), "{tokens:?}");
        }
    }

    #[test]
    fn by_name_is_asked_with_the_origin_and_the_raw_cutoff_hash() {
        let git = tap_git(&["alpha"]);
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            ..acme_brew()
        };
        run(&brew, &git, &["alpha"], &[]);
        let want = sha256_hex(formula_rb("alpha", "1.1.0", "midsha").as_bytes());
        let seen = brew.by_name_queries.lock().expect("queries").clone();
        let q = seen.iter().find(|q| q.name == "alpha").expect("asked");
        assert_eq!(q.origin, ACME);
        assert_eq!(q.kind, PkgKind::Formula);
        assert_eq!(q.cutoff_sha256.as_deref(), Some(want.as_str()));
    }

    #[test]
    fn deps_failure_on_a_third_party_formula_holds_it_and_the_run_continues() {
        let git = tap_git(&["alpha", "delta"]);
        let mut deps_errors = BTreeMap::new();
        deps_errors.insert(
            "alpha".to_string(),
            "Error: No available formula with the name \"alpha\".".to_string(),
        );
        let brew = MockBrew {
            installed: vec![outdated("alpha"), outdated("delta")],
            deps_errors,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &[], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "held alpha: brew could not read its dependencies (Error: No available formula with the name \"alpha\".)"
            ),
            "{text}"
        );
        assert!(!text.contains("#17"), "{text}");
        assert!(run_is_name_install(&lock_runs(&brew), "delta"), "{text}");
        assert!(!run_is_name_install(&lock_runs(&brew), "alpha"), "{text}");
        assert!(summary(&text, "held", "1"), "{text}");
        assert!(summary(&text, "upgraded", "1"), "{text}");
    }

    #[test]
    fn by_name_lookup_failure_holds_the_target_and_the_run_continues() {
        let git = tap_git(&["alpha", "delta"]);
        let mut by_name = BTreeMap::new();
        by_name.insert(
            "alpha".to_string(),
            Err("FormulaUnavailableError: No available formula\nmore detail".to_string()),
        );
        let brew = MockBrew {
            installed: vec![outdated("alpha"), outdated("delta")],
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &[], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "held alpha: brew could not describe it by name (FormulaUnavailableError: No available formula)"
            ),
            "{text}"
        );
        assert!(!text.contains("more detail"), "{text}");
        assert!(run_is_name_install(&lock_runs(&brew), "delta"), "{text}");
        assert!(summary(&text, "held", "1"), "{text}");
    }

    #[test]
    fn missing_dep_not_at_brew_current_holds_the_target() {
        let git = tap_git(&["alpha", "libx"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.2.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            deps: deps_of(&[("alpha", &["libx"])]),
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "alpha: dependency libx: brew would install 1.2.0, which is not the soaked cutoff; it installs once that change soaks; use `brew upgrade acme/tools/alpha` to bypass brewsoak."
            ),
            "{text}"
        );
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
        assert!(summary(&text, "held", "1"), "{text}");
        assert!(summary(&text, "upgraded", "0"), "{text}");
    }

    #[test]
    fn same_version_changed_file_says_the_change_must_soak() {
        let git = tap_git(&["alpha"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("alpha".to_string(), Ok(answer(ACME, "1.1.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "held alpha: brew's 1.1.0 formula changed since the soaked cutoff; it installs once the change soaks"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "alpha: brew's 1.1.0 formula changed since the soaked cutoff; it installs once the change soaks; use `brew upgrade acme/tools/alpha` to bypass brewsoak."
            ),
            "{text}"
        );
        assert!(!text.contains("#17"), "{text}");
        assert!(!text.contains("not the soaked cutoff"), "{text}");
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
    }

    #[test]
    fn same_version_with_a_revision_says_the_change_must_soak() {
        let git = tap_git(&["alpha"]);
        git.insert_blob(
            "tapcut",
            "Formula/alpha.rb",
            "class X < Formula\n  url \"https://example.com/alpha-1.0.tar.gz\"\n  sha256 \"midsha\"\n  revision 1\nend\n"
                .to_string(),
        );
        let mut by_name = BTreeMap::new();
        by_name.insert("alpha".to_string(), Ok(answer(ACME, "1.0_1", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            by_name,
            ..acme_brew()
        };
        let (_, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(
            text.contains(
                "held alpha: brew's 1.0_1 formula changed since the soaked cutoff; it installs once the change soaks"
            ),
            "{text}"
        );
    }

    #[test]
    fn dependency_with_an_unparseable_cutoff_says_not_the_soaked_cutoff() {
        let git = tap_git(&["alpha", "libx"]);
        git.insert_blob("tapcut", "Formula/libx.rb", "not a formula\n".to_string());
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.1.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            deps: deps_of(&[("alpha", &["libx"])]),
            by_name,
            ..acme_brew()
        };
        let (_, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(
            text.contains(
                "alpha: dependency libx: brew would install 1.1.0, which is not the soaked cutoff; it installs once that change soaks"
            ),
            "{text}"
        );
        assert!(!text.contains("changed since the soaked cutoff"), "{text}");
    }

    #[test]
    fn same_version_changed_dep_file_keeps_the_dependency_prefix() {
        let git = tap_git(&["alpha", "libx"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.1.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            deps: deps_of(&[("alpha", &["libx"])]),
            by_name,
            ..acme_brew()
        };
        let (_, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(
            text.contains(
                "alpha: dependency libx: brew's 1.1.0 formula changed since the soaked cutoff; it installs once the change soaks; use `brew upgrade acme/tools/alpha` to bypass brewsoak."
            ),
            "{text}"
        );
        assert!(!text.contains("#17"), "{text}");
    }

    #[test]
    fn different_version_says_it_installs_once_the_change_soaks() {
        let git = tap_git(&["alpha"]);
        let mut by_name = BTreeMap::new();
        by_name.insert(
            "alpha".to_string(),
            Ok(answer(ACME, "1.1.0_1", false, false)),
        );
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            by_name,
            ..acme_brew()
        };
        let (_, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(
            text.contains("brew would install 1.1.0_1, which is not the soaked cutoff"),
            "{text}"
        );
        assert!(
            text.contains("it installs once that change soaks"),
            "{text}"
        );
        assert!(!text.contains("#17"), "{text}");
    }

    #[test]
    fn outdated_installed_dep_not_at_cutoff_holds_the_target() {
        let git = tap_git(&["alpha", "libx"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.2.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha"), at_cutoff("libx")],
            deps: deps_of(&[("alpha", &["libx"])]),
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains("alpha: dependency libx: brew would install 1.2.0"),
            "{text}"
        );
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
    }

    #[test]
    fn installed_current_dep_is_left_alone_and_walked_through() {
        let git = tap_git(&["alpha", "libx", "liby"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.2.0", false, true)));
        by_name.insert("liby".to_string(), Ok(answer(ACME, "1.2.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha"), at_cutoff("libx")],
            deps: deps_of(&[("alpha", &["libx"]), ("libx", &["liby"])]),
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains("alpha: dependency liby: brew would install 1.2.0"),
            "{text}"
        );
        assert!(!text.contains("dependency libx"), "{text}");
    }

    #[test]
    fn installed_current_dep_passes_alone() {
        let git = tap_git(&["alpha", "libx"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.2.0", false, true)));
        let brew = MockBrew {
            installed: vec![outdated("alpha"), at_cutoff("libx")],
            deps: deps_of(&[("alpha", &["libx"])]),
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(!r.refused, "{text}");
        assert!(run_is_name_install(&lock_runs(&brew), "alpha"), "{text}");
        crate::cmd::test_support::assert_gate_precedes_install(&brew, "alpha");
        assert!(
            !run_is_name_install(&lock_runs(&brew), "libx"),
            "an installed dependency brew leaves alone is never installed: {text}"
        );
    }

    #[test]
    fn name_resolving_to_another_tap_holds_the_target() {
        let git = InMemoryGit::new();
        git.insert_blob(
            "tapcut",
            "Formula/cyclonedx-gomod.rb",
            formula_rb("cyclonedx-gomod", "1.1.0", "midsha"),
        );
        git.insert_blob(
            "taphead",
            "Formula/cyclonedx-gomod.rb",
            formula_rb("cyclonedx-gomod", "1.2.0", "newsha"),
        );
        let mut by_name = BTreeMap::new();
        by_name.insert(
            "cyclonedx-gomod".to_string(),
            Ok(answer(CORE, "1.2.0", true, false)),
        );
        let brew = MockBrew {
            installed: vec![formula_pkg_from(
                "cyclonedx-gomod",
                "cyclonedx/cyclonedx",
                formula_rb("cyclonedx-gomod", "1.0.0", "oldsha"),
            )],
            taps: vec![tapped(
                "cyclonedx/cyclonedx",
                Some("https://github.com/cyclonedx/homebrew-cyclonedx"),
            )],
            by_name,
            ..acme_brew()
        };
        let snaps = tap_snaps(&git, "cyclonedx/cyclonedx", Some("tapcut"), "taphead");
        git.insert_tree("tapcut", &["Formula/cyclonedx-gomod.rb"]);
        git.insert_tree("taphead", &["Formula/cyclonedx-gomod.rb"]);
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let cache = tempfile::tempdir().expect("cache");
        let tap = tempfile::tempdir().expect("tap");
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
        .expect("upgrade");
        let text = String::from_utf8(out).expect("utf8");
        assert!(r.refused, "{text}");
        assert!(
            text.contains("brew resolves the name to homebrew/core, not cyclonedx/cyclonedx"),
            "{text}"
        );
        assert!(
            text.contains(
                "use `brew upgrade cyclonedx/cyclonedx/cyclonedx-gomod` to bypass brewsoak."
            ),
            "{text}"
        );
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
    }

    #[test]
    fn held_target_takes_back_its_upgraded_count() {
        let git = tap_git(&["alpha"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("alpha".to_string(), Ok(answer(ACME, "1.2.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            by_name,
            ..acme_brew()
        };
        let (_, text) = run(&brew, &git, &[], &[]);
        assert!(summary(&text, "held", "1"), "{text}");
        assert!(summary(&text, "upgraded", "0"), "{text}");
    }

    #[test]
    fn dry_run_reports_the_same_hold() {
        let git = tap_git(&["alpha"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("alpha".to_string(), Ok(answer(ACME, "1.2.0", false, false)));
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &[], &["--dry-run"]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held alpha: brew would install 1.2.0, which is not the soaked cutoff"),
            "{text}"
        );
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
    }

    #[test]
    fn third_party_cask_target_is_gated_by_name() {
        let git = InMemoryGit::new();
        git.insert_blob("tapcut", "Casks/app.rb", cask_rb("app", "1.1.0"));
        git.insert_blob("taphead", "Casks/app.rb", cask_rb("app", "1.2.0"));
        git.insert_tree("tapcut", &["Casks/app.rb"]);
        git.insert_tree("taphead", &["Casks/app.rb"]);
        let ask = |at_cutoff: bool| {
            let mut by_name = BTreeMap::new();
            by_name.insert(
                "app".to_string(),
                Ok(answer(ACME, "1.2.0", at_cutoff, false)),
            );
            let brew = RecordBrew {
                inner: MockBrew {
                    by_name,
                    ..acme_brew()
                },
                tokens: Mutex::new(Vec::new()),
                fail_by_name: None,
            };
            let cfg = cfg24();
            let inv = inv_from(&brew.inner, &cfg);
            let tap = tempfile::tempdir().expect("tap");
            let mut out = Vec::new();
            let r = install(
                &crate::lock::RunLock::for_tests(),
                &brew,
                &git,
                &acme_snaps(),
                test_cache(),
                tap.path(),
                &inv,
                &cfg,
                &["acme/tools/app".to_string()],
                true,
                false,
                &[],
                &mut out,
            )
            .expect("install");
            (r, String::from_utf8(out).expect("utf8"), brew)
        };
        let (r, text, brew) = ask(false);
        assert!(r.refused, "{text}");
        let seen = brew.inner.by_name_queries.lock().expect("q").clone();
        assert_eq!(seen[0].kind, PkgKind::Cask);
        assert_eq!(seen[0].name, "app");
        assert!(
            text.contains("held app: brew would install 1.2.0, which is not the soaked cutoff"),
            "{text}"
        );
        assert!(
            text.contains("use `brew install acme/tools/app` to bypass brewsoak."),
            "{text}"
        );
        // Once the gate passes, the dependency list is asked by the bare token.
        let (_, _, brew) = ask(true);
        assert_eq!(brew.tokens.lock().expect("tokens").as_slice(), ["app"]);
    }

    #[test]
    fn changed_latest_cask_says_the_change_must_soak_for_either_spelling() {
        for spelling in [":latest", "\"latest\""] {
            let latest_rb = |url: &str| {
                format!("cask \"app\"\n  version {spelling}\n  sha256 :no_check\n  url \"{url}\"\n")
            };
            let git = InMemoryGit::new();
            git.insert_blob(
                "tapcut",
                "Casks/app.rb",
                latest_rb("https://example.com/a.zip"),
            );
            git.insert_blob(
                "taphead",
                "Casks/app.rb",
                latest_rb("https://example.com/b.zip"),
            );
            git.insert_tree("tapcut", &["Casks/app.rb"]);
            git.insert_tree("taphead", &["Casks/app.rb"]);
            let mut by_name = BTreeMap::new();
            by_name.insert("app".to_string(), Ok(answer(ACME, "latest", false, false)));
            let brew = RecordBrew {
                inner: MockBrew {
                    by_name,
                    ..acme_brew()
                },
                tokens: Mutex::new(Vec::new()),
                fail_by_name: None,
            };
            let cfg = cfg24();
            let inv = inv_from(&brew.inner, &cfg);
            let tap = tempfile::tempdir().expect("tap");
            let mut out = Vec::new();
            let r = install(
                &crate::lock::RunLock::for_tests(),
                &brew,
                &git,
                &acme_snaps(),
                test_cache(),
                tap.path(),
                &inv,
                &cfg,
                &["acme/tools/app".to_string()],
                true,
                false,
                &[],
                &mut out,
            )
            .expect("install");
            let text = String::from_utf8(out).expect("utf8");
            assert!(r.refused, "{spelling}: {text}");
            assert!(
                text.contains(
                    "held app: brew's latest cask changed since the soaked cutoff; it installs once the change soaks"
                ),
                "{spelling}: {text}"
            );
            assert!(
                !text.contains("not the soaked cutoff"),
                "{spelling}: {text}"
            );
        }
    }

    #[test]
    fn by_name_untrusted_tap_refusal_holds_with_the_trust_note() {
        let git = tap_git(&["alpha"]);
        let mut by_name = BTreeMap::new();
        by_name.insert(
            "alpha".to_string(),
            Err("Error: alpha: Refusing to load formula acme/tools/alpha from untrusted tap acme/tools.".to_string()),
        );
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &[], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains("brew does not trust tap acme/tools; run brew trust acme/tools"),
            "{text}"
        );
        assert!(summary(&text, "held", "1"), "{text}");
        assert!(summary(&text, "upgraded", "0"), "{text}");
        assert!(
            lock_runs(&brew)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("trust"))
        );
    }

    #[test]
    fn installed_dep_whose_by_name_call_fails_refuses_the_target() {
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
        let tap = tempfile::tempdir().unwrap();
        let mut deps = BTreeMap::new();
        deps.insert(
            "terraform".to_string(),
            vec!["acme/tools/widget".to_string()],
        );
        let brew = MockBrew {
            deps,
            installed: vec![formula_pkg_from(
                "widget",
                "acme/tools",
                formula_rb("widget", "2.0.0", "w1"),
            )],
            taps: vec![
                tapped(
                    "hashicorp/tap",
                    Some("https://github.com/hashicorp/homebrew-tap"),
                ),
                tapped("acme/tools", Some("https://github.com/acme/homebrew-tools")),
            ],
            ..MockBrew::new()
        };
        let cfg = cfg24();
        let inv = inv_from(&brew, &cfg);
        let brew = RecordBrew {
            inner: brew,
            tokens: Mutex::new(Vec::new()),
            fail_by_name: Some("widget"),
        };
        let mut snaps = tap_snaps(&git, "hashicorp/tap", Some("tapcut"), "taphead");
        snaps
            .held_taps
            .insert("acme/tools".into(), "fatal: boom".into());
        let cache = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let r = install(
            &crate::lock::RunLock::for_tests(),
            &brew,
            &git,
            &snaps,
            cache.path(),
            tap.path(),
            &inv,
            &cfg,
            &["hashicorp/tap/terraform".into()],
            false,
            false,
            &[],
            &mut out,
        )
        .unwrap();
        assert!(r.refused);
        assert!(
            lock_runs(&brew.inner)
                .iter()
                .chain(brew.inner.visible_runs.lock().unwrap().iter())
                .all(|a| a.first().map(String::as_str) != Some("install")),
            "no install ran"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "held terraform: dependency widget: brew could not describe it by name (Error: brew ruby crashed)"
            ),
            "{text}"
        );
        assert!(
            !text.contains("does not count the installed widget"),
            "{text}"
        );
    }

    #[test]
    fn whole_call_by_name_failure_on_a_dependency_holds_it_as_a_lookup_failure() {
        let git = tap_git(&["alpha", "delta", "libx"]);
        let brew = RecordBrew {
            inner: MockBrew {
                installed: vec![outdated("alpha"), outdated("delta")],
                deps: deps_of(&[("alpha", &["libx"])]),
                ..acme_brew()
            },
            tokens: Mutex::new(Vec::new()),
            fail_by_name: Some("libx"),
        };
        let (r, text) = run_on(&brew, &brew.inner, &git, &[], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "held alpha: dependency libx: brew could not describe it by name (Error: brew ruby crashed)"
            ),
            "{text}"
        );
        assert!(!text.contains("read its dependencies"), "{text}");
        assert!(
            run_is_name_install(&lock_runs(&brew.inner), "delta"),
            "{text}"
        );
        assert!(
            !run_is_name_install(&lock_runs(&brew.inner), "alpha"),
            "{text}"
        );
    }

    #[test]
    fn whole_call_by_name_failure_on_the_target_holds_it_without_a_dep() {
        let git = tap_git(&["alpha"]);
        let brew = RecordBrew {
            inner: MockBrew {
                installed: vec![outdated("alpha")],
                ..acme_brew()
            },
            tokens: Mutex::new(Vec::new()),
            fail_by_name: Some("alpha"),
        };
        let (r, text) = run_on(&brew, &brew.inner, &git, &[], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held alpha: brew could not describe it by name"),
            "{text}"
        );
    }

    #[test]
    fn installed_dep_brew_leaves_alone_is_demoted_to_a_check() {
        // libx is outdated, so this run would upgrade it, but brew already
        // has its latest version installed and would not touch it.
        let git = tap_git(&["alpha", "libx"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.2.0", false, true)));
        let brew = MockBrew {
            installed: vec![outdated("alpha"), outdated("libx")],
            deps: deps_of(&[("alpha", &["libx"])]),
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(!r.refused, "{text}");
        assert!(run_is_name_install(&lock_runs(&brew), "alpha"), "{text}");
        assert!(!run_is_name_install(&lock_runs(&brew), "libx"), "{text}");
    }

    #[test]
    fn deps_failure_on_a_dependency_holds_the_target_naming_it() {
        let git = tap_git(&["alpha", "libx"]);
        let mut deps_errors = BTreeMap::new();
        deps_errors.insert(
            "libx".to_string(),
            "Error: No available formula with the name \"libx\".".to_string(),
        );
        let brew = MockBrew {
            installed: vec![outdated("alpha")],
            deps: deps_of(&[("alpha", &["libx"])]),
            deps_errors,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "held alpha: dependency libx: brew could not read its dependencies (Error: No available formula with the name \"libx\".)"
            ),
            "{text}"
        );
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
        assert!(summary(&text, "held", "1"), "{text}");
    }

    #[test]
    fn untrusted_tap_refusal_on_a_checked_dependency_keeps_the_trust_note() {
        let git = tap_git(&["alpha", "libx"]);
        let mut by_name = BTreeMap::new();
        by_name.insert("libx".to_string(), Ok(answer(ACME, "1.2.0", false, true)));
        let mut deps_errors = BTreeMap::new();
        deps_errors.insert(
            "libx".to_string(),
            "Error: libx: Refusing to load formula acme/tools/libx from untrusted tap acme/tools."
                .to_string(),
        );
        let brew = MockBrew {
            installed: vec![outdated("alpha"), at_cutoff("libx")],
            deps: deps_of(&[("alpha", &["libx"])]),
            deps_errors,
            by_name,
            ..acme_brew()
        };
        let (r, text) = run(&brew, &git, &["alpha"], &[]);
        assert!(r.refused, "{text}");
        assert!(
            text.contains(
                "alpha: dependency libx: brew does not trust tap acme/tools; run brew trust acme/tools, or add it to NO_SOAK"
            ),
            "{text}"
        );
        assert!(summary(&text, "held", "1"), "{text}");
        assert!(
            lock_runs(&brew)
                .iter()
                .all(|a| a.first().map(String::as_str) != Some("trust"))
        );
        assert!(installs(&brew).is_empty(), "{:?}", installs(&brew));
    }
}

#[cfg(test)]
mod soak_closure_tests {
    use crate::brew::{ByName, InstalledPkg, MockBrew};
    use crate::cmd::test_support::{
        assert_soak_tap_commands, formula_pkg, formula_pkg_pinned, formula_rb, lock_runs,
        run_upgrade, soak_and_packer_world, soak_tap_at, soak_world, summary_has, tap_file,
    };
    use crate::git::InMemoryGit;
    use crate::origin::{OwnTap, SOAK_TAP};
    use crate::resolve::PkgKind;
    use crate::soaktap::NotReady;
    use crate::taps::TapInfo;
    use std::path::Path;

    fn strs(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    fn visible(brew: &MockBrew) -> Vec<Vec<String>> {
        brew.visible_runs.lock().unwrap().clone()
    }

    fn add_core(git: &InMemoryGit, names: &[&str]) {
        for name in names {
            let dir = &name[..1];
            git.insert_blob(
                "cutoffsha",
                &format!("Formula/{dir}/{name}.rb"),
                formula_rb(name, "1.1.0", "midsha"),
            );
            git.insert_blob(
                "headsha",
                &format!("Formula/{dir}/{name}.rb"),
                formula_rb(name, "1.2.0", "newsha"),
            );
        }
    }

    fn old(name: &str) -> InstalledPkg {
        formula_pkg(name, formula_rb(name, "1.0.0", "oldsha"))
    }

    fn pinned_old(name: &str) -> InstalledPkg {
        formula_pkg_pinned(name, formula_rb(name, "1.0.0", "oldsha"))
    }

    fn with_tap(pkg: InstalledPkg, own: OwnTap) -> InstalledPkg {
        InstalledPkg {
            own_tap: Some(own),
            ..pkg
        }
    }

    fn at_cutoff(name: &str) -> InstalledPkg {
        formula_pkg(name, formula_rb(name, "1.1.0", "midsha"))
    }

    fn answer(same_source: bool, version: &str, satisfied: bool) -> Result<ByName, String> {
        Ok(ByName {
            tap: "homebrew/core".into(),
            version: version.into(),
            same_source,
            installed_current: false,
            satisfied,
        })
    }

    /// `target` outdated with the dependency `dep`, both with cutoffs.
    fn world(tap: &Path, dep: InstalledPkg) -> (MockBrew, InMemoryGit) {
        let (mut brew, git) = soak_world(tap);
        brew.installed = vec![old("target"), dep];
        brew.deps.insert("target".into(), vec!["dep".into()]);
        add_core(&git, &["target", "dep", "leaf"]);
        (brew, git)
    }

    fn run(brew: &MockBrew, git: &InMemoryGit, tap: &Path, names: &[&str]) -> String {
        run_upgrade(
            brew,
            git,
            &crate::cmd::test_support::core_snaps(),
            tap,
            names,
            &[],
        )
        .1
    }

    #[test]
    fn missing_and_upgraded_dependencies_install_from_the_tap_before_the_target() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = soak_world(tap.path());
        brew.installed = vec![old("target"), old("olddep")];
        brew.deps
            .insert("target".into(), vec!["newdep".into(), "olddep".into()]);
        add_core(&git, &["target", "olddep", "newdep"]);
        run(&brew, &git, tap.path(), &["target"]);
        assert_eq!(
            visible(&brew)[1..],
            [
                strs(&["install", "--formula", "ericfitz/brewsoak/newdep"]),
                strs(&["upgrade", "--formula", "ericfitz/brewsoak/olddep"]),
                strs(&["upgrade", "--formula", "ericfitz/brewsoak/target"]),
            ]
        );
        for (_, token) in brew.deps_calls.lock().unwrap().iter() {
            assert!(token.starts_with("ericfitz/brewsoak/"), "{token}");
        }
        assert_soak_tap_commands(&brew, &["target", "olddep", "newdep"]);
    }

    #[test]
    fn satisfied_dependency_is_left_alone_and_walked_through() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = world(tap.path(), at_cutoff("dep"));
        brew.by_name
            .insert("dep".into(), answer(false, "1.2.0", true));
        brew.deps.insert("dep".into(), vec!["leaf".into()]);
        let text = run(&brew, &git, tap.path(), &["target"]);
        assert_eq!(
            visible(&brew)[1..],
            [
                strs(&["install", "--formula", "ericfitz/brewsoak/leaf"]),
                strs(&["upgrade", "--formula", "ericfitz/brewsoak/target"]),
            ],
            "{text}"
        );
    }

    #[test]
    fn unsatisfied_dependency_from_core_passes_when_brew_has_the_cutoff() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = world(tap.path(), pinned_old("dep"));
        brew.by_name
            .insert("dep".into(), answer(true, "1.1.0", false));
        let text = run(&brew, &git, tap.path(), &["target"]);
        assert!(!text.contains("held target"), "{text}");
        assert!(
            visible(&brew).contains(&strs(&["upgrade", "--formula", "ericfitz/brewsoak/target"])),
            "{text}"
        );
    }

    #[test]
    fn unsatisfied_dependency_brew_might_replace_holds_the_target() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = world(tap.path(), pinned_old("dep"));
        brew.by_name
            .insert("dep".into(), answer(false, "2.0", false));
        let text = run(&brew, &git, tap.path(), &["target"]);
        assert!(
            text.contains(
                "held target: dependency dep: brew would replace installed dep 1.0.0 with 2.0, which has not soaked; target installs once it has"
            ),
            "{text}"
        );
        assert!(visible(&brew).len() == 1, "{:?}", visible(&brew));
    }

    #[test]
    fn hold_text_names_the_keg_directory_version_not_the_install_record() {
        // The keg directory says 1.0.0_1; the receipt file parses to 1.0.0
        // (WouldReplace), or does not parse at all (CannotReplace).
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = world(
            tap.path(),
            InstalledPkg {
                keg_version: "1.0.0_1".into(),
                ..pinned_old("dep")
            },
        );
        brew.by_name
            .insert("dep".into(), answer(false, "2.0", false));
        let text = run(&brew, &git, tap.path(), &["target"]);
        assert!(
            text.contains("brew would replace installed dep 1.0.0_1 with 2.0,"),
            "{text}"
        );
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = world(
            tap.path(),
            InstalledPkg {
                keg_version: "1.0.0".into(),
                receipt_rb: "not a formula".into(),
                ..with_tap(pinned_old("dep"), OwnTap::Legacy)
            },
        );
        brew.by_name
            .insert("dep".into(), answer(false, "1.2.0", false));
        let text = run(&brew, &git, tap.path(), &["target"]);
        assert!(
            text.contains(
                "brew cannot replace installed dep 1.0.0 as a dependency; run brew upgrade dep first"
            ),
            "{text}"
        );
        assert!(!text.contains("installed dep ?"), "{text}");
    }

    #[test]
    fn soak_receipt_dependency_at_its_cutoff_gets_its_file_and_passes() {
        for kept in [true, false] {
            let tap = tempfile::tempdir().unwrap();
            let (mut brew, git) = world(tap.path(), with_tap(at_cutoff("dep"), OwnTap::Soak));
            brew.by_name
                .insert("dep".into(), answer(false, "1.2.0", false));
            if kept {
                brew.receipt_taps.insert(
                    (PkgKind::Formula, "dep".into(), "1.1.0".into()),
                    SOAK_TAP.into(),
                );
            }
            let text = run(&brew, &git, tap.path(), &["target"]);
            assert!(!text.contains("held target"), "{text}");
            assert!(
                visible(&brew).contains(&strs(&[
                    "upgrade",
                    "--formula",
                    "ericfitz/brewsoak/target"
                ])),
                "{text}"
            );
            // Its dependencies are listed through the file it now has.
            let calls = brew.deps_calls.lock().unwrap().clone();
            assert!(
                calls.contains(&(PkgKind::Formula, "ericfitz/brewsoak/dep".to_string())),
                "{calls:?}"
            );
            let file = tap_file(tap.path(), "Formula/dep.rb");
            assert_eq!(file.is_some(), kept, "kept={kept}");
        }
    }

    #[test]
    fn soak_receipt_dependency_with_a_differently_named_keg_keeps_its_file_only_for_a_matching_copy()
     {
        // brew named the keg `go1.1_2`, not the cutoff's `1.1.0`: the file the
        // dependency's cutoff wrote is kept when the keg's own copy has the
        // file's version, and put back otherwise.
        for (copy_version, kept) in [("1.1.0", true), ("1.0.0", false)] {
            let tap = tempfile::tempdir().unwrap();
            let (mut brew, git) = world(tap.path(), with_tap(at_cutoff("dep"), OwnTap::Soak));
            brew.by_name
                .insert("dep".into(), answer(false, "1.2.0", false));
            brew.receipt_taps.insert(
                (PkgKind::Formula, "dep".into(), "go1.1_2".into()),
                SOAK_TAP.into(),
            );
            brew.kegs.insert(
                ("dep".into(), "go1.1_2".into()),
                formula_rb("dep", copy_version, "midsha"),
            );
            let text = run(&brew, &git, tap.path(), &["target"]);
            assert!(!text.contains("held target"), "{text}");
            let file = tap_file(tap.path(), "Formula/dep.rb");
            assert_eq!(file.is_some(), kept, "copy {copy_version}: {text}");
        }
    }

    #[test]
    fn legacy_receipt_dependency_that_brew_cannot_replace_holds_the_target() {
        let want =
            "brew cannot replace installed dep 1.0.0 as a dependency; run brew upgrade dep first";
        // A legacy receipt, and a soak receipt at another version than the cutoff.
        for own in [OwnTap::Legacy, OwnTap::Soak] {
            let tap = tempfile::tempdir().unwrap();
            let (mut brew, git) = world(tap.path(), with_tap(pinned_old("dep"), own));
            brew.by_name
                .insert("dep".into(), answer(false, "1.2.0", false));
            let text = run(&brew, &git, tap.path(), &["target"]);
            assert!(text.contains(want), "{own:?}: {text}");
            assert!(!text.contains("has no file"), "{text}");
            assert!(tap_file(tap.path(), "Formula/dep.rb").is_none(), "{own:?}");
            assert!(visible(&brew).len() == 1, "{:?}", visible(&brew));
        }
    }

    #[test]
    fn legacy_receipt_dependency_that_is_satisfied_does_not_hold() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = world(tap.path(), with_tap(pinned_old("dep"), OwnTap::Legacy));
        brew.by_name
            .insert("dep".into(), answer(false, "1.2.0", true));
        let text = run(&brew, &git, tap.path(), &["target"]);
        assert!(!text.contains("held target"), "{text}");
        assert!(
            visible(&brew).contains(&strs(&["upgrade", "--formula", "ericfitz/brewsoak/target"])),
            "{text}"
        );
    }

    #[test]
    fn satisfied_dependency_is_never_listed_through_a_tap_that_is_not_ready() {
        let states = [
            Some(TapInfo::new(SOAK_TAP, Some("https://example.com/x"))),
            None, // local and untrusted, set below
        ];
        for state in states {
            let tap = tempfile::tempdir().unwrap();
            let (mut brew, git, snaps) = soak_and_packer_world(tap.path());
            brew.soak_tap = Some(state.unwrap_or_else(|| soak_tap_at(tap.path(), false)));
            add_core(&git, &["dep"]);
            brew.installed = vec![
                brew.installed.pop().unwrap(),
                with_tap(at_cutoff("dep"), OwnTap::Soak),
            ];
            brew.deps.insert("packer".into(), vec!["dep".into()]);
            brew.by_name
                .insert("dep".into(), answer(false, "1.2.0", true));
            // The file brew would load if the tap were ready.
            let file =
                crate::tap::sanitize_unofficial(formula_rb("dep", "1.1.0", "midsha").as_bytes());
            std::fs::create_dir_all(tap.path().join("Formula")).unwrap();
            std::fs::write(tap.path().join("Formula/dep.rb"), file).unwrap();
            let (_, text) = run_upgrade(
                &brew,
                &git,
                &snaps,
                tap.path(),
                &["hashicorp/tap/packer"],
                &[],
            );
            let calls = brew.deps_calls.lock().unwrap().clone();
            assert!(
                calls.contains(&(PkgKind::Formula, "dep".to_string())),
                "{text}"
            );
            assert!(
                calls.iter().all(|(_, t)| !t.contains("ericfitz/brewsoak/")),
                "{calls:?}"
            );
            assert!(
                lock_runs(&brew)
                    .iter()
                    .all(|a| a.iter().all(|x| !x.contains("ericfitz/brewsoak/"))),
                "{:?}",
                lock_runs(&brew)
            );
            assert!(
                visible(&brew).contains(&strs(&["install", "--formula", "packer"])),
                "{text}"
            );
        }
    }

    #[test]
    fn third_party_target_installs_its_core_dependency_from_the_tap() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = soak_and_packer_world(tap.path());
        add_core(&git, &["dep"]);
        brew.deps.insert("packer".into(), vec!["dep".into()]);
        run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert_eq!(
            visible(&brew)[1..],
            [
                strs(&["install", "--formula", "ericfitz/brewsoak/dep"]),
                strs(&["install", "--formula", "packer"]),
            ]
        );
        assert_soak_tap_commands(&brew, &["dep"]);
    }

    #[test]
    fn soaked_copy_that_brew_cannot_load_holds_the_target() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git) = soak_world(tap.path());
        add_core(&git, &["beta"]);
        brew.installed.push(old("beta"));
        brew.deps_errors.insert(
            "ericfitz/brewsoak/alpha".into(),
            "Error: alpha: boom\nmore".into(),
        );
        let (r, text) = run_upgrade(
            &brew,
            &git,
            &crate::cmd::test_support::core_snaps(),
            tap.path(),
            &[],
            &[],
        );
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held alpha: brew could not load its soaked copy (Error: alpha: boom)"),
            "{text}"
        );
        assert!(!text.contains("more\n"), "{text}");
        assert!(
            visible(&brew).contains(&strs(&["upgrade", "--formula", "ericfitz/brewsoak/beta"])),
            "{text}"
        );
        assert!(summary_has(&text, "held", "1"), "{text}");
        assert!(tap_file(tap.path(), "Formula/alpha.rb").is_none());
    }

    fn third_party_with_core_dep(
        tap: &Path,
    ) -> (MockBrew, InMemoryGit, crate::snapshot::Snapshots) {
        let (mut brew, git, snaps) = soak_and_packer_world(tap);
        add_core(&git, &["dep"]);
        brew.deps.insert("packer".into(), vec!["dep".into()]);
        (brew, git, snaps)
    }

    const REFUSAL: &str = "Error: Refusing to load formula ericfitz/brewsoak/dep from untrusted tap ericfitz/brewsoak.";

    #[test]
    fn untrusted_soak_tap_text_from_brew_maps_to_the_tap_not_ready_hold() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = third_party_with_core_dep(tap.path());
        brew.deps_errors
            .insert("ericfitz/brewsoak/dep".into(), REFUSAL.into());
        let (r, text) = run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held packer: brewsoak's tap is not ready"),
            "{text}"
        );
        assert!(text.contains(&NotReady::Untrusted.note()), "{text}");
        assert!(!text.contains("NO_SOAK"), "{text}");
    }

    #[test]
    fn untrusted_soak_tap_text_from_by_name_maps_to_the_tap_not_ready_hold() {
        // A dependency brew leaves alone is asked by name (the Check rule).
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = third_party_with_core_dep(tap.path());
        brew.installed.push(pinned_old("dep"));
        brew.by_name.insert("dep".into(), Err(REFUSAL.into()));
        let (r, text) = run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held packer: brewsoak's tap is not ready"),
            "{text}"
        );
        assert_eq!(
            text.matches(&NotReady::Untrusted.note()).count(),
            1,
            "{text}"
        );
        assert!(!text.contains("NO_SOAK"), "{text}");
        assert!(
            !visible(&brew)
                .iter()
                .any(|a| a.last().is_some_and(|l| l == "packer")),
            "{text}"
        );
    }

    fn remote_soak_tap(brew: &mut MockBrew, tap: &std::path::Path) {
        let mut entry = soak_tap_at(tap, true);
        entry.remote = Some("https://example.invalid/x".into());
        brew.soak_tap = Some(entry);
    }

    #[test]
    fn soak_tap_refusal_with_a_remote_tap_gives_the_remote_note() {
        let remote_note = NotReady::Remote("https://example.invalid/x".into()).note();
        // The target's own dependency lookup is refused.
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = soak_and_packer_world(tap.path());
        remote_soak_tap(&mut brew, tap.path());
        brew.deps_errors.insert(
            "packer".into(),
            "Error: Refusing to load formula ericfitz/brewsoak/x from untrusted tap ericfitz/brewsoak."
                .into(),
        );
        let (_, text) = run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert_eq!(text.matches(&remote_note).count(), 1, "{text}");
        assert!(!text.contains(&NotReady::Untrusted.note()), "{text}");
        // A dependency's lookup is refused.
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = third_party_with_core_dep(tap.path());
        remote_soak_tap(&mut brew, tap.path());
        brew.installed.push(pinned_old("dep"));
        brew.by_name.insert("dep".into(), Err(REFUSAL.into()));
        let (_, text) = run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert_eq!(text.matches(&remote_note).count(), 1, "{text}");
        assert!(!text.contains(&NotReady::Untrusted.note()), "{text}");
    }

    const MULTI_REFUSAL: &str = "Error: packer: Refusing to load formula hashicorp/tap/packer from untrusted tap hashicorp/tap.\nError: dep: Refusing to load formula ericfitz/brewsoak/dep from untrusted tap ericfitz/brewsoak.";

    #[test]
    fn soak_tap_refusal_after_another_taps_from_by_name_is_the_tap_not_ready_hold() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = third_party_with_core_dep(tap.path());
        brew.installed.push(pinned_old("dep"));
        brew.by_name.insert("dep".into(), Err(MULTI_REFUSAL.into()));
        let (r, text) = run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held packer: brewsoak's tap is not ready"),
            "{text}"
        );
        assert!(!text.contains("NO_SOAK"), "{text}");
    }

    #[test]
    fn soak_tap_refusal_after_another_taps_from_a_third_party_install_is_the_tap_not_ready_hold() {
        let tap = tempfile::tempdir().unwrap();
        let (mut brew, git, snaps) = third_party_with_core_dep(tap.path());
        brew.next_status = 1;
        brew.next_stdout = MULTI_REFUSAL.as_bytes().to_vec();
        let (r, text) = run_upgrade(
            &brew,
            &git,
            &snaps,
            tap.path(),
            &["hashicorp/tap/packer"],
            &[],
        );
        assert!(r.refused, "{text}");
        assert!(
            text.contains("held packer: brewsoak's tap is not ready"),
            "{text}"
        );
        assert!(!text.contains("NO_SOAK"), "{text}");
    }
}
