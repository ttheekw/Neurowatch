//! Hosted plugin services on the recorder. Every [`CHECK_INTERVAL`] the portal
//! says which services this recorder should use (`link::services`); each
//! plugin service becomes a **managed** plugin server. Its address and key
//! come from the portal's reply, but only what a paired owner approved is
//! used (`approvals`: the server's key, its permissions and its cameras); the
//! rest is reported as waiting. Nobody edits it here. A service no longer offered is removed, or switched off if
//! cameras are bound to it, so their settings are there if it returns.
//!
//! The portal also names the cameras each plugin is for, and those are bound
//! here: nobody binds a hosted plugin by hand. A camera that leaves the list
//! is switched off with its settings kept, and comes back on if it returns.
//! Bindings may name cameras held over the free edition's limit (inactive
//! until the camera runs) and cameras removed from the recorder (withdrawn,
//! kept [`KEEP_HIDDEN_SECS`], back if the same camera returns).
//!
//! **Failures stop only what they touch.** An entry the recorder can't read
//! or apply is skipped and reported (`plugins.status` `hosted.problems`), the
//! others apply. A portal that can't be reached leaves tickets and settings
//! as they are and is asked again after a growing pause ([`backoff`]). A
//! portal that refuses this recorder (removed or revoked) is treated like an
//! unlink: tickets are cleared, sessions stop, and it is asked again only
//! hourly or when the recorder is linked again. Linking to a different
//! organisation clears the hosted plugins' settings.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{watch, RwLock};

use super::approvals::Approvals;
use super::link::services::{ServiceEntry, ServiceProblem, ServicesReply, BACKUP_SERVICE};
use super::link::{CloudError, CloudNode};
use crate::app_state::AppState;
use crate::plugin_host::{
    unix_now, HostedPhase, HostedProblem, Managed, PluginBinding, PluginServer, PluginsConfig,
    KEEP_HIDDEN_SECS,
};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// The longest pause after failed checks.
const MAX_PAUSE: Duration = Duration::from_secs(600);
/// How often a portal that refused this recorder is asked again.
const REMOVED_RECHECK: Duration = Duration::from_secs(3600);
/// How often the wait for the next check looks at the link (a recorder
/// linked or unlinked is looked at without waiting out the pause).
const WATCH_TICK: Duration = Duration::from_secs(5);
/// What a hosted plugin may ask for. Decoded pictures need the same machine.
const HOSTED_PERMISSIONS: [&str; 4] = ["video", "events", "overlays", "web_ui"];
/// Every permission a plugin approval can hold (`PluginsConfig::validate`).
const KNOWN_PERMISSIONS: [&str; 6] = [
    "video",
    "audio",
    "decoded_frames",
    "events",
    "overlays",
    "web_ui",
];
const SERVER_PREFIX: &str = "hosted.";
const MAX_ID: usize = 64;
/// The longest catalog name kept (the portal allows 80 characters).
const MAX_LABEL: usize = 80;

/// The pause before the next check after `failures` failed ones in a row:
/// [`CHECK_INTERVAL`] after a success, doubling to [`MAX_PAUSE`].
pub fn backoff(failures: u32) -> Duration {
    CHECK_INTERVAL
        .saturating_mul(1u32 << failures.min(10))
        .min(MAX_PAUSE)
}

/// The catalog's name for a hosted plugin, if it is one fit to show.
pub(super) fn label(entry: &ServiceEntry) -> Option<String> {
    let label = entry.label.as_deref()?.trim();
    (!label.is_empty() && !label.chars().any(char::is_control))
        .then(|| label.chars().take(MAX_LABEL).collect())
}

/// The plugin address of a service entry, only encrypted transports: QUIC
/// first, with TLS over TCP as its fallback when the portal offers both
/// (UDP is blocked on some networks); TLS alone otherwise.
fn address(entry: &ServiceEntry) -> Option<(String, Option<String>)> {
    let tls = entry
        .endpoint
        .tls
        .as_ref()
        .map(|address| format!("tls:{address}"));
    match &entry.endpoint.quic {
        Some(quic) => Some((format!("quic:{quic}"), tls)),
        None => tls.map(|tls| (tls, None)),
    }
}

/// Why a plugin entry can't become a server, if it can't.
fn unusable(entry: &ServiceEntry) -> Option<&'static str> {
    if server_id(&entry.service, entry.part).len() > MAX_ID {
        return Some("its name is too long");
    }
    if address(entry).is_none() || entry.public_key.is_none() {
        return Some("it has no encrypted address or key");
    }
    None
}

/// What this entry's plugin is approved for: the hosted baseline and what
/// the catalog lists (known permissions only), in a fixed order.
pub(super) fn approved_permissions(entry: &ServiceEntry) -> Vec<String> {
    let mut permissions: Vec<String> = HOSTED_PERMISSIONS.map(str::to_owned).to_vec();
    for permission in &entry.permissions {
        if KNOWN_PERMISSIONS.contains(&permission.as_str()) && !permissions.contains(permission) {
            permissions.push(permission.clone());
        }
    }
    permissions
}

/// The server a part of a hosted service runs on: part 0 is
/// `hosted.<service>`, part n `hosted.<service>.<n>` (C9).
pub(crate) fn server_id(service: &str, part: u32) -> String {
    if part == 0 {
        format!("{SERVER_PREFIX}{service}")
    } else {
        format!("{SERVER_PREFIX}{service}.{part}")
    }
}

/// Make a hosted service's bindings match the cameras the portal names for
/// its parts. `targets`: (server, cameras it is for). Settings belong to the
/// service and the camera, not the part: a camera that moved to another part
/// has its binding moved (never reset). Only `known` cameras (running or
/// held) get a binding; a binding of a part's server to a camera that no part
/// names is withdrawn (off, settings kept). `siblings`: the service's other
/// servers a binding may move from; `kept` ones are never touched.
fn bind_service(
    next: &mut PluginsConfig,
    targets: &[(String, &[String])],
    siblings: &[String],
    known: &[String],
    now: u64,
) {
    let mut named: Vec<(&String, &String)> = Vec::new(); // (camera, server)
    for (server, cameras) in targets {
        for camera in cameras.iter() {
            if !named.iter().any(|(c, _)| *c == camera) {
                named.push((camera, server));
            }
        }
    }
    for (camera, server) in named.iter().filter(|(c, _)| known.contains(c)) {
        let on_target = next
            .bindings
            .iter()
            .position(|b| &b.server == *server && &b.camera_id == *camera);
        let position = on_target.or_else(|| {
            next.bindings
                .iter()
                .position(|b| siblings.contains(&b.server) && &b.camera_id == *camera)
        });
        match position {
            Some(at) => {
                if let Some(binding) = next.bindings.get_mut(at) {
                    binding.server = (*server).clone();
                    // Off by its owner's choice stays off; off because it lapsed does not.
                    if binding.withdrawn {
                        binding.withdrawn = false;
                        binding.withdrawn_at = None;
                        binding.enabled = true;
                    }
                }
                // Any other copy of it in this service is stale.
                let mut index = 0;
                next.bindings.retain(|b| {
                    let keep =
                        index == at || !(siblings.contains(&b.server) && &b.camera_id == *camera);
                    index += 1;
                    keep
                });
            }
            None => next.bindings.push(PluginBinding {
                server: (*server).clone(),
                camera_id: (*camera).clone(),
                enabled: true,
                config: serde_json::json!({}),
                stream: None,
                wall_layers: None,
                own_decoder: false,
                withdrawn: false,
                withdrawn_at: None,
            }),
        }
    }
    for binding in next.bindings.iter_mut().filter(|binding| {
        targets.iter().any(|(server, _)| server == &binding.server)
            && !named
                .iter()
                .any(|(camera, server)| *camera == &binding.camera_id && *server == &binding.server)
    }) {
        binding.enabled = false;
        binding.withdrawn = true;
        binding.withdrawn_at.get_or_insert(now);
    }
}

/// The settings with the portal's answer applied. `keep`: servers (ids)
/// whose entry could not be used, left exactly as they are. `known`: this
/// recorder's cameras, held ones included. `now`: unix seconds.
fn build(
    config: &PluginsConfig,
    entries: &[ServiceEntry],
    keep: &[String],
    known: &[String],
    now: u64,
) -> PluginsConfig {
    let mut next = config.clone();
    let mut offered: Vec<String> = keep.to_vec();
    let mut services: Vec<&str> = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.service != BACKUP_SERVICE)
    {
        if !services.contains(&entry.service.as_str()) {
            services.push(&entry.service);
        }
    }
    for service in services {
        let mut parts: Vec<&ServiceEntry> = entries
            .iter()
            .filter(|entry| entry.service == service)
            .collect();
        parts.sort_by_key(|entry| entry.part);
        let mut targets: Vec<(String, &ServiceEntry)> = Vec::new();
        for entry in parts {
            let id = server_id(service, entry.part);
            offered.push(id.clone());
            if keep.contains(&id) || targets.iter().any(|(held, _)| *held == id) {
                continue;
            }
            if unusable(entry).is_some() {
                // One bad entry never withdraws what it was.
                tracing::warn!(service = %entry.service, part = entry.part, "Hosted service entry cannot be used");
                continue;
            }
            targets.push((id, entry));
        }
        for (id, entry) in &targets {
            let (Some((address, fallback)), Some(public_key)) =
                (address(entry), entry.public_key.clone())
            else {
                continue;
            };
            let managed = Managed {
                service: entry.service.clone(),
                instance: entry.instance.clone(),
                label: label(entry),
                fallback,
                hidden_at: None,
            };
            let approval = nw_analytics_protocol::auth::Approval {
                public_key,
                permissions: approved_permissions(entry),
            };
            match next.servers.iter_mut().find(|server| &server.id == id) {
                Some(server) => {
                    server.address = address;
                    server.approval = Some(approval);
                    server.managed = Some(managed);
                    server.enabled = true;
                }
                None => next.servers.push(PluginServer {
                    id: id.clone(),
                    address,
                    enabled: true,
                    approval: Some(approval),
                    credential_revision: 0,
                    plugin_id: None,
                    managed: Some(managed),
                }),
            }
        }
        let siblings: Vec<String> = next
            .servers
            .iter()
            .filter(|server| {
                server
                    .managed
                    .as_ref()
                    .is_some_and(|managed| managed.service == service)
                    && !keep.contains(&server.id)
            })
            .map(|server| server.id.clone())
            .collect();
        let bound: Vec<(String, &[String])> = targets
            .iter()
            .map(|(id, entry)| (id.clone(), entry.cameras.as_slice()))
            .collect();
        bind_service(&mut next, &bound, &siblings, known, now);
    }
    // A plugin no longer provided covers none of its cameras: they are off
    // with their settings kept, and come back on if it returns.
    for server in next
        .servers
        .iter_mut()
        .filter(|server| server.managed.is_some() && !offered.contains(&server.id))
    {
        server.enabled = false;
        if let Some(managed) = server.managed.as_mut() {
            managed.hidden_at.get_or_insert(now);
        }
    }
    let gone: Vec<String> = next
        .servers
        .iter()
        .filter(|server| server.managed.is_some() && !offered.contains(&server.id))
        .map(|server| server.id.clone())
        .collect();
    for binding in next
        .bindings
        .iter_mut()
        .filter(|binding| binding.enabled && gone.contains(&binding.server))
    {
        binding.enabled = false;
        binding.withdrawn = true;
        binding.withdrawn_at.get_or_insert(now);
    }
    // What stayed hidden for 90 days goes.
    for binding in next.bindings.iter_mut().filter(|b| b.withdrawn) {
        binding.withdrawn_at.get_or_insert(now);
    }
    next.bindings.retain(|binding| {
        !binding.withdrawn
            || binding
                .withdrawn_at
                .is_none_or(|at| now.saturating_sub(at) < KEEP_HIDDEN_SECS)
    });
    let expired: Vec<String> = next
        .servers
        .iter()
        .filter(|server| {
            server
                .managed
                .as_ref()
                .and_then(|managed| managed.hidden_at)
                .is_some_and(|at| !server.enabled && now.saturating_sub(at) >= KEEP_HIDDEN_SECS)
        })
        .map(|server| server.id.clone())
        .collect();
    next.servers.retain(|server| !expired.contains(&server.id));
    next.bindings
        .retain(|binding| !expired.contains(&binding.server));
    let bound: Vec<String> = next
        .bindings
        .iter()
        .map(|binding| binding.server.clone())
        .collect();
    next.servers.retain(|server| {
        server.managed.is_none() || offered.contains(&server.id) || bound.contains(&server.id)
    });
    next
}

/// The settings with the portal's answer applied; `None` when nothing changes.
pub fn reconcile(
    config: &PluginsConfig,
    entries: &[ServiceEntry],
    keep: &[String],
    known: &[String],
    now: u64,
) -> Option<PluginsConfig> {
    let next = build(config, entries, keep, known, now);
    (next != *config).then_some(next)
}

/// Linking to another organisation than before clears the hosted plugins'
/// settings (nothing carries over between organisations); the organisation
/// is then remembered. Returns whether `config` changed.
pub fn follow_organisation(config: &mut PluginsConfig, tenant: Option<&str>) -> bool {
    let Some(tenant) = tenant else {
        return false;
    };
    match config.hosted_org.as_deref() {
        Some(before) if before == tenant => return false,
        Some(_) => {
            let hosted: Vec<String> = config
                .servers
                .iter()
                .filter(|server| server.managed.is_some())
                .map(|server| server.id.clone())
                .collect();
            config.servers.retain(|server| !hosted.contains(&server.id));
            config
                .bindings
                .retain(|binding| !hosted.contains(&binding.server));
            tracing::info!("Linked to another organisation: hosted plugin settings cleared");
        }
        None => {}
    }
    config.hosted_org = Some(tenant.to_owned());
    true
}

/// What to save (`None`: nothing changes) for the portal's answer, and the
/// entries that could not be used. An entry that can't be read (`problems`,
/// from the reply), has no usable address or key, or makes the settings
/// invalid is skipped alone: the others apply and it stays as it was.
pub fn plan(
    config: &PluginsConfig,
    entries: &[ServiceEntry],
    mut problems: Vec<HostedProblem>,
    known: &[String],
    now: u64,
    tenant: Option<&str>,
) -> (Option<PluginsConfig>, Vec<HostedProblem>) {
    let mut base = config.clone();
    follow_organisation(&mut base, tenant);
    for entry in entries.iter().filter(|e| e.service != BACKUP_SERVICE) {
        if let Some(why) = unusable(entry) {
            problems.push(HostedProblem {
                service: Some(entry.service.clone()),
                detail: format!("skipped: {why}"),
            });
        }
    }
    // A service whose entry could not be read keeps every server it has.
    let mut keep: Vec<String> = base
        .servers
        .iter()
        .filter(|server| {
            server.managed.as_ref().is_some_and(|managed| {
                problems
                    .iter()
                    .any(|problem| problem.service.as_deref() == Some(&managed.service))
            })
        })
        .map(|server| server.id.clone())
        .collect();
    keep.extend(
        entries
            .iter()
            .filter(|entry| entry.service != BACKUP_SERVICE && unusable(entry).is_some())
            .map(|entry| server_id(&entry.service, entry.part)),
    );
    let valid = |candidate: &PluginsConfig| {
        candidate
            .validate(known.iter().map(String::as_str))
            .map_err(|problem| problem.to_string())
    };
    let whole = build(&base, entries, &keep, known, now);
    let chosen = match valid(&whole) {
        Ok(()) => whole,
        Err(_) => {
            // Find the entries that make it invalid by adding them one at
            // a time; the ones not tried yet stay as they are meanwhile.
            let mut accepted: Vec<ServiceEntry> = Vec::new();
            for (index, entry) in entries.iter().enumerate() {
                let mut trial_keep = keep.clone();
                trial_keep.extend(
                    entries
                        .iter()
                        .skip(index + 1)
                        .map(|e| server_id(&e.service, e.part)),
                );
                let mut trial = accepted.clone();
                trial.push(entry.clone());
                match valid(&build(&base, &trial, &trial_keep, known, now)) {
                    Ok(()) => accepted = trial,
                    Err(problem) => {
                        tracing::warn!(service = %entry.service, %problem, "Hosted service could not be applied");
                        problems.push(HostedProblem {
                            service: Some(entry.service.clone()),
                            detail: format!("skipped: {problem}"),
                        });
                        keep.push(server_id(&entry.service, entry.part));
                    }
                }
            }
            build(&base, &accepted, &keep, known, now)
        }
    };
    let result = valid(&chosen).is_ok().then_some(chosen);
    (result.filter(|next| next != config), problems)
}

fn tickets(entries: &[ServiceEntry]) -> HashMap<String, String> {
    entries
        .iter()
        .filter(|entry| entry.service != BACKUP_SERVICE)
        .map(|entry| (server_id(&entry.service, entry.part), entry.ticket.clone()))
        .collect()
}

fn hosted_problems(problems: Vec<ServiceProblem>) -> Vec<HostedProblem> {
    problems
        .into_iter()
        .map(|problem| HostedProblem {
            service: problem.service,
            detail: problem.detail,
        })
        .collect()
}

/// How a check ended.
enum Check {
    /// The portal's answer.
    Reply(ServicesReply),
    /// The portal could not be reached.
    Unreachable,
    /// The portal refused this recorder, or it is not linked.
    Removed,
}

pub(crate) async fn run_loop(
    node: CloudNode,
    state: Arc<RwLock<AppState>>,
    approvals: Arc<Approvals>,
    mut stop: watch::Receiver<bool>,
) {
    let mut failures = 0u32;
    let mut approved = approvals.changes();
    loop {
        let identity = node.link_identity();
        let mut pause = CHECK_INTERVAL;
        match &identity {
            // Unlinked: nothing hosted may run.
            None => {
                node.forget_services();
                failures = 0;
                apply(&state, &approvals, Check::Removed, None).await;
            }
            Some((tenant, _, _)) => {
                let check = match node.hosted_services_checked().await {
                    Ok(reply) => Check::Reply(reply),
                    // Revoked: like an unlink, asked again rarely.
                    Err(CloudError::Refused(_)) => Check::Removed,
                    Err(error) => {
                        // Tickets lapse by themselves; settings stay as they are.
                        tracing::debug!(%error, "Hosted services could not be checked");
                        Check::Unreachable
                    }
                };
                match &check {
                    Check::Reply(_) => failures = 0,
                    Check::Unreachable => {
                        failures = failures.saturating_add(1);
                        pause = backoff(failures);
                    }
                    Check::Removed => {
                        failures = 0;
                        pause = REMOVED_RECHECK;
                    }
                }
                apply(&state, &approvals, check, Some(tenant)).await;
            }
        }
        if !wait(&node, &identity, pause, &mut approved, &mut stop).await {
            break;
        }
    }
}

/// Sleep for `pause`, but not past a change of the link (unlinked, linked
/// again) or of what is approved. `false` when asked to stop.
async fn wait(
    node: &CloudNode,
    identity: &Option<(String, String, u64)>,
    pause: Duration,
    approved: &mut watch::Receiver<u64>,
    stop: &mut watch::Receiver<bool>,
) -> bool {
    let deadline = tokio::time::Instant::now() + pause;
    loop {
        let step = WATCH_TICK.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        tokio::select! {
            _ = tokio::time::sleep(step) => {}
            _ = approved.changed() => return true,
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return false;
                }
            }
        }
        if node.link_identity() != *identity {
            node.forget_services();
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return true;
        }
    }
}

async fn apply(
    state: &RwLock<AppState>,
    approvals: &Approvals,
    check: Check,
    tenant: Option<&str>,
) {
    let (entries, problems, waiting, phase) = match check {
        Check::Reply(reply) => {
            // Only what an owner approved goes any further: not even the
            // ticket of anything else is kept.
            let (entries, waiting) = approvals.review(reply.entries);
            (
                entries,
                hosted_problems(reply.problems),
                waiting,
                HostedPhase::Ready,
            )
        }
        Check::Removed => {
            approvals.forget_offers();
            (Vec::new(), Vec::new(), Vec::new(), HostedPhase::Removed)
        }
        Check::Unreachable => {
            state
                .read()
                .await
                .plugins
                .set_hosted(HostedPhase::PortalUnreachable, Vec::new());
            return;
        }
    };
    let mut st = state.write().await;
    st.plugins.set_tickets(tickets(&entries));
    let cameras: Vec<String> = st
        .config
        .all_camera_ids()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let (next, mut problems) = plan(
        &st.config.plugins,
        &entries,
        problems,
        &cameras,
        unix_now(),
        tenant,
    );
    // Said after planning: a plugin named in a problem before it would keep
    // running as it was.
    problems.extend(waiting.into_iter().map(|(service, detail)| HostedProblem {
        service: Some(service),
        detail,
    }));
    st.plugins.set_hosted(phase, problems);
    let Some(next) = next else {
        return;
    };
    let previous = std::mem::replace(&mut st.config.plugins, next);
    if let Err(error) = st.save_config() {
        st.config.plugins = previous;
        tracing::warn!(%error, "Hosted services could not be saved");
    }
}

#[cfg(test)]
mod tests {
    use super::super::link::services::ServiceEndpoint;
    use super::*;
    use crate::plugin_host::PluginBinding;

    fn entry(service: &str, instance: &str) -> ServiceEntry {
        ServiceEntry {
            service: service.into(),
            instance: instance.into(),
            endpoint: ServiceEndpoint {
                quic: Some(format!("{instance}:443")),
                ..Default::default()
            },
            public_key: Some("ab".repeat(32)),
            ca_pem: None,
            ticket: "a.b".into(),
            cameras: Vec::new(),
            label: None,
            permissions: Vec::new(),
            part: 0,
            container: None,
        }
    }

    fn key(n: u8) -> Option<String> {
        Some(format!("{n:02x}").repeat(32))
    }

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 24 * 60 * 60;

    fn known() -> Vec<String> {
        vec!["cam-1".into(), "cam-2".into()]
    }

    fn offered(config: &PluginsConfig, entries: &[ServiceEntry]) -> Option<PluginsConfig> {
        reconcile(config, entries, &[], &known(), NOW)
    }

    fn offered_at(
        config: &PluginsConfig,
        entries: &[ServiceEntry],
        now: u64,
    ) -> Option<PluginsConfig> {
        reconcile(config, entries, &[], &known(), now)
    }

    fn binding(server: &str) -> PluginBinding {
        serde_json::from_value(serde_json::json!({"server": server, "camera_id": "cam-1"})).unwrap()
    }

    #[test]
    fn a_service_becomes_a_managed_server_needing_no_approval() {
        let next = offered(&PluginsConfig::default(), &[entry("nw.counter", "v1")]).unwrap();
        let server = &next.servers[0];
        assert_eq!(server.id, "hosted.nw.counter");
        assert_eq!(server.address, "quic:v1:443");
        assert_eq!(server.managed.as_ref().unwrap().instance, "v1");
        assert_eq!(
            server.approval.as_ref().unwrap().public_key,
            "ab".repeat(32)
        );
    }

    #[test]
    fn quic_comes_first_with_tls_as_its_fallback() {
        let both = ServiceEntry {
            endpoint: ServiceEndpoint {
                quic: Some("v1:7691".into()),
                tls: Some("v1:7691".into()),
                ..Default::default()
            },
            ..entry("nw.counter", "v1")
        };
        let next = offered(&PluginsConfig::default(), &[both]).unwrap();
        let server = &next.servers[0];
        assert_eq!(server.address, "quic:v1:7691");
        let managed = server.managed.as_ref().unwrap();
        assert_eq!(managed.fallback.as_deref(), Some("tls:v1:7691"));
        let cameras = known();
        assert!(next.validate(cameras.iter().map(String::as_str)).is_ok());
        let mut wrong = next.clone();
        wrong.servers[0].managed.as_mut().unwrap().fallback = Some("quic:v1:1".into());
        assert!(wrong.validate(cameras.iter().map(String::as_str)).is_err());

        let tls_only = ServiceEntry {
            endpoint: ServiceEndpoint {
                tls: Some("v1:7691".into()),
                ..Default::default()
            },
            ..entry("nw.counter", "v1")
        };
        let next = offered(&PluginsConfig::default(), &[tls_only]).unwrap();
        assert_eq!(next.servers[0].address, "tls:v1:7691");
        assert_eq!(next.servers[0].managed.as_ref().unwrap().fallback, None);
    }

    #[test]
    fn a_hosted_plugin_is_shown_by_its_catalog_name() {
        let named = ServiceEntry {
            label: Some("  Vehicle counting ".into()),
            ..entry("nw.counter", "v1")
        };
        let next = offered(&PluginsConfig::default(), std::slice::from_ref(&named)).unwrap();
        assert_eq!(next.servers[0].shown_name(None), "Vehicle counting");
        assert_eq!(
            next.servers[0].shown_name(Some("nw-counter")),
            "Vehicle counting"
        );
        // A renamed plugin follows the portal.
        let renamed = ServiceEntry {
            label: Some("Traffic counts".into()),
            ..named
        };
        let next = offered(&next, &[renamed]).unwrap();
        assert_eq!(next.servers[0].shown_name(None), "Traffic counts");
        // No name, or one unfit to show: the plugin's own, else the id.
        let bad = ServiceEntry {
            label: Some("bad\nname".into()),
            ..entry("nw.counter", "v1")
        };
        let next = offered(&next, &[bad]).unwrap();
        assert_eq!(next.servers[0].shown_name(Some("Counting")), "Counting");
        assert_eq!(next.servers[0].shown_name(None), "hosted.nw.counter");
    }

    #[test]
    fn the_same_answer_changes_nothing() {
        let entries = [entry("nw.counter", "v1")];
        let next = offered(&PluginsConfig::default(), &entries).unwrap();
        assert_eq!(offered(&next, &entries), None);
    }

    #[test]
    fn a_move_to_another_instance_follows_the_portal() {
        let next = offered(&PluginsConfig::default(), &[entry("nw.counter", "v1")]).unwrap();
        let moved = offered(&next, &[entry("nw.counter", "v2")]).unwrap();
        assert_eq!(moved.servers[0].address, "quic:v2:443");
    }

    #[test]
    fn backup_is_not_a_plugin() {
        assert_eq!(
            offered(&PluginsConfig::default(), &[entry(BACKUP_SERVICE, "i1")]),
            None
        );
    }

    #[test]
    fn a_service_withdrawn_is_removed_but_bound_cameras_keep_their_settings() {
        let mut config = offered(&PluginsConfig::default(), &[entry("nw.counter", "v1")]).unwrap();
        let unbound = offered(&config, &[]).unwrap();
        assert!(unbound.servers.is_empty());
        config.bindings.push(binding("hosted.nw.counter"));
        let kept = offered(&config, &[]).unwrap();
        assert!(!kept.servers[0].enabled);
        assert_eq!(kept.bindings.len(), 1);
        let back = offered(&kept, &[entry("nw.counter", "v1")]).unwrap();
        assert!(back.servers[0].enabled);
    }

    #[test]
    fn a_plugin_taken_away_takes_its_cameras_off_and_brings_them_back() {
        let mut config = offered(
            &PluginsConfig::default(),
            &[for_cameras(&["cam-1", "cam-2"])],
        )
        .unwrap();
        config.bindings[1].enabled = false; // switched off by its owner
        let gone = offered(&config, &[]).unwrap();
        assert!(!gone.servers[0].enabled);
        assert!(!gone.bindings[0].enabled && gone.bindings[0].withdrawn);
        assert!(!gone.bindings[1].enabled && !gone.bindings[1].withdrawn);
        let back = offered(&gone, &[for_cameras(&["cam-1", "cam-2"])]).unwrap();
        assert!(back.bindings[0].enabled && !back.bindings[0].withdrawn);
        assert!(!back.bindings[1].enabled, "the owner's choice stays");
    }

    fn for_cameras(cameras: &[&str]) -> ServiceEntry {
        ServiceEntry {
            cameras: cameras.iter().map(|camera| (*camera).to_owned()).collect(),
            ..entry("nw.counter", "v1")
        }
    }

    #[test]
    fn the_cameras_the_portal_names_are_bound_without_anyone_doing_it() {
        let next = offered(
            &PluginsConfig::default(),
            &[for_cameras(&["cam-1", "cam-2"])],
        )
        .unwrap();
        let bound: Vec<_> = next
            .bindings
            .iter()
            .map(|b| (&*b.server, &*b.camera_id, b.enabled))
            .collect();
        assert_eq!(
            bound,
            [
                ("hosted.nw.counter", "cam-1", true),
                ("hosted.nw.counter", "cam-2", true)
            ]
        );
    }

    #[test]
    fn a_camera_this_recorder_does_not_have_is_not_bound() {
        let next = offered(&PluginsConfig::default(), &[for_cameras(&["gone"])]).unwrap();
        assert!(next.bindings.is_empty());
    }

    #[test]
    fn a_camera_taken_off_stops_keeping_its_settings_and_comes_back() {
        let mut config = offered(
            &PluginsConfig::default(),
            &[for_cameras(&["cam-1", "cam-2"])],
        )
        .unwrap();
        config.bindings[1].config = serde_json::json!({"fps": 5});
        let off = offered(&config, &[for_cameras(&["cam-1"])]).unwrap();
        assert!(!off.bindings[1].enabled && off.bindings[1].withdrawn);
        assert_eq!(off.bindings[1].config, serde_json::json!({"fps": 5}));
        let back = offered(&off, &[for_cameras(&["cam-1", "cam-2"])]).unwrap();
        assert!(back.bindings[1].enabled && !back.bindings[1].withdrawn);
        assert_eq!(back.bindings[1].config, serde_json::json!({"fps": 5}));
    }

    #[test]
    fn a_camera_switched_off_by_its_owner_stays_off() {
        let mut config = offered(&PluginsConfig::default(), &[for_cameras(&["cam-1"])]).unwrap();
        config.bindings[0].enabled = false;
        assert_eq!(offered(&config, &[for_cameras(&["cam-1"])]), None);
    }

    #[test]
    fn hand_added_plugins_are_left_alone() {
        let config: PluginsConfig = serde_json::from_value(serde_json::json!({
            "servers": [{"id": "motion", "address": "unix:/tmp/m.sock"}]}))
        .unwrap();
        assert_eq!(offered(&config, &[]), None);
    }

    // --- back-off ---

    #[test]
    fn the_pause_grows_with_failures_and_is_capped() {
        assert_eq!(backoff(0), Duration::from_secs(60));
        assert_eq!(backoff(1), Duration::from_secs(120));
        assert_eq!(backoff(2), Duration::from_secs(240));
        assert_eq!(backoff(3), Duration::from_secs(480));
        assert_eq!(backoff(4), Duration::from_secs(600));
        assert_eq!(backoff(500), Duration::from_secs(600));
    }

    // --- held cameras ---

    #[test]
    fn a_binding_on_a_held_camera_is_valid_and_stays_inactive() {
        // `cam-9` is held over the free edition's limit: known, not running.
        let known = vec!["cam-1".to_owned(), "cam-9".to_owned()];
        let entries = [for_cameras(&["cam-1", "cam-9"])];
        let (next, problems) = plan(
            &PluginsConfig::default(),
            &entries,
            Vec::new(),
            &known,
            NOW,
            None,
        );
        assert!(problems.is_empty(), "{problems:?}");
        let next = next.expect("applied");
        assert_eq!(next.bindings.len(), 2);
        // Validation with the running cameras only (the old behaviour) fails.
        assert!(next.validate(["cam-1"]).is_err());
        assert!(next.validate(["cam-1", "cam-9"]).is_ok());
    }

    // --- one bad entry ---

    #[test]
    fn an_entry_without_an_address_leaves_the_others_and_itself_untouched() {
        let first = for_cameras(&["cam-1"]);
        let config = offered(&PluginsConfig::default(), std::slice::from_ref(&first)).unwrap();
        let broken = ServiceEntry {
            endpoint: ServiceEndpoint::default(),
            ..for_cameras(&["cam-1"])
        };
        let other = ServiceEntry {
            cameras: vec!["cam-2".into()],
            public_key: key(7),
            ..entry("nw.other", "v9")
        };
        let (next, problems) = plan(&config, &[broken, other], Vec::new(), &known(), NOW, None);
        let next = next.expect("the other service applies");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].service.as_deref(), Some("nw.counter"));
        // The broken one stays as it was: still on, same camera, same address.
        let counter = next
            .servers
            .iter()
            .find(|s| s.id == "hosted.nw.counter")
            .unwrap();
        assert!(counter.enabled);
        assert_eq!(counter.address, "quic:v1:443");
        assert!(next
            .bindings
            .iter()
            .any(|b| b.server == "hosted.nw.counter" && b.enabled));
        assert!(next.servers.iter().any(|s| s.id == "hosted.nw.other"));
    }

    #[test]
    fn an_unreadable_entry_named_by_the_reply_keeps_that_service_as_it_was() {
        let config = offered(&PluginsConfig::default(), &[for_cameras(&["cam-1"])]).unwrap();
        let problem = vec![HostedProblem {
            service: Some("nw.counter".into()),
            detail: "unreadable".into(),
        }];
        let (next, problems) = plan(&config, &[], problem, &known(), NOW, None);
        assert_eq!(
            next, None,
            "nothing withdrawn for a service that failed to read"
        );
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn an_entry_that_makes_the_settings_invalid_is_skipped_alone() {
        // Two services offering the same instance and key clash in validation.
        let a = ServiceEntry {
            public_key: key(1),
            ..entry("nw.a", "v1")
        };
        let b = ServiceEntry {
            cameras: vec!["cam-2".into()],
            public_key: key(2),
            ..entry("nw.b", "v1")
        };
        let c = ServiceEntry {
            cameras: vec!["cam-1".into()],
            public_key: key(3),
            ..entry("nw.c", "v3")
        };
        let (next, problems) = plan(
            &PluginsConfig::default(),
            &[a, b, c],
            Vec::new(),
            &known(),
            NOW,
            None,
        );
        let next = next.expect("applied");
        let ids: Vec<&str> = next.servers.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["hosted.nw.a", "hosted.nw.c"], "{problems:?}");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].service.as_deref(), Some("nw.b"));
    }

    // --- permissions ---

    #[test]
    fn the_permissions_the_catalog_lists_count_as_approved() {
        let with = ServiceEntry {
            permissions: vec!["audio".into(), "video".into(), "bogus".into()],
            ..entry("nw.counter", "v1")
        };
        let next = offered(&PluginsConfig::default(), &[with]).unwrap();
        let approval = next.servers[0].approval.as_ref().unwrap();
        assert_eq!(
            approval.permissions,
            ["video", "events", "overlays", "web_ui", "audio"]
        );
        let cameras = known();
        assert!(next.validate(cameras.iter().map(String::as_str)).is_ok());
        // Without the list, the baseline: audio still needs approval.
        let plain = offered(&PluginsConfig::default(), &[entry("nw.counter", "v1")]).unwrap();
        assert!(!plain.servers[0]
            .approval
            .as_ref()
            .unwrap()
            .permissions
            .contains(&"audio".to_owned()));
    }

    // --- organisations ---

    #[test]
    fn another_organisation_starts_with_no_hosted_settings() {
        let mut config = offered(&PluginsConfig::default(), &[for_cameras(&["cam-1"])]).unwrap();
        config.bindings[0].config = serde_json::json!({"lane": 1});
        config.servers.push(
            serde_json::from_value(
                serde_json::json!({"id": "motion", "address": "unix:/tmp/m.sock"}),
            )
            .unwrap(),
        );
        assert!(follow_organisation(&mut config, Some("org-a")));
        assert_eq!(config.hosted_org.as_deref(), Some("org-a"));
        assert_eq!(config.bindings.len(), 1, "the same organisation keeps them");
        assert!(!follow_organisation(&mut config, Some("org-a")));
        assert!(follow_organisation(&mut config, Some("org-b")));
        assert!(config.bindings.is_empty());
        assert_eq!(config.servers.len(), 1, "the hand-added plugin stays");
        assert_eq!(config.servers[0].id, "motion");
        assert_eq!(config.hosted_org.as_deref(), Some("org-b"));
        // Unlinked: nothing is decided.
        assert!(!follow_organisation(&mut config, None));
    }

    // --- 90 days ---

    #[test]
    fn a_removed_camera_keeps_its_hosted_settings_for_ninety_days() {
        let mut config = offered(&PluginsConfig::default(), &[for_cameras(&["cam-1"])]).unwrap();
        config.bindings[0].config = serde_json::json!({"lane": 3});
        config.camera_removed("cam-1", NOW);
        let kept = &config.bindings[0];
        assert!(kept.withdrawn && !kept.enabled);
        assert_eq!(kept.withdrawn_at, Some(NOW));
        // The portal still lists it for a while, but the recorder has no
        // such camera: the binding stays withdrawn, and valid.
        let known_now = vec!["cam-2".to_owned()];
        assert!(config
            .validate(known_now.iter().map(String::as_str))
            .is_ok());
        let mut portal = for_cameras(&["cam-1"]);
        portal.cameras = vec!["cam-1".into()];
        let still = reconcile(&config, &[portal.clone()], &[], &known_now, NOW + DAY);
        assert!(still.is_none_or(|c| c.bindings.len() == 1 && c.bindings[0].withdrawn));
        // The camera comes back with the same id: settings and all.
        let back = reconcile(&config, &[portal.clone()], &[], &known(), NOW + 30 * DAY).unwrap();
        assert!(back.bindings[0].enabled && !back.bindings[0].withdrawn);
        assert_eq!(back.bindings[0].withdrawn_at, None);
        assert_eq!(back.bindings[0].config, serde_json::json!({"lane": 3}));
        // After 90 days it is gone.
        let later = reconcile(&config, &[], &[], &known_now, NOW + 91 * DAY).unwrap();
        assert!(later.bindings.is_empty());
        assert!(later.servers.is_empty());
    }

    #[test]
    fn removing_a_camera_drops_ordinary_plugin_bindings_but_keeps_hosted_ones() {
        let mut config = offered(&PluginsConfig::default(), &[for_cameras(&["cam-1"])]).unwrap();
        config.servers.push(
            serde_json::from_value(
                serde_json::json!({"id": "motion", "address": "unix:/tmp/m.sock"}),
            )
            .unwrap(),
        );
        config.bindings.push(binding("motion"));
        config.camera_removed("cam-1", NOW);
        assert_eq!(config.bindings.len(), 1);
        assert_eq!(config.bindings[0].server, "hosted.nw.counter");
    }

    #[test]
    fn a_switched_off_hosted_plugin_is_hidden_then_cleaned_up_after_ninety_days() {
        let mut config = offered(&PluginsConfig::default(), &[for_cameras(&["cam-1"])]).unwrap();
        config.bindings[0].config = serde_json::json!({"lane": 1});
        let gone = offered_at(&config, &[], NOW).unwrap();
        assert_eq!(
            gone.servers[0].managed.as_ref().unwrap().hidden_at,
            Some(NOW)
        );
        assert_eq!(gone.bindings[0].withdrawn_at, Some(NOW));
        // The stamp is not renewed by later checks.
        assert_eq!(offered_at(&gone, &[], NOW + 10 * DAY), None);
        // Back within the time: settings return, the stamp is cleared.
        let back = offered_at(&gone, &[for_cameras(&["cam-1"])], NOW + 10 * DAY).unwrap();
        assert!(back.servers[0].enabled);
        assert_eq!(back.servers[0].managed.as_ref().unwrap().hidden_at, None);
        assert_eq!(back.bindings[0].config, serde_json::json!({"lane": 1}));
        // Not back in 90 days: server and bindings are removed.
        let cleaned = offered_at(&gone, &[], NOW + 91 * DAY).unwrap();
        assert!(cleaned.servers.is_empty() && cleaned.bindings.is_empty());
    }

    #[test]
    fn hidden_hosted_servers_do_not_block_a_new_one_or_fill_the_limits() {
        // An old hidden server (kept for a withdrawn binding) with the same
        // address and key as the new one.
        let old = ServiceEntry {
            cameras: vec!["cam-1".into()],
            ..entry("nw.old", "v1")
        };
        let live = offered(&PluginsConfig::default(), &[old]).unwrap();
        let hidden = offered(&live, &[]).unwrap();
        assert!(!hidden.servers[0].enabled, "kept for its withdrawn camera");
        let (next, problems) = plan(
            &hidden,
            &[entry("nw.new", "v1")],
            Vec::new(),
            &known(),
            NOW,
            None,
        );
        assert!(problems.is_empty(), "{problems:?}");
        let next = next.expect("applied");
        assert!(next
            .servers
            .iter()
            .any(|s| s.id == "hosted.nw.new" && s.enabled));
        assert!(next
            .servers
            .iter()
            .any(|s| s.id == "hosted.nw.old" && !s.enabled));
        // Without the exemption the same two servers are refused.
        let mut refused = next.clone();
        refused.servers[0].enabled = true;
        assert!(refused.validate(["cam-1", "cam-2"]).is_err());
        // Many hidden servers and withdrawn bindings do not count.
        let mut crowded = PluginsConfig::default();
        for n in 0..40u8 {
            crowded.servers.push(
                serde_json::from_value(serde_json::json!({
                    "id": format!("hosted.s{n}"), "address": format!("quic:h{n}.example.test:443"),
                    "enabled": false,
                    "managed": {"service": format!("s{n}"), "instance": "x"}}))
                .unwrap(),
            );
        }
        assert!(crowded.validate(["cam-1"]).is_ok());
        crowded.servers[0].enabled = true;
        let lapsed = || PluginBinding {
            withdrawn: true,
            enabled: false,
            ..binding("hosted.s0")
        };
        crowded.bindings = (0..1100)
            .map(|n| PluginBinding {
                camera_id: format!("gone-{n}"),
                ..lapsed()
            })
            .collect();
        assert!(
            crowded.validate(["cam-1"]).is_ok(),
            "withdrawn bindings are not counted"
        );
    }

    // --- label rename ---

    #[test]
    fn a_rename_changes_only_the_label() {
        let named = ServiceEntry {
            label: Some("Counting".into()),
            ..entry("nw.counter", "v1")
        };
        let config = offered(&PluginsConfig::default(), std::slice::from_ref(&named)).unwrap();
        let renamed = ServiceEntry {
            label: Some("Traffic counts".into()),
            ..named
        };
        let next = offered(&config, &[renamed]).unwrap();
        assert!(crate::plugin_host::same_session(
            &next.servers[0],
            &config.servers[0]
        ));
    }

    // --- pools: one server per part (C9) ---

    fn part(n: u32, cameras: &[&str], container: &str) -> ServiceEntry {
        ServiceEntry {
            part: n,
            container: Some(container.into()),
            cameras: cameras.iter().map(|c| (*c).to_owned()).collect(),
            ..entry("nw.counter", &format!("pool-{container}"))
        }
    }

    #[test]
    fn each_part_of_a_pool_is_its_own_server_with_its_own_cameras() {
        let config = offered(
            &PluginsConfig::default(),
            &[part(0, &["cam-1"], "a"), part(1, &["cam-2"], "b")],
        )
        .unwrap();
        let ids: Vec<&str> = config.servers.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["hosted.nw.counter", "hosted.nw.counter.1"]);
        let bound: Vec<(&str, &str)> = config
            .bindings
            .iter()
            .map(|b| (b.server.as_str(), b.camera_id.as_str()))
            .collect();
        assert_eq!(
            bound,
            [
                ("hosted.nw.counter", "cam-1"),
                ("hosted.nw.counter.1", "cam-2")
            ]
        );
        // The parts share the pool's identity and still validate.
        let cameras = known();
        assert!(config.validate(cameras.iter().map(String::as_str)).is_ok());
        // An entry without a part is part 0, as before.
        assert_eq!(entry("nw.counter", "v1").part, 0);
        // Each part's ticket is kept under its own server.
        let mut second = part(1, &["cam-2"], "b");
        second.ticket = "b.second".into();
        let held = tickets(&[part(0, &["cam-1"], "a"), second]);
        assert_eq!(held["hosted.nw.counter.1"], "b.second");
        assert_eq!(held["hosted.nw.counter"], "a.b");
    }

    #[test]
    fn a_camera_moving_between_parts_keeps_its_settings() {
        let mut config = offered(
            &PluginsConfig::default(),
            &[part(0, &["cam-1", "cam-2"], "a"), part(1, &[], "b")],
        )
        .unwrap();
        for binding in &mut config.bindings {
            binding.config = serde_json::json!({"lane": binding.camera_id});
            binding.stream = Some(nw_analytics_protocol::messages::StreamChoice::Main);
        }
        config.bindings[1].enabled = false; // switched off by its owner
                                            // The pool moves cam-2 to part 1.
        let moved = offered(
            &config,
            &[part(0, &["cam-1"], "a"), part(1, &["cam-2"], "b")],
        )
        .unwrap();
        assert_eq!(moved.bindings.len(), 2, "moved, not copied or reset");
        let cam2 = moved
            .bindings
            .iter()
            .find(|b| b.camera_id == "cam-2")
            .unwrap();
        assert_eq!(cam2.server, "hosted.nw.counter.1");
        assert_eq!(cam2.config, serde_json::json!({"lane": "cam-2"}));
        assert!(cam2.stream.is_some());
        assert!(!cam2.enabled && !cam2.withdrawn, "the owner's choice stays");
        let cam1 = moved
            .bindings
            .iter()
            .find(|b| b.camera_id == "cam-1")
            .unwrap();
        assert!(cam1.enabled && cam1.server == "hosted.nw.counter");
        // And back again.
        let back = offered(
            &moved,
            &[part(0, &["cam-1", "cam-2"], "a"), part(1, &[], "b")],
        )
        .unwrap();
        let cam2 = back
            .bindings
            .iter()
            .find(|b| b.camera_id == "cam-2")
            .unwrap();
        assert_eq!(cam2.server, "hosted.nw.counter");
        assert_eq!(cam2.config, serde_json::json!({"lane": "cam-2"}));
    }

    #[test]
    fn a_part_that_changes_container_keeps_its_server_and_one_that_goes_is_withdrawn() {
        let config = offered(
            &PluginsConfig::default(),
            &[part(0, &["cam-1"], "a"), part(1, &["cam-2"], "b")],
        )
        .unwrap();
        let moved = offered(
            &config,
            &[part(0, &["cam-1"], "a"), part(1, &["cam-2"], "c")],
        )
        .unwrap();
        assert_eq!(moved.servers.len(), 2);
        assert_eq!(moved.servers[1].id, "hosted.nw.counter.1");
        assert_eq!(moved.servers[1].address, "quic:pool-c:443");
        assert_eq!(moved.bindings, config.bindings, "bindings untouched");
        // Part 1 disappears with its camera: hidden, settings kept.
        let fewer = offered(&moved, &[part(0, &["cam-1"], "a")]).unwrap();
        assert!(!fewer.servers[1].enabled);
        assert!(fewer.bindings[1].withdrawn && !fewer.bindings[1].enabled);
    }

    #[test]
    fn an_unreadable_part_keeps_every_server_of_its_service() {
        let config = offered(
            &PluginsConfig::default(),
            &[part(0, &["cam-1"], "a"), part(1, &["cam-2"], "b")],
        )
        .unwrap();
        let problem = vec![HostedProblem {
            service: Some("nw.counter".into()),
            detail: "unreadable".into(),
        }];
        let (next, _) = plan(&config, &[], problem, &known(), NOW, None);
        assert_eq!(next, None);
    }

    /// The portal offers a plugin: it runs only once an owner approved its
    /// server key, for the cameras they approved, and stops when the portal
    /// names another server.
    #[tokio::test]
    async fn a_hosted_plugin_runs_only_as_an_owner_approved_it() {
        let dir = std::env::temp_dir().join(format!("nw-hosted-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::config::AppConfig {
            cameras: ["a", "b"]
                .map(|id| {
                    serde_json::from_value(serde_json::json!({
                        "id": id, "name": id, "url": "rtsp://camera.example.com/main",
                        "transport": "tcp", "notes": "",
                    }))
                    .unwrap()
                })
                .to_vec(),
            ..Default::default()
        };
        let state = RwLock::new(AppState::with_database(
            config,
            dir.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        ));
        let trust = || {
            Some(super::super::approvals::Trust {
                node_id: "node".into(),
                list: Some("list".into()),
            })
        };
        let approvals = Approvals::new(dir.clone(), Box::new(trust), None);
        let offer = |key: &str| {
            let mut entry = entry("count", "plugin.example.com");
            entry.cameras = vec!["a".into(), "b".into()];
            entry.public_key = Some(key.repeat(32));
            Check::Reply(ServicesReply {
                entries: vec![entry],
                problems: Vec::new(),
            })
        };
        let running = || async {
            let st = state.read().await;
            let bound: Vec<String> = st
                .config
                .plugins
                .bindings
                .iter()
                .filter(|binding| binding.enabled)
                .map(|binding| binding.camera_id.clone())
                .collect();
            let said: Vec<String> = st
                .plugins
                .hosted()
                .problems
                .into_iter()
                .map(|problem| problem.detail)
                .collect();
            (bound, said)
        };

        apply(&state, &approvals, offer("ab"), Some("org")).await;
        let waiting = super::super::approvals::WAITING.to_owned();
        assert_eq!(running().await, (vec![], vec![waiting]));

        let approval = serde_json::json!({"service": "count", "public_key": "ab".repeat(32),
            "permissions": HOSTED_PERMISSIONS, "cameras": ["a"]});
        let caller = crate::audit::Caller::portal();
        approvals
            .set_plugin(approval.as_object().unwrap(), &caller, "device")
            .unwrap();
        apply(&state, &approvals, offer("ab"), Some("org")).await;
        let more = super::super::approvals::MORE_CAMERAS.to_owned();
        assert_eq!(running().await, (vec!["a".to_owned()], vec![more]));

        apply(&state, &approvals, offer("cd"), Some("org")).await;
        let changed = super::super::approvals::CHANGED.to_owned();
        assert_eq!(running().await, (vec![], vec![changed]));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
