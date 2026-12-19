//! What a target's card says when its block is hovered: why it stands where
//! it does, what to do about it, and how far it is through what it changes.

use buckle_api::{
    FleetPlan, HostRolloutState, ModuleReport, ModuleState, RolloutHost, StepReport, StepState,
    TargetRun,
};
use chrono::{DateTime, Utc};

use super::areas::{Mark, changed_on};
use super::clusters;
use super::format::{count, millis};
use super::run::{
    current_step, elapsed_ms, module_has_problem, resource_module, run_finished, step_key,
};
use super::tone::{Tone, host_error_headline, host_error_tone};
use super::units;
use super::words::{column, summary};

/// One module of a target, as its card lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub mark: Mark,
    pub name: String,
    pub note: String,
    /// How long it took, or has been at it.
    pub time: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Card {
    /// Why the target stands where it does, most telling first.
    pub why: Vec<(Tone, String)>,
    /// The first thing to try, for a failure.
    pub fix: Option<String>,
    pub modules: Vec<Line>,
    /// Modules left out of `modules`.
    pub more: usize,
}

/// The most modules a card lists: those in question first, then in order.
const MAX_MODULES: usize = 6;

pub fn card(
    h: &RolloutHost,
    plan: Option<&FleetPlan>,
    run: Option<&TargetRun>,
    now: DateTime<Utc>,
) -> Card {
    let mut modules = match run {
        Some(run) => ran(run, now),
        None => plan.map(|p| planned(p, &units::key(h))).unwrap_or_default(),
    };
    let more = modules.len().saturating_sub(MAX_MODULES);
    if more > 0 {
        let settled = |l: &Line| matches!(l.mark, Mark::Done | Mark::Wait);
        let mut order: Vec<usize> = (0..modules.len()).collect();
        order.sort_by_key(|i| settled(&modules[*i]));
        order.truncate(MAX_MODULES);
        let mut at = 0;
        modules.retain(|_| {
            at += 1;
            order.contains(&(at - 1))
        });
    }
    Card {
        why: why(h),
        fix: h
            .error_detail
            .as_ref()
            .filter(|_| host_error_tone(h) == Tone::Danger)
            .and_then(|e| e.advice.first().cloned()),
        modules,
        more,
    }
}

fn why(h: &RolloutHost) -> Vec<(Tone, String)> {
    let mut out = Vec::new();
    let error = host_error_headline(h);
    // The headline may say already that the rollback failed.
    let said = error.as_ref().is_some_and(|e| e.contains("roll"));
    out.extend(error.map(|e| (host_error_tone(h), e)));
    if h.needs_attention {
        let text = if said {
            "It may be on a mix of revisions."
        } else {
            "Rolling it back failed too, so it may be on a mix of revisions."
        };
        out.push((Tone::Danger, text.into()));
    }
    let waits = clusters::waiting(h);
    if let Some(w) = &waits {
        let tone = if w.blocked() {
            Tone::Warn
        } else {
            Tone::Neutral
        };
        out.push((tone, w.describe()));
    }
    let started = !matches!(
        h.state,
        HostRolloutState::Pending
            | HostRolloutState::PlanPending
            | HostRolloutState::Planned
            | HostRolloutState::Held
    );
    if h.needs_approval && !started {
        out.push((Tone::Info, format!("Waits for {} to be approved.", h.phase)));
    }
    if !h.baseline_failing.is_empty() && !started {
        out.push((
            Tone::Warn,
            format!(
                "Already failing before this rollout: {}.",
                h.baseline_failing.join(", ")
            ),
        ));
    }
    if h.removal {
        out.push((
            Tone::Neutral,
            "Left the configuration: this removes it.".into(),
        ));
    }
    if units::settled(h) {
        out.push((
            Tone::Neutral,
            "Not planned: nothing it is given changed since it last applied.".into(),
        ));
    } else if units::unchanged(h) {
        out.push((Tone::Neutral, "Already as configured.".into()));
    } else if h.drifted_from.is_some() && !started {
        out.push((
            Tone::Warn,
            "Its plan changed since the rollout started.".into(),
        ));
    }
    if !h.earlier.is_empty() {
        out.push((
            Tone::Neutral,
            format!(
                "Attempt {}: planned again since it started.",
                h.earlier.len() + 1
            ),
        ));
    }
    if !h.waived_checks.is_empty() {
        out.push((
            Tone::Neutral,
            format!("Waived for this rollout: {}.", h.waived_checks.join(", ")),
        ));
    }
    out
}

/// The modules of a run that change something or stumbled.
fn ran(run: &TargetRun, now: DateTime<Utc>) -> Vec<Line> {
    let live = !run_finished(run.report.state);
    let mut out: Vec<Line> = run
        .report
        .modules
        .iter()
        .filter(|m| {
            !m.steps.is_empty()
                || !m.handlers.is_empty()
                || !matches!(m.state, ModuleState::Pending | ModuleState::Unchanged)
        })
        .map(|m| Line {
            mark: match m.state {
                ModuleState::Applied | ModuleState::Unchanged => Mark::Done,
                ModuleState::Running => Mark::Running,
                ModuleState::Failed | ModuleState::Unhealthy => Mark::Failed,
                ModuleState::Blocked | ModuleState::Indeterminate => Mark::Blocked,
                ModuleState::RolledBack => Mark::Back,
                ModuleState::Pending
                | ModuleState::Deferred
                | ModuleState::NotStarted
                | ModuleState::Skipped => Mark::Wait,
            },
            name: m.name.clone(),
            note: said(m, run.earlier.get(&m.name).copied()),
            time: elapsed_ms(
                m.duration_ms,
                m.started_at,
                m.finished_at,
                now,
                live && m.state == ModuleState::Running,
            )
            .map(millis),
        })
        .collect();
    let mut gone: Vec<(&str, Vec<StepState>)> = Vec::new();
    for r in &run.report.removals {
        let module = resource_module(&r.resource).unwrap_or(&r.resource);
        match gone.iter_mut().find(|(m, _)| *m == module) {
            Some((_, states)) => states.push(r.state),
            None => gone.push((module, vec![r.state])),
        }
    }
    for (module, states) in gone {
        if out.iter().any(|l| l.name == module) {
            continue;
        }
        let worst = [StepState::Failed, StepState::Blocked, StepState::Running]
            .into_iter()
            .find(|s| states.contains(s))
            .unwrap_or(states[0]);
        out.push(Line {
            mark: Mark::of(worst),
            name: module.to_owned(),
            note: count(states.len(), "removal", "removals"),
            time: None,
        });
    }
    out
}

/// How far a module is, in the step that says it.
fn said(m: &ModuleReport, attempt: Option<u32>) -> String {
    let steps: Vec<&StepReport> = m.steps.iter().chain(&m.handlers).collect();
    let at = |s: &StepReport| {
        let i = steps.iter().position(|x| x.id == s.id).unwrap_or(0);
        let name = column(&m.name, &s.kind, step_key(&s.kind, &s.id));
        let place = if steps.len() > 1 {
            format!("step {} of {}: ", i + 1, steps.len())
        } else {
            String::new()
        };
        format!("{place}{name}")
    };
    if let Some(s) = current_step(m) {
        return match &s.result {
            Some(result) => format!("{}, {result}", at(s)),
            None => at(s),
        };
    }
    if module_has_problem(m)
        && let Some(s) = steps
            .iter()
            .find(|s| matches!(s.state, StepState::Failed | StepState::Blocked))
    {
        return at(s);
    }
    match (m.state, attempt) {
        (_, Some(n)) => format!("applied by attempt {n}"),
        (ModuleState::Unhealthy, _) => "a health check failed".into(),
        (ModuleState::Blocked, _) => "blocked by what it needs".into(),
        (ModuleState::Skipped, _) => "skipped".into(),
        (ModuleState::NotStarted, _) => "not reached".into(),
        _ => changes(m.steps.len()),
    }
}

fn changes(n: usize) -> String {
    match n {
        0 => String::new(),
        n => count(n, "change", "changes"),
    }
}

/// What `target`'s plan changes, before it has a run.
fn planned(plan: &FleetPlan, target: &str) -> Vec<Line> {
    let on = |hosts: &[String]| hosts.iter().any(|h| h == target);
    let line = |name: &str, note: String| Line {
        mark: Mark::Wait,
        name: name.to_owned(),
        note,
        time: None,
    };
    let mut out: Vec<Line> = plan
        .modules
        .iter()
        .filter(|m| changed_on(m).any(|h| h == target))
        .map(|m| {
            let steps = m
                .steps
                .iter()
                .filter(|s| s.changed_hosts().any(|h| h == target))
                .count();
            // A stack's own plan is all it has: said by what it does.
            let own = units::stack_target(&m.module) == target;
            let note = if own {
                summary(&m.module, Some(m), &[], false, 0)
            } else {
                changes(steps)
            };
            line(&m.module, note)
        })
        .collect();
    let mut gone: Vec<(&str, usize)> = Vec::new();
    for r in plan.removals.iter().filter(|r| on(&r.hosts)) {
        match gone.iter_mut().find(|(m, _)| *m == r.value.module) {
            Some((_, n)) => *n += 1,
            None => gone.push((&r.value.module, 1)),
        }
    }
    for (module, n) in gone {
        let removed = count(n, "removal", "removals");
        match out.iter_mut().find(|l| l.name == module) {
            Some(l) if l.note.is_empty() => l.note = removed,
            Some(l) => l.note = format!("{}, {removed}", l.note),
            None => out.push(line(module, removed)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::run::tests::{module, report, step};
    use serde_json::json;

    fn host(more: serde_json::Value) -> RolloutHost {
        let mut v = json!({"host": "pi-1", "phase": "home", "wave": 1, "state": "planned",
            "updated_at": "2026-12-18T00:00:00Z"});
        v.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    }

    fn run(modules: Vec<ModuleReport>) -> TargetRun {
        TargetRun {
            target: "pi-1".into(),
            report: report(modules),
            earlier: Default::default(),
        }
    }

    #[test]
    fn a_card_says_why_a_target_stands_where_it_does() {
        for (what, more, says, fix) in [
            (
                "failed",
                json!({"state": "failed", "error_detail": {"kind": "user", "message": "no port", "advice": ["add one"]}}),
                "no port",
                Some("add one"),
            ),
            (
                "queued",
                json!({"waiting": {"kind": "limit", "reason": "nomad is on 1 of 1"}}),
                "nomad is on 1 of 1",
                None,
            ),
            (
                "gated",
                json!({"needs_approval": true}),
                "Waits for home to be approved.",
                None,
            ),
        ] {
            let c = card(&host(more), None, None, Utc::now());
            assert_eq!(c.why[0].1, says, "{what}");
            assert_eq!(c.fix.as_deref(), fix, "{what}");
        }
    }

    #[test]
    fn a_card_places_a_module_in_its_steps() {
        let c = card(
            &host(json!({"state": "applying"})),
            None,
            Some(&run(vec![
                module(
                    "common",
                    ModuleState::Applied,
                    vec![step("/a", StepState::Changed)],
                ),
                module(
                    "nomad",
                    ModuleState::Running,
                    vec![
                        step("/a", StepState::Changed),
                        step("/etc/nomad.hcl", StepState::Running),
                    ],
                ),
            ])),
            Utc::now(),
        );
        let said: Vec<(Mark, &str)> = c
            .modules
            .iter()
            .map(|l| (l.mark, l.note.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                (Mark::Done, "1 change"),
                (Mark::Running, "step 2 of 2: nomad.hcl")
            ]
        );
    }

    /// A long run keeps what is in question on its card.
    #[test]
    fn a_card_lists_the_modules_in_question_first() {
        let one = || vec![step("/a", StepState::Changed)];
        let mut modules: Vec<ModuleReport> = (0..9)
            .map(|i| module(&format!("m{i}"), ModuleState::Applied, one()))
            .collect();
        modules.push(module("bad", ModuleState::Failed, one()));
        let c = card(
            &host(json!({"state": "failed"})),
            None,
            Some(&run(modules)),
            Utc::now(),
        );
        assert_eq!(c.more, 4);
        assert_eq!(c.modules.last().unwrap().name, "bad");
    }
}
