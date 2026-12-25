//! Why an event did or did not send an alert: the decision each alert rule
//! made for it, kept for the last [`TRACES`] events, in words a person can
//! read (`alerts.explain`).
//!
//! A trace only describes the alert decision. Recording, live view,
//! detection and the event list never read it, and a snooze or an ignored
//! spot that kept an alert back changed nothing else.

use std::collections::HashMap;

use nw_core::event::{EventKind, EventRecord, EventSource};
use serde::Serialize;

use super::{label, local_time};

/// Decisions kept, newest last; a newer decision for the same event
/// replaces the older one.
pub const TRACES: usize = 256;
/// Zones a trace names.
const TRACE_ZONES: usize = 16;

/// What the alert rules decided for one event.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DecisionTrace {
    pub event_id: i64,
    pub decided_at_ms: i64,
    /// Worked out later against the current settings, not kept from when the
    /// event came: cooldowns and follow-ups are not known.
    pub retrospective: bool,
    pub camera_id: Option<String>,
    pub kind: &'static str,
    pub source: &'static str,
    /// What the event is called in alerts ("Motion", "Person").
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<String>,
    /// Normalised `[x, y, width, height]`, as the event has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f32; 4]>,
    /// At least one alert went out (or, retrospectively, would).
    pub fired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_outcome: Option<EventOutcome>,
    pub rules: Vec<RuleDecision>,
}

/// A decision about the whole event, before or instead of the rules.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum EventOutcome {
    /// A plugin's detection: recorded and listed, never alerted.
    Detection,
    /// There are no alert rules.
    NoRules,
    /// Alerts for the event's camera are snoozed.
    Snoozed { until_ms: i64 },
    /// The event is in an ignored spot for its kind of object.
    IgnoredSpot { spot_id: String },
}

/// What one rule decided.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RuleDecision {
    pub rule_id: String,
    pub rule_name: String,
    #[serde(flatten)]
    pub outcome: RuleOutcome,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RuleOutcome {
    /// Sent to these channels (by name); `joined`: as part of the camera's
    /// follow-up alert.
    Fired {
        channels: Vec<String>,
        joined: bool,
    },
    /// Retrospective only: the rule matches and would send to these channels.
    WouldFire {
        channels: Vec<String>,
    },
    Disabled,
    KindMismatch,
    PluginMismatch,
    CameraMismatch,
    OutsideSchedule,
    /// The rule has hours, and the recorder's clock was not known.
    NoClock,
    Snoozed {
        until_ms: i64,
    },
    IgnoredSpot {
        spot_id: String,
    },
    /// Already alerted this label for the camera's current activity.
    AlreadySentInItem,
    Cooldown {
        remaining_sec: u64,
    },
    /// Matched, but none of its channels is turned on.
    NoEnabledChannels,
}

impl RuleOutcome {
    /// The rule did not look at this kind of event, plugin or camera.
    fn not_for_event(&self) -> bool {
        matches!(self, Self::KindMismatch | Self::PluginMismatch)
    }
}

/// The name an event goes by: a plugin's class ("Car"), else its kind.
fn what(event: &EventRecord) -> String {
    match event.detail.as_deref().map(str::trim) {
        Some(class) if event.kind == EventKind::Object && !class.is_empty() => class.to_owned(),
        _ => label(event.kind).to_owned(),
    }
}

impl DecisionTrace {
    /// A trace of `event` with no decisions yet.
    pub fn of(event: &EventRecord, decided_at_ms: i64, retrospective: bool) -> Self {
        let class = event
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|class| event.kind == EventKind::Object && !class.is_empty());
        Self {
            event_id: event.id,
            decided_at_ms,
            retrospective,
            camera_id: event.camera_id.clone(),
            kind: event.kind.as_str(),
            source: event.source.as_str(),
            what: what(event),
            plugin: (event.source == EventSource::Plugin)
                .then(|| event.topic.clone())
                .flatten(),
            label: class.map(str::to_owned),
            score: event.score.filter(|score| score.is_finite()),
            zones: event.zones.iter().take(TRACE_ZONES).cloned().collect(),
            bbox: event.bbox,
            fired: false,
            event_outcome: None,
            rules: Vec::new(),
        }
    }

    pub(crate) fn decide(&mut self, rule: &super::AlertRule, outcome: RuleOutcome) {
        self.rules.push(RuleDecision {
            rule_id: rule.id.clone(),
            rule_name: rule.name.clone(),
            outcome,
        });
    }

    /// The whole event was kept back by a snooze or an ignored spot
    /// (`quieted`): said first, when a rule got as far as it.
    pub(crate) fn quieted_by(&mut self, quieted: Option<(EventOutcome, RuleOutcome)>) {
        let Some((why, _)) = quieted else {
            return;
        };
        if self.rules.iter().any(|decision| {
            matches!(
                decision.outcome,
                RuleOutcome::Snoozed { .. } | RuleOutcome::IgnoredSpot { .. }
            )
        }) {
            self.event_outcome = Some(why);
        }
    }

    /// One plain sentence, and a line for each rule that had a say, with
    /// camera names from `names` (camera id → name).
    pub fn summary(&self, names: &HashMap<String, String>) -> (String, Vec<String>) {
        let camera = match self.camera_id.as_deref() {
            Some(id) => names.get(id).map_or(id, String::as_str),
            None => "the recorder",
        };
        let sent = if self.retrospective {
            "would be sent"
        } else {
            "was sent"
        };
        let what = self.what.as_str();
        let mut lines = Vec::new();
        for decision in &self.rules {
            if decision.outcome.not_for_event() {
                continue;
            }
            let rule = &decision.rule_name;
            let line = match &decision.outcome {
                RuleOutcome::Fired { channels, joined } => {
                    let mut line = format!("“{rule}”: sent to {}.", channels.join(", "));
                    if *joined {
                        line.pop();
                        line.push_str(", with what else this camera saw just then.");
                    }
                    line
                }
                RuleOutcome::WouldFire { channels } => {
                    format!("“{rule}”: would send to {}.", channels.join(", "))
                }
                RuleOutcome::Disabled => format!("“{rule}”: turned off."),
                RuleOutcome::KindMismatch => format!("“{rule}”: watches other kinds of events."),
                RuleOutcome::PluginMismatch => format!("“{rule}”: watches other plugins."),
                RuleOutcome::CameraMismatch => format!("“{rule}”: watches other cameras."),
                RuleOutcome::OutsideSchedule => format!("“{rule}”: outside its hours."),
                RuleOutcome::NoClock => {
                    format!("“{rule}”: has hours, and the recorder's clock was not known.")
                }
                RuleOutcome::Snoozed { until_ms } => format!(
                    "“{rule}”: alerts for {camera} are snoozed until {}.",
                    local_time(*until_ms)
                ),
                RuleOutcome::IgnoredSpot { .. } => {
                    format!("“{rule}”: {what} in this spot is ignored.")
                }
                RuleOutcome::AlreadySentInItem => {
                    format!("“{rule}”: already alerted {what} for this camera's current activity.")
                }
                RuleOutcome::Cooldown { remaining_sec } => {
                    format!("“{rule}”: quiet for {remaining_sec} s more after its last alert.")
                }
                RuleOutcome::NoEnabledChannels => {
                    format!("“{rule}”: matched, but none of its channels is turned on.")
                }
            };
            lines.push(line);
        }

        let sentence = match &self.event_outcome {
            Some(EventOutcome::Detection) => format!(
                "No alert {sent}: {what} on {camera} was recorded as a detection, which never sends alerts."
            ),
            Some(EventOutcome::NoRules) => format!("No alert {sent}: there are no alert rules."),
            Some(EventOutcome::Snoozed { until_ms }) => format!(
                "No alert {sent}: alerts for {camera} are snoozed until {}.",
                local_time(*until_ms)
            ),
            Some(EventOutcome::IgnoredSpot { .. }) => format!(
                "No alert {sent}: {what} in this spot on {camera} is ignored for alerts."
            ),
            None if self.fired => {
                let mut rules = Vec::new();
                let mut channels: Vec<&str> = Vec::new();
                for decision in &self.rules {
                    if let RuleOutcome::Fired { channels: to, .. }
                    | RuleOutcome::WouldFire { channels: to } = &decision.outcome
                    {
                        rules.push(format!("“{}”", decision.rule_name));
                        for channel in to {
                            if !channels.contains(&channel.as_str()) {
                                channels.push(channel.as_str());
                            }
                        }
                    }
                }
                let alert = if self.retrospective {
                    "An alert would be sent"
                } else {
                    "An alert was sent"
                };
                format!("{alert} by {} to {}.", rules.join(", "), channels.join(", "))
            }
            None if self.rules.iter().all(|d| d.outcome.not_for_event()) => {
                format!("No alert rule covers {what} on {camera}.")
            }
            None => format!("No alert {sent} for {what} on {camera}."),
        };
        let summary = if self.retrospective {
            format!(
                "Explained now against the current alert settings; the decision made at the time is no longer kept, so cooldowns are not known. {sentence}"
            )
        } else {
            sentence
        };
        (summary, lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn trace(outcomes: Vec<RuleOutcome>) -> DecisionTrace {
        let mut event = super::super::tests::event(EventKind::Motion, Some("cam-1"));
        event.score = Some(0.75);
        event.zones = (0..20).map(|n| format!("z{n}")).collect();
        event.bbox = Some([0.1, 0.2, 0.3, 0.4]);
        let mut trace = DecisionTrace::of(&event, 5, false);
        for (n, outcome) in outcomes.into_iter().enumerate() {
            trace.rules.push(RuleDecision {
                rule_id: format!("r{n}"),
                rule_name: format!("Rule {n}"),
                outcome,
            });
        }
        trace
    }

    fn names() -> HashMap<String, String> {
        HashMap::from([("cam-1".to_owned(), "Gate".to_owned())])
    }

    #[test]
    fn a_trace_keeps_the_events_details_bounded() {
        let trace = trace(vec![]);
        assert_eq!(trace.zones.len(), TRACE_ZONES);
        assert_eq!(trace.score, Some(0.75));
        assert_eq!(trace.what, "Motion");
        let value = serde_json::to_value(&trace).unwrap();
        assert_eq!(value["kind"], "motion");
        assert_eq!(value["bbox"], json!([0.1f32, 0.2f32, 0.3f32, 0.4f32]));
        assert!(value.get("plugin").is_none() && value.get("label").is_none());
        // A plugin's object goes by its class.
        let mut found = super::super::tests::event(EventKind::Object, Some("cam-1"));
        found.source = EventSource::Plugin;
        found.topic = Some("nw.detect".into());
        found.detail = Some(" Person ".into());
        let trace = DecisionTrace::of(&found, 0, false);
        assert_eq!(trace.plugin.as_deref(), Some("nw.detect"));
        assert_eq!(trace.label.as_deref(), Some("Person"));
        assert_eq!(trace.what, "Person");
    }

    #[test]
    fn outcomes_serialise_by_name() {
        let decision = RuleDecision {
            rule_id: "r".into(),
            rule_name: "R".into(),
            outcome: RuleOutcome::Cooldown { remaining_sec: 42 },
        };
        assert_eq!(
            serde_json::to_value(&decision).unwrap(),
            json!({"rule_id": "r", "rule_name": "R", "outcome": "cooldown", "remaining_sec": 42})
        );
        assert_eq!(
            serde_json::to_value(EventOutcome::IgnoredSpot {
                spot_id: "spot-1".into()
            })
            .unwrap(),
            json!({"outcome": "ignored_spot", "spot_id": "spot-1"})
        );
    }

    #[test]
    fn the_summary_says_who_sent_it_where() {
        let mut fired = trace(vec![
            RuleOutcome::Fired {
                channels: vec!["This computer".into(), "Phone".into()],
                joined: false,
            },
            RuleOutcome::KindMismatch,
            RuleOutcome::Cooldown { remaining_sec: 42 },
        ]);
        fired.rules[0].rule_name = "Gate motion".into();
        fired.fired = true;
        let (summary, lines) = fired.summary(&names());
        assert_eq!(
            summary,
            "An alert was sent by “Gate motion” to This computer, Phone."
        );
        assert_eq!(
            lines,
            [
                "“Gate motion”: sent to This computer, Phone.",
                "“Rule 2”: quiet for 42 s more after its last alert."
            ]
        );
    }

    #[test]
    fn the_summary_names_each_reason_for_no_alert() {
        let cases: Vec<(RuleOutcome, &str)> = vec![
            (RuleOutcome::Disabled, "turned off"),
            (RuleOutcome::CameraMismatch, "watches other cameras"),
            (RuleOutcome::OutsideSchedule, "outside its hours"),
            (RuleOutcome::NoClock, "clock was not known"),
            (RuleOutcome::AlreadySentInItem, "already alerted Motion"),
            (RuleOutcome::NoEnabledChannels, "none of its channels"),
            (
                RuleOutcome::IgnoredSpot {
                    spot_id: "spot-1".into(),
                },
                "Motion in this spot is ignored",
            ),
            (
                RuleOutcome::Snoozed { until_ms: 0 },
                "alerts for Gate are snoozed until",
            ),
        ];
        for (outcome, words) in cases {
            let (summary, lines) = trace(vec![outcome.clone()]).summary(&names());
            assert_eq!(
                summary, "No alert was sent for Motion on Gate.",
                "{outcome:?}"
            );
            assert!(lines[0].contains(words), "{outcome:?}: {lines:?}");
        }
        let (summary, lines) =
            trace(vec![RuleOutcome::KindMismatch, RuleOutcome::PluginMismatch]).summary(&names());
        assert_eq!(summary, "No alert rule covers Motion on Gate.");
        assert!(lines.is_empty());
        let (summary, _) = trace(vec![]).summary(&HashMap::new());
        assert_eq!(summary, "No alert rule covers Motion on cam-1.");
    }

    #[test]
    fn the_summary_leads_with_what_decided_for_the_whole_event() {
        for (outcome, words) in [
            (EventOutcome::Detection, "recorded as a detection"),
            (EventOutcome::NoRules, "there are no alert rules"),
            (
                EventOutcome::Snoozed { until_ms: 0 },
                "No alert was sent: alerts for Gate are snoozed until ",
            ),
            (
                EventOutcome::IgnoredSpot {
                    spot_id: "spot-1".into(),
                },
                "Motion in this spot on Gate is ignored for alerts",
            ),
        ] {
            let mut trace = trace(vec![]);
            trace.event_outcome = Some(outcome);
            let (summary, _) = trace.summary(&names());
            assert!(summary.contains(words), "{summary}");
        }
    }

    #[test]
    fn a_retrospective_summary_says_so_first() {
        let mut later = trace(vec![RuleOutcome::WouldFire {
            channels: vec!["Phone".into()],
        }]);
        later.retrospective = true;
        later.fired = true;
        let (summary, lines) = later.summary(&names());
        assert!(
            summary.starts_with("Explained now against the current alert settings;"),
            "{summary}"
        );
        assert!(summary.ends_with("An alert would be sent by “Rule 0” to Phone."));
        assert_eq!(lines, ["“Rule 0”: would send to Phone."]);
    }
}
