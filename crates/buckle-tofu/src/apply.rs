//! Following an apply: OpenTofu's messages as progress of the plan's steps.

use crate::diagnostics::{Diagnostic, Hook, Line};
use crate::plan::{Action, TofuPlan};
use buckle_core::engine::{
    ApplyEvent, ModuleOutcome, ModuleStatus, StepOutcome, StepState, step_id,
};
use buckle_core::error::ErrorReport;
use buckle_core::plan::{ModulePlan, Step};
use buckle_core::secrets::redact::Redactor;
use chrono::{DateTime, Utc};
use std::collections::HashMap;

/// What a resource still has to go through.
struct Pending {
    /// The step's place in the plan.
    step: usize,
    address: String,
    /// `delete` and `create` for a replacement, in either order.
    actions: Vec<&'static str>,
}

/// Turns OpenTofu's messages into events of the steps they are about, and
/// ends with the module's outcome.
pub(crate) struct Tracker<'a> {
    plan: &'a ModulePlan,
    redactor: &'a Redactor,
    pending: Vec<Pending>,
    steps: Vec<StepOutcome>,
    errors: Vec<Diagnostic>,
    started: DateTime<Utc>,
}

impl<'a> Tracker<'a> {
    pub fn new(plan: &'a ModulePlan, tofu: &TofuPlan, redactor: &'a Redactor) -> Self {
        let places: HashMap<&str, usize> = plan
            .steps
            .iter()
            .enumerate()
            .filter(|(_, s)| s.planned.is_change())
            .map(|(i, s)| (s.resource.key.as_str(), i))
            .collect();
        let pending = tofu
            .resources()
            .filter_map(|r| {
                let step = *places.get(r.key().as_str())?;
                let actions: Vec<&str> = r
                    .change
                    .actions
                    .iter()
                    .filter_map(|a| match a {
                        Action::Create => Some("create"),
                        Action::Update => Some("update"),
                        Action::Delete => Some("delete"),
                        _ => None,
                    })
                    .collect();
                // A rename or an import passes without a message.
                (!actions.is_empty()).then(|| Pending {
                    step,
                    address: r.address.clone(),
                    actions,
                })
            })
            .collect();
        let steps = plan
            .steps
            .iter()
            .map(|s| {
                let state = if s.planned.is_change() {
                    StepState::Pending
                } else {
                    StepState::Unchanged
                };
                StepOutcome::planned(s, state)
            })
            .collect();
        Self {
            plan,
            redactor,
            pending,
            steps,
            errors: Vec::new(),
            started: Utc::now(),
        }
    }

    pub fn start(&self) -> ApplyEvent {
        ApplyEvent::ModuleStarted {
            module: self.plan.module.clone(),
        }
    }

    /// Takes in one line of `tofu apply -json`.
    pub fn line(&mut self, line: &str) -> Option<ApplyEvent> {
        let line = Line::parse(line)?;
        if let Some(diagnostic) = line.diagnostic.filter(Diagnostic::is_error) {
            self.errors.push(diagnostic);
            return None;
        }
        let hook = line.hook?;
        let at = self.pending.iter().position(|p| {
            p.address == hook.resource.addr
                && (hook.action.is_empty() || p.actions.contains(&hook.action.as_str()))
        })?;
        let index = self.pending[at].step;
        match line.kind.as_str() {
            "apply_start" => {
                if self.steps[index].state != StepState::Pending {
                    return None;
                }
                self.steps[index].state = StepState::Running;
                self.steps[index].started_at = Some(Utc::now());
                let (module, task_id, id, kind) = names(&self.plan.steps[index]);
                Some(ApplyEvent::StepStarted {
                    module,
                    task_id,
                    id,
                    kind,
                })
            }
            "apply_progress" | "provision_progress" => {
                let (module, task_id, id, kind) = names(&self.plan.steps[index]);
                Some(ApplyEvent::StepProgress {
                    module,
                    task_id,
                    id,
                    kind,
                    message: self.progress(&hook)?,
                })
            }
            "apply_complete" => {
                let pending = &mut self.pending[at];
                pending.actions.retain(|a| *a != hook.action);
                if !pending.actions.is_empty() {
                    return None;
                }
                self.pending.remove(at);
                Some(self.finish(index, StepState::Changed))
            }
            // The reason comes with the diagnostics, once every other
            // resource in flight is done.
            _ => None,
        }
    }

    fn progress(&self, hook: &Hook) -> Option<String> {
        let output = hook.output.trim();
        if !output.is_empty() {
            return Some(self.redactor.redact(output).into_inner());
        }
        let verb = match hook.action.as_str() {
            "create" => "creating",
            "update" => "updating",
            "delete" => "deleting",
            _ => return None,
        };
        Some(format!("{verb}, {:.0} s so far", hook.elapsed_seconds))
    }

    /// Ends a step, returning the event that says so.
    fn finish(&mut self, index: usize, state: StepState) -> ApplyEvent {
        let now = Utc::now();
        let outcome = &mut self.steps[index];
        let started = *outcome.started_at.get_or_insert(now);
        outcome.finished_at = Some(now);
        outcome.duration_ms = u64::try_from((now - started).num_milliseconds()).ok();
        outcome.state = state;
        outcome.result = Some("done".into());
        let (module, task_id, id, kind) = names(&self.plan.steps[index]);
        ApplyEvent::StepFinished {
            module,
            task_id,
            id,
            kind,
            changed: true,
            summary: "done".into(),
        }
    }

    /// Ends the module. `error` is why the command as a whole failed, when
    /// it did and no diagnostic says more.
    pub fn end(
        mut self,
        failed: Option<buckle_core::Error>,
    ) -> (Vec<ApplyEvent>, ModuleOutcome, Option<buckle_core::Error>) {
        let mut events = Vec::new();
        let error = failed.map(|fallback| match self.errors.first() {
            Some(d) => d.error(self.redactor),
            None => fallback,
        });
        for index in 0..self.steps.len() {
            let step = &self.plan.steps[index];
            let state = self.steps[index].state;
            let own = self
                .errors
                .iter()
                .find(|d| d.address.as_deref() == Some(address(&step.resource.key)));
            match (&error, state) {
                (Some(_), StepState::Pending) if own.is_none() => {
                    self.steps[index].state = StepState::NotRun;
                }
                (Some(error), StepState::Pending | StepState::Running) => {
                    let report = match own {
                        Some(d) => ErrorReport::of(&d.error(self.redactor)),
                        None => ErrorReport::of(error).context(
                            "It was under way when the apply ended, so it may be half done.",
                        ),
                    };
                    let _ = self.finish(index, StepState::Failed);
                    self.steps[index].result = None;
                    self.steps[index].error_detail = Some(report.clone());
                    let (module, task_id, id, kind) = names(&self.plan.steps[index]);
                    events.push(ApplyEvent::StepFailed {
                        module,
                        task_id,
                        id,
                        kind,
                        error: report.one_line(),
                        error_detail: Some(report),
                    });
                }
                // Imports, renames and outputs, which OpenTofu does not
                // announce.
                (None, StepState::Pending | StepState::Running) => {
                    events.push(self.finish(index, StepState::Changed));
                }
                _ => {}
            }
        }
        let changes = self
            .steps
            .iter()
            .filter(|s| s.state == StepState::Changed)
            .count();
        let status = match (&error, changes) {
            (Some(_), _) => ModuleStatus::Failed,
            (None, 0) => ModuleStatus::Unchanged,
            (None, _) => ModuleStatus::Applied,
        };
        events.push(ApplyEvent::ModuleFinished {
            module: self.plan.module.clone(),
            status,
        });
        let finished = Utc::now();
        let mut outcome = ModuleOutcome {
            changes,
            duration_ms: u64::try_from((finished - self.started).num_milliseconds()).unwrap_or(0),
            steps: self.steps,
            started_at: Some(self.started),
            finished_at: Some(finished),
            ..ModuleOutcome::new(&self.plan.module, status)
        };
        if let Some(e) = &error {
            outcome = outcome.with_error(ErrorReport::of(e));
        }
        (events, outcome, error)
    }
}

/// The address in a step's key, which may say more (`x (deposed 1a2b)`).
fn address(key: &str) -> &str {
    key.split(" (deposed ").next().unwrap_or(key)
}

fn names(step: &Step) -> (String, String, String, String) {
    (
        step.resource.module.clone(),
        step.task.id.clone(),
        step_id(&step.resource),
        step.resource.kind.clone(),
    )
}
