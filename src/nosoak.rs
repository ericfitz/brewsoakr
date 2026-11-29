//! The `NO_SOAK` list: packages and taps brewsoak hands straight to brew.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoSoakEntry {
    /// `wget`: that formula or cask from any origin.
    Name(String),
    /// `ericfitz/tap`: every package whose origin is that tap.
    Tap(String),
    /// `hashicorp/tap/terraform`: that package from that tap only.
    TapPkg { tap: String, name: String },
}

/// Parse one `NO_SOAK` entry. `Err` carries the reason, worded for a `-v` note.
/// Matching is case-insensitive, so entries are lowercased here.
pub fn parse_entry(raw: &str) -> Result<NoSoakEntry, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("NO_SOAK entry is empty; skipped".to_string());
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!(
            "NO_SOAK entry {raw:?} has an empty path segment; skipped"
        ));
    }
    let lower = raw.to_ascii_lowercase();
    match parts.len() {
        1 => Ok(NoSoakEntry::Name(lower)),
        2 => Ok(NoSoakEntry::Tap(lower)),
        3 => {
            let (tap, name) = lower.rsplit_once('/').expect("three segments");
            Ok(NoSoakEntry::TapPkg {
                tap: tap.to_string(),
                name: name.to_string(),
            })
        }
        _ => Err(format!(
            "NO_SOAK entry {raw:?} has more than two slashes; skipped"
        )),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoSoakList {
    entries: Vec<NoSoakEntry>,
}

impl NoSoakList {
    pub fn new(entries: Vec<NoSoakEntry>) -> Self {
        Self { entries }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `origin` is `user/repo` (core and cask included); `name` is the formula
    /// name or cask token. Both compare case-insensitively.
    pub fn matches(&self, origin: &str, name: &str) -> bool {
        let origin = origin.to_ascii_lowercase();
        let name = name.to_ascii_lowercase();
        self.entries.iter().any(|e| match e {
            NoSoakEntry::Name(n) => *n == name,
            NoSoakEntry::Tap(t) => *t == origin,
            NoSoakEntry::TapPkg { tap, name: n } => *tap == origin && *n == name,
        })
    }
}

use crate::Error;
use crate::brew::{Brew, TapMethod, TapQuery};
use crate::cmd::{max_status, merge_status};
use crate::flags::{dropped_note, filter_for_verb, is_dry_run};
use crate::origin;
use crate::quiet;
use crate::report::{Verb, nosoak_header, nosoak_header_running};
use crate::resolve::PkgKind;
use crate::section::Section;
use crate::tap::{is_kind_flag, is_stripped_flag};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;

/// One no-soak package handed to brew. `switch_tap`: the installed keg was
/// staged by brewsoak (receipt tap empty) and the origin is a third-party tap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub origin: String,
    pub name: String,
    pub switch_tap: bool,
    /// Known for an installed package; `None` for a name not installed yet.
    pub kind: Option<PkgKind>,
    /// Installed from the soak tap: goes to brew under its official tap.
    pub official: bool,
    /// The origin tap is tapped (core and cask always are). An untapped
    /// third-party origin cannot load its bare name, so it is held.
    pub tapped: bool,
}

/// `homebrew/core/<name>` (or `homebrew/cask/<name>` for a cask) when
/// `official`, else `brew_token`.
pub fn target_token(t: &Target) -> String {
    match (t.official, t.kind) {
        (true, Some(PkgKind::Formula)) => format!("{}/{}", origin::CORE, t.name),
        (true, Some(PkgKind::Cask)) => format!("{}/{}", origin::CASK, t.name),
        _ => brew_token(&t.origin, &t.name),
    }
}

/// The brew verb for a package brew knows under its official tap while it is
/// installed from the soak tap: `install` would be refused over that keg, so
/// it becomes `upgrade`; `reinstall` stays.
pub fn official_verb(brew_verb: &str) -> &'static str {
    if brew_verb == "reinstall" {
        "reinstall"
    } else {
        "upgrade"
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub status: Option<i32>,
    pub notes: Vec<String>,
    /// Targets handed to brew (the `no-soak N` count).
    pub count: usize,
    /// Cellar versions brew reported installing, for the staleness check.
    pub installed: BTreeMap<String, String>,
    /// Tap-switch targets brew replaced; their staged-keg origin record is stale.
    pub switched: Vec<Target>,
    /// Targets brew upgraded, installed or (dry run) listed as upgradable.
    pub upgraded: usize,
    /// Targets brew said were already installed and current.
    pub current: usize,
    /// Targets brew said nothing about.
    pub no_result: usize,
    /// A failed run whose brew refused brewsoak's own tap; the caller says
    /// why, from the tap's state.
    pub soak_tap_refused: bool,
    /// Third-party targets not handed to brew: it does not load them by their
    /// bare name from their tap (each has a note), so the run exits 1.
    pub held: usize,
    /// The notes of `notes` that explain a hold; the caller prints them
    /// under `Held:`.
    pub held_notes: Vec<String>,
}

impl StepResult {
    /// One target not handed to brew: counted, and its note kept apart.
    fn hold(&mut self, note: String) {
        self.held += 1;
        self.notes.push(note.clone());
        self.held_notes.push(note);
    }
}

/// The targets as `(kind flag, group)` runs: one unflagged group, or when
/// `split` a `--formula` group and a `--cask` group (kind unknown counts as
/// formula, as brew resolves a bare token).
fn kind_groups<'a>(
    targets: &[&'a Target],
    split: bool,
) -> Vec<(Option<&'static str>, Vec<&'a Target>)> {
    if targets.is_empty() {
        return Vec::new();
    }
    if !split {
        return vec![(None, targets.to_vec())];
    }
    let (casks, formulae): (Vec<&Target>, Vec<&Target>) =
        targets.iter().partition(|t| t.kind == Some(PkgKind::Cask));
    [(Some("--formula"), formulae), (Some("--cask"), casks)]
        .into_iter()
        .filter(|(_, g)| !g.is_empty())
        .collect()
}

pub fn brew_token(origin_tap: &str, name: &str) -> String {
    if origin::is_core_or_cask(origin_tap) {
        name.to_string()
    } else {
        format!("{origin_tap}/{name}")
    }
}

/// The token a true repair gives `brew reinstall` for a package that is not
/// third-party: its bare name, and only for a package whose origin is core or
/// cask. Any other state (an official package with another tap as its origin,
/// a non-official package from brewsoak's own tap) is unrecognized, so it has
/// no token and the caller holds it; a full `user/repo/name` never reaches brew.
pub fn repair_token(origin_tap: &str, name: &str) -> Option<String> {
    origin::is_core_or_cask(origin_tap).then(|| name.to_string())
}

/// Runs `brew update` under the `Updating Homebrew` header.
/// `None` when it succeeded, else brew's exit code.
pub fn brew_update(brew: &impl Brew, out: &mut impl Write) -> Result<Option<i32>, Error> {
    let mut updating = Section::new(&mut *out, "Updating Homebrew");
    updating.open()?;
    let update = brew.run_visible(&["update".to_string()], &mut updating)?;
    drop(updating);
    if update.status.success() {
        Ok(None)
    } else {
        Ok(Some(update.status.code().unwrap_or(1)))
    }
}

/// Spec "No-soak packages": one `brew update`, then one `brew <verb>` with
/// bare names for third-party targets brew loads from their origin (the rest
/// held); tap-switch targets go through `brew reinstall` on `upgrade`.
pub fn run_step(
    brew: &impl Brew,
    verb: &str,
    user_flags: &[String],
    targets: &[Target],
    out: &mut impl Write,
) -> Result<StepResult, Error> {
    run_step_after(brew, verb, user_flags, targets, false, out)
}

/// A failed no-soak run whose brew refused brewsoak's own untrusted tap
/// (a dependency of a no-soak package is anchored there): flag it, so the
/// caller says why, once. The failure itself is reported as for any other.
fn note_soak_tap_refusal(result: &mut StepResult, output: &std::process::Output) {
    if output.status.success() {
        return;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if !crate::taps::untrusted_taps(&text)
        .iter()
        .any(|tap| tap.eq_ignore_ascii_case(crate::origin::SOAK_TAP))
    {
        return;
    }
    result.soak_tap_refused = true;
}

/// The verb brew runs for `t` in the no-soak step: a tap-switch target runs
/// `reinstall` under `upgrade`, everything else the verb brewsoak was given.
fn run_verb_for<'a>(t: &Target, verb: &'a str) -> &'a str {
    if t.switch_tap && verb == "upgrade" {
        "reinstall"
    } else {
        verb
    }
}

/// A package brewsoak hands to brew by bare name after asking brew where the
/// name loads from: not core, not a cask, not brewsoak's own tap, and not
/// anchored to the soak tap (`official`: those keep their official tokens).
pub fn is_third_party(origin_tap: &str, official: bool) -> bool {
    !official && !origin::is_core_or_cask(origin_tap) && origin::own_tap(origin_tap).is_none()
}

/// One third-party package whose bare name brewsoak wants to hand to brew.
pub struct BareItem<'a> {
    pub origin: &'a str,
    pub name: &'a str,
    /// The installed kind, or `None` for a name that is not installed.
    pub kind: Option<PkgKind>,
    /// The brew verb that will run (`install`, `upgrade` or `reinstall`).
    pub verb: &'a str,
}

/// The note for a third-party target whose origin tap is not tapped: brew
/// cannot load its bare name, and the full token would make brew trust the tap.
fn untapped_hold_text(t: &Target, verb: &str) -> String {
    let (origin, name) = (&t.origin, &t.name);
    format!(
        "{name}: tap {origin} is not tapped; brewsoak will not pass {origin}/{name}, which would make brew trust it; run `brew tap {origin}` first, or `brew {verb} {origin}/{name}` to bypass brewsoak."
    )
}

/// The first line of brew's error text.
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

/// Why `item` is held, after `<prefix>: `: brew's answer for its bare name is
/// not the origin brewsoak means, and brewsoak never passes `<origin>/<name>`,
/// which makes brew trust the tap.
fn hold_text(item: &BareItem, answer: &Result<String, String>) -> String {
    let BareItem {
        origin, name, verb, ..
    } = item;
    let bypass = format!("brew {verb} {origin}/{name}");
    let refusal = |why: &str| {
        format!(
            "{name} {why}; brewsoak will not pass {origin}/{name}, which would make brew trust it; use `{bypass}` to bypass brewsoak."
        )
    };
    match answer {
        Ok(tap) => refusal(&format!(
            "does not load from {origin} by its bare name (brew loads it from {tap})"
        )),
        Err(text) => {
            if let Some(tap) = crate::taps::blocking_untrusted_tap(text) {
                format!(
                    "{name}: brew does not trust tap {tap}; brewsoak never trusts it for you; run `brew trust {tap}` or `{bypass}` yourself."
                )
            } else if crate::taps::ambiguous_formula(text) {
                refusal("matches formulae in several taps")
            } else {
                refusal(&format!(
                    "does not load from {origin} by its bare name (brew: {})",
                    first_line(text)
                ))
            }
        }
    }
}

/// For each item, the kind flag to hand brew its bare name with (`Ok`), or
/// the text of its hold (`Err`, to follow `<prefix>: `). One `resolve_taps`
/// call asks every item as its kind (a kind that is not known asks as a
/// formula, then only on an `Err` as a cask); the bare name goes to brew only
/// when brew's own loader for the verb loads it from the item's origin. A call
/// that fails as a whole with `Error::Brew` holds every item; any other error
/// is returned.
pub fn bare_decisions(
    brew: &impl Brew,
    items: &[BareItem],
) -> Result<Vec<Result<PkgKind, String>>, Error> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let methods = items
        .iter()
        .map(|i| {
            TapMethod::for_verb(i.verb)
                .ok_or_else(|| Error::Usage(format!("no-soak: unknown brew verb {:?}", i.verb)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let query = |i: usize, kind: PkgKind| TapQuery {
        kind,
        method: methods[i],
        name: items[i].name.to_string(),
    };
    let ask = |queries: &[TapQuery]| -> Result<Vec<Result<String, String>>, Error> {
        match brew.resolve_taps(queries) {
            Err(Error::Brew { message, .. }) => Ok(vec![Err(message); queries.len()]),
            Ok(mut answers) => {
                answers.resize(queries.len(), Err("brew gave no answer".to_string()));
                Ok(answers)
            }
            Err(e) => Err(e),
        }
    };
    let first: Vec<TapQuery> = items
        .iter()
        .enumerate()
        .map(|(n, i)| query(n, i.kind.unwrap_or(PkgKind::Formula)))
        .collect();
    let mut answers: Vec<(PkgKind, Result<String, String>)> = first
        .iter()
        .zip(ask(&first)?)
        .map(|(q, a)| (q.kind, a))
        .collect();
    // A name that is not installed may be a cask: only a formula answer that
    // is an Err asks the cask question, and a cask answer that is an Ok wins.
    let retry: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].kind.is_none() && answers[i].1.is_err())
        .collect();
    if !retry.is_empty() {
        let second: Vec<TapQuery> = retry.iter().map(|&i| query(i, PkgKind::Cask)).collect();
        for (&i, answer) in retry.iter().zip(ask(&second)?) {
            if answer.is_ok() {
                answers[i] = (PkgKind::Cask, answer);
            }
        }
    }
    Ok(items
        .iter()
        .zip(answers)
        .map(|(item, (kind, answer))| match &answer {
            Ok(tap) if tap.eq_ignore_ascii_case(item.origin) => Ok(kind),
            _ => Err(hold_text(item, &answer)),
        })
        .collect())
}

/// The kind flag `brew` takes for `kind`.
pub fn kind_flag_for(kind: PkgKind) -> &'static str {
    match kind {
        PkgKind::Formula => "--formula",
        PkgKind::Cask => "--cask",
    }
}

/// `run_step`, skipping its own update (and header) when `updated`.
pub fn run_step_after(
    brew: &impl Brew,
    verb: &str,
    user_flags: &[String],
    targets: &[Target],
    updated: bool,
    out: &mut impl Write,
) -> Result<StepResult, Error> {
    let verb_kind = Verb::parse(verb)
        .ok_or_else(|| Error::Usage(format!("no-soak: unknown brew verb {verb:?}")))?;
    let mut result = StepResult::default();
    if targets.is_empty() {
        return Ok(result);
    }
    // A third-party target whose kind is not known (not installed) takes the
    // kind the user typed (`--formula` or `--cask`), so brew is asked, and
    // runs, only that kind instead of guessing a formula first.
    let user_kind = crate::flags::kind_filter(user_flags)?;
    let seeded: Vec<Target> = targets
        .iter()
        .map(|t| Target {
            kind: t
                .kind
                .or(user_kind.filter(|_| is_third_party(&t.origin, t.official))),
            ..t.clone()
        })
        .collect();
    let targets: &[Target] = &seeded;
    result.count = targets.len();

    if !updated && let Some(code) = brew_update(brew, out)? {
        result.notes.push(format!(
            "no-soak: brew update failed (exit {code}); not {verb}d: {}",
            targets
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        result.status = Some(code);
        result.no_result = targets.len();
        return Ok(result);
    }

    // Brew's own loader for the verb that will run decides which tap a bare
    // name loads from. A third-party target goes by its bare name, with its
    // kind flag, only where that is its origin; otherwise it is held.
    let third_party: Vec<&Target> = targets
        .iter()
        .filter(|t| is_third_party(&t.origin, t.official) && t.tapped)
        .collect();
    let items: Vec<BareItem> = third_party
        .iter()
        .map(|t| BareItem {
            origin: &t.origin,
            name: &t.name,
            kind: t.kind,
            verb: run_verb_for(t, verb),
        })
        .collect();
    let mut bare: HashSet<(String, String, PkgKind)> = HashSet::new();
    let mut kept: Vec<Target> = Vec::new();
    let mut decisions = bare_decisions(brew, &items)?.into_iter();
    for t in targets {
        if !is_third_party(&t.origin, t.official) {
            kept.push(t.clone());
            continue;
        }
        if !t.tapped {
            result.hold(format!(
                "no-soak: {}",
                untapped_hold_text(t, run_verb_for(t, verb))
            ));
            continue;
        }
        match decisions.next() {
            Some(Ok(kind)) => {
                bare.insert((t.origin.to_ascii_lowercase(), t.name.clone(), kind));
                kept.push(Target {
                    kind: Some(kind),
                    ..t.clone()
                });
            }
            Some(Err(text)) => {
                result.hold(format!("no-soak: {text}"));
            }
            None => {
                result.hold(format!(
                    "no-soak: {}: brew gave no answer for its bare name; held.",
                    t.name
                ));
            }
        }
    }
    result.count = kept.len();
    if result.held > 0 {
        max_status(&mut result.status, 1);
    }
    let targets: &[Target] = &kept;
    let is_bare = |t: &Target| {
        t.kind
            .is_some_and(|k| bare.contains(&(t.origin.to_ascii_lowercase(), t.name.clone(), k)))
    };
    // Brew gets the bare name of a target the lookup cleared; every message
    // and verdict keeps the full token, which brew's own lines name.
    let arg_of = |t: &Target| {
        if is_bare(t) {
            t.name.clone()
        } else {
            target_token(t)
        }
    };
    let token_of = |t: &Target| target_token(t);
    // What the output calls a target: brew is given the bare name of a
    // cleared one, and AGENTS says to show bare names.
    let shown = |t: &Target| {
        if is_bare(t) {
            t.name.clone()
        } else {
            token_of(t)
        }
    };

    let flags: Vec<String> = user_flags
        .iter()
        .filter(|f| !is_stripped_flag(f))
        .cloned()
        .collect();
    let dry_run = is_dry_run(&flags);
    let ctx = quiet::RunContext {
        mode: quiet::RunMode::NoSoak,
        ..quiet::RunContext::default()
    };
    // What each brew run said and whether it exited 0, for the per-package verdicts.
    let mut runs: Vec<RunSaid> = Vec::new();
    // A target cleared by name goes in a group of its own, with its kind flag.
    let (cleared, rest): (Vec<&Target>, Vec<&Target>) = targets.iter().partition(|t| is_bare(t));
    let (switch_bare, plain_bare): (Vec<&Target>, Vec<&Target>) = cleared
        .into_iter()
        .partition(|t| t.switch_tap && verb == "upgrade");
    let (switch, plain): (Vec<&Target>, Vec<&Target>) = rest
        .iter()
        .copied()
        .partition(|t| t.switch_tap && verb == "upgrade");
    // brew refuses `install homebrew/core/<name>` over a keg from the soak
    // tap, so an anchored formula under `install` runs as `upgrade`.
    let (anchored, plain): (Vec<&Target>, Vec<&Target>) = plain
        .into_iter()
        .partition(|t| verb == "install" && t.official && t.kind == Some(PkgKind::Formula));

    // A formula and a cask can share a name, and a full token cannot tell
    // them apart (`brew upgrade vacuum` takes the formula). brew honours
    // `--formula` and `--cask` on upgrade, install, and reinstall, so when
    // both kinds are present each runs in its own flagged group.
    let split_kinds = rest.iter().any(|t| t.kind == Some(PkgKind::Formula))
        && rest.iter().any(|t| t.kind == Some(PkgKind::Cask));
    // Each split group carries the kind flag brewsoak adds, and brew rejects
    // two of them, so the user's own is dropped there.
    let no_kind_flags: Vec<String> = flags.iter().filter(|f| !is_kind_flag(f)).cloned().collect();
    let flags: Vec<String> = if split_kinds {
        no_kind_flags.clone()
    } else {
        flags
    };

    let plain_flags = filter_for_verb(verb, &flags);
    let bare_plain_flags = filter_for_verb(verb, &no_kind_flags);
    // `-g` is `--git` to install and `--greedy` to upgrade.
    let anchored_verb = official_verb(verb);
    // The header says what brew runs when that is not the verb brewsoak was
    // given: `brewsoak install` runs `brew upgrade` for an anchored formula.
    let header = if anchored.is_empty() || anchored_verb == verb {
        nosoak_header(verb_kind, dry_run)
    } else {
        let mut verbs = Vec::new();
        if !plain.is_empty() || !plain_bare.is_empty() {
            verbs.push(verb);
        }
        verbs.push(anchored_verb);
        nosoak_header_running(verb_kind, dry_run, &verbs)
    };
    let mut section = Section::new(&mut *out, header);
    let anchored_flags = filter_for_verb(anchored_verb, &crate::flags::without_greedy(&flags));
    for (run_verb, run_flags, run_targets) in [
        (verb, &plain_flags, &plain),
        (verb, &bare_plain_flags, &plain_bare),
        (anchored_verb, &anchored_flags, &anchored),
    ] {
        if !run_targets.is_empty()
            && let Some(note) = dropped_note(run_verb, &run_flags.dropped, "the no-soak run")
            && !result.notes.contains(&note)
        {
            result.notes.push(note);
        }
    }
    let plain_runs = kind_groups(&plain, split_kinds)
        .into_iter()
        .map(|(kind_flag, group)| (verb, &plain_flags, kind_flag, group))
        .chain(
            kind_groups(&plain_bare, true)
                .into_iter()
                .map(|(kind_flag, group)| (verb, &bare_plain_flags, kind_flag, group)),
        );
    let anchored_runs = kind_groups(&anchored, split_kinds)
        .into_iter()
        .map(|(kind_flag, group)| (anchored_verb, &anchored_flags, kind_flag, group));
    for (run_verb, run_flags, kind_flag, group) in plain_runs.chain(anchored_runs) {
        let mut args = vec![run_verb.to_string()];
        args.extend(run_flags.kept.iter().cloned());
        args.extend(kind_flag.map(str::to_string));
        args.extend(group.iter().map(|t| arg_of(t)));
        let output = brew.run_visible_in(&args, &mut section, &ctx)?;
        runs.push(RunSaid::new(&group, &output));
        note_soak_tap_refusal(&mut result, &output);
        result
            .installed
            .extend(quiet::installed_from_output(&output.stdout));
        merge_status(&mut result.status, output);
    }

    // brew install says "already installed" and leaves a staged keg alone;
    // reinstall replaces it, and the receipt then carries the real tap.
    // reinstall has no dry run, so a dry run must not reach it.
    let all_switch: Vec<&Target> = switch.iter().chain(&switch_bare).copied().collect();
    if dry_run && !all_switch.is_empty() {
        result.notes.push(format!(
            "no-soak: skipped moving staged kegs to their tap for a dry run: {}",
            all_switch
                .iter()
                .map(|t| shown(t))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // On upgrade `-g` is `--greedy`, but on reinstall the same letter is
    // `--git`: the switch must not see it.
    let switch_input = |flags: &[String]| {
        if verb == "upgrade" {
            crate::flags::without_greedy(flags)
        } else {
            flags.to_vec()
        }
    };
    let switch_flags = filter_for_verb("reinstall", &switch_input(&flags));
    let bare_switch_flags = filter_for_verb("reinstall", &switch_input(&no_kind_flags));
    if !dry_run
        && !all_switch.is_empty()
        && let Some(note) =
            dropped_note("reinstall", &switch_flags.dropped, "the no-soak tap switch")
    {
        result.notes.push(note);
    }
    let switch_groups = if dry_run {
        Vec::new()
    } else {
        kind_groups(&switch, split_kinds)
            .into_iter()
            .map(|(kind_flag, group)| (&switch_flags, kind_flag, group))
            .chain(
                kind_groups(&switch_bare, true)
                    .into_iter()
                    .map(|(kind_flag, group)| (&bare_switch_flags, kind_flag, group)),
            )
            .collect()
    };
    for (group_flags, kind_flag, switch) in switch_groups {
        let mut args = vec!["reinstall".to_string()];
        args.extend(group_flags.kept.iter().cloned());
        args.extend(kind_flag.map(str::to_string));
        args.extend(switch.iter().map(|t| arg_of(t)));
        for t in &switch {
            writeln!(
                section,
                "reinstalling {} (moving staged keg to its tap)",
                shown(t)
            )?;
        }
        // The "reinstalling X (moving ...)" line above is this package's line.
        let switch_ctx = quiet::RunContext {
            parent_announced: true,
            ..ctx.clone()
        };
        let output = brew.run_visible_in(&args, &mut section, &switch_ctx)?;
        runs.push(RunSaid::new(&switch, &output));
        note_soak_tap_refusal(&mut result, &output);
        // A Cellar line or a cask's success line proves that target's keg was
        // replaced even when the run as a whole failed. Without that proof,
        // success means exit 0 with no already-installed message for it.
        let installed = quiet::cellar_installed_from_output(&output.stdout);
        let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        let mut code = output.status.code().unwrap_or(1);
        let mut failed = Vec::new();
        let mut proven = Vec::new();
        for t in &switch {
            let name = t.name.to_ascii_lowercase();
            let said_installed = text
                .lines()
                .any(|l| crate::cmd::already_installed_line(l) && l.contains(&name));
            let replaced = installed.contains_key(&name)
                || text.lines().any(|l| cask_success_for(l, |w| w == name));
            if replaced && !said_installed {
                proven.push(*t);
            } else if code != 0 || said_installed {
                let cask = if t.kind == Some(PkgKind::Cask) {
                    " --cask"
                } else {
                    ""
                };
                result.notes.push(format!(
                    "{}: brew did not replace the staged keg; run brew uninstall{cask} {} then brew install{cask} {} (--ignore-dependencies will not help)",
                    t.name,
                    t.name,
                    token_of(t)
                ));
                code = code.max(1);
                failed.push(*t);
            }
        }
        // When the run failed as a whole, only proven kegs count as replaced;
        // the rest keep their records and the next run tries again.
        result.switched.extend(
            switch
                .iter()
                .filter(|t| proven.contains(t) || (code == 0 && !failed.contains(t)))
                .map(|t| (*t).clone()),
        );
        result.installed.extend(installed);
        max_status(&mut result.status, code);
    }

    // A dry run never reaches the staged-keg targets (reinstall has no dry
    // run); report them as the reinstall they would get.
    if dry_run {
        for t in &all_switch {
            writeln!(
                section,
                "would reinstall {} (moving staged keg to its tap)",
                shown(t)
            )?;
            result.upgraded += 1;
        }
    }
    for run in &runs {
        for t in &run.targets {
            match verdict(&run.said, &run.cellar, &token_of(t), dry_run, run.ok) {
                Verdict::Upgraded => result.upgraded += 1,
                Verdict::Current => result.current += 1,
                Verdict::NoResult => {
                    result.no_result += 1;
                    let why = if run.ok {
                        "no result from brew"
                    } else {
                        "brew failed"
                    };
                    writeln!(section, "{}\n  {why}; see the full log", shown(t))?;
                }
            }
        }
    }
    Ok(result)
}

/// One brew run of the section: the targets it was given, what it said, the
/// lowercase names of the kegs it poured, and whether it exited 0.
struct RunSaid<'a> {
    targets: Vec<&'a Target>,
    said: String,
    cellar: Vec<String>,
    ok: bool,
}

impl<'a> RunSaid<'a> {
    fn new(targets: &[&'a Target], output: &std::process::Output) -> Self {
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        let beer_lines: String = said
            .lines()
            .filter(|l| l.trim_start().starts_with('\u{1f37a}'))
            .flat_map(|l| [l, "\n"])
            .collect();
        let cellar = quiet::cellar_installed_from_output(beer_lines.as_bytes())
            .into_keys()
            .map(|k| k.to_ascii_lowercase())
            .collect();
        RunSaid {
            targets: targets.to_vec(),
            said,
            cellar,
            ok: output.status.success(),
        }
    }
}

enum Verdict {
    Upgraded,
    Current,
    NoResult,
}

/// brew's cask summary, `<badge>  <token> was successfully upgraded!` (or
/// `installed`; Homebrew's `Cask::Installer#summary`), when it names the
/// target. Casks pour no keg, so this line is their proof of a finished
/// install in a run that failed on another package. `l` is lowercase.
fn cask_success_for(l: &str, is_me: impl Fn(&str) -> bool) -> bool {
    let Some((head, tail)) = l.trim_end().split_once(" was successfully ") else {
        return false;
    };
    matches!(tail, "upgraded!" | "installed!") && head.split_whitespace().last().is_some_and(is_me)
}

/// What brew's output says about one target, matching its token or its last
/// `/` segment case-insensitively. An upgrade outranks an already-current
/// warning. `cellar` holds the lowercase names of the kegs brew poured. A bare
/// `name a -> b` line counts only on a dry run: in a real run it is brew's
/// plan, and the upgrade can still fail. When the run failed (`ok` false),
/// only a poured keg or a cask's `was successfully upgraded!` line proves an
/// upgrade: brew's plan and `==> Upgrading` lines come before the failure.
fn verdict(said: &str, cellar: &[String], token: &str, dry_run: bool, ok: bool) -> Verdict {
    let token = token.to_ascii_lowercase();
    let name = token.rsplit('/').next().unwrap_or(&token).to_string();
    let is_me = |w: &str| {
        let w = w.trim_matches(|c: char| c == '\'' || c == '"' || c == ',' || c == '.');
        w == token || w == name
    };
    if cellar.iter().any(|c| is_me(c)) {
        return Verdict::Upgraded;
    }
    let mut current = false;
    // Inside a `==> Would install|upgrade ...` target list (dry run).
    let mut in_would = false;
    for line in said.lines() {
        let l = line.to_ascii_lowercase();
        let l = l.trim_end();
        let first = l.split_whitespace().next().unwrap_or("");
        if let Some(rest) = l.strip_prefix("==> ") {
            in_would = dry_run && quiet::would_list_verb(&line["==> ".len()..]).is_some();
            let action = rest
                .strip_prefix("upgrading ")
                .or_else(|| rest.strip_prefix("installing "))
                .or_else(|| rest.strip_prefix("reinstalling "))
                .map(|r| r.strip_prefix("cask ").unwrap_or(r));
            if ok
                && let Some(r) = action
                && r.split_whitespace().next().is_some_and(is_me)
            {
                return Verdict::Upgraded;
            }
            if ok
                && let Some(file) = rest.strip_prefix("pouring ")
                && file.split("--").next().is_some_and(is_me)
            {
                return Verdict::Upgraded;
            }
        } else if l.trim().is_empty() {
            in_would = false;
        } else if cask_success_for(l, is_me)
            || (ok
                && !l.starts_with(' ')
                && is_me(first)
                && (in_would || (dry_run && l.contains(" -> "))))
        {
            return Verdict::Upgraded;
        } else if crate::cmd::already_installed_line(l) && l.split_whitespace().any(is_me) {
            current = true;
        }
    }
    if current {
        Verdict::Current
    } else {
        Verdict::NoResult
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_name_matches_any_origin() {
        let list = NoSoakList::new(vec![parse_entry("wget").unwrap()]);
        assert!(list.matches("homebrew/core", "wget"));
        assert!(list.matches("acme/tools", "WGET"));
        assert!(!list.matches("homebrew/core", "wget2"));
    }

    #[test]
    fn one_slash_is_a_whole_tap() {
        let list = NoSoakList::new(vec![parse_entry("EricFitz/Tap").unwrap()]);
        assert!(list.matches("ericfitz/tap", "brewsoak"));
        assert!(list.matches("ericfitz/tap", "anything"));
        assert!(!list.matches("homebrew/core", "brewsoak"));
    }

    #[test]
    fn two_slashes_is_one_package_from_one_tap() {
        let list = NoSoakList::new(vec![parse_entry("hashicorp/tap/terraform").unwrap()]);
        assert!(list.matches("hashicorp/tap", "terraform"));
        assert!(!list.matches("hashicorp/tap", "vault"));
        assert!(!list.matches("homebrew/core", "terraform"));
    }

    #[test]
    fn core_and_cask_are_valid_tap_entries() {
        let list = NoSoakList::new(vec![parse_entry("homebrew/cask").unwrap()]);
        assert!(list.matches("homebrew/cask", "firefox"));
        assert!(!list.matches("homebrew/core", "firefox"));
    }

    #[test]
    fn malformed_entries_are_rejected_with_a_reason() {
        for raw in ["", "  ", "a/b/c/d", "/tap", "tap/", "a//c", "a/b/"] {
            let err = parse_entry(raw).expect_err(raw);
            assert!(
                err.contains(&format!("{raw:?}")) || raw.trim().is_empty(),
                "{raw:?}: {err}"
            );
        }
    }

    #[test]
    fn empty_list_matches_nothing() {
        assert!(NoSoakList::default().is_empty());
        assert!(!NoSoakList::default().matches("homebrew/core", "wget"));
    }

    use crate::brew::MockBrew;
    use std::collections::VecDeque;

    fn t(origin: &str, name: &str) -> Target {
        Target {
            origin: origin.into(),
            name: name.into(),
            switch_tap: false,
            kind: None,
            official: false,
            tapped: true,
        }
    }

    /// `super::run_step`, for the tests that do not care how a third-party
    /// target reaches brew: brew's loader is scripted to answer each
    /// third-party target the tap it came from, as the formula (or, for a
    /// target of kind cask, the cask) it is, unless the test scripted it.
    fn run_step(
        brew: &MockBrew,
        verb: &str,
        user_flags: &[String],
        targets: &[Target],
        out: &mut impl Write,
    ) -> Result<StepResult, Error> {
        for t in targets
            .iter()
            .filter(|t| is_third_party(&t.origin, t.official))
        {
            let kind = t.kind.unwrap_or(PkgKind::Formula);
            if !brew.has_tap_answer(kind, &t.name) {
                brew.answer_tap(kind, &t.name, Ok(t.origin.clone()));
            }
        }
        super::run_step(brew, verb, user_flags, targets, out)
    }

    fn runs(brew: &MockBrew) -> Vec<Vec<String>> {
        brew.visible_runs.lock().unwrap().clone()
    }

    #[test]
    fn brew_token_is_bare_for_core_and_cask() {
        assert_eq!(brew_token("homebrew/core", "wget"), "wget");
        assert_eq!(brew_token("homebrew/cask", "firefox"), "firefox");
        assert_eq!(
            brew_token("ericfitz/tap", "brewsoak"),
            "ericfitz/tap/brewsoak"
        );
    }

    #[test]
    fn no_targets_runs_nothing() {
        let brew = MockBrew::new();
        let r = run_step(&brew, "upgrade", &[], &[], &mut Vec::new()).unwrap();
        assert_eq!(r, StepResult::default());
        assert!(runs(&brew).is_empty());
    }

    #[test]
    fn one_update_then_one_upgrade_with_bare_names_for_a_third_party_formula() {
        let brew = MockBrew::new();
        let mut out = Vec::new();
        let r = run_step(
            &brew,
            "upgrade",
            &["--verbose".into()],
            &[t("ericfitz/tap", "brewsoak"), t("homebrew/core", "wget")],
            &mut out,
        )
        .unwrap();
        let got = runs(&brew);
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0], vec!["update".to_string()]);
        assert_eq!(got[1], vec!["upgrade", "--verbose", "wget"]);
        assert_eq!(
            got[2],
            vec!["upgrade", "--verbose", "--formula", "brewsoak"],
            "the third-party formula has its own flagged group"
        );
        assert_eq!(r.count, 2);
        assert_eq!(r.status, Some(0));
        assert!(r.notes.is_empty(), "{:?}", r.notes);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("Updating Homebrew\n")
        );
    }

    #[test]
    fn install_verb_uses_install_and_strips_subcommand_words_from_flags() {
        let brew = MockBrew::new();
        run_step(
            &brew,
            "install",
            &[
                "install".into(),
                "--cask".into(),
                "--ignore-dependencies".into(),
            ],
            &[t("homebrew/cask", "firefox")],
            &mut Vec::new(),
        )
        .unwrap();
        let got = runs(&brew);
        assert_eq!(got[1], vec!["install", "--cask", "firefox"]);
    }

    #[test]
    fn brew_update_returns_the_exit_code_on_failure() {
        let ok = MockBrew::new();
        let mut out = Vec::new();
        assert_eq!(brew_update(&ok, &mut out).unwrap(), None);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("Updating Homebrew")
        );
        let bad = MockBrew {
            next_status: 3,
            ..MockBrew::new()
        };
        assert_eq!(brew_update(&bad, &mut Vec::new()).unwrap(), Some(3));
        assert_eq!(runs(&bad), vec![vec!["update"]]);
    }

    #[test]
    fn run_step_after_an_update_runs_no_brew_update_and_prints_no_header() {
        let brew = MockBrew::new();
        let mut out = Vec::new();
        let r = run_step_after(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget")],
            true,
            &mut out,
        )
        .unwrap();
        assert_eq!(runs(&brew), vec![vec!["upgrade", "wget"]]);
        assert!(
            !String::from_utf8(out)
                .unwrap()
                .contains("Updating Homebrew")
        );
        assert_eq!(r.status, Some(0));
    }

    #[test]
    fn tap_switch_targets_use_reinstall_in_a_separate_run() {
        let brew = MockBrew {
            next_outputs: std::sync::Mutex::new(VecDeque::from(vec![
                (0, Vec::new()),
                (0, Vec::new()),
                (
                    0,
                    b"\xf0\x9f\x8d\xba  /opt/homebrew/Cellar/vault/1.2.0: 5 files, 1MB\n".to_vec(),
                ),
            ])),
            ..MockBrew::new()
        };
        let targets = [
            t("homebrew/core", "wget"),
            Target {
                origin: "hashicorp/tap".into(),
                name: "vault".into(),
                switch_tap: true,
                kind: None,
                official: false,
                tapped: true,
            },
        ];
        let r = run_step(&brew, "upgrade", &[], &targets, &mut Vec::new()).unwrap();
        let got = runs(&brew);
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[1], vec!["upgrade", "wget"]);
        assert_eq!(got[2], vec!["reinstall", "--formula", "vault"]);
        // The kind brew was asked as is the kind it was run as.
        assert_eq!(
            r.switched,
            vec![Target {
                kind: Some(PkgKind::Formula),
                ..targets[1].clone()
            }]
        );
        assert_eq!(r.status, Some(0));
        assert_eq!(r.installed.get("vault").map(String::as_str), Some("1.2.0"));
        assert!(r.notes.is_empty(), "{:?}", r.notes);
        let ctx = brew.last_ctx.lock().unwrap().clone().unwrap();
        assert!(ctx.parent_announced, "the switch run has its own line");
    }

    #[test]
    fn switch_install_that_did_not_replace_keg_keeps_status_and_notes() {
        let brew = MockBrew {
            next_outputs: std::sync::Mutex::new(VecDeque::from(vec![
                (0, Vec::new()),
                (
                    1,
                    b"Warning: hashicorp/tap/vault 1.2.0 is already installed and up-to-date.\n"
                        .to_vec(),
                ),
            ])),
            ..MockBrew::new()
        };
        let targets = [Target {
            origin: "hashicorp/tap".into(),
            name: "vault".into(),
            switch_tap: true,
            kind: None,
            official: false,
            tapped: true,
        }];
        let r = run_step(&brew, "upgrade", &[], &targets, &mut Vec::new()).unwrap();
        assert_eq!(
            r.status,
            Some(1),
            "already-installed masking must not apply to the switch run"
        );
        assert!(
            r.notes.iter().any(|n| n.contains("did not replace")
                && n.contains("brew uninstall vault")
                && n.contains("brew install hashicorp/tap/vault")
                && n.contains("--ignore-dependencies will not help")
                && !n.contains("run brew reinstall")),
            "{:?}",
            r.notes
        );
        assert!(r.switched.is_empty(), "{:?}", r.switched);
    }

    #[test]
    fn switch_run_keeps_clusters_and_value_options_and_notes_what_it_dropped() {
        let brew = MockBrew::new();
        let flags = ["-vyx", "--appdir=/x", "--language=en", "--no-ask", "--foo"].map(String::from);
        let r = run_step(
            &brew,
            "upgrade",
            &flags,
            &switch_target("hashicorp/tap", "packer"),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            runs(&brew)[1],
            vec![
                "reinstall",
                "-vy",
                "--appdir=/x",
                "--language=en",
                "--no-ask",
                "--formula",
                "packer"
            ]
        );
        assert!(
            r.notes.iter().any(|n| n
                == "brew reinstall does not accept -x, --foo; dropped from the no-soak tap switch"),
            "{:?}",
            r.notes
        );
    }

    #[test]
    fn dry_run_skips_the_switch_with_a_note_and_never_claims_a_failure() {
        for flag in ["--dry-run", "-n"] {
            let brew = MockBrew::new();
            let r = run_step(
                &brew,
                "upgrade",
                &[flag.to_string()],
                &switch_target("hashicorp/tap", "packer"),
                &mut Vec::new(),
            )
            .unwrap();
            let got = runs(&brew);
            assert_eq!(got, vec![vec!["update".to_string()]], "{flag}: {got:?}");
            assert_eq!(r.status, None, "{flag}");
            assert!(
                r.notes.iter().any(|n| n.contains("dry run")
                    && n.ends_with(": packer")
                    && !n.contains("hashicorp/tap/packer")
                    && !n.contains("did not replace")),
                "{flag}: {:?}",
                r.notes
            );
        }
    }

    #[test]
    fn switch_line_per_package_and_flags_reinstall_rejects_are_dropped() {
        let brew = MockBrew::new();
        let mut out = Vec::new();
        let flags = [
            "--greedy".to_string(),
            "--fetch-HEAD".to_string(),
            "--overwrite".to_string(),
            "--no-quit".to_string(),
            "--some-future-flag".to_string(),
            "--verbose".to_string(),
        ];
        run_step(
            &brew,
            "upgrade",
            &flags,
            &switch_target("hashicorp/tap", "packer"),
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("reinstalling packer (moving staged keg to its tap)"),
            "{text}"
        );
        assert!(!text.contains("no-soak: brew"), "{text}");
        assert_eq!(
            runs(&brew)[1],
            vec!["reinstall", "--verbose", "--formula", "packer"]
        );
    }

    #[test]
    fn short_g_never_reaches_reinstall_but_plain_upgrade_keeps_greedy() {
        for (flag, want) in [("-g", vec![]), ("-vg", vec!["-v"])] {
            let brew = MockBrew::new();
            run_step(
                &brew,
                "upgrade",
                &[flag.to_string()],
                &switch_target("hashicorp/tap", "packer"),
                &mut Vec::new(),
            )
            .unwrap();
            let got = runs(&brew);
            let mut expect = vec!["reinstall".to_string()];
            expect.extend(want.iter().map(|s| s.to_string()));
            expect.extend(["--formula".into(), "packer".into()]);
            assert_eq!(got[1], expect, "`g` is --git to brew reinstall: {flag}");
        }
        for flag in ["-g", "--greedy"] {
            let brew = MockBrew::new();
            run_step(
                &brew,
                "upgrade",
                &[flag.to_string()],
                &[t("homebrew/cask", "foo")],
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(runs(&brew)[1], vec!["upgrade", flag, "foo"]);
        }
    }

    fn mock_with(outs: Vec<(i32, &[u8])>) -> MockBrew {
        MockBrew {
            next_outputs: std::sync::Mutex::new(
                outs.into_iter().map(|(c, o)| (c, o.to_vec())).collect(),
            ),
            ..MockBrew::new()
        }
    }

    #[test]
    fn classifies_upgraded_current_and_no_result() {
        let brew = mock_with(vec![
            (0, b""),
            (
                0,
                b"Warning: ericfitz/tap/brewsoak 1.5.2 already installed\n\
                  ==> Upgrading ericfitz/tap/agentbus\n  1.15.0 -> 1.16.0\n",
            ),
        ]);
        let targets = [
            t("ericfitz/tap", "agentbus"),
            t("ericfitz/tap", "brewsoak"),
            t("ericfitz/tap", "sqdist"),
        ];
        let mut out = Vec::new();
        let r = run_step(&brew, "upgrade", &[], &targets, &mut out).unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 1, 1));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "Updating Homebrew\nUpgrading no-soak packages (brew decides)\n  sqdist\n    no result from brew; see the full log\n"
        );
    }

    #[test]
    fn failed_run_does_not_count_a_planned_upgrade() {
        let brew = mock_with(vec![
            (0, b""),
            (1, b"==> Upgrading foo\n  1.0 -> 2.0\nError: boom\n"),
        ]);
        let mut out = Vec::new();
        let r = run_step(&brew, "upgrade", &[], &[t("acme/tap", "foo")], &mut out).unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 0, 1));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("foo\n    brew failed; see the full log\n"),
            "{text}"
        );
        assert!(!text.contains("no result from brew"), "{text}");
    }

    #[test]
    fn failed_run_counts_only_targets_with_a_cellar_line() {
        let brew = mock_with(vec![
            (0, b""),
            (
                1,
                b"==> Upgrading acme/tap/foo\n  1.0 -> 2.0\n\
                  \xf0\x9f\x8d\xba  /opt/homebrew/Cellar/foo/2.0: 10 files, 1MB\n\
                  ==> Upgrading acme/tap/bar\n  1.0 -> 2.0\nError: boom\n",
            ),
        ]);
        let targets = [t("acme/tap", "foo"), t("acme/tap", "bar")];
        let r = run_step(&brew, "upgrade", &[], &targets, &mut Vec::new()).unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 1));
    }

    #[test]
    fn failed_run_keeps_an_already_installed_target_current() {
        let brew = mock_with(vec![
            (0, b""),
            (
                1,
                b"Warning: acme/tap/foo 1.0 already installed\nError: boom\n",
            ),
        ]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("acme/tap", "foo")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 1, 0));
    }

    #[test]
    fn classifies_by_last_segment_and_ignores_case() {
        let brew = mock_with(vec![
            (0, b""),
            (
                0,
                b"==> Pouring AgentBus--1.16.0.arm64_sequoia.bottle.tar.gz\n",
            ),
        ]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("ericfitz/tap", "agentbus")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 0));
    }

    #[test]
    fn dry_run_list_counts_as_upgraded_and_header_says_would() {
        let brew = mock_with(vec![
            (0, b""),
            (0, b"==> Would upgrade 1 formula:\ncertifi 1 -> 2\n"),
        ]);
        let mut out = Vec::new();
        let r = run_step(
            &brew,
            "upgrade",
            &["--dry-run".to_string()],
            &[t("homebrew/core", "certifi"), t("homebrew/core", "other")],
            &mut out,
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 1));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("\nWould upgrade no-soak packages (brew decides)\n"),
            "{text}"
        );
    }

    #[test]
    fn runs_in_nosoak_mode() {
        let brew = MockBrew::new();
        run_step(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget")],
            &mut Vec::new(),
        )
        .unwrap();
        let ctx = brew.last_ctx.lock().unwrap().clone();
        assert_eq!(
            ctx,
            Some(quiet::RunContext {
                mode: quiet::RunMode::NoSoak,
                ..quiet::RunContext::default()
            })
        );
    }

    #[test]
    fn unknown_verb_is_rejected() {
        let brew = MockBrew::new();
        let err = run_step(
            &brew,
            "frobnicate",
            &[],
            &[t("homebrew/core", "wget")],
            &mut Vec::new(),
        )
        .expect_err("unknown verb");
        assert!(err.to_string().contains("frobnicate"), "{err}");
        assert!(runs(&brew).is_empty(), "no brew command may run");
    }

    #[test]
    fn dry_run_switch_target_is_reported_and_counted() {
        let brew = MockBrew::new();
        let mut out = Vec::new();
        let r = run_step(
            &brew,
            "upgrade",
            &["--dry-run".to_string()],
            &switch_target("hashicorp/tap", "packer"),
            &mut out,
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 0));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "Would upgrade no-soak packages (brew decides)\n  would reinstall packer (moving staged keg to its tap)\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn failed_update_counts_every_target_as_no_result() {
        let brew = mock_with(vec![(3, b"Error: no network\n")]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("ericfitz/tap", "a"), t("homebrew/core", "b")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 0, 2));
    }

    #[test]
    fn real_run_outdated_list_alone_is_not_an_upgrade() {
        let brew = mock_with(vec![
            (0, b""),
            (
                1,
                b"==> Upgrading 1 outdated package:\nfoo 1.0 -> 2.0\nError: boom\n",
            ),
        ]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "foo")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 0, 1));
    }

    const CASK_A_OK_FORMULA_B_FAILED: &[u8] = "\
==> Upgrading 2 outdated packages:\n\
cask-a 1.0 -> 2.0\n\
formula-b 1.0 -> 2.0\n\
==> Upgrading cask cask-a\n\
\u{1f37a}  cask-a was successfully upgraded!\n\
==> Upgrading formula-b\n\
Error: formula-b: boom\n"
        .as_bytes();

    #[test]
    fn failed_run_counts_a_cask_with_its_success_line() {
        let brew = mock_with(vec![(0, b""), (1, CASK_A_OK_FORMULA_B_FAILED)]);
        let mut out = Vec::new();
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[
                t("homebrew/cask", "cask-a"),
                t("homebrew/core", "formula-b"),
            ],
            &mut out,
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 1));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("formula-b\n    brew failed"), "{text}");
        assert!(!text.contains("cask-a\n    brew failed"), "{text}");
    }

    #[test]
    fn success_line_for_another_cask_does_not_count() {
        let brew = mock_with(vec![
            (0, b""),
            (
                1,
                "\u{1f37a}  cask-a was successfully upgraded!\nError: boom\n".as_bytes(),
            ),
        ]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/cask", "cask-ab")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 0, 1));
    }

    #[test]
    fn successful_cask_run_is_unchanged() {
        let brew = mock_with(vec![
            (0, b""),
            (
                0,
                "==> Upgrading cask cask-a\n\u{1f37a}  cask-a was successfully upgraded!\n"
                    .as_bytes(),
            ),
        ]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/cask", "cask-a")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 0));
    }

    #[test]
    fn cellar_path_in_an_error_line_is_not_an_upgrade() {
        let brew = mock_with(vec![
            (0, b""),
            (
                1,
                b"Error: Could not symlink /opt/homebrew/Cellar/foo/1.0/bin/foo\n",
            ),
        ]);
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "foo")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 0, 1));
    }

    #[test]
    fn install_verdicts_cover_real_and_dry_runs() {
        let brew = mock_with(vec![(0, b""), (0, b"==> Installing cowsay\n")]);
        let r = run_step(
            &brew,
            "install",
            &[],
            &[t("homebrew/core", "cowsay")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 0));
        let brew = mock_with(vec![
            (0, b""),
            (
                0,
                b"==> Would install 1 formula:\ncowsay 3.8.4\n==> Would install 1 dependency for cowsay:\nperl\n",
            ),
        ]);
        let r = run_step(
            &brew,
            "install",
            &["--dry-run".to_string()],
            &[t("homebrew/core", "cowsay"), t("homebrew/core", "perl")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            (r.upgraded, r.current, r.no_result),
            (1, 0, 1),
            "dependency list is not a target verdict"
        );
    }

    #[test]
    fn output_nests_under_the_header_as_designed() {
        let mut f = quiet::Filter::new();
        f.start_run(&quiet::RunContext {
            mode: quiet::RunMode::NoSoak,
            ..quiet::RunContext::default()
        });
        let mut out = Vec::new();
        {
            let mut s = Section::new(&mut out, nosoak_header(Verb::Upgrade, false));
            for l in [
                "Warning: ericfitz/tap/brewsoak 1.5.2 already installed",
                "==> Upgrading ericfitz/tap/agentbus",
                "  1.15.0 -> 1.16.0",
                "==> Pouring agentbus--1.16.0.arm64_sequoia.bottle.tar.gz",
                "==> Upgrading foo",
            ] {
                if let Some(o) = f.line(l) {
                    writeln!(s, "{o}").unwrap();
                }
            }
            if let Some(o) = f.finish_run() {
                writeln!(s, "{o}").unwrap();
            }
        }
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Upgrading no-soak packages (brew decides)\n  ericfitz/tap/brewsoak 1.5.2\n    Already up-to-date.\n  upgrading ericfitz/tap/agentbus 1.15.0 -> 1.16.0\n    installing agentbus 1.16.0\n  upgrading foo\n"
        );
    }

    fn typed(origin: &str, name: &str, kind: PkgKind) -> Target {
        Target {
            kind: Some(kind),
            ..t(origin, name)
        }
    }

    #[test]
    fn same_name_formula_and_cask_run_in_separate_kind_groups() {
        let brew = MockBrew::new();
        let targets = [
            typed("homebrew/core", "vacuum", PkgKind::Formula),
            typed("homebrew/cask", "vacuum", PkgKind::Cask),
        ];
        run_step(&brew, "upgrade", &[], &targets, &mut Vec::new()).unwrap();
        let got = runs(&brew);
        assert_eq!(got.len(), 3, "one update, one run per kind: {got:?}");
        assert_eq!(got[0], vec!["update"]);
        assert_eq!(got[1], vec!["upgrade", "--formula", "vacuum"]);
        assert_eq!(got[2], vec!["upgrade", "--cask", "vacuum"]);
    }

    fn strs(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_soak_split_groups_drop_the_users_kind_flags() {
        let flags = vec![
            "--cask".to_string(),
            "--casks".to_string(),
            "--verbose".to_string(),
        ];
        // upgrade: a formula group and a cask group, plus a tap switch of each kind.
        let brew = MockBrew::new();
        let switch = |name: &str, kind| Target {
            switch_tap: true,
            ..typed("hashicorp/tap", name, kind)
        };
        let targets = [
            typed("homebrew/core", "vacuum", PkgKind::Formula),
            typed("homebrew/cask", "vacuum", PkgKind::Cask),
            switch("vault", PkgKind::Formula),
            switch("vaultc", PkgKind::Cask),
        ];
        run_step(&brew, "upgrade", &flags, &targets, &mut Vec::new()).unwrap();
        let got = runs(&brew);
        assert!(
            got.contains(&strs(&["upgrade", "--verbose", "--formula", "vacuum"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["upgrade", "--verbose", "--cask", "vacuum"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["reinstall", "--verbose", "--formula", "vault"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["reinstall", "--verbose", "--cask", "vaultc"])),
            "{got:?}"
        );
        // install: the anchored formula runs as upgrade, in its own kind group.
        let brew = MockBrew::new();
        let targets = [
            Target {
                official: true,
                tapped: true,
                ..typed("homebrew/core", "hello", PkgKind::Formula)
            },
            typed("homebrew/cask", "firefox", PkgKind::Cask),
        ];
        run_step(&brew, "install", &flags, &targets, &mut Vec::new()).unwrap();
        let got = runs(&brew);
        assert!(
            got.contains(&strs(&[
                "upgrade",
                "--verbose",
                "--formula",
                "homebrew/core/hello"
            ])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["install", "--verbose", "--cask", "firefox"])),
            "{got:?}"
        );
        // One kind: no kind flag of brewsoak's own, so the user's stays.
        let brew = MockBrew::new();
        let targets = [typed("homebrew/core", "wget", PkgKind::Formula)];
        run_step(&brew, "upgrade", &flags, &targets, &mut Vec::new()).unwrap();
        assert_eq!(
            runs(&brew)[1],
            vec!["upgrade", "--cask", "--casks", "--verbose", "wget"]
        );
    }

    #[test]
    fn header_names_the_brew_verbs_when_install_runs_upgrade_for_an_anchored_formula() {
        let header = |targets: &[Target], verb: &str| {
            let brew = MockBrew::new();
            let mut out = Vec::new();
            run_step(&brew, verb, &[], targets, &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            text.lines()
                .find(|l| l.contains("no-soak packages"))
                .unwrap_or_default()
                .to_string()
        };
        let anchored = Target {
            official: true,
            tapped: true,
            ..typed("homebrew/core", "hello", PkgKind::Formula)
        };
        let plain = typed("homebrew/core", "wget", PkgKind::Formula);
        assert_eq!(
            header(&[anchored.clone(), plain.clone()], "install"),
            "Installing no-soak packages (brew decides; runs brew install and brew upgrade)"
        );
        assert_eq!(
            header(std::slice::from_ref(&anchored), "install"),
            "Installing no-soak packages (brew decides; runs brew upgrade)"
        );
        // Nothing differs from the verb the user gave: the header is unchanged.
        assert_eq!(
            header(&[plain], "install"),
            "Installing no-soak packages (brew decides)"
        );
        assert_eq!(
            header(&[anchored], "upgrade"),
            "Upgrading no-soak packages (brew decides)"
        );
    }

    #[test]
    fn one_kind_keeps_the_single_unflagged_run() {
        let brew = MockBrew::new();
        let targets = [
            typed("homebrew/core", "wget", PkgKind::Formula),
            typed("homebrew/core", "curl", PkgKind::Formula),
        ];
        run_step(&brew, "upgrade", &[], &targets, &mut Vec::new()).unwrap();
        assert_eq!(runs(&brew)[1], vec!["upgrade", "wget", "curl"]);
    }

    #[test]
    fn switch_only_applies_to_upgrade() {
        let brew = MockBrew::new();
        let targets = [Target {
            origin: "hashicorp/tap".into(),
            name: "vault".into(),
            switch_tap: true,
            kind: None,
            official: false,
            tapped: true,
        }];
        run_step(&brew, "reinstall", &[], &targets, &mut Vec::new()).unwrap();
        assert_eq!(runs(&brew)[1], vec!["reinstall", "--formula", "vault"]);
    }

    #[test]
    fn failed_brew_update_fails_the_step_only() {
        let brew = MockBrew {
            next_outputs: std::sync::Mutex::new(VecDeque::from(vec![(
                3,
                b"Error: no network\n".to_vec(),
            )])),
            ..MockBrew::new()
        };
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("ericfitz/tap", "brewsoak"), t("homebrew/core", "wget")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(runs(&brew).len(), 1, "no upgrade after a failed update");
        assert_eq!(r.status, Some(3));
        assert_eq!(r.count, 2);
        assert!(
            r.notes
                .iter()
                .any(|n| n.contains("brew update failed (exit 3)") && n.contains("brewsoak, wget")),
            "{:?}",
            r.notes
        );
    }

    #[test]
    fn plain_run_already_installed_nonzero_is_success() {
        let brew = MockBrew {
            next_outputs: std::sync::Mutex::new(VecDeque::from(vec![
                (0, Vec::new()),
                (
                    1,
                    b"Warning: wget 1.0 is already installed and up-to-date.\n".to_vec(),
                ),
            ])),
            ..MockBrew::new()
        };
        let r = run_step(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget")],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(r.status, Some(0));
    }

    fn switch_target(origin: &str, name: &str) -> [Target; 1] {
        [Target {
            origin: origin.into(),
            name: name.into(),
            switch_tap: true,
            kind: None,
            official: false,
            tapped: true,
        }]
    }

    fn switch_with(out: (i32, &[u8]), targets: &[Target]) -> StepResult {
        let brew = MockBrew {
            next_outputs: std::sync::Mutex::new(VecDeque::from(vec![
                (0, Vec::new()),
                (out.0, out.1.to_vec()),
            ])),
            ..MockBrew::new()
        };
        run_step(&brew, "upgrade", &[], targets, &mut Vec::new()).unwrap()
    }

    #[test]
    fn switch_exit_zero_already_installed_is_not_a_replacement() {
        let r = switch_with(
            (
                0,
                b"Warning: vault 1.2.0 is already installed and up-to-date.\n",
            ),
            &switch_target("hashicorp/tap", "vault"),
        );
        assert_eq!(r.status, Some(1));
        assert!(r.switched.is_empty());
        assert!(
            r.notes.iter().any(|n| n.contains("did not replace")),
            "{:?}",
            r.notes
        );
        assert!(r.installed.is_empty(), "{:?}", r.installed);
    }

    #[test]
    fn failed_tap_switch_is_not_an_upgrade() {
        let r = switch_with(
            (1, b"==> Reinstalling vault\nError: boom\n"),
            &switch_target("hashicorp/tap", "vault"),
        );
        assert_eq!((r.upgraded, r.current, r.no_result), (0, 0, 1));
        assert!(r.switched.is_empty());
    }

    #[test]
    fn failed_tap_switch_keeps_a_proven_cask_and_holds_the_rest() {
        let targets = [
            switch_target("acme/tap", "foo")[0].clone(),
            switch_target("acme/tap", "bar")[0].clone(),
        ];
        let r = switch_with(
            (
                1,
                b"==> Installing Cask foo\n\xf0\x9f\x8d\xba  foo was successfully installed!\nError: bar: boom\n",
            ),
            &targets,
        );
        assert_eq!((r.upgraded, r.current, r.no_result), (1, 0, 1));
        let switched: Vec<&str> = r.switched.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(switched, ["foo"]);
        assert!(
            r.notes.iter().all(|n| !n.starts_with("foo:")),
            "{:?}",
            r.notes
        );
        assert!(
            r.notes.iter().any(|n| n.starts_with("bar:")),
            "{:?}",
            r.notes
        );
    }

    #[test]
    fn cask_switch_success_is_replaced_and_already_installed_is_not() {
        let ok = switch_with(
            (0, b"==> Installing Cask foo\n"),
            &switch_target("acme/tap", "foo"),
        );
        assert_eq!(ok.status, Some(0));
        assert!(ok.notes.is_empty(), "{:?}", ok.notes);
        let stale = switch_with(
            (0, b"Warning: Cask 'foo' is already installed.\n"),
            &switch_target("acme/tap", "foo"),
        );
        assert_eq!(stale.status, Some(1));
        assert!(
            stale
                .notes
                .iter()
                .any(|n| n.contains("brew install acme/tap/foo")),
            "{:?}",
            stale.notes
        );
    }

    #[test]
    fn soak_tap_refusal_sets_the_flag_and_no_note() {
        let refusal = |tap: &str| {
            format!("Error: Refusing to load formula {tap}/hello from untrusted tap {tap}.\n")
                .into_bytes()
        };
        let brew = MockBrew {
            next_status: 1,
            next_stdout: refusal("ericfitz/brewsoak"),
            ..MockBrew::new()
        };
        let r = run_step_after(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget"), t("homebrew/core", "curl")],
            true,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(r.soak_tap_refused && r.notes.is_empty(), "{:?}", r.notes);
        assert_eq!(r.status, Some(1));

        // The soak tap's refusal is found after another tap's.
        let brew = MockBrew {
            next_status: 1,
            next_stdout: [refusal("hashicorp/tap"), refusal("ericfitz/brewsoak")].concat(),
            ..MockBrew::new()
        };
        let r = run_step_after(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget")],
            true,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(r.soak_tap_refused && r.notes.is_empty(), "{:?}", r.notes);

        // Another tap's refusal, or a success, adds nothing.
        let brew = MockBrew {
            next_status: 1,
            next_stdout: refusal("hashicorp/tap"),
            ..MockBrew::new()
        };
        let r = run_step_after(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget")],
            true,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!r.soak_tap_refused, "{:?}", r.notes);
        let brew = MockBrew {
            next_stdout: refusal("ericfitz/brewsoak"),
            ..MockBrew::new()
        };
        let r = run_step_after(
            &brew,
            "upgrade",
            &[],
            &[t("homebrew/core", "wget")],
            true,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!r.soak_tap_refused, "{:?}", r.notes);
    }

    #[test]
    fn official_target_goes_to_brew_under_its_official_tap() {
        let formula = Target {
            kind: Some(PkgKind::Formula),
            official: true,
            tapped: true,
            ..t("homebrew/core", "hello")
        };
        let cask = Target {
            kind: Some(PkgKind::Cask),
            official: true,
            tapped: true,
            ..t("homebrew/cask", "font-hack")
        };
        let core = Target {
            kind: Some(PkgKind::Formula),
            ..t("homebrew/core", "hello")
        };
        assert_eq!(target_token(&formula), "homebrew/core/hello");
        assert_eq!(target_token(&cask), "homebrew/cask/font-hack");
        assert_eq!(target_token(&core), "hello");
        for (target, want) in [
            (formula, "homebrew/core/hello"),
            (cask, "homebrew/cask/font-hack"),
            (core, "hello"),
        ] {
            let brew = MockBrew::new();
            run_step_after(&brew, "upgrade", &[], &[target], true, &mut Vec::new()).unwrap();
            assert_eq!(
                runs(&brew)[0],
                vec!["upgrade".to_string(), want.to_string()]
            );
        }
    }

    #[test]
    fn install_of_an_anchored_formula_runs_as_upgrade_in_its_own_group() {
        let anchored = Target {
            kind: Some(PkgKind::Formula),
            official: true,
            tapped: true,
            ..t("homebrew/core", "hello")
        };
        let plain = t("homebrew/core", "wget");
        let brew = MockBrew::new();
        run_step_after(
            &brew,
            "install",
            &[],
            &[anchored.clone(), plain.clone()],
            true,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            runs(&brew),
            vec![
                vec!["install".to_string(), "wget".to_string()],
                vec!["upgrade".to_string(), "homebrew/core/hello".to_string()],
            ]
        );
        // `-g` is `--git` for install: upgrade must not read it as greedy.
        let brew = MockBrew::new();
        run_step_after(
            &brew,
            "install",
            &["-g".to_string()],
            &[anchored],
            true,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            runs(&brew),
            vec![vec![
                "upgrade".to_string(),
                "homebrew/core/hello".to_string()
            ]]
        );
    }

    /// A `MockBrew` whose `resolve_taps` knows each `(kind, name, tap)`.
    fn answering(taps: &[(PkgKind, &str, &str)]) -> MockBrew {
        let brew = MockBrew::new();
        for (kind, name, tap) in taps {
            brew.answer_tap(*kind, name, Ok(tap.to_string()));
        }
        brew
    }

    fn asked(brew: &MockBrew) -> Vec<(PkgKind, TapMethod, String)> {
        brew.tap_queries
            .lock()
            .unwrap()
            .iter()
            .map(|q| (q.kind, q.method, q.name.clone()))
            .collect()
    }

    fn step(brew: &MockBrew, verb: &str, flags: &[&str], targets: &[Target]) -> StepResult {
        let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
        super::run_step(brew, verb, &flags, targets, &mut Vec::new()).unwrap()
    }

    fn brew_ran_a_target(brew: &MockBrew, name: &str) -> bool {
        runs(brew)
            .iter()
            .skip(1)
            .any(|r| r.iter().any(|a| a.ends_with(name)))
    }

    #[test]
    fn third_party_upgrade_runs_by_bare_name_with_its_kind_flag_after_the_update() {
        let brew = answering(&[
            (PkgKind::Formula, "terraform", "hashicorp/tap"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        let r = step(
            &brew,
            "upgrade",
            &["--verbose"],
            &[
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
                typed("acme/tap", "tool", PkgKind::Cask),
            ],
        );
        let got = runs(&brew);
        assert_eq!(got[0], strs(&["update"]));
        assert!(
            got.contains(&strs(&["upgrade", "--verbose", "--formula", "terraform"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["upgrade", "--verbose", "--cask", "tool"])),
            "{got:?}"
        );
        assert_eq!((r.count, r.held), (2, 0));
        assert_eq!(
            asked(&brew),
            vec![
                (
                    PkgKind::Formula,
                    TapMethod::Resolve,
                    "terraform".to_string()
                ),
                (PkgKind::Cask, TapMethod::Resolve, "tool".to_string()),
            ]
        );
        let events = brew.events.lock().unwrap().clone();
        let update = events.iter().position(|e| e == "visible update").unwrap();
        let ask = events
            .iter()
            .position(|e| e.starts_with("resolve_taps "))
            .unwrap();
        assert!(update < ask, "asked after the update: {events:?}");
    }

    #[test]
    fn third_party_install_asks_with_the_bottle_loader() {
        let brew = answering(&[
            (PkgKind::Formula, "terraform", "hashicorp/tap"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        step(
            &brew,
            "install",
            &[],
            &[
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
                typed("acme/tap", "tool", PkgKind::Cask),
            ],
        );
        let got = runs(&brew);
        assert!(
            got.contains(&strs(&["install", "--formula", "terraform"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["install", "--cask", "tool"])),
            "{got:?}"
        );
        assert!(
            asked(&brew)
                .iter()
                .all(|(_, method, _)| *method == TapMethod::Bottle)
        );
    }

    #[test]
    fn origin_is_compared_without_case() {
        let brew = answering(&[(PkgKind::Formula, "terraform", "hashicorp/tap")]);
        step(
            &brew,
            "upgrade",
            &[],
            &[typed("HashiCorp/Tap", "terraform", PkgKind::Formula)],
        );
        assert_eq!(runs(&brew)[1], strs(&["upgrade", "--formula", "terraform"]));
    }

    #[test]
    fn a_third_party_target_of_unknown_kind_is_asked_as_a_formula_then_only_on_err_as_a_cask() {
        let brew = answering(&[
            (PkgKind::Formula, "tool", "acme/tap"),
            (PkgKind::Cask, "app", "acme/tap"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        brew.answer_tap(
            PkgKind::Formula,
            "app",
            Err("No available formula with the name \"app\".".into()),
        );
        let r = step(
            &brew,
            "upgrade",
            &[],
            &[t("acme/tap", "tool"), t("acme/tap", "app")],
        );
        let got = runs(&brew);
        assert!(
            got.contains(&strs(&["upgrade", "--formula", "tool"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["upgrade", "--cask", "app"])),
            "{got:?}"
        );
        assert_eq!((r.count, r.held), (2, 0));
        assert_eq!(
            asked(&brew),
            vec![
                (PkgKind::Formula, TapMethod::Resolve, "tool".to_string()),
                (PkgKind::Formula, TapMethod::Resolve, "app".to_string()),
                (PkgKind::Cask, TapMethod::Resolve, "app".to_string()),
            ],
            "a cask question only for the formula answer that was an Err"
        );
    }

    #[test]
    fn a_users_cask_flag_gives_an_unknown_kind_and_only_the_cask_is_asked() {
        let brew = answering(&[
            (PkgKind::Formula, "tool", "acme/tap"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        let r = step(&brew, "install", &["--cask"], &[t("acme/tap", "tool")]);
        assert_eq!(runs(&brew)[1], strs(&["install", "--cask", "tool"]));
        assert_eq!((r.count, r.held), (1, 0));
        assert_eq!(
            asked(&brew),
            vec![(PkgKind::Cask, TapMethod::Bottle, "tool".to_string())]
        );
    }

    #[test]
    fn a_users_cask_flag_is_not_held_by_a_same_named_core_formula() {
        let brew = answering(&[
            (PkgKind::Formula, "tool", "homebrew/core"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        let r = step(&brew, "install", &["--cask"], &[t("acme/tap", "tool")]);
        assert_eq!(runs(&brew)[1], strs(&["install", "--cask", "tool"]));
        assert_eq!((r.count, r.held), (1, 0), "{:?}", r.notes);
    }

    #[test]
    fn a_users_formula_flag_gives_an_unknown_kind_and_only_the_formula_is_asked() {
        let brew = answering(&[
            (PkgKind::Formula, "tool", "acme/tap"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        let r = step(&brew, "install", &["--formula"], &[t("acme/tap", "tool")]);
        assert_eq!(runs(&brew)[1], strs(&["install", "--formula", "tool"]));
        assert_eq!((r.count, r.held), (1, 0));
        assert_eq!(
            asked(&brew),
            vec![(PkgKind::Formula, TapMethod::Bottle, "tool".to_string())]
        );
    }

    #[test]
    fn a_users_formula_flag_is_never_retried_as_a_cask() {
        let brew = answering(&[(PkgKind::Cask, "tool", "acme/tap")]);
        brew.answer_tap(
            PkgKind::Formula,
            "tool",
            Err("No available formula with the name \"tool\".".into()),
        );
        let r = step(&brew, "upgrade", &["--formula"], &[t("acme/tap", "tool")]);
        assert_eq!((r.count, r.held), (0, 1), "{:?}", r.notes);
        assert!(!brew_ran_a_target(&brew, "tool"), "{:?}", runs(&brew));
        assert_eq!(
            asked(&brew),
            vec![(PkgKind::Formula, TapMethod::Resolve, "tool".to_string())]
        );
    }

    #[test]
    fn both_kind_flags_for_a_no_soak_step_are_a_usage_error() {
        let brew = MockBrew::new();
        let flags = ["--formula".to_string(), "--cask".to_string()];
        let e = super::run_step(
            &brew,
            "install",
            &flags,
            &[t("acme/tap", "tool")],
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(e, Error::Usage(_)), "{e:?}");
        assert!(runs(&brew).is_empty());
    }

    #[test]
    fn a_repair_token_is_a_bare_name_for_core_and_cask_origins_only() {
        assert_eq!(
            repair_token("homebrew/core", "wget").as_deref(),
            Some("wget")
        );
        assert_eq!(
            repair_token("homebrew/cask", "firefox").as_deref(),
            Some("firefox")
        );
        // An official package with a third-party origin record, and a
        // non-official package whose origin is brewsoak's own tap.
        assert_eq!(repair_token("acme/tap", "tool"), None);
        assert_eq!(repair_token(origin::SOAK_TAP, "tool"), None);
    }

    #[test]
    fn an_installed_third_party_package_keeps_its_installed_kind_under_a_contrary_flag() {
        // The flag only seeds an unknown kind: an installed formula is asked
        // and run as a formula although the user typed --cask.
        let brew = answering(&[
            (PkgKind::Formula, "tool", "acme/tap"),
            (PkgKind::Cask, "tool", "acme/tap"),
        ]);
        let r = step(
            &brew,
            "upgrade",
            &["--cask"],
            &[typed("acme/tap", "tool", PkgKind::Formula)],
        );
        assert_eq!(runs(&brew)[1], strs(&["upgrade", "--formula", "tool"]));
        assert_eq!((r.count, r.held), (1, 0));
        assert_eq!(
            asked(&brew),
            vec![(PkgKind::Formula, TapMethod::Resolve, "tool".to_string())]
        );
    }

    #[test]
    fn the_users_kind_flag_is_dropped_where_a_bare_group_carries_its_own() {
        let brew = answering(&[(PkgKind::Formula, "terraform", "hashicorp/tap")]);
        step(
            &brew,
            "upgrade",
            &["--cask", "--verbose"],
            &[
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
                t("homebrew/core", "wget"),
            ],
        );
        let got = runs(&brew);
        assert!(
            got.contains(&strs(&["upgrade", "--verbose", "--formula", "terraform"])),
            "{got:?}"
        );
        assert!(
            got.contains(&strs(&["upgrade", "--cask", "--verbose", "wget"])),
            "the other group keeps the user's flag: {got:?}"
        );
    }

    #[test]
    fn core_cask_and_official_targets_are_not_asked_and_keep_their_tokens() {
        let brew = MockBrew::new();
        step(
            &brew,
            "upgrade",
            &[],
            &[
                t("homebrew/core", "wget"),
                Target {
                    official: true,
                    tapped: true,
                    ..typed("ericfitz/brewsoak", "hello", PkgKind::Formula)
                },
            ],
        );
        assert!(asked(&brew).is_empty());
        assert_eq!(
            runs(&brew)[1],
            strs(&["upgrade", "wget", "homebrew/core/hello"])
        );
    }

    #[test]
    fn a_tap_switch_target_reinstalls_by_bare_name_and_asks_with_the_resolve_loader() {
        let brew = answering(&[(PkgKind::Formula, "vault", "hashicorp/tap")]);
        let targets = [Target {
            switch_tap: true,
            ..typed("hashicorp/tap", "vault", PkgKind::Formula)
        }];
        let r = step(&brew, "upgrade", &[], &targets);
        assert_eq!(runs(&brew)[1], strs(&["reinstall", "--formula", "vault"]));
        assert_eq!(asked(&brew)[0].1, TapMethod::Resolve);
        assert_eq!(r.switched.len(), 1);
    }

    #[test]
    fn a_staged_keg_that_brew_loads_from_another_tap_is_held_not_moved() {
        // F6: a staged `cyclonedx-gomod` keg has no receipt tap, so brew's
        // resolver loads it from homebrew/core.
        let brew = answering(&[(PkgKind::Formula, "cyclonedx-gomod", "homebrew/core")]);
        let targets = [Target {
            switch_tap: true,
            ..t("acme/tap", "cyclonedx-gomod")
        }];
        let r = step(&brew, "upgrade", &[], &targets);
        assert!(
            !brew_ran_a_target(&brew, "cyclonedx-gomod"),
            "{:?}",
            runs(&brew)
        );
        assert_eq!((r.count, r.held), (0, 1));
        assert!(r.switched.is_empty());
        assert_eq!(r.status, Some(1));
        assert_eq!(
            r.notes,
            vec![
                "no-soak: cyclonedx-gomod does not load from acme/tap by its bare name (brew loads it from homebrew/core); brewsoak will not pass acme/tap/cyclonedx-gomod, which would make brew trust it; use `brew reinstall acme/tap/cyclonedx-gomod` to bypass brewsoak."
            ]
        );
    }

    #[test]
    fn an_unknown_verb_is_a_usage_error_not_a_resolve_question() {
        let brew = MockBrew::new();
        let item = BareItem {
            origin: "acme/tap",
            name: "x",
            kind: Some(PkgKind::Formula),
            verb: "bogus",
        };
        match bare_decisions(&brew, &[item]) {
            Err(Error::Usage(m)) => assert!(m.contains("bogus"), "{m}"),
            other => panic!("expected a usage error: {other:?}"),
        }
        assert!(asked(&brew).is_empty());
    }

    #[test]
    fn a_dropped_flag_is_noted_once_when_plain_and_bare_runs_both_drop_it() {
        let brew = answering(&[(PkgKind::Formula, "terraform", "hashicorp/tap")]);
        let r = step(
            &brew,
            "upgrade",
            &["--bogus-flag"],
            &[
                t("homebrew/core", "wget"),
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
            ],
        );
        let noted = r
            .notes
            .iter()
            .filter(|n| n.contains("does not accept --bogus-flag"))
            .count();
        assert_eq!(noted, 1, "{:?}", r.notes);
    }

    #[test]
    fn output_lines_show_the_bare_name_of_a_third_party_target() {
        let brew = answering(&[
            (PkgKind::Formula, "vault", "hashicorp/tap"),
            (PkgKind::Formula, "silent", "acme/tap"),
        ]);
        let targets = [
            Target {
                switch_tap: true,
                ..typed("hashicorp/tap", "vault", PkgKind::Formula)
            },
            typed("acme/tap", "silent", PkgKind::Formula),
        ];
        let mut out = Vec::new();
        super::run_step(&brew, "upgrade", &[], &targets, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("reinstalling vault (moving staged keg to its tap)"),
            "{text}"
        );
        assert!(text.contains("silent\n    no result"), "{text}");
        assert!(!text.contains("hashicorp/tap/vault"), "{text}");
        assert!(!text.contains("acme/tap/silent"), "{text}");
    }

    #[test]
    fn a_target_whose_tap_is_not_tapped_is_held_with_the_tap_it_needs() {
        let brew = MockBrew::new();
        let r = step(
            &brew,
            "install",
            &[],
            &[Target {
                tapped: false,
                ..typed("nobody/tap", "x", PkgKind::Formula)
            }],
        );
        assert!(asked(&brew).is_empty(), "no question for an untapped tap");
        assert!(!brew_ran_a_target(&brew, "x"), "{:?}", runs(&brew));
        assert_eq!((r.count, r.held, r.status), (0, 1, Some(1)));
        assert_eq!(
            r.notes,
            vec![
                "no-soak: x: tap nobody/tap is not tapped; brewsoak will not pass nobody/tap/x, which would make brew trust it; run `brew tap nobody/tap` first, or `brew install nobody/tap/x` to bypass brewsoak."
            ]
        );
    }

    #[test]
    fn a_name_brew_loads_from_another_tap_is_held_with_the_other_tap_note() {
        let brew = answering(&[
            (PkgKind::Formula, "terraform", "homebrew/core"),
            (PkgKind::Formula, "good", "acme/tap"),
        ]);
        let r = step(
            &brew,
            "upgrade",
            &[],
            &[
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
                typed("acme/tap", "good", PkgKind::Formula),
            ],
        );
        let got = runs(&brew);
        assert!(!brew_ran_a_target(&brew, "terraform"), "{got:?}");
        assert!(
            got.contains(&strs(&["upgrade", "--formula", "good"])),
            "{got:?}"
        );
        assert_eq!((r.count, r.held), (1, 1));
        assert_eq!(r.status, Some(1));
        assert_eq!(
            r.notes,
            vec![
                "no-soak: terraform does not load from hashicorp/tap by its bare name (brew loads it from homebrew/core); brewsoak will not pass hashicorp/tap/terraform, which would make brew trust it; use `brew upgrade hashicorp/tap/terraform` to bypass brewsoak."
            ]
        );
    }

    #[test]
    fn an_untrusted_tap_refusal_is_held_with_the_trust_note() {
        let brew = MockBrew::new();
        brew.answer_tap(PkgKind::Formula, "terraform", Err("Refusing to load formula hashicorp/tap/terraform from untrusted tap hashicorp/tap.".into()));
        let r = step(
            &brew,
            "upgrade",
            &[],
            &[typed("hashicorp/tap", "terraform", PkgKind::Formula)],
        );
        assert!(!brew_ran_a_target(&brew, "terraform"));
        assert_eq!((r.count, r.held, r.status), (0, 1, Some(1)));
        assert_eq!(
            r.notes,
            vec![
                "no-soak: terraform: brew does not trust tap hashicorp/tap; brewsoak never trusts it for you; run `brew trust hashicorp/tap` or `brew upgrade hashicorp/tap/terraform` yourself."
            ]
        );
    }

    #[test]
    fn an_ambiguous_name_is_held_with_the_ambiguity_note() {
        let brew = MockBrew::new();
        brew.answer_tap(
            PkgKind::Formula,
            "terraform",
            Err(
                "Formulae found in multiple taps: hashicorp/tap/terraform, acme/tap/terraform"
                    .into(),
            ),
        );
        let r = step(
            &brew,
            "install",
            &[],
            &[typed("hashicorp/tap", "terraform", PkgKind::Formula)],
        );
        assert!(!brew_ran_a_target(&brew, "terraform"));
        assert_eq!((r.count, r.held, r.status), (0, 1, Some(1)));
        assert_eq!(
            r.notes,
            vec![
                "no-soak: terraform matches formulae in several taps; brewsoak will not pass hashicorp/tap/terraform, which would make brew trust it; use `brew install hashicorp/tap/terraform` to bypass brewsoak."
            ]
        );
    }

    #[test]
    fn any_other_error_is_held_with_brews_first_line_and_unanswered_names_never_pass() {
        let brew = MockBrew::new();
        brew.answer_tap(
            PkgKind::Formula,
            "terraform",
            Err("No available formula with the name \"terraform\".".into()),
        );
        // The cask question is unconfigured ("no answer"): the formula error is
        // the one reported, and the target is held, never passed in full.
        let r = step(&brew, "upgrade", &[], &[t("hashicorp/tap", "terraform")]);
        let got = runs(&brew);
        assert!(!brew_ran_a_target(&brew, "terraform"), "{got:?}");
        assert_eq!((r.count, r.held, r.status), (0, 1, Some(1)));
        assert_eq!(
            r.notes,
            vec![
                "no-soak: terraform does not load from hashicorp/tap by its bare name (brew: No available formula with the name \"terraform\".); brewsoak will not pass hashicorp/tap/terraform, which would make brew trust it; use `brew upgrade hashicorp/tap/terraform` to bypass brewsoak."
            ]
        );
    }

    #[test]
    fn a_failed_lookup_holds_every_third_party_target_and_core_still_runs() {
        let brew = MockBrew {
            tap_of_error: Some("brew ruby exploded".into()),
            ..MockBrew::new()
        };
        let r = step(
            &brew,
            "upgrade",
            &[],
            &[
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
                typed("acme/tap", "tool", PkgKind::Cask),
                t("homebrew/core", "wget"),
            ],
        );
        let got = runs(&brew);
        assert_eq!(got[1], strs(&["upgrade", "wget"]));
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!((r.count, r.held, r.status), (1, 2, Some(1)));
        assert_eq!(r.notes.len(), 2);
        assert!(r.notes.iter().all(
            |n| n.contains("brew: brew ruby exploded") && n.contains("brewsoak will not pass")
        ));
    }

    #[test]
    fn a_dry_run_asks_too_and_holds_the_same_targets() {
        let brew = answering(&[
            (PkgKind::Formula, "terraform", "homebrew/core"),
            (PkgKind::Formula, "good", "acme/tap"),
        ]);
        let r = step(
            &brew,
            "upgrade",
            &["--dry-run"],
            &[
                typed("hashicorp/tap", "terraform", PkgKind::Formula),
                typed("acme/tap", "good", PkgKind::Formula),
            ],
        );
        let got = runs(&brew);
        assert!(
            got.contains(&strs(&["upgrade", "--dry-run", "--formula", "good"])),
            "{got:?}"
        );
        assert!(!brew_ran_a_target(&brew, "terraform"), "{got:?}");
        assert_eq!((r.count, r.held, r.status), (1, 1, Some(1)));
    }
}
