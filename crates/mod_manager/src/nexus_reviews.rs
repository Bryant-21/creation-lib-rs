//! Reviewed Nexus account requests and bulk batches. Reviews only read local state; the run
//! steps send what was reviewed and nothing else, and stop when the context moved.

use crate::error::{Error, Result};
use crate::nexus::{NexusClient, NexusUser, NxmLink, game_domain, mod_identity, nexus_error};
use crate::op::{CancelToken, Progress};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub type LinkIdentity = (String, u64, u64);

fn account_action(value: &str) -> bool {
    matches!(value, "endorse" | "unendorse" | "track" | "untrack")
}

fn endorsement(value: &str) -> bool {
    matches!(value, "endorse" | "unendorse")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub version: String,
    pub nexus_game: String,
    pub nexus_mod_id: u64,
    pub nexus_file_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileFacts {
    pub id: String,
    pub name: String,
    /// The profile's `_modbox_game` file entry.
    pub game: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFacts {
    pub id: String,
    pub name: String,
    pub game_root: String,
}

/// Everything `destination` reads from the controller.
#[derive(Debug, Clone, Default)]
pub struct DestinationFacts {
    /// Library id and root.
    pub library: Option<(String, String)>,
    pub profile: Option<ProfileFacts>,
    pub target: Option<TargetFacts>,
    /// `[game] gamename` of the instance configuration, the fallback for profile games.
    pub configured_game_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Destination {
    pub library_id: String,
    pub library_root: String,
    pub profile_id: String,
    pub profile_name: String,
    pub target_id: String,
    pub target_name: String,
    pub target_root: String,
    pub game: String,
    pub ready: bool,
}

pub type DestinationPin = (String, String, String, String, String);

pub fn destination(facts: &DestinationFacts) -> Destination {
    let mut result = Destination::default();
    let mut game = String::new();
    if let Some((id, root)) = &facts.library {
        result.library_id = id.clone();
        result.library_root = root.clone();
    }
    if let Some(profile) = &facts.profile {
        result.profile_id = profile.id.clone();
        result.profile_name = profile.name.clone();
        game = game_domain(&profile.game);
        if game.is_empty() && facts.library.is_some() {
            game = game_domain(&facts.configured_game_name);
        }
    }
    if let Some(target) = &facts.target {
        result.target_id = target.id.clone();
        result.target_name = target.name.clone();
        result.target_root = target.game_root.clone();
        game = "fallout4".into();
    }
    result.ready = facts.library.is_some() && facts.profile.is_some() && !game.is_empty();
    result.game = game;
    result
}

pub fn destination_pin(value: &Destination) -> DestinationPin {
    (
        value.library_id.clone(),
        value.profile_id.clone(),
        value.target_id.clone(),
        value.target_root.clone(),
        value.game.clone(),
    )
}

pub fn destination_validate(current: &Destination, expected: &Destination) -> Result<()> {
    if !current.ready || current != expected {
        return Err(Error::invalid(
            "Browser destination changed. Refresh and choose a current library/profile/target.",
        ));
    }
    Ok(())
}

/// What the controller exposes to reviews. `context` is an opaque snapshot of the account,
/// library, profile, target and mod rows: two equal snapshots mean nothing relevant changed.
pub trait Session {
    fn client(&self) -> Option<&NexusClient>;
    fn row(&self, mod_id: &str) -> Option<ModRow>;
    fn context(&self) -> Value;
    fn destination(&self) -> Destination;
    /// Pending browser requests in arrival order.
    fn pending_links(&self) -> Vec<(LinkIdentity, NxmLink)>;
    fn pending_destination(&self, identity: &LinkIdentity) -> Option<DestinationPin>;
    fn transfer_active(&self, identity: &LinkIdentity) -> bool;
    fn downloads_active(&self) -> bool;
    fn rate_blocked(&self) -> bool;
    fn schedule_download(&self, link: &NxmLink) -> Result<()>;
}

fn connected_user(session: &dyn Session) -> Option<(&NexusClient, &NexusUser)> {
    let client = session.client()?;
    Some((client, client.user.as_ref()?))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub mod_id: String,
    pub action: String,
    pub name: String,
    pub game: String,
    pub nexus_mod_id: u64,
    pub file_id: u64,
    pub version: String,
    pub account_name: String,
    pub context: Value,
}

pub fn review(session: &dyn Session, mod_id: &str, requested: &str) -> Result<Review> {
    let mapped = session
        .row(mod_id)
        .filter(|row| !row.nexus_game.is_empty() && row.nexus_mod_id != 0);
    let (Some((_, user)), Some(row)) = (connected_user(session), mapped) else {
        return Err(nexus_error("Connect a session account and select a mapped mod."));
    };
    if !account_action(requested) {
        return Err(nexus_error("Unsupported Nexus account request."));
    }
    if endorsement(requested) && row.version.is_empty() {
        return Err(nexus_error(
            "Set the installed published version before reviewing an endorsement request.",
        ));
    }
    Ok(Review {
        mod_id: mod_id.into(),
        action: requested.into(),
        name: row.name,
        game: row.nexus_game,
        nexus_mod_id: row.nexus_mod_id,
        file_id: row.nexus_file_id,
        version: row.version,
        account_name: user.name.clone(),
        context: session.context(),
    })
}

pub fn review_validate(session: &dyn Session, plan: &Review) -> Result<()> {
    let changed = || {
        nexus_error(
            "Account, target, profile or installed metadata changed. Review the account request again.",
        )
    };
    if plan.context != session.context() {
        return Err(changed());
    }
    if review(session, &plan.mod_id, &plan.action)? != *plan {
        return Err(changed());
    }
    Ok(())
}

/// Item ids and identities: account batches use mod ids and Nexus identities, download batches
/// use the request identity for both.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ItemKey {
    Mod(String),
    Nexus(String, u64),
    Link(String, u64, u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: ItemKey,
    pub name: String,
    pub identity: ItemKey,
    pub version: String,
    pub issue: String,
    pub link: Option<NxmLink>,
    pub file_id: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BulkReview {
    pub kind: String,
    pub action: String,
    pub account: String,
    pub context: Value,
    pub destination: Destination,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BulkResult {
    pub rows: Vec<(ItemKey, String)>,
    pub stopped: bool,
    pub retry_after: i64,
}

fn distinct<T: Ord + Clone>(values: &[T]) -> Vec<T> {
    let mut seen = BTreeSet::new();
    values
        .iter()
        .filter(|value| seen.insert((*value).clone()))
        .cloned()
        .collect()
}

pub fn bulk_account(session: &dyn Session, ids: &[String], requested: &str) -> Result<BulkReview> {
    let Some((_, user)) = connected_user(session).filter(|_| account_action(requested)) else {
        return Err(nexus_error(
            "Connect an account and choose a supported account action.",
        ));
    };
    let selected = distinct(ids);
    if selected.is_empty() || selected.len() > 20 {
        return Err(Error::invalid(
            "Select between one and 20 mods for an account batch.",
        ));
    }
    let mut items = Vec::new();
    for id in selected {
        let row = session.row(&id).ok_or_else(|| {
            Error::invalid("Selected profile mods changed. Review the selection again.")
        })?;
        let mut issue = if row.nexus_game.is_empty() || row.nexus_mod_id == 0 {
            "No known Nexus identity"
        } else {
            ""
        };
        if matches!(row.kind.as_str(), "separator" | "foreign") {
            issue = "Select an installed mod";
        }
        if issue.is_empty() && mod_identity(&row.nexus_game, &json!(row.nexus_mod_id)).is_err() {
            issue = "Unsupported Nexus identity";
        }
        if endorsement(requested) && row.version.is_empty() {
            issue = "Installed published version is unknown";
        }
        items.push(Item {
            id: ItemKey::Mod(row.id),
            name: row.name,
            identity: ItemKey::Nexus(row.nexus_game, row.nexus_mod_id),
            version: row.version,
            issue: issue.into(),
            link: None,
            file_id: row.nexus_file_id,
        });
    }
    Ok(BulkReview {
        kind: "account".into(),
        action: requested.into(),
        account: user.name.clone(),
        context: session.context(),
        destination: session.destination(),
        items,
    })
}

fn download_issue(
    session: &dyn Session,
    identity: &LinkIdentity,
    link: &NxmLink,
    destination: &Destination,
    user: &NexusUser,
) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    link.check_expiry(now)?;
    if link.game != destination.game {
        return Err(nexus_error("Request game differs from the selected profile"));
    }
    if session
        .pending_destination(identity)
        .is_some_and(|pin| pin != destination_pin(destination))
    {
        return Err(nexus_error("Request is bound to another library/profile/target"));
    }
    if session.transfer_active(identity) {
        return Err(nexus_error("Already active or queued"));
    }
    if link.user_id != 0 && link.user_id as i64 != user.user_id {
        return Err(nexus_error("Browser link belongs to another account"));
    }
    if !user.premium && (link.key.is_empty() || link.expires == 0 || link.user_id == 0) {
        return Err(nexus_error("Free account needs a fresh authenticated browser link"));
    }
    Ok(())
}

pub fn bulk_downloads(session: &dyn Session) -> Result<BulkReview> {
    let destination = session.destination();
    let user = match connected_user(session) {
        Some((_, user)) if destination.ready => user,
        _ => {
            return Err(nexus_error(
                "Open a known-game profile and connect a session account before reviewing downloads.",
            ));
        }
    };
    let mut items = Vec::new();
    for (identity, link) in session.pending_links().into_iter().take(20) {
        let issue = match download_issue(session, &identity, &link, &destination, user) {
            Ok(()) => String::new(),
            Err(Error::Nexus { message, .. }) => message,
            Err(error) => return Err(error),
        };
        let key = ItemKey::Link(identity.0, identity.1, identity.2);
        items.push(Item {
            id: key.clone(),
            name: link.label(),
            identity: key,
            version: String::new(),
            issue,
            link: Some(link),
            file_id: 0,
        });
    }
    if items.is_empty() {
        return Err(nexus_error("No pending browser requests to review."));
    }
    Ok(BulkReview {
        kind: "downloads".into(),
        action: "queue".into(),
        account: user.name.clone(),
        context: session.context(),
        destination,
        items,
    })
}

/// Checks `selected` against the reviewed `plan` and a fresh review; returns the items to send.
pub fn bulk_validate(
    session: &dyn Session,
    plan: &BulkReview,
    selected: &[ItemKey],
) -> Result<Vec<Item>> {
    if plan.context != session.context() || plan.destination != session.destination() {
        return Err(nexus_error(
            "Account or destination context changed. Review this batch again.",
        ));
    }
    let account = plan.kind == "account";
    if account {
        if session.downloads_active() {
            return Err(nexus_error(
                "Pause or finish transfers before sending a reviewed account batch.",
            ));
        }
        if session.rate_blocked() {
            return Err(nexus_error(
                "Account batches are waiting for Nexus rate-limit backoff.",
            ));
        }
    }
    let selected: BTreeSet<_> = selected.iter().cloned().collect();
    let items: Vec<Item> = plan
        .items
        .iter()
        .filter(|item| selected.contains(&item.id))
        .cloned()
        .collect();
    let ids: BTreeSet<_> = items.iter().map(|item| item.id.clone()).collect();
    if items.is_empty() || selected != ids || items.iter().any(|item| !item.issue.is_empty()) {
        return Err(Error::invalid("Choose available items from the reviewed batch."));
    }
    let fresh = if account {
        let all: Vec<String> = plan
            .items
            .iter()
            .filter_map(|item| match &item.id {
                ItemKey::Mod(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        bulk_account(session, &all, &plan.action)?
    } else {
        bulk_downloads(session)?
    };
    if &fresh != plan {
        return Err(nexus_error(
            "Reviewed requests or installed versions changed. Review the batch again.",
        ));
    }
    let mut versions: BTreeMap<&ItemKey, &str> = BTreeMap::new();
    for item in &items {
        if endorsement(&plan.action)
            && versions
                .get(&item.identity)
                .is_some_and(|previous| *previous != item.version)
        {
            return Err(Error::invalid(
                "Choose one installed version per Nexus mod identity for an endorsement batch.",
            ));
        }
        versions.insert(&item.identity, &item.version);
    }
    Ok(items)
}

/// Sends the validated account items one by one. Auth and rate-limit failures stop the rest;
/// every sent request stays "unconfirmed" until the account state is refreshed.
pub fn bulk_run(
    session: &dyn Session,
    plan: &BulkReview,
    items: &[Item],
    cancel: &CancelToken,
    progress: &dyn Progress,
) -> Result<BulkResult> {
    let client = session
        .client()
        .ok_or_else(|| nexus_error("Connect an account and choose a supported account action."))?;
    let mut result = BulkResult::default();
    let mut seen = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let row = |text: &str| (item.id.clone(), text.to_owned());
        if result.stopped {
            result.rows.push(row("Not sent"));
            continue;
        }
        if seen.contains(&item.identity) {
            result.rows.push(row("Same Nexus identity: request already sent once"));
            continue;
        }
        if cancel.is_cancelled() || plan.context != session.context() {
            result.stopped = true;
            result.rows.push(row("Not sent: batch stopped"));
            continue;
        }
        seen.insert(item.identity.clone());
        let ItemKey::Nexus(game, id) = &item.identity else {
            return Err(Error::invalid("Reviewed account items carry Nexus identities."));
        };
        let sent = match plan.action.as_str() {
            "endorse" => client.endorse(game, *id, &item.version),
            "unendorse" => client.unendorse(game, *id, &item.version),
            other => client.track(game, *id, other == "track"),
        };
        match sent {
            Ok(_) => result
                .rows
                .push(row("Request accepted; refresh account state to verify")),
            Err(Error::Nexus {
                retry_after,
                http_status,
                ..
            }) => {
                result
                    .rows
                    .push(row("Remote outcome unconfirmed; refresh before retrying"));
                if matches!(http_status, Some(401 | 403 | 429)) {
                    result.stopped = true;
                    result.retry_after = (retry_after as i64).clamp(60, 86400);
                }
            }
            Err(error) => return Err(error),
        }
        progress.report(
            Some((index + 1) as f64 / items.len() as f64),
            &format!(
                "Processed {} of {} reviewed account items",
                index + 1,
                items.len()
            ),
        );
    }
    Ok(result)
}

/// Queues the validated browser requests on the download scheduler; installation stays a
/// separate review.
pub fn bulk_queue(
    session: &dyn Session,
    plan: &BulkReview,
    selected: &[ItemKey],
) -> Result<BulkResult> {
    let mut result = BulkResult::default();
    for item in bulk_validate(session, plan, selected)? {
        let link = item
            .link
            .as_ref()
            .ok_or_else(|| Error::invalid("Reviewed download items carry their request."))?;
        let status = match session.schedule_download(link) {
            Ok(()) => "Queued for owned download; installation requires review".to_owned(),
            Err(Error::Invalid(message)) | Err(Error::Nexus { message, .. }) => {
                format!("Not queued: {message}")
            }
            Err(error) => return Err(error),
        };
        result.rows.push((item.id, status));
    }
    Ok(result)
}

/// What this window did with a browser request another window routed to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received {
    /// Queued here; the window shows its Nexus tab.
    Delivered,
    /// Its destination no longer matches this window; the receipt is cleared and the caller
    /// routes the link again.
    Stale,
}

/// Accepts `request` into the controller when its pinned destination still matches the
/// current library, profile and target.
pub fn receive(
    controller: &mut crate::controller::Controller,
    inbox: &crate::nxm_instances::Inbox,
    request: &crate::nxm_instances::Request,
) -> Result<Received> {
    let routed = (|| {
        let pinned = request
            .destination
            .as_ref()
            .ok_or_else(|| Error::invalid("The browser request has no pinned destination."))?;
        let context = &pinned.context;
        let expected = Destination {
            library_id: context.library_id.clone(),
            library_root: context.library_root.clone(),
            profile_id: context.profile_id.clone(),
            profile_name: context.profile_name.clone(),
            target_id: context.target_id.clone(),
            target_name: context.target_name.clone(),
            target_root: context.target_root.clone(),
            game: context.game.clone(),
            ready: context.ready,
        };
        let current = controller.destination();
        destination_validate(&current, &expected)?;
        controller.state.nexus.nexus_game = current.game.clone();
        controller.accept_nxm_link(request.link.clone(), Some(&current))
    })();
    match routed {
        Ok(_) => {}
        Err(Error::Invalid(_) | Error::Nexus { .. }) => {
            inbox.mark(request, "stale")?;
            inbox.discard(request)?;
            return Ok(Received::Stale);
        }
        Err(error) => return Err(error),
    }
    if let Err(Error::Io(_) | Error::Invalid(_)) = inbox.mark(request, "delivered") {
        controller.state.status = "Browser link is queued here, but its delivery receipt could not be updated. Review this queue before retrying; no download was started.".into();
    }
    Ok(Received::Delivered)
}
