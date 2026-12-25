//! The steps of a camera check or setup as a UI shows them while it runs:
//! what happens now, what worked, what did not, and what to do next.
//!
//! A job keeps its steps in its registry entry and changes them as it goes;
//! each status poll returns a copy. Labels, details and hints are plain words
//! for the operator and never carry credentials.

use serde::Serialize;

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Ok,
    Warning,
    Failed,
    Skipped,
}

/// One step of a job.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct Step {
    /// Stable, for a UI to keep its rows (`onvif`, `rtsp_ports`…).
    pub id: &'static str,
    pub label: String,
    pub status: StepStatus,
    /// What it found or why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the operator can do about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// The steps of one job, in the order shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Steps(Vec<Step>);

impl Steps {
    /// Every step pending.
    pub fn new(plan: &[(&'static str, &str)]) -> Self {
        Self(
            plan.iter()
                .map(|(id, label)| Step {
                    id,
                    label: (*label).to_owned(),
                    status: StepStatus::Pending,
                    detail: None,
                    hint: None,
                })
                .collect(),
        )
    }

    fn step(&mut self, id: &str) -> Option<&mut Step> {
        self.0.iter_mut().find(|step| step.id == id)
    }

    /// Set a step's status and detail (a `None` detail clears it).
    pub fn set(&mut self, id: &str, status: StepStatus, detail: Option<String>) {
        if let Some(step) = self.step(id) {
            step.status = status;
            step.detail = detail;
        }
    }

    /// Set a step's status, detail and hint.
    pub fn set_with_hint(
        &mut self,
        id: &str,
        status: StepStatus,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) {
        if let Some(step) = self.step(id) {
            step.status = status;
            step.detail = Some(detail.into());
            step.hint = Some(hint.into());
        }
    }

    pub fn relabel(&mut self, id: &str, label: impl Into<String>) {
        if let Some(step) = self.step(id) {
            step.label = label.into();
        }
    }

    pub fn status(&self, id: &str) -> Option<StepStatus> {
        self.0.iter().find(|step| step.id == id).map(|s| s.status)
    }

    /// At the end of a job: a step still running ends as `running_as` with
    /// `why`; one never started is skipped.
    pub fn settle(&mut self, running_as: StepStatus, why: &str) {
        for step in &mut self.0 {
            match step.status {
                StepStatus::Running => {
                    step.status = running_as;
                    step.detail = Some(why.to_owned());
                }
                StepStatus::Pending => step.status = StepStatus::Skipped,
                _ => {}
            }
        }
    }

    pub fn list(&self) -> Vec<Step> {
        self.0.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_change_in_place_and_settle_at_the_end() {
        let mut steps = Steps::new(&[("a", "First"), ("b", "Second"), ("c", "Third")]);
        assert!(steps.list().iter().all(|s| s.status == StepStatus::Pending));
        steps.set("a", StepStatus::Ok, Some("done".into()));
        steps.set("b", StepStatus::Running, None);
        steps.set_with_hint("x", StepStatus::Failed, "unknown", "ignored");
        steps.relabel("c", "Third, renamed");
        steps.settle(StepStatus::Skipped, "Stopped.");
        let list = steps.list();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].status, StepStatus::Ok);
        assert_eq!(list[0].detail.as_deref(), Some("done"));
        assert_eq!(list[1].status, StepStatus::Skipped);
        assert_eq!(list[1].detail.as_deref(), Some("Stopped."));
        assert_eq!(
            (list[2].status, list[2].label.as_str()),
            (StepStatus::Skipped, "Third, renamed")
        );
        assert_eq!(steps.status("a"), Some(StepStatus::Ok));
        let json = serde_json::to_value(&list[0]).expect("json");
        assert_eq!(json["status"], "ok");
        assert!(json.get("hint").is_none());
    }
}
