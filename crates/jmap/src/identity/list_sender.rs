/*
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Optional JMAP-only sender grants. Nothing is added to the account, address
//! cache, persistent identities or SMTP authentication. The owner projects a
//! read-only JSON array outside the writable data volume. Never cache a grant.

mod permissions;

use common::{Server, auth::AccessToken};
use jmap_proto::types::state::State;
use permissions::ListAccess;
use registry::{
    pickle::{Pickle, PickledStream, unpickle_sender_list},
    schema::{
        prelude::UTCDateTime,
        structs::{Account, Domain, MailingList},
    },
    types::{EnumImpl, ObjectImpl},
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
};
pub(crate) use store::registry::write::list_senders_enabled as enabled;
use store::{
    ValueKey,
    write::{RegistryClass, ValueClass, serialize::RawValue},
    xxhash_rust::xxh3::Xxh3,
};
use types::id::Id;

const MAX_BYTES: u64 = 64 * 1024;
// EmailSubmission stores a u32 identity id. Never shadow a real identity.
const LIST_FLAG: u32 = 1 << 31;

#[derive(Clone, Deserialize, Hash, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ListSender {
    account_id: Id,
    account_created_at: String,
    account_address: String,
    list_id: Id,
    list_generation: String,
    pub(crate) list_address: String,
}

impl ListSender {
    pub(crate) fn identity_id(&self) -> u32 {
        self.list_id.document_id() | LIST_FLAG
    }

    fn requested(&self, actor_id: u32, account_id: u32, identity_id: Option<u32>) -> bool {
        actor_id == account_id
            && self.account_id == Id::from(account_id)
            && identity_id.is_none_or(|id| self.identity_id() == id)
    }

    fn matches(
        &self,
        account: &Account,
        domain: &Domain,
        list: &MailingList,
        generation: u128,
    ) -> bool {
        let Account::User(user) = account else {
            return false;
        };
        domain.enable
            && self.list_generation == format!("{generation:032x}")
            && user.domain_id == list.domain_id
            && user.created_at.is_valid()
            && user.created_at.to_string() == self.account_created_at
            && format!("{}@{}", user.name, domain.name) == self.account_address
            && format!("{}@{}", list.name, domain.name) == self.list_address
            && list.recipients.contains(&self.account_address)
    }

    pub(crate) fn permits_submission(
        &self,
        account: &str,
        envelope: &email::submission::Address,
        message: &[u8],
    ) -> bool {
        // No deferred delivery or extra SMTP parameters on delegated sends.
        account == self.account_address
            && envelope.email == self.list_address
            && envelope.parameters.as_ref().is_none_or(|p| p.is_empty())
            && self.matches_headers(message)
    }

    pub(crate) async fn current(&self, server: &Server) -> trc::Result<bool> {
        let id = self.account_id.document_id();
        Ok(authorized(server, id, id, Some(self.identity_id()))
            .await?
            .contains(self))
    }
}

// Limit the file to canonical, literal primary addresses. No catchalls,
// subaddress stripping, wildcards, display names or address-list syntax.
fn address_domain(value: &str) -> Option<&str> {
    let (local, domain) = value.split_once('@')?;
    (value.len() <= 254
        && utils::sanitize_email(value).as_deref() == Some(value)
        && local.len() <= 64
        && local
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        && !domain.contains('_')
        && domain.split('.').all(|part| part.len() <= 63))
    .then_some(domain)
}

fn parse(bytes: &[u8]) -> Option<Vec<ListSender>> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let grants = serde_json::from_slice::<Vec<ListSender>>(bytes).ok()?;
    let mut seen = HashSet::new();
    for grant in &grants {
        let domain = address_domain(&grant.account_address)?;
        if grant.account_id.id() > u64::from(store::write::MAX_ACCOUNT_ID)
            || grant.list_id.id() >= (LIST_FLAG - 1) as u64
            || grant.list_generation.len() != 32
            || !grant
                .list_generation
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || grant.list_generation == "00000000000000000000000000000000"
            || !grant
                .account_created_at
                .parse::<UTCDateTime>()
                .is_ok_and(|stamp| {
                    stamp.is_valid() && stamp.to_string() == grant.account_created_at
                })
            || grant.account_address == grant.list_address
            || address_domain(&grant.list_address)? != domain
            || !seen.insert((grant.account_id, grant.list_id))
        {
            return None;
        }
    }
    Some(grants)
}

#[cfg(unix)]
fn read_grants() -> Option<Vec<ListSender>> {
    use std::{fs, os::unix::fs::MetadataExt, path::Path};

    let path = Path::new(store::registry::write::LIST_SENDERS_FILE);
    for dir in path.parent()?.ancestors() {
        let meta = fs::symlink_metadata(dir).ok()?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return None;
        }
    }
    read_projection(path, 0)
}

#[cfg(unix)]
fn read_projection(path: &std::path::Path, owner: u32) -> Option<Vec<ListSender>> {
    use std::{fs, io::Read, os::unix::fs::MetadataExt};

    let root = path.parent()?;
    // A projected volume uses a ..data link. Follow it only inside the
    // dedicated root and inspect the actual inode, not just the symlink.
    let resolved = path.canonicalize().ok()?;
    if !resolved.starts_with(root) {
        return None;
    }
    for dir in resolved
        .parent()?
        .ancestors()
        .take_while(|dir| *dir != root)
    {
        let meta = fs::symlink_metadata(dir).ok()?;
        if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 {
            return None;
        }
    }
    let before = fs::symlink_metadata(&resolved).ok()?;
    if !before.is_file()
        || before.uid() != owner
        || before.mode() & 0o222 != 0
        || before.len() > MAX_BYTES
    {
        return None;
    }
    let file = fs::File::open(&resolved).ok()?;
    let meta = file.metadata().ok()?;
    if (meta.dev(), meta.ino(), meta.mode(), meta.uid())
        != (before.dev(), before.ino(), before.mode(), before.uid())
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    // Fail closed if the owner rotated the projection during the read.
    let current = fs::metadata(path).ok()?;
    if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
        return None;
    }
    parse(&bytes)
}

#[cfg(not(unix))]
fn read_grants() -> Option<Vec<ListSender>> {
    None
}

// Virtual identities have no change log. Reserve an impossible page range
// for their opaque state, including both the stored and visible identities.
pub(crate) fn state(stored: State, senders: &[ListSender]) -> State {
    if senders.is_empty() {
        return stored;
    }
    let mut hash = Xxh3::new();
    stored.get_change_id().hash(&mut hash);
    senders.hash(&mut hash);
    State::new_intermediate(u64::MAX, u64::MAX, (hash.finish() as usize).max(1))
}

pub(crate) fn projected(state: &State) -> bool {
    matches!(state, State::Intermediate(page) if page.from_id == u64::MAX)
}

// The SMTP session verifies the envelope only. Keep ordinary JMAP identities
// from impersonating a list in the visible author fields, even with no grants.
pub(crate) fn ordinary_sender(addresses: &[String], envelope: &str, message: &[u8]) -> bool {
    use mail_parser::{HeaderName, MessageParser};
    let permitted = |value: &str| addresses.iter().any(|a| a.eq_ignore_ascii_case(value));
    if !permitted(envelope) {
        return false;
    }
    let Some(message) = MessageParser::default().parse_headers(message) else {
        return false;
    };
    let mut seen = [false; 4];
    for header in message.headers().iter() {
        let index = match header.name() {
            HeaderName::From => 0,
            HeaderName::Sender => 1,
            HeaderName::ResentFrom => 2,
            HeaderName::ResentSender => 3,
            _ => continue,
        };
        let Some(list) = header.value().as_address() else {
            return false;
        };
        let mut authors = list.mailboxes();
        let Some(author) = authors.next() else {
            return false;
        };
        if seen[index]
            || list.has_groups()
            || !author.address().is_some_and(permitted)
            || author
                .name()
                .is_some_and(|name| name.contains('@') && !permitted(name))
            || authors.next().is_some()
        {
            return false;
        }
        seen[index] = true;
    }
    seen[0]
}

// Always read the primary, even when other directory queries use a replica.
async fn fresh<T: ObjectImpl>(server: &Server, id: Id) -> trc::Result<Option<RawValue>> {
    server
        .registry()
        .store()
        .get_value_fresh(ValueKey::from(ValueClass::Registry(RegistryClass::Item {
            object_id: T::OBJECT.to_id(),
            item_id: id.id(),
        })))
        .await
}

async fn fresh_object<T: ObjectImpl + Pickle>(server: &Server, id: Id) -> trc::Result<Option<T>> {
    Ok(fresh::<T>(server, id)
        .await?
        .and_then(|raw| T::unpickle(&mut PickledStream::new(&raw.0)?)))
}

async fn current_list(server: &Server, id: Id) -> trc::Result<Option<(MailingList, u128)>> {
    let Some((list, generation)) = fresh::<MailingList>(server, id)
        .await?
        .and_then(|raw| unpickle_sender_list(&raw.0))
    else {
        return Ok(None);
    };
    #[cfg(feature = "enterprise")]
    if list.member_tenant_id.is_some() {
        return Ok(None);
    }
    Ok(Some((list, generation)))
}

async fn current_domain(server: &Server, id: Id) -> trc::Result<Option<Domain>> {
    let domain = fresh_object::<Domain>(server, id).await?;
    #[cfg(feature = "enterprise")]
    if domain
        .as_ref()
        .is_some_and(|domain| domain.member_tenant_id.is_some())
    {
        return Ok(None);
    }
    Ok(domain.filter(|domain| domain.enable))
}

pub(crate) async fn generation(
    server: &Server,
    token: &AccessToken,
    id: Id,
) -> trc::Result<Option<String>> {
    if !enabled() || !ListAccess::Provision.token_allows(token) {
        return Err(trc::JmapEvent::Forbidden.into_err());
    }
    let Some(Account::User(admin)) =
        fresh_object::<Account>(server, token.account_id().into()).await?
    else {
        return Err(trc::JmapEvent::Forbidden.into_err());
    };
    if !ListAccess::Provision.allows(server, &admin).await?
        || current_domain(server, admin.domain_id).await?.is_none()
    {
        return Err(trc::JmapEvent::Forbidden.into_err());
    }
    if let Some((list, generation)) = current_list(server, id).await?
        && current_domain(server, list.domain_id).await?.is_some()
    {
        return Ok(Some(format!("{generation:032x}")));
    }
    Ok(None)
}

// Retain any credential and OAuth restrictions in addition to checking the
// current account. No grant may target the invalid account sentinel.
pub(crate) fn actor(token: &AccessToken) -> u32 {
    if ListAccess::Send.token_allows(token) {
        token.account_id()
    } else {
        u32::MAX
    }
}

pub(crate) async fn authorized(
    server: &Server,
    actor_id: u32,
    account_id: u32,
    identity_id: Option<u32>,
) -> trc::Result<Vec<ListSender>> {
    if actor_id != account_id || identity_id.is_some_and(|id| id & LIST_FLAG == 0) || !enabled() {
        return Ok(Vec::new());
    }
    let Some(mut grants) = tokio::task::spawn_blocking(read_grants)
        .await
        .ok()
        .flatten()
    else {
        return Ok(Vec::new());
    };
    grants.retain(|grant| grant.requested(actor_id, account_id, identity_id));
    if grants.is_empty() {
        return Ok(grants);
    }

    // Bypass the account and recipient caches. The registry is authoritative
    // for disabled/deleted domains, account reuse and current direct members.
    let Some(account) = fresh_object::<Account>(server, account_id.into()).await? else {
        return Ok(Vec::new());
    };
    let Account::User(user) = &account else {
        return Ok(Vec::new());
    };
    if !ListAccess::Send.allows(server, user).await? {
        return Ok(Vec::new());
    }
    let Some(domain) = current_domain(server, user.domain_id).await? else {
        return Ok(Vec::new());
    };
    let mut allowed = Vec::new();
    for grant in grants {
        if let Some((list, generation)) = current_list(server, grant.list_id).await?
            && grant.matches(&account, &domain, &list, generation)
        {
            allowed.push(grant);
        }
    }
    allowed.sort_unstable_by_key(ListSender::identity_id);
    Ok(allowed)
}

impl ListSender {
    // Only accept one literal From and optional matching Sender/Reply-To.
    // Avoid permissive recovery of malformed address lists and obsolete syntax.
    fn matches_headers(&self, message: &[u8]) -> bool {
        let mut seen = [false; 3];
        let mut allow_continuation = false;
        for raw in message.split_inclusive(|b| *b == b'\n') {
            let Some(line) = raw.strip_suffix(b"\n") else {
                return false;
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                return seen[0];
            }
            if line.iter().any(|b| b.is_ascii_control() && *b != b'\t') {
                return false;
            }
            if matches!(line.first(), Some(b' ' | b'\t')) {
                if !allow_continuation {
                    return false;
                }
                continue;
            }
            let Some(colon) = line.iter().position(|b| *b == b':') else {
                return false;
            };
            let name = &line[..colon];
            if name.is_empty()
                || !name.iter().all(u8::is_ascii_graphic)
                || name.eq_ignore_ascii_case(b"Return-Path")
                || name
                    .get(..7)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"Resent-"))
            {
                return false;
            }
            let Some(index) = [b"From".as_slice(), b"Sender", b"Reply-To"]
                .iter()
                .position(|field| name.eq_ignore_ascii_case(field))
            else {
                allow_continuation = true;
                continue;
            };
            allow_continuation = false;
            if seen[index] || !single_mailbox(line[colon + 1..].trim_ascii(), &self.list_address) {
                return false;
            }
            seen[index] = true;
        }
        false
    }
}

fn single_mailbox(raw: &[u8], expected: &str) -> bool {
    if raw == expected.as_bytes() {
        return true;
    }
    let Some(name) = raw
        .strip_suffix(b">")
        .and_then(|rest| rest.strip_suffix(expected.as_bytes()))
        .and_then(|rest| rest.strip_suffix(b"<"))
    else {
        return false;
    };
    let name = name.trim_ascii();
    let display = name
        .strip_prefix(b"\"")
        .and_then(|s| s.strip_suffix(b"\""))
        .unwrap_or(name);
    display
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(b))
}

#[cfg(test)]
mod tests;
