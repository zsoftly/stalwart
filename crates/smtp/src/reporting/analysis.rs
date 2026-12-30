/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use ahash::AHashSet;
#[cfg(feature = "enterprise")]
use common::psl;
// SPDX-SnippetEnd
use common::Server;
use compact_str::{CompactString, ToCompactString, format_compact};
use mail_parser::{Message, MessagePart, PartKind};
use registry::{
    schema::structs::{ArfExternalReport, DmarcExternalReport, TlsExternalReport},
    types::datetime::UTCDateTime,
};
use smtp_report::{arf::FeedbackReport, dmarc::AggregateReport, tlsrpt::TlsReport, zip};
use std::{
    borrow::Cow,
    io::{Cursor, Read},
};
use store::write::{BatchBuilder, now};
use trc::IncomingReportEvent;
// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use types::id::Id;
// SPDX-SnippetEnd

use crate::reporting::{inbound::LogReport, index::ExternalReportIndex};

mod route;
pub(crate) use route::{PendingReport, clean_aggregate, prepare_report};

enum Compression {
    None,
    Gzip,
    Zip,
}

enum Format<D, T, A> {
    Dmarc(D),
    Tls(T),
    Arf(A),
}

pub(crate) struct ReportData<'x> {
    compression: Compression,
    format: Format<(), (), ()>,
    data: Cow<'x, [u8]>,
}

impl<'x> ReportData<'x> {
    fn from_part(part: MessagePart<'x>) -> Option<Self> {
        let (compression, format) = Self::classify(&part)?;
        Some(ReportData {
            compression,
            format,
            data: match part.text() {
                Some(Cow::Borrowed(text)) => Cow::Borrowed(text.as_bytes()),
                Some(Cow::Owned(text)) => Cow::Owned(text.into_bytes()),
                None => part.decoded(),
            },
        })
    }

    fn classify(part: &MessagePart<'_>) -> Option<(Compression, Format<(), (), ()>)> {
        match part.kind() {
            PartKind::Text => {
                if part
                    .content_type()
                    .and_then(|ct| ct.subtype())
                    .is_some_and(|t| t.eq_ignore_ascii_case("xml"))
                    || part
                        .attachment_name()
                        .and_then(|n| n.rsplit_once('.'))
                        .is_some_and(|(_, e)| e.eq_ignore_ascii_case("xml"))
                {
                    Some((Compression::None, Format::Dmarc(())))
                } else if part.is_content_type("message", "feedback-report") {
                    Some((Compression::None, Format::Arf(())))
                } else {
                    None
                }
            }
            PartKind::Binary | PartKind::InlineBinary => {
                if part.is_content_type("message", "feedback-report") {
                    return Some((Compression::None, Format::Arf(())));
                }

                let subtype = part
                    .content_type()
                    .and_then(|ct| ct.subtype())
                    .unwrap_or("");
                let attachment_name = part.attachment_name();
                let ext = attachment_name
                    .and_then(|f| f.rsplit_once('.'))
                    .map_or("", |(_, e)| e);
                let tls_parts = subtype.rsplit_once('+');
                let compression = match (tls_parts.map(|(_, c)| c).unwrap_or(subtype), ext) {
                    ("gzip", _) => Compression::Gzip,
                    ("zip", _) => Compression::Zip,
                    (_, "gz") => Compression::Gzip,
                    (_, "zip") => Compression::Zip,
                    _ => Compression::None,
                };
                let format = match (tls_parts.map(|(c, _)| c).unwrap_or(subtype), ext) {
                    ("xml", _) => Format::Dmarc(()),
                    ("tlsrpt", _) | (_, "json") => Format::Tls(()),
                    _ => {
                        if attachment_name.is_some_and(|n| n.contains(".xml") || n.contains('!')) {
                            Format::Dmarc(())
                        } else {
                            return None;
                        }
                    }
                };

                Some((compression, format))
            }
            _ => None,
        }
    }

    // Archive and routing share one decode, parse and telemetry path. A report
    // may still be archived even when it must reach the recipient's mailbox.
    async fn parse_and_log(
        self,
        session_id: u64,
        from: &str,
        max_size: usize,
        target: Option<&str>,
    ) -> Option<(
        Format<AggregateReport, TlsReport, FeedbackReport<'static>>,
        bool,
    )> {
        let (data, single) = match self.decode(max_size, target.is_some()).await {
            Ok(decoded) => decoded,
            Err(err) => {
                trc::event!(
                    IncomingReport(IncomingReportEvent::DecompressError),
                    SpanId = session_id,
                    From = CompactString::from(from),
                    Reason = err.to_compact_string(),
                    CausedBy = trc::location!()
                );
                return None;
            }
        };
        let target = target.filter(|_| single);
        match self.format {
            Format::Dmarc(_) => match AggregateReport::parse_xml(&data) {
                Ok(report) => {
                    report.log();
                    let eligible =
                        target.is_some_and(|target| route::valid_dmarc(&report, &data, target));
                    Some((Format::Dmarc(report), eligible))
                }
                Err(err) => {
                    trc::event!(
                        IncomingReport(IncomingReportEvent::DmarcParseFailed),
                        SpanId = session_id,
                        From = CompactString::from(from),
                        Reason = err.to_compact_string(),
                        CausedBy = trc::location!()
                    );
                    None
                }
            },
            Format::Tls(_) => match TlsReport::parse_json(&data) {
                Ok(report) => {
                    report.log();
                    let eligible =
                        target.is_some_and(|target| route::valid_tls(&report, &data, target));
                    Some((Format::Tls(report), eligible))
                }
                Err(err) => {
                    trc::event!(
                        IncomingReport(IncomingReportEvent::TlsRpcParseFailed),
                        SpanId = session_id,
                        From = CompactString::from(from),
                        Reason = format_compact!("{err:?}"),
                        CausedBy = trc::location!()
                    );
                    None
                }
            },
            Format::Arf(_) => match FeedbackReport::parse_arf(&data) {
                Ok(report) => {
                    report.log();
                    Some((Format::Arf(report.into_owned()), false))
                }
                Err(err) => {
                    trc::event!(
                        IncomingReport(IncomingReportEvent::ArfParseFailed),
                        SpanId = session_id,
                        From = CompactString::from(from),
                        Reason = err.to_compact_string(),
                        CausedBy = trc::location!()
                    );
                    None
                }
            },
        }
    }

    async fn decode(
        &self,
        max_size: usize,
        strict: bool,
    ) -> std::io::Result<(Cow<'_, [u8]>, bool)> {
        let (bytes, single) = match self.compression {
            Compression::None if strict && self.data.len() > max_size => {
                return Err(std::io::Error::other("Report exceeds size limit"));
            }
            Compression::None => return Ok((Cow::Borrowed(&self.data), true)),
            Compression::Gzip => route::gzip(&self.data, max_size)?,
            Compression::Zip => {
                let data = self.data.to_vec();
                tokio::task::spawn_blocking(move || read_zip(&data, max_size))
                    .await
                    .map_err(std::io::Error::other)??
            }
        };
        Ok((Cow::Owned(bytes), single))
    }

    fn extract(message: &'x Message<'x>) -> Vec<Self> {
        message.root().parts().filter_map(Self::from_part).collect()
    }

    pub(crate) fn is_present(message: &Message<'_>) -> bool {
        message
            .root()
            .parts()
            .any(|part| ReportData::classify(&part).is_some())
    }
}

pub trait AnalyzeReport: Sync + Send {
    fn analyze_report(&self, message: Message<'static>, session_id: u64) {
        drop(self.analyze_and_store(message, session_id, None));
    }

    fn analyze_and_store(
        &self,
        message: Message<'static>,
        session_id: u64,
        target: Option<String>,
    ) -> tokio::task::JoinHandle<bool>;
}

impl AnalyzeReport for Server {
    fn analyze_and_store(
        &self,
        message: Message<'static>,
        session_id: u64,
        target: Option<String>,
    ) -> tokio::task::JoinHandle<bool> {
        let core = self.clone();
        tokio::spawn(async move {
            let max_size = core.core.smtp.report.analysis.max_size;
            let from: String = message
                .from()
                .and_then(|a| a.last())
                .and_then(|a| a.address())
                .unwrap_or_default()
                .into();
            let to: Vec<String> = message.to().map_or_else(Vec::new, |a| {
                a.mailboxes()
                    .filter_map(|a| a.address())
                    .map(|a| a.into())
                    .collect()
            });
            let subject: String = message.subject().unwrap_or_default().into();
            let reports = ReportData::extract(&message);
            let target = target.filter(|_| reports.len() == 1);

            for report in reports {
                let Some((report, may_suppress)) = report
                    .parse_and_log(session_id, &from, max_size, target.as_deref())
                    .await
                else {
                    continue;
                };

                // Store report
                if let Some(expires_in) = &core.core.smtp.report.analysis.store {
                    let expires = now() + expires_in.as_secs();
                    let item_id = core.inner.data.queue_id_gen.generate();
                    let mut batch = BatchBuilder::new();

                    match report {
                        Format::Dmarc(report) => {
                            #[cfg_attr(not(feature = "enterprise"), allow(unused_mut))]
                            let mut report = DmarcExternalReport {
                                from,
                                to: to.into(),
                                subject,
                                // SPDX-SnippetBegin
                                // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                                // SPDX-License-Identifier: LicenseRef-SEL
                                #[cfg(feature = "enterprise")]
                                member_tenant_id: None,
                                // SPDX-SnippetEnd
                                expires_at: UTCDateTime::from_timestamp(expires as i64),
                                received_at: UTCDateTime::now(),
                                report: report.into(),
                            };
                            // SPDX-SnippetBegin
                            // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                            // SPDX-License-Identifier: LicenseRef-SEL
                            #[cfg(feature = "enterprise")]
                            {
                                report.member_tenant_id = tenant_ids(
                                    &core,
                                    report
                                        .domains()
                                        .filter_map(psl::domain_str)
                                        .collect::<AHashSet<_>>(),
                                )
                                .await;
                            }
                            // SPDX-SnippetEnd
                            report.write_ops(&mut batch, item_id, true);
                        }
                        Format::Tls(report) => {
                            #[cfg_attr(not(feature = "enterprise"), allow(unused_mut))]
                            let mut report = TlsExternalReport {
                                from,
                                to: to.into(),
                                subject,
                                // SPDX-SnippetBegin
                                // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                                // SPDX-License-Identifier: LicenseRef-SEL
                                #[cfg(feature = "enterprise")]
                                member_tenant_id: None,
                                // SPDX-SnippetEnd
                                expires_at: UTCDateTime::from_timestamp(expires as i64),
                                received_at: UTCDateTime::now(),
                                report: report.into(),
                            };
                            // SPDX-SnippetBegin
                            // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                            // SPDX-License-Identifier: LicenseRef-SEL
                            #[cfg(feature = "enterprise")]
                            {
                                report.member_tenant_id = tenant_ids(
                                    &core,
                                    report
                                        .domains()
                                        .filter_map(psl::domain_str)
                                        .collect::<AHashSet<_>>(),
                                )
                                .await;
                            }
                            // SPDX-SnippetEnd
                            report.write_ops(&mut batch, item_id, true);
                        }
                        Format::Arf(report) => {
                            #[cfg_attr(not(feature = "enterprise"), allow(unused_mut))]
                            let mut report = ArfExternalReport {
                                from,
                                to: to.into(),
                                subject,
                                // SPDX-SnippetBegin
                                // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                                // SPDX-License-Identifier: LicenseRef-SEL
                                #[cfg(feature = "enterprise")]
                                member_tenant_id: None,
                                // SPDX-SnippetEnd
                                expires_at: UTCDateTime::from_timestamp(expires as i64),
                                received_at: UTCDateTime::now(),
                                report: report.into(),
                            };
                            // SPDX-SnippetBegin
                            // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                            // SPDX-License-Identifier: LicenseRef-SEL
                            #[cfg(feature = "enterprise")]
                            {
                                report.member_tenant_id = tenant_ids(
                                    &core,
                                    report
                                        .domains()
                                        .filter_map(psl::domain_str)
                                        .collect::<AHashSet<_>>(),
                                )
                                .await;
                            }
                            // SPDX-SnippetEnd
                            report.write_ops(&mut batch, item_id, true);
                        }
                    }

                    let stored =
                        route::persist(&core.core.storage.data, &mut batch, session_id).await;
                    if stored
                        && may_suppress
                        && let Some(target) = &target
                    {
                        return route::exact_mailbox(&core, target)
                            .await
                            .unwrap_or_else(|err| {
                                trc::error!(
                                    err.span_id(session_id)
                                        .caused_by(trc::location!())
                                        .details("Failed to verify report mailbox")
                                );
                                false
                            });
                    }
                }
                return false;
            }
            false
        })
    }
}

// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
async fn tenant_ids(server: &Server, domains: AHashSet<&str>) -> Option<Id> {
    let mut tenant_ids = Vec::with_capacity(domains.len());
    for domain in domains {
        if let Some(tenant_id) = server
            .domain(domain)
            .await
            .map_err(|err| {
                trc::error!(
                    err.caused_by(trc::location!())
                        .details("Failed to lookup domain")
                );
            })
            .unwrap_or_default()
            .and_then(|domain| domain.id_tenant)
            .map(Id::from)
            && !tenant_ids.contains(&tenant_id)
        {
            tenant_ids.push(tenant_id);
        }
    }

    if tenant_ids.len() == 1 {
        tenant_ids.into_iter().next()
    } else {
        None
    }
}
// SPDX-SnippetEnd

fn read_zip(data: &[u8], max_size: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut archive = zip::ZipArchive::new(Cursor::new(data)).map_err(std::io::Error::other)?;
    let single = archive.len() == 1
        && !archive.has_duplicate_names()
        && archive.offset() == 0
        && archive.comment().is_empty()
        && route::zip_ends_at_eof(data, archive.central_directory_start());
    if archive.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut file = archive.by_index(0).map_err(std::io::Error::other)?;
    let single = single && file.is_file() && file.header_start() == 0 && file.comment().is_empty();
    let size_hint = file.size();
    Ok((read_capped(&mut file, size_hint, max_size)?, single))
}

fn read_capped(
    reader: impl Read,
    size_hint: u64,
    max_size: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let max_size = max_size as u64;
    if size_hint > max_size {
        return Err(std::io::Error::other(format!(
            "Report is larger than the {max_size} byte limit"
        )));
    }

    let mut buf = Vec::with_capacity(size_hint.min(64 * 1024) as usize);
    reader
        .take(max_size.saturating_add(1))
        .read_to_end(&mut buf)?;

    if buf.len() as u64 > max_size {
        return Err(std::io::Error::other(format!(
            "Report is larger than the {max_size} byte limit"
        )));
    }

    Ok(buf)
}
