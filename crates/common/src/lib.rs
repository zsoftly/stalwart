/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#![warn(clippy::large_futures)]

use crate::auth::{AccessTokenInner, EmailAddress, TokenScope};
use crate::manager::application::WebApplications;
use crate::network::asn::AsnGeoLookupData;
use crate::network::memory::MemoryBudget;
// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use crate::auth::TenantCache;
// SPDX-SnippetEnd
use crate::{
    auth::{AccountCache, DomainCache, EmailCache, MailingListCache, RoleCache},
    cache::{
        email::{IdIndex, ThreadRange},
        http_auth::{GrantRevocations, HttpAuthEntries},
        large::{LargeMessageCaches, LargeResourceCaches},
        swap::evict::SwapEviction,
    },
    config::{
        mailstore::{
            email::EmailConfig,
            imap::ImapConfig,
            scripts::Scripting,
            spamfilter::{SpamClassifier, SpamFilterConfig, SpamLookup},
        },
        smtp::auth::DkimSigners,
    },
    ipc::TrainTaskController,
    network::security::BlockedIps,
    storage::metadata::MetadataViewerCache,
};
use ahash::AHashMap;
use arc_swap::ArcSwap;
use auth::oauth::config::OAuthConfig;
use calcard::common::timezone::Tz;
use compact_str::CompactString;
use config::{
    blob::BlobConfig,
    groupware::GroupwareConfig,
    mailstore::jmap::JmapConfig,
    metadata::MetadataConfig,
    network::Network,
    smtp::{
        SmtpConfig,
        resolver::{MtaStsEntry, Tlsa},
    },
    storage::Storage,
    telemetry::Metrics,
};
use gateway::resolver::{KeyCacheKey, KeyEntry};
use ipc::{BroadcastEvent, PushEvent, QueueEvent, ReportingEvent, subscribers::PushSubscribers};
use mail_auth::{Mx, Negative, RecordSet, TxtRecord};
use parking_lot::{Mutex, RwLock};
use rustls::sign::CertifiedKey;
use std::sync::atomic::AtomicU64;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, OnceLock, Weak, atomic::AtomicBool},
    time::Duration,
};
use store::InMemoryStore;
use tinyvec::TinyVec;
use tokio::sync::{Notify, OnceCell, Semaphore, mpsc};
use tokio_rustls::TlsConnector;
use types::{acl::AclGrant, metadata::MetadataKinds, special_use::SpecialUse};
use utils::{
    cache::{Cache, CacheWithTtl, SpillCache},
    snowflake::SnowflakeIdGenerator,
};

// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use bytes::Bytes;
#[cfg(feature = "enterprise")]
use manager::application::Resource;
// SPDX-SnippetEnd

pub mod auth;
pub mod cache;
pub mod config;
pub mod expr;
pub mod gateway;
pub mod i18n;
pub mod ipc;
pub mod manager;
pub mod network;
pub mod scripts;
pub mod sharing;
pub mod storage;
pub mod telemetry;

// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL

#[cfg(feature = "enterprise")]
pub mod enterprise;

// SPDX-SnippetEnd

pub use psl;

pub static VERSION_PRIVATE: &str = env!("CARGO_PKG_VERSION");
pub static VERSION_PUBLIC: &str = "1.0.0";

pub static USER_AGENT: &str = "Stalwart/1.0.0";
pub static DAEMON_NAME: &str = concat!("Stalwart v", env!("CARGO_PKG_VERSION"),);
pub static PROD_ID: &str = "-//Stalwart Labs LLC//Stalwart Server//EN";

/*

Schema history:

1 - v0.12.0
2 - v0.12.4
3 - v0.13.0
4 - v0.14.0
5 - v0.15.0
6 - v0.16.0
7 - v1.0.0

*/

pub const DATABASE_SCHEMA_VERSION_BASE: u32 = 7;
pub const DATABASE_SCHEMA_OSS_FLAG: u32 = 1 << 31;

#[cfg(feature = "enterprise")]
pub const DATABASE_SCHEMA_VERSION: u32 = DATABASE_SCHEMA_VERSION_BASE;
#[cfg(not(feature = "enterprise"))]
pub const DATABASE_SCHEMA_VERSION: u32 = DATABASE_SCHEMA_VERSION_BASE | DATABASE_SCHEMA_OSS_FLAG;

pub const LONG_1D_SLUMBER: Duration = Duration::from_secs(60 * 60 * 24);
pub const LONG_1Y_SLUMBER: Duration = Duration::from_secs(60 * 60 * 24 * 365);

pub const IPC_CHANNEL_BUFFER: usize = 1024;

pub const KV_ACME: u8 = 0;
pub const KV_OAUTH: u8 = 1;
pub const KV_RATE_LIMIT_RCPT: u8 = 2;
pub const KV_RATE_LIMIT_SCAN: u8 = 3;
pub const KV_RATE_LIMIT_LOITER: u8 = 4;
pub const KV_RATE_LIMIT_AUTH: u8 = 5;
pub const KV_RATE_LIMIT_SMTP: u8 = 6;
pub const KV_RATE_LIMIT_CONTACT: u8 = 7;
pub const KV_RATE_LIMIT_HTTP_AUTHENTICATED: u8 = 8;
pub const KV_RATE_LIMIT_HTTP_ANONYMOUS: u8 = 9;
pub const KV_RATE_LIMIT_IMAP: u8 = 10;
pub const KV_QUOTA_BLOB: u8 = 11;
pub const KV_RATE_LIMIT_AVAILABILITY: u8 = 12;
pub const KV_GREYLIST: u8 = 13;
pub const KV_LOCK_QUEUE_MESSAGE: u8 = 14;
pub const KV_LOCK_TASK: u8 = 15;
pub const KV_LOCK_DAV: u8 = 16;
pub const KV_LOCK_SEARCH_INDEX: u8 = 17;
pub const KV_OAUTH_CIMD: u8 = 18;
pub const KV_RATE_LIMIT_CIMD: u8 = 19;
pub const KV_KEY_LOOKUP: u8 = 20;

#[derive(Clone)]
pub struct Server {
    pub inner: Arc<Inner>,
    pub core: Arc<Core>,
}

pub struct Inner {
    pub shared_core: ArcSwap<Core>,
    pub data: Data,
    pub cache: Caches,
    pub ipc: Ipc,
}

#[allow(clippy::type_complexity)]
pub struct Data {
    pub spam_classifier: ArcSwap<SpamClassifier>,

    pub tls_certificates: ArcSwap<AHashMap<Box<str>, Arc<CertifiedKey>>>,
    pub tls_self_signed_cert: Option<Arc<CertifiedKey>>,

    pub blocked_ips: RwLock<BlockedIps>,
    pub lookup_stores: ArcSwap<AHashMap<Box<str>, InMemoryStore>>,

    pub asn_geo_data: AsnGeoLookupData,
    pub password_verifier: directory::core::verifier::PasswordVerifier,

    pub jmap_id_gen: SnowflakeIdGenerator,
    pub queue_id_gen: SnowflakeIdGenerator,
    pub span_id_gen: SnowflakeIdGenerator,
    pub registry_id_gen: SnowflakeIdGenerator,
    pub queue_status: AtomicBool,

    pub applications: WebApplications,
    pub logos: Mutex<AHashMap<Box<str>, LogoCache>>,

    pub smtp_connectors: TlsConnectors,
    pub memory_budget: MemoryBudget,

    pub harvest_tasks: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct LogoCache {
    domain_id: u32,
    // SPDX-SnippetBegin
    // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
    // SPDX-License-Identifier: LicenseRef-SEL
    #[cfg(feature = "enterprise")]
    tenant_id: Option<u32>,
    #[cfg(feature = "enterprise")]
    data: Option<Resource<Bytes>>,
    // SPDX-SnippetEnd
}

pub struct Caches {
    pub swap: crate::cache::swap::SwapTier,
    pub revalidate: crate::cache::RevalidateInterval,

    pub access_tokens: SpillCache<u32, Arc<AccessTokenInner>>,
    pub http_auth: HttpAuthEntries,
    pub grant_revocations: GrantRevocations,

    pub messages: Cache<u32, Arc<MessageStoreCache>, SwapEviction>,
    pub messages_large: LargeMessageCaches,
    pub resources_large: LargeResourceCaches,
    pub files: Cache<u32, Arc<GroupwareResources>, SwapEviction>,
    pub contacts: Cache<u32, Arc<GroupwareResources>, SwapEviction>,
    pub events: Cache<u32, Arc<GroupwareResources>, SwapEviction>,
    pub scheduling: Cache<u32, Arc<GroupwareResources>, SwapEviction>,
    pub metadata_viewers: MetadataViewerCache,

    pub emails: Cache<EmailAddress, EmailCache>,
    pub emails_negative: CacheWithTtl<EmailAddress, ()>,
    pub domain_names: Cache<CompactString, u32>,
    pub domain_names_negative: CacheWithTtl<CompactString, ()>,

    pub domains: Cache<u32, Arc<DomainCache>>,
    pub accounts: Cache<u32, Arc<AccountCache>>,
    pub roles: Cache<u32, Arc<RoleCache>>,
    // SPDX-SnippetBegin
    // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
    // SPDX-License-Identifier: LicenseRef-SEL
    #[cfg(feature = "enterprise")]
    pub tenants: Cache<u32, Arc<TenantCache>>,
    // SPDX-SnippetEnd
    pub lists: Cache<u32, Arc<MailingListCache>>,

    pub dkim_signers: Cache<u32, Arc<DkimSigners>>,
    pub external_public_keys: CacheWithTtl<KeyCacheKey, Option<Arc<KeyEntry>>>,

    pub dns_txt: CacheWithTtl<Box<str>, TxtRecord>,
    pub dns_mx: CacheWithTtl<Box<str>, Result<RecordSet<Mx>, Negative>>,
    pub dns_ptr: CacheWithTtl<IpAddr, Result<RecordSet<Box<str>>, Negative>>,
    pub dns_ipv4: CacheWithTtl<Box<str>, Result<RecordSet<Ipv4Addr>, Negative>>,
    pub dns_ipv6: CacheWithTtl<Box<str>, Result<RecordSet<Ipv6Addr>, Negative>>,
    pub dns_tlsa: CacheWithTtl<Box<str>, Option<Arc<Tlsa>>>,
    pub dns_mta_sts: CacheWithTtl<Box<str>, MtaStsEntry>,
    pub spam_lookup: CacheWithTtl<Box<str>, SpamLookup>,

    pub directory_recipients: CacheWithTtl<Box<str>, ()>,
    pub directory_recipients_ttl: Duration,

    pub negative_cache_ttl: Duration,
}

#[derive(Debug, Clone)]
pub struct MessageStoreCache {
    pub emails: Arc<MessagesCache>,
    pub mailboxes: Arc<MailboxesCache>,
    pub update_lock: Arc<MessageUpdateLock>,
    pub refresh: Arc<RefreshState>,
    pub last_change_id: u64,
    pub size: u64,
    pub verification: Verification,
}

#[derive(Debug, Default)]
pub struct RefreshState {
    pub deltas: Box<[ItemDelta]>,
    pub uid_next: UidNextMemo,
    pub mailbox_rows: Arc<MailboxRowsMemo>,
}

#[derive(Debug, Clone)]
pub struct ItemDelta {
    pub from_change_id: u64,
    pub to_change_id: u64,
    pub document_ids: Arc<[u32]>,
}

#[derive(Debug, Default)]
pub struct UidNextMemo {
    values: Mutex<Vec<(u32, Arc<OnceCell<u32>>)>>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MailboxRow {
    pub uid: u32,
    pub id: u32,
}

#[derive(Debug, Default)]
pub struct MailboxRowsMemo {
    entries: Mutex<Vec<SharedMailboxRows>>,
}

#[derive(Debug)]
struct SharedMailboxRows {
    mailbox_id: u32,
    emails: Weak<MessagesCache>,
    rows: Arc<Vec<MailboxRow>>,
}

#[derive(Debug, Clone)]
pub struct MailboxesCache {
    pub change_id: u64,
    pub index: AHashMap<u32, u32>,
    pub items: Box<[MailboxCache]>,
    pub size: u64,
}

pub const CACHE_CHUNK: usize = 16384;

pub const MAX_RECEIVED_AT: u64 = u32::MAX as u64;

#[derive(Debug, Clone)]
pub struct ColBlock {
    pub(crate) document_ids: Arc<[u32]>,
    pub(crate) change_ids: Arc<[u64]>,
    pub(crate) received_at: Arc<[u32]>,
    pub(crate) sent_at: Arc<[i32]>,
    pub(crate) sizes: Arc<[u32]>,
    pub(crate) keywords: Arc<[u32]>,
    pub(crate) thread_ids: Arc<[u32]>,
    pub(crate) thread_range: ThreadRange,
    pub(crate) mb_offsets: Arc<[u32]>,
    pub(crate) mb_arena: Arc<[MessageUid]>,
}

#[derive(Debug, Clone)]
pub struct MessagesCache {
    pub change_id: u64,
    pub(crate) blocks: Vec<Arc<ColBlock>>,
    pub(crate) starts: Vec<u32>,
    pub(crate) index: IdIndex,
    pub(crate) keywords: Arc<[CustomKeywords]>,
    pub(crate) len: usize,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct CustomKeywords {
    pub names: Box<[CompactString]>,
    pub document_id: u32,
}

#[derive(Debug, Clone)]
pub struct MessageCache {
    pub(crate) document_id: u32,
    pub(crate) mailboxes: TinyVec<[MessageUid; 2]>,
    pub(crate) keywords: u32,
    pub(crate) thread_id: u32,
    pub(crate) change_id: u64,
    pub(crate) size: u32,
    pub(crate) received_at: u64,
    pub(crate) sent_at: i32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct MessageUid {
    pub mailbox_id: u32,
    pub uid: u32,
}

#[derive(Debug, Clone)]
pub struct MailboxCache {
    pub document_id: u32,
    pub name: Arc<str>,
    pub path: Arc<str>,
    pub role: SpecialUse,
    pub parent_id: u32,
    pub sort_order: u32,
    pub subscribers: TinyVec<[u32; 4]>,
    pub uid_validity: u32,
    pub acls: TinyVec<[AclGrant; 2]>,
    pub metadata_kinds: MetadataKinds,
}

const _: () = assert!(size_of::<MailboxCache>() <= 136);

#[derive(Debug, Clone)]
pub struct HttpAuthCache {
    pub account_id: u32,
    pub expires: u32,
    pub credential_id: Option<u32>,
    pub revision: u64,
    pub token_scope: Option<TokenScope>,
}

const _: () = assert!(size_of::<HttpAuthCache>() <= 40);

pub struct Ipc {
    pub push_tx: mpsc::Sender<PushEvent>,
    pub push_subscribers: Arc<PushSubscribers>,
    pub task_tx: ipc::TaskQueueNotify,
    pub index_tx: Arc<Notify>,
    pub queue_tx: mpsc::Sender<QueueEvent>,
    pub report_tx: mpsc::Sender<ReportingEvent>,
    pub broadcast_tx: Option<mpsc::Sender<BroadcastEvent>>,
    pub train_task_controller: Arc<TrainTaskController>,
}

impl Ipc {
    pub fn index_queue_notify(&self) -> ipc::IndexQueueNotify {
        ipc::IndexQueueNotify::new(self.index_tx.clone(), self.broadcast_tx.clone())
    }
}

pub struct TlsConnectors {
    pub pki_verify: TlsConnector,
    pub dummy_verify: TlsConnector,
}

pub struct NameWrapper(pub String);

#[derive(Debug)]
pub struct UpdateLock {
    pub semaphore: Semaphore,
    pub revision: AtomicU64,
    pub epoch: AtomicU64,
}

#[derive(Debug, Default)]
pub struct MessageUpdateLock {
    is_updating: AtomicBool,
    released: Notify,
    epoch: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Verification {
    verified_at: u64,
    epoch: u64,
}

pub const DAV_CHUNK: usize = 4096;
pub const NO_ID: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArenaRef {
    pub off: u32,
    pub len: u32,
}

impl ArenaRef {
    #[inline(always)]
    pub fn range(&self) -> std::ops::Range<usize> {
        self.off as usize..(self.off as usize + self.len as usize)
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Debug, Clone)]
pub struct GroupwareResources {
    pub base_path: String,
    pub paths: Arc<PathIndex>,
    pub resources: ResourceStore,
    pub item_change_id: u64,
    pub container_change_id: u64,
    pub highest_change_id: u64,
    pub size: u64,
    pub update_lock: Arc<UpdateLock>,
    pub verification: Verification,
}

#[derive(Debug, Clone, Default)]
pub struct ResourceStore {
    pub chunks: Vec<Arc<ResourceChunk>>,
    pub containers_end: usize,
    pub total: usize,
    pub unified_id_space: bool,
}

#[derive(Debug, Default)]
pub struct ResourceChunk {
    pub records: Box<[GroupwareResource]>,
    pub bytes: Box<[u8]>,
    pub names: Box<[CachedName]>,
    pub acls: Box<[AclGrant]>,
    pub prefs: Box<[TinyCalendarPreferences]>,
    pub principals: Box<[u32]>,
    pub uid_index: OnceLock<Box<[u64]>>,
    pub min_id: u32,
    pub max_id: u32,
}

#[derive(Debug, Clone, Default)]
pub struct PathIndex {
    pub chunks: Vec<Arc<PathChunk>>,
    pub total: usize,
}

#[derive(Debug, Default)]
pub struct PathChunk {
    pub paths: Box<[DavPath]>,
    pub bytes: Box<[u8]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CachedName {
    pub name: ArenaRef,
    pub parent_id: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DavPath {
    pub path: ArenaRef,
    pub parent_id: u32,
    pub hierarchy_seq: u32,
    pub document_id: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct GroupwareResource {
    pub document_id: u32,
    pub data: GroupwareResourceMetadata,
}

#[derive(Debug, Clone, Copy)]
pub struct GroupwareResourceRef<'x> {
    pub chunk: &'x ResourceChunk,
    pub resource: &'x GroupwareResource,
}

#[derive(Debug, Clone, Copy)]
pub struct DavResourcePath<'x> {
    pub path: &'x DavPath,
    pub path_chunk: &'x PathChunk,
    pub resource: GroupwareResourceRef<'x>,
}

#[derive(Debug, Clone, Copy)]
pub enum GroupwareResourceMetadata {
    File {
        name: ArenaRef,
        size: u32,
        parent_id: u32,
        acls: ArenaRef,
        etag: u32,
        modified: i64,
        created_delta: i32,
        flags: FileFlags,
    },
    Calendar {
        name: ArenaRef,
        acls: ArenaRef,
        preferences: ArenaRef,
        etag: u32,
        metadata: MetadataKinds,
    },
    CalendarEvent {
        names: ArenaRef,
        start: i64,
        duration: u32,
        created_at: i64,
        modified_at: i32,
        uid: ArenaRef,
        etag: u32,
        flags: u16,
    },
    CalendarEventNotification {
        names: ArenaRef,
        created_at: i64,
        event_id: u32,
        etag: u32,
        changed_by: u32,
        principals: ArenaRef,
        calendar_ids_len: u16,
        flags: u16,
    },
    AddressBook {
        name: ArenaRef,
        acls: ArenaRef,
        etag: u32,
        metadata: MetadataKinds,
    },
    ContactCard {
        names: ArenaRef,
        created_at: i64,
        modified_at: i32,
        uid: ArenaRef,
        etag: u32,
        flags: u16,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileFlags(pub u32);

#[derive(Debug, Clone, Copy, Default)]
pub struct TinyCalendarPreferences {
    pub account_id: u32,
    pub tz: Tz,
    pub flags: u16,
}

#[derive(
    rkyv::Archive, rkyv::Deserialize, rkyv::Serialize, Debug, Default, Clone, PartialEq, Eq,
)]
#[rkyv(derive(Debug))]
pub struct DavName {
    pub name: String,
    pub parent_id: u32,
}

#[derive(Clone)]
pub struct Core {
    pub storage: Storage,
    pub sieve: Scripting,
    pub network: Network,
    pub oauth: OAuthConfig,
    pub email: EmailConfig,
    pub jmap: JmapConfig,
    pub imap: ImapConfig,
    pub smtp: SmtpConfig,
    pub spam: SpamFilterConfig,
    pub groupware: GroupwareConfig,
    pub metadata: MetadataConfig,
    pub metrics: Metrics,
    pub blob: BlobConfig,

    // SPDX-SnippetBegin
    // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
    // SPDX-License-Identifier: LicenseRef-SEL
    #[cfg(feature = "enterprise")]
    pub enterprise: Option<enterprise::Enterprise>,
    // SPDX-SnippetEnd
}

pub trait BuildServer {
    fn build_server(&self) -> Server;
}

impl BuildServer for Arc<Inner> {
    fn build_server(&self) -> Server {
        Server {
            inner: self.clone(),
            core: self.shared_core.load_full(),
        }
    }
}

pub trait IntoString: Sized {
    fn into_string(self) -> String;
}

impl IntoString for Vec<u8> {
    fn into_string(self) -> String {
        String::from_utf8(self)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    }
}

#[derive(Debug, Clone, Eq)]
pub struct ThrottleKey {
    pub hash: [u8; 32],
}

impl MessageUid {
    pub fn new(mailbox_id: u32, uid: u32) -> Self {
        MessageUid { mailbox_id, uid }
    }

    pub fn new_unassigned(mailbox_id: u32) -> Self {
        MessageUid { mailbox_id, uid: 0 }
    }
}

// ZSoftly Calendar email band (CORP-543), from zsoftly/zs-media brand/email/stalwart-calendar.
pub const DEFAULT_LOGO_BASE64: &str = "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";
