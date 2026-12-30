// SPDX-License-Identifier: AGPL-3.0-only

use super::{AnalyzeReport, Format, ReportData, read_capped};
use crate::{
    core::{SessionAddress, SessionData},
    reporting::ReportAddress,
};
use common::{Server, config::smtp::report::ReportAnalysis};
use mail_auth::dmarc::Policy;
use mail_parser::{DateTime, Message};
use serde_json::Value;
use smtp_report::{
    dmarc::{AggregateReport, Disposition, DmarcStatus},
    flate2::bufread::GzDecoder,
    tlsrpt::{FailureType, PolicyType, TlsReport},
};
use spam_filter::analysis::score::SpamFilterScore;
use std::net::IpAddr;
use store::{Store, write::BatchBuilder};

#[cfg(test)]
mod tests;

pub(crate) fn clean_aggregate(aligned: bool, score: &SpamFilterScore, threshold: f32) -> bool {
    aligned
        && !score.is_spam
        && score.score.is_finite()
        && score.score < threshold
        && matches!(score.results.as_slice(), [user] if user.is_finite() && *user < threshold)
}

pub(super) async fn persist(store: &Store, batch: &mut BatchBuilder, session_id: u64) -> bool {
    if batch.is_empty() {
        return false;
    }
    match store.write_batch(batch).await {
        // A bootstrap store can acknowledge a write that will vanish on restart.
        Ok(_) => !store.is_ephemeral(),
        Err(err) => {
            if !err.is_assertion_failure() {
                trc::error!(
                    err.span_id(session_id)
                        .caused_by(trc::location!())
                        .details("Failed to write report")
                );
            }
            false
        }
    }
}

// A directory alias can be accepted without an SMTP rewrite. Verify that
// delivery would reach the opted-in primary mailbox, not a group or alias.
pub(super) async fn exact_mailbox(server: &Server, target: &str) -> trc::Result<bool> {
    let Some(id) = server.account_id_from_email(target, false).await? else {
        return Ok(false);
    };
    Ok(server.try_account(id).await?.is_some_and(|account| {
        account.is_user_account() && account.name().eq_ignore_ascii_case(target)
    }))
}

pub(crate) struct PendingReport {
    target: String,
    task: tokio::task::JoinHandle<bool>,
}

impl PendingReport {
    // Dropping the handle on a filter rejection detaches the original analyzer.
    // Only an unchanged, clean delivery waits for its single storage attempt.
    pub(crate) fn start(
        analyzer: &impl AnalyzeReport,
        message: Message<'static>,
        session_id: u64,
        target: String,
    ) -> Self {
        let task = analyzer.analyze_and_store(message, session_id, Some(target.clone()));
        Self { target, task }
    }

    pub(crate) async fn can_suppress(self, data: &SessionData, clean: bool) -> bool {
        clean
            && exact_recipient(
                &self.target,
                data.explicit_postmaster,
                data.rcpt_oks,
                &data.rcpt_to,
            )
            && self.task.await.unwrap_or(false)
    }
}

// Select the SMTP delivery path before launching the archive analyzer. Only
// single-part candidates need to wait for spam checks and a durable write.
pub(crate) fn prepare_report(
    analysis: &ReportAnalysis,
    data: &mut SessionData,
    message: &Message<'_>,
    authenticated_report: bool,
) -> Option<String> {
    if !analysis.forward {
        // A conflicting legacy switch must never drop the opted-in address
        // before authentication, filtering and storage have completed.
        let protected = configured_target(analysis);
        data.rcpt_to.retain(|rcpt| {
            protected.is_some_and(|target| {
                rcpt.orig_address().eq_ignore_ascii_case(target)
                    || rcpt.address_lcase.eq_ignore_ascii_case(target)
            }) || !analysis.is_report_address(rcpt.orig_address())
        });
        return None;
    }
    if !authenticated_report {
        return None;
    }
    postmaster_target(
        analysis,
        data.explicit_postmaster,
        data.rcpt_oks,
        &data.rcpt_to,
    )
    .filter(|target| single_report(message, target, analysis.max_size))
}

fn configured_target(analysis: &ReportAnalysis) -> Option<&str> {
    analysis.aggregate_postmaster.as_deref().filter(|target| {
        target.starts_with("postmaster@") && ReportAddress::parse(target).is_some()
    })
}

// Duplicate RCPTs can collapse onto the same final mailbox. Never suppress in that case.
fn postmaster_target(
    analysis: &ReportAnalysis,
    explicit: bool,
    accepted: usize,
    recipients: &[SessionAddress],
) -> Option<String> {
    let target = configured_target(analysis)?;
    (analysis.forward
        && analysis.store?.as_secs() > 0
        && analysis.is_report_address(target)
        && exact_recipient(target, explicit, accepted, recipients))
    .then(|| target.to_owned())
}

fn exact_recipient(
    target: &str,
    explicit: bool,
    accepted: usize,
    recipients: &[SessionAddress],
) -> bool {
    let [recipient] = recipients else {
        return false;
    };
    explicit
        && accepted == 1
        && recipient.flags & crate::queue::RCPT_REWRITTEN == 0
        && recipient.dsn_info.is_none()
        && recipient.address_lcase == target
}

pub(super) fn single_report(message: &Message<'_>, target: &str, max_size: usize) -> bool {
    let headers = message.headers();
    if message.raw().len() > max_size
        || headers.all("To").count() != 1
        || headers.all("From").count() != 1
        || [
            "Cc",
            "Bcc",
            "Resent-To",
            "Resent-Cc",
            "Resent-Bcc",
            "Resent-From",
        ]
        .iter()
        .any(|header| headers.contains(*header))
        || !message.to().is_some_and(|to| {
            !to.has_groups()
                && to.mailboxes().count() == 1
                && to
                    .first()
                    .and_then(|m| m.address())
                    .is_some_and(|a| a.eq_ignore_ascii_case(target))
        })
        || !message
            .from()
            .is_some_and(|from| !from.has_groups() && from.mailboxes().count() == 1)
    {
        return false;
    }
    // Any companion text, second attachment, nested message or damaged MIME stays in the inbox.
    let mut found = false;
    for part in message.parts() {
        if part.has_problems()
            || part.headers().all("Content-Type").count() > 1
            || part.headers().all("Content-Transfer-Encoding").count() > 1
        {
            return false;
        }
        if part.is_multipart() {
            let Some(boundary) = part.content_type().and_then(|ct| ct.attribute("boundary")) else {
                return false;
            };
            let raw = part.raw_body().trim_ascii();
            if !raw.starts_with(format!("--{boundary}\r\n").as_bytes())
                || !raw.ends_with(format!("\r\n--{boundary}--").as_bytes())
            {
                return false;
            }
            continue;
        }
        if found
            || !matches!(
                ReportData::classify(&part),
                Some((_, Format::Dmarc(_) | Format::Tls(_)))
            )
            || !part.decoded_checked().1.is_empty()
            || part
                .text_checked()
                .is_some_and(|(_, errors)| !errors.is_empty())
        {
            return false;
        }
        found = true;
    }
    found
}

pub(super) fn gzip(data: &[u8], max_size: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut decoder = GzDecoder::new(data);
    let bytes = read_capped(&mut decoder, 0, max_size)?;
    // Leave concatenated streams and trailing content for human review.
    Ok((bytes, decoder.into_inner().is_empty()))
}

// ZipArchive searches backwards past trailing content. Require one ZIP32
// directory entry immediately followed by its comment-free end record at EOF.
pub(super) fn zip_ends_at_eof(data: &[u8], directory_start: u64) -> bool {
    let Some((body, footer)) = data.split_last_chunk::<22>() else {
        return false;
    };
    let Ok(start) = u32::try_from(directory_start) else {
        return false;
    };
    let Some(directory) = body.get(start as usize..) else {
        return false;
    };
    let Some((header, fields)) = directory.split_first_chunk::<46>() else {
        return false;
    };
    let name_len = u16::from_le_bytes([header[28], header[29]]) as usize;
    let extra_len = u16::from_le_bytes([header[30], header[31]]) as usize;
    header.starts_with(b"PK\x01\x02")
        && fields.len() == name_len + extra_len
        && footer.starts_with(b"PK\x05\x06\0\0\0\0\x01\0\x01\0")
        && footer[12..16] == (directory.len() as u32).to_le_bytes()
        && footer[16..20] == start.to_le_bytes()
        && footer[20..] == [0, 0]
}

pub(super) fn valid_dmarc(report: &AggregateReport, data: &[u8], target: &str) -> bool {
    let meta = &report.report_metadata;
    let policy = &report.policy_published;
    let domain = target.strip_prefix("postmaster@").unwrap_or_default();
    policy.domain.eq_ignore_ascii_case(domain)
        && policy.p != Policy::Unspecified
        && !meta.org_name.trim().is_empty()
        && !meta.report_id.trim().is_empty()
        && ReportAddress::parse(&meta.email).is_some()
        && meta.date_range.begin > 0
        && meta.date_range.begin < meta.date_range.end
        && meta.date_range.end <= store::write::now()
        && !report.records.is_empty()
        && report.records.iter().all(|record| {
            let evaluated = &record.row.policy_evaluated;
            record.row.count > 0
                && record.row.source_ip.is_some()
                && record.identifiers.header_from.eq_ignore_ascii_case(domain)
                && evaluated.disposition != Disposition::Unspecified
                && evaluated.dkim != DmarcStatus::Unspecified
                && evaluated.spf != DmarcStatus::Unspecified
        })
        && AggregateReport::is_single_document(data)
}

pub(super) fn valid_tls(report: &TlsReport, data: &[u8], target: &str) -> bool {
    let start = report.date_range.start_datetime.to_timestamp();
    let end = report.date_range.end_datetime.to_timestamp();
    let domain = target.strip_prefix("postmaster@").unwrap_or_default();
    start > 0
        && start < end
        && end <= store::write::now() as i64
        && !report.report_id.trim().is_empty()
        && !report.policies.is_empty()
        && report.policies.iter().all(|entry| {
            entry.policy.policy_type != PolicyType::Other
                && entry.policy.policy_domain.eq_ignore_ascii_case(domain)
                && (entry.summary.successful_sessions > 0 || entry.summary.failed_sessions > 0)
                && entry
                    .failure_details
                    .iter()
                    .all(|detail| detail.result_type != FailureType::Other)
        })
        && closed_tls_document(data)
}

// TlsReport::parse_json rejects duplicate known fields and validates their types.
// It ignores extra keys and defaults missing counters, so check the original
// objects before suppressing delivery. Unknown keys fail even when repeated.
fn closed_tls_document(data: &[u8]) -> bool {
    let Ok(report) = serde_json::from_slice::<Value>(data) else {
        return false;
    };
    fields(
        &report,
        &["date-range", "report-id", "policies"],
        &["organization-name", "contact-info"],
    ) && fields(
        &report["date-range"],
        &["start-datetime", "end-datetime"],
        &[],
    ) && valid_timestamp(&report["date-range"]["start-datetime"])
        && valid_timestamp(&report["date-range"]["end-datetime"])
        && report["policies"]
            .as_array()
            .is_some_and(|items| items.iter().all(closed_policy))
}

// The archive parser ignores stray characters and subsecond precision, and
// normalizes impossible calendar dates. Only route lossless timestamps.
fn valid_timestamp(value: &Value) -> bool {
    let Some(raw) = value.as_str() else {
        return false;
    };
    let Some(date) = DateTime::parse_rfc3339(raw).filter(DateTime::is_valid) else {
        return false;
    };
    let offset = date.to_timestamp_local() - date.to_timestamp();
    let canonical = date.to_timezone(offset).to_rfc3339();
    raw == canonical
        || raw
            .strip_suffix("+00:00")
            .is_some_and(|utc| canonical.strip_suffix('Z') == Some(utc))
}

fn closed_policy(entry: &Value) -> bool {
    fields(entry, &["policy", "summary"], &["failure-details"])
        && fields(
            &entry["policy"],
            &["policy-type", "policy-domain"],
            &["policy-string", "mx-host"],
        )
        && entry["policy"]["policy-type"].is_string()
        && fields(
            &entry["summary"],
            &[
                "total-successful-session-count",
                "total-failure-session-count",
            ],
            &[],
        )
        && entry.get("failure-details").is_none_or(|details| {
            details
                .as_array()
                .is_some_and(|items| items.iter().all(closed_failure))
        })
}

fn closed_failure(item: &Value) -> bool {
    fields(
        item,
        &["result-type", "failed-session-count"],
        &[
            "sending-mta-ip",
            "receiving-mx-hostname",
            "receiving-mx-helo",
            "receiving-ip",
            "additional-information",
            "failure-reason-code",
        ],
    ) && item["result-type"].is_string()
        && ["sending-mta-ip", "receiving-ip"].iter().all(|key| {
            item.get(*key)
                .is_none_or(|ip| ip.as_str().is_some_and(|s| s.parse::<IpAddr>().is_ok()))
        })
}

fn fields(value: &Value, required: &[&str], optional: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        required.iter().all(|key| object.contains_key(*key))
            && object
                .keys()
                .all(|key| required.contains(&key.as_str()) || optional.contains(&key.as_str()))
    })
}
