// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use crate::reporting::index::ExternalReportIndex;
use common::config::smtp::report::AddressMatch;
use mail_parser::MessageParser;
use registry::{
    schema::prelude::{DmarcExternalReport, Object, ObjectInner, ObjectType},
    types::EnumImpl,
};
use smtp_report::flate2::{Compression, write::GzEncoder};
use smtp_report::zip::{ZipWriter, write::SimpleFileOptions};
use std::{io::Write, time::Duration};
use store::{ValueKey, backend::ephemeral::EphemeralStore, write::RegistryClass};

const TARGET: &str = "postmaster@receiver.test";
const XML: &str = r#"<feedback>
<report_metadata><org_name>Reporter</org_name><email>reports@sender.test</email>
<report_id>123</report_id><date_range><begin>1000</begin><end>2000</end></date_range></report_metadata>
<policy_published><domain>receiver.test</domain><p>none</p></policy_published>
<record><row><source_ip>192.0.2.1</source_ip><count>5</count><policy_evaluated>
<disposition>none</disposition><dkim>pass</dkim><spf>fail</spf></policy_evaluated></row>
<identifiers><envelope_from>receiver.test</envelope_from><header_from>receiver.test</header_from></identifiers>
<auth_results><dkim><domain>receiver.test</domain><selector>mail</selector><result>pass</result></dkim></auth_results>
</record></feedback>"#;
const JSON: &str = r#"{"organization-name":"Reporter","report-id":"123",
"date-range":{"start-datetime":"2026-01-01T00:00:00Z","end-datetime":"2026-01-01T23:59:59Z"},
"policies":[{"policy":{"policy-type":"sts","policy-domain":"receiver.test"},
"summary":{"total-successful-session-count":3,"total-failure-session-count":0}}]}"#;

fn analysis() -> ReportAnalysis {
    ReportAnalysis {
        addresses: vec![AddressMatch::StartsWith("postmaster@".into())],
        aggregate_postmaster: Some(TARGET.into()),
        forward: true,
        store: Some(Duration::from_secs(86400)),
        max_size: 4096,
    }
}

#[test]
fn aligned_authentication_and_clean_global_and_recipient_scores_are_required() {
    let mut score = SpamFilterScore::default();
    assert!(!clean_aggregate(true, &score, 5.0));
    score.results = vec![1.0];
    assert!(!clean_aggregate(false, &score, 5.0));
    assert!(clean_aggregate(true, &score, 5.0));
    score.is_spam = true;
    assert!(!clean_aggregate(true, &score, 5.0));
    score.is_spam = false;
    for unsafe_score in [5.0, f32::NAN] {
        score.score = unsafe_score;
        assert!(!clean_aggregate(true, &score, 5.0));
        score.score = 0.0;
        score.results[0] = unsafe_score;
        assert!(!clean_aggregate(true, &score, 5.0));
        score.results[0] = 1.0;
    }
}

#[tokio::test]
async fn failed_or_nondurable_writes_keep_delivery() {
    let report = DmarcExternalReport {
        report: AggregateReport::parse_xml(XML.as_bytes()).unwrap().into(),
        ..Default::default()
    };
    let mut batch = BatchBuilder::new();
    report.write_ops(&mut batch, 1, true);
    assert!(!persist(&Store::None, &mut batch, 1).await);

    let store = EphemeralStore::open();
    let mut batch = BatchBuilder::new();
    report.write_ops(&mut batch, 1, true);
    assert!(!persist(&store, &mut batch, 1).await);
    let key = ValueKey::from(RegistryClass::Item {
        object_id: ObjectType::DmarcExternalReport.to_id(),
        item_id: 1,
    });
    let saved = store.get_value::<Object>(key).await.unwrap().unwrap();
    let ObjectInner::DmarcExternalReport(saved) = saved.inner else {
        panic!("wrong report type")
    };
    assert_eq!(saved.report.policy_domain, "receiver.test");
    assert_eq!(saved.report.report_id, "123");
}

#[test]
fn disabled_or_inexact_targets_and_missing_retention_never_suppress() {
    let mut config = analysis();
    let rcpt = [SessionAddress::new(TARGET.into())];
    for target in [
        None,
        Some("postmaster@*"),
        Some("noreply@receiver.test"),
        Some("postmaster@other.test"),
    ] {
        config.aggregate_postmaster = target.map(str::to_string);
        assert_eq!(postmaster_target(&config, true, 1, &rcpt), None);
    }
    config = analysis();
    config.forward = false;
    assert_eq!(postmaster_target(&config, true, 1, &rcpt), None);
    config = analysis();
    config.addresses.clear();
    assert_eq!(postmaster_target(&config, true, 1, &rcpt), None);
    for retention in [None, Some(Duration::ZERO)] {
        config = analysis();
        config.store = retention;
        assert_eq!(postmaster_target(&config, true, 1, &rcpt), None);
    }
}

#[tokio::test]
async fn deferred_analysis_preserves_archive_and_error_events_once() {
    use trc::{
        Collector,
        EventType::{IncomingReport, Store as StoreEventType},
        IncomingReportEvent, StoreEvent,
        ipc::subscriber::SubscriberBuilder,
    };
    let expected = [
        IncomingReport(IncomingReportEvent::DmarcReportWithWarnings),
        IncomingReport(IncomingReportEvent::TlsReport),
        IncomingReport(IncomingReportEvent::DmarcParseFailed),
        IncomingReport(IncomingReportEvent::TlsRpcParseFailed),
        IncomingReport(IncomingReportEvent::DecompressError),
        IncomingReport(IncomingReportEvent::DecompressError),
        StoreEventType(StoreEvent::NotConfigured),
    ];
    let marker = IncomingReport(IncomingReportEvent::MessageParseFailed);
    let id = "deferred-report-test";
    let builder =
        SubscriberBuilder::new(id.into()).set_interests(expected.into_iter().chain([marker]));
    let mut previous = trc::ipc::subscriber::Interests::default();
    for event in 0..trc::TOTAL_EVENT_COUNT {
        if Collector::has_interest(event) {
            previous.set(event);
        }
    }
    Collector::union_interests(builder.interests.clone());
    let (_, mut rx, _) = builder.register();
    for (mime, content, archived) in [
        (
            "application/xml",
            XML.replace("receiver.test", "other.test"),
            true,
        ),
        (
            "application/tlsrpt+json",
            JSON.replace("receiver.test", "other.test"),
            true,
        ),
        ("application/xml", "broken".into(), false),
        ("application/tlsrpt+json", "broken".into(), false),
        ("application/tlsrpt+gzip", "broken".into(), false),
        ("application/tlsrpt+zip", "broken".into(), false),
    ] {
        let message = smtp_message(&format!("Content-Type: {mime}\r\n\r\n{content}"));
        assert!(single_report(&message, TARGET, 4096));
        let report = ReportData::extract(&message).pop().unwrap();
        let result = report
            .parse_and_log(0, "reports@sender.test", 4096, Some(TARGET))
            .await;
        assert_eq!(
            result.map(|(_, suppress)| suppress),
            archived.then_some(false)
        );
    }
    let mut batch = BatchBuilder::new();
    DmarcExternalReport::default().write_ops(&mut batch, 2, true);
    assert!(!persist(&Store::None, &mut batch, 0).await);
    // Drain this thread's events through an independent end marker.
    trc::event!(
        IncomingReport(IncomingReportEvent::MessageParseFailed),
        SpanId = 0u64
    );
    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut observed = Vec::new();
        loop {
            for event in rx.recv().await.unwrap() {
                if event.inner.typ == marker {
                    return observed;
                }
                if event.span_id().is_none_or(|span| span == 0) {
                    observed.push(event.inner.typ);
                }
            }
        }
    })
    .await;
    Collector::remove_subscriber(id.into());
    Collector::set_interests(previous);
    Collector::reload();
    assert_eq!(observed.unwrap(), expected);
}

#[test]
fn require_one_explicit_recipient_even_after_alias_deduplication() {
    let config = analysis();
    let mut recipients = vec![SessionAddress::new(TARGET.into())];
    assert_eq!(
        postmaster_target(&config, true, 1, &recipients).as_deref(),
        Some(TARGET)
    );
    recipients[0] = SessionAddress::new("security@receiver.test".into());
    assert_eq!(postmaster_target(&config, true, 1, &recipients), None);
    recipients[0].dsn_info = Some(TARGET.into());
    assert_eq!(postmaster_target(&config, false, 1, &recipients), None);
    assert_eq!(postmaster_target(&config, true, 1, &recipients), None);
    recipients[0].flags |= crate::queue::RCPT_REWRITTEN;
    assert_eq!(postmaster_target(&config, true, 1, &recipients), None);
    recipients[0] = SessionAddress::new(TARGET.into());
    recipients[0].flags |= crate::queue::RCPT_REWRITTEN;
    assert_eq!(postmaster_target(&config, true, 1, &recipients), None);
    recipients[0].flags = 0;
    assert_eq!(postmaster_target(&config, true, 2, &recipients), None);
    recipients.push(SessionAddress::new("operations@receiver.test".into()));
    assert_eq!(postmaster_target(&config, true, 1, &recipients), None);
    assert_eq!(postmaster_target(&config, true, 2, &recipients), None);
}

fn eligible(body: &str) -> bool {
    let raw = format!("From: reports@sender.test\r\nTo: {TARGET}\r\n{body}");
    let message = MessageParser::new().parse(&raw).unwrap();
    single_report(&message, TARGET, 4096)
}

fn smtp_data() -> SessionData {
    let ip = std::net::Ipv4Addr::LOCALHOST.into();
    let mut data = SessionData::new(ip, 25, ip, 1000, Default::default(), 1);
    data.rcpt_to.push(SessionAddress::new(TARGET.into()));
    data.rcpt_oks = 1;
    data.explicit_postmaster = true;
    data
}

fn smtp_message(body: &str) -> Message<'static> {
    let raw = format!("From: reports@sender.test\r\nTo: {TARGET}\r\n{body}");
    MessageParser::new().parse_owned(raw.into_bytes()).unwrap()
}

#[tokio::test]
async fn smtp_analyzes_original_once_even_on_early_filter_exit() {
    use tokio::sync::mpsc;
    struct Analyzer {
        stored: bool,
        runs: mpsc::UnboundedSender<(Option<String>, Vec<u8>)>,
    }
    impl AnalyzeReport for Analyzer {
        fn analyze_and_store(
            &self,
            message: Message<'static>,
            _: u64,
            target: Option<String>,
        ) -> tokio::task::JoinHandle<bool> {
            let stored = self.stored;
            let runs = self.runs.clone();
            tokio::spawn(async move {
                tokio::task::yield_now().await;
                runs.send((target, message.raw().to_vec())).unwrap();
                stored
            })
        }
    }
    for (clean, stored, redirected) in [
        (None, true, false),
        (Some(false), true, false),
        (Some(true), true, true),
        (Some(true), false, false),
        (Some(true), true, false),
    ] {
        let (runs, mut observed) = mpsc::unbounded_channel();
        let analyzer = Analyzer { stored, runs };
        let message = smtp_message(&format!("Content-Type: application/xml\r\n\r\n{XML}"));
        let mut data = smtp_data();
        let target = prepare_report(&analysis(), &mut data, &message, true).unwrap();
        let original = message.raw().to_vec();
        let pending = PendingReport::start(&analyzer, message, 1, target);
        if redirected {
            data.rcpt_to[0] = SessionAddress::new("security@receiver.test".into());
        }
        if let Some(clean) = clean {
            assert_eq!(
                pending.can_suppress(&data, clean).await,
                clean && stored && !redirected
            );
        } else {
            // Spam, Milter, MTA-hook and Sieve early returns drop the handle.
            drop(pending);
        }
        drop(analyzer);
        assert_eq!(observed.recv().await, Some((Some(TARGET.into()), original)));
        assert_eq!(observed.recv().await, None);
    }
}

#[test]
fn smtp_forwarding_conflict_keeps_the_opted_in_recipient() {
    let mut config = analysis();
    config.forward = false;
    let message = smtp_message("Content-Type: application/xml\r\n\r\nHuman request");
    assert!(ReportData::is_present(&message));
    for aligned in [false, true] {
        let mut data = smtp_data();
        assert_eq!(prepare_report(&config, &mut data, &message, aligned), None);
        assert_eq!(data.rcpt_to.len(), 1);

        data.rcpt_to[0] = SessionAddress::new("security@receiver.test".into());
        data.rcpt_to[0].dsn_info = Some(TARGET.into());
        data.rcpt_to
            .push(SessionAddress::new("operations@receiver.test".into()));
        data.rcpt_oks += 1;
        assert_eq!(prepare_report(&config, &mut data, &message, aligned), None);
        assert_eq!(data.rcpt_to.len(), 2);
    }
    config.aggregate_postmaster = None;
    let mut data = smtp_data();
    assert_eq!(prepare_report(&config, &mut data, &message, true), None);
    assert!(data.rcpt_to.is_empty());
}

#[test]
fn smtp_cover_text_and_arf_keep_normal_analysis_and_delivery() {
    let mut data = smtp_data();
    let config = analysis();
    let report = format!("Content-Type: application/xml\r\n\r\n{XML}");
    let single = smtp_message(&report);
    assert_eq!(
        prepare_report(&config, &mut data, &single, true).as_deref(),
        Some(TARGET)
    );
    assert_eq!(prepare_report(&config, &mut data, &single, false), None);
    let cover = smtp_message(&format!(
        "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nPlease review\r\n--b\r\n{report}\r\n--b--\r\n"
    ));
    let arf = smtp_message(
        "Content-Type: message/feedback-report\r\n\r\nFeedback-Type: abuse\r\nVersion: 1\r\n",
    );
    for message in [&cover, &arf] {
        assert!(ReportData::is_present(message));
        assert_eq!(prepare_report(&config, &mut data, message, true), None);
        assert_eq!(data.rcpt_to.len(), 1);
        let extracted = ReportData::extract(message);
        assert_eq!(extracted.len(), 1);
        let report = &extracted[0];
        match report.format {
            Format::Dmarc(_) => assert!(AggregateReport::parse_xml(&report.data).is_ok()),
            Format::Arf(_) => {
                assert!(smtp_report::arf::FeedbackReport::parse_arf(&report.data).is_ok())
            }
            _ => panic!("unexpected report"),
        }
    }
}

#[test]
fn only_one_undamaged_report_part_and_unambiguous_headers() {
    let report = format!("Content-Type: application/xml\r\n\r\n{XML}");
    assert!(eligible(&report));
    let multipart =
        format!("Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n{report}\r\n--b--\r\n");
    assert!(eligible(&multipart));
    assert!(!eligible(
        &multipart.replace("--b\r\n", "Please review\r\n--b\r\n")
    ));
    assert!(!eligible(&format!("{multipart}Please review")));
    assert!(eligible(&format!(
        "Content-Type: application/tlsrpt+json\r\n\r\n{JSON}"
    )));
    for extra in [
        "To: other@receiver.test",
        "Cc: security@receiver.test",
        "Bcc: hidden@receiver.test",
        "Resent-To: other@receiver.test",
        "From: other@sender.test",
    ] {
        assert!(!eligible(&format!("{extra}\r\n{report}")));
    }
    for other in ["Content-Type: text/plain\r\n\r\nPlease review", &report] {
        assert!(!eligible(&format!(
            "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n{report}\r\n--b\r\n{other}\r\n--b--\r\n"
        )));
    }
    assert!(!eligible("Content-Type: text/plain\r\n\r\nPlease review"));
    assert!(!eligible(
        "Content-Type: message/feedback-report\r\n\r\nFeedback-Type: abuse"
    ));
    assert!(!eligible(
        "Content-Type: application/xml\r\nContent-Transfer-Encoding: base64\r\n\r\n!?"
    ));
    assert!(!eligible(&format!("{report}{}", " ".repeat(4096))));
}

#[test]
fn parse_real_dmarc_and_preserve_partial_or_ambiguous_reports() {
    let valid = |xml: &str| {
        AggregateReport::parse_xml(xml.as_bytes())
            .is_ok_and(|report| valid_dmarc(&report, xml.as_bytes(), TARGET))
    };
    assert!(valid(XML));
    let record = &XML[XML.find("<record>").unwrap()..XML.find("</feedback>").unwrap()];
    assert!(valid(
        &XML.replace("</feedback>", &format!("{record}</feedback>"))
    ));
    for bad in [
        "not XML".to_owned(),
        XML.replace("receiver.test", "other.test"),
        XML.replace("<count>5", "<count>0"),
        XML.replace("</feedback>", ""),
        XML.replace("<feedback>", "<feedback>Please review"),
        XML.replace("<record>", "<record>Help needed"),
        XML.replace("<row>", "<row><unexpected>Help needed</unexpected>"),
        XML.replace(
            "<header_from>",
            "<header_from>other.test</header_from><header_from>",
        ),
        XML.replace("<report_id>", "<report_id>other</report_id><report_id>"),
        XML.replace("<count>", "<count>3</count><count>"),
        XML.replace("<dkim>pass", "<dkim>fail</dkim><dkim>pass"),
        XML.replace("<source_ip>", "<source_ip>192.0.2.2</source_ip><source_ip>"),
        XML.replace(
            "<domain>receiver.test",
            "<domain>other.test</domain><domain>receiver.test",
        ),
        format!("{XML}{XML}"),
        format!("{XML}Please review"),
    ] {
        assert!(!valid(&bad));
    }
}

#[test]
fn every_dmarc_record_and_authentication_entry_must_be_complete() {
    let dkim =
        "<dkim><domain>receiver.test</domain><selector>mail</selector><result>pass</result></dkim>";
    let spf = "<spf><domain>receiver.test</domain><scope>mfrom</scope><result>fail</result></spf>";
    let auth = format!("<auth_results>{dkim}</auth_results>");
    let record = &XML[XML.find("<record>").unwrap()..XML.find("</feedback>").unwrap()];
    let routable = |xml: &str| {
        // Incomplete reports must still be accepted by the ordinary archive.
        let report = AggregateReport::parse_xml(xml.as_bytes()).unwrap();
        valid_dmarc(&report, xml.as_bytes(), TARGET)
    };
    assert!(routable(XML));
    assert!(routable(&XML.replace(dkim, spf)));
    assert!(routable(&XML.replace(dkim, &format!("{dkim}{spf}"))));
    for incomplete in [
        XML.replace(&auth, ""),
        XML.replace(dkim, ""),
        XML.replace(
            dkim,
            "<dkim><domain>receiver.test</domain><selector>mail</selector></dkim>",
        ),
        XML.replace(
            dkim,
            "<dkim><selector>mail</selector><result>pass</result></dkim>",
        ),
        XML.replace("<selector>mail</selector>", ""),
        XML.replace(
            dkim,
            "<spf><domain>receiver.test</domain><scope>mfrom</scope></spf>",
        ),
        XML.replace(dkim, "<spf><scope>mfrom</scope><result>fail</result></spf>"),
        XML.replace(
            dkim,
            &format!("{dkim}<spf><domain>receiver.test</domain></spf>"),
        ),
        XML.replace(dkim, &format!("{spf}<dkim><result>pass</result></dkim>")),
        XML.replace(
            "</feedback>",
            &format!("{}</feedback>", record.replace(&auth, "")),
        ),
        XML.replace("<envelope_from>receiver.test</envelope_from>", ""),
        XML.replace(
            "</policy_evaluated>",
            "<reason><comment>Review</comment></reason></policy_evaluated>",
        ),
    ] {
        assert!(!routable(&incomplete));
    }
}

#[test]
fn xml_attributes_are_restricted_only_for_delivery_suppression() {
    let declared = format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>{XML}"#)
        .replace(
            "<feedback>",
            r#"<feedback xmlns="urn:ietf:params:xml:ns:dmarc-2.0">"#,
        );
    assert!(AggregateReport::is_single_document(declared.as_bytes()));
    for extra in [
        XML.replace("<feedback>", r#"<feedback message="Please review">"#),
        XML.replace("<count>", r#"<count note="Please review">"#),
        XML.replace("<record>", r#"<record xmlns="unexpected">"#),
        XML.replace("<feedback>", r#"<feedback xmlns="other">"#),
        declared.replace("standalone=", r#"note="Please review" standalone="#),
        declared.replace(
            "xmlns=",
            r#"xmlns="urn:ietf:params:xml:ns:dmarc-2.0" xmlns="#,
        ),
    ] {
        let report = AggregateReport::parse_xml(extra.as_bytes()).unwrap();
        assert!(!valid_dmarc(&report, extra.as_bytes(), TARGET));
    }
}

#[test]
fn lossy_dmarc_fields_keep_mailbox_delivery() {
    let policy = |fields: &str| {
        XML.replace(
            "</policy_published>",
            &format!("{fields}</policy_published>"),
        )
    };
    for input in [
        policy("<adkim>really unexpected</adkim>"),
        policy("<testing>review</testing>"),
        policy("<sp>review</sp>"),
        policy("<discovery_method>review</discovery_method>"),
        policy("<fo>1:review</fo>"),
        policy("<pct>100</pct>"),
        XML.replace("<result>pass", "<result>review"),
        XML.replace(
            "</auth_results>",
            "<spf><domain>receiver.test</domain><scope>mfrom</scope><result>review</result></spf></auth_results>",
        ),
        XML.replace(
            "</auth_results>",
            "<spf><domain>receiver.test</domain><scope>review</scope><result>fail</result></spf></auth_results>",
        ),
        XML.replace(
            "</policy_evaluated>",
            "<reason><type>review</type></reason></policy_evaluated>",
        ),
    ] {
        let report = AggregateReport::parse_xml(input.as_bytes()).unwrap();
        assert!(!valid_dmarc(&report, input.as_bytes(), TARGET));
    }
    let valid = policy("<adkim>r</adkim><fo>1:d</fo>").replace("<result>pass", "<result>none");
    let report = AggregateReport::parse_xml(valid.as_bytes()).unwrap();
    assert!(valid_dmarc(&report, valid.as_bytes(), TARGET));
}

fn tls_with_failure() -> String {
    JSON.replace(r#""total-failure-session-count":0"#, r#""total-failure-session-count":1"#)
        .replace(r#""summary":"#, r#""failure-details":[{"result-type":"certificate-expired","failed-session-count":1}],"summary":"#)
}

fn tls_routable(data: &str) -> bool {
    let report = TlsReport::parse_json(data.as_bytes()).unwrap();
    valid_tls(&report, data.as_bytes(), TARGET)
}

#[test]
fn each_supplied_tls_ip_must_parse() {
    let json = tls_with_failure();
    for key in ["sending-mta-ip", "receiving-ip"] {
        for (value, expected) in [
            (r#""192.0.2.1""#, true),
            (r#""2001:db8::1""#, true),
            (r#""Please review""#, false),
            (r#""""#, false),
            ("null", false),
            (r#""192.0.2.1 additional text""#, false),
        ] {
            let input = json.replace(
                r#""result-type":"#,
                &format!(r#""{key}":{value},"result-type":"#),
            );
            assert_eq!(tls_routable(&input), expected);
        }
    }
}

#[test]
fn unknown_tls_failures_and_policies_keep_mailbox_delivery() {
    let json = tls_with_failure();
    assert!(!tls_routable(
        &json.replace("certificate-expired", "Please review")
    ));
    assert!(!tls_routable(&json.replace(r#""sts""#, r#""unsupported""#)));
    assert!(!tls_routable(&json.replace(
        r#""certificate-expired""#,
        r#"{"certificate-expired":null}"#
    )));
    assert!(!tls_routable(&json.replace(r#""sts""#, r#"{"sts":null}"#)));
}

#[test]
fn tls_timestamps_must_round_trip_without_data_loss() {
    let start = "2026-01-01T00:00:00Z";
    for time in ["2026-01-01T00:00:00+00:00", "2026-01-01T01:00:00+01:00"] {
        assert!(tls_routable(&JSON.replace(start, time)));
    }
    for time in [
        "invalid",
        "2026-01-01T00:00:00ZPlease review",
        "2026-01-01T00:00:00.123Z",
    ] {
        assert!(!tls_routable(&JSON.replace(start, time)));
    }
    assert!(!tls_routable(
        &JSON.replace("2026-01-01T23", "2026-02-30T23")
    ));
}

#[test]
fn extra_tls_fields_and_defaulted_counters_are_archive_only() {
    let with_failures = tls_with_failure();
    let report = TlsReport::parse_json(with_failures.as_bytes()).unwrap();
    assert!(valid_tls(&report, with_failures.as_bytes(), TARGET));
    for input in [
        JSON.replace(
            r#""report-id":"#,
            r#""message":"Please review","report-id":"#,
        ),
        JSON.replace(
            r#""date-range":{"#,
            r#""date-range":{"message":"Please review","#,
        ),
        JSON.replace(
            r#""policies":[{"#,
            r#""policies":[{"message":"Please review","#,
        ),
        JSON.replace(r#""policy":{"#, r#""policy":{"message":"Please review","#),
        JSON.replace(r#""summary":{"#, r#""summary":{"message":"Please review","#),
        JSON.replace(r#","total-failure-session-count":0"#, ""),
        with_failures.replace(r#""total-successful-session-count":3,"#, ""),
        with_failures.replace(r#","failed-session-count":1"#, ""),
        with_failures.replace(
            r#""result-type":"#,
            r#""message":"Please review","result-type":"#,
        ),
        JSON.replace(
            r#""summary":{"#,
            r#""summary":{"extra":true,"extra":false,"#,
        ),
    ] {
        let report = TlsReport::parse_json(input.as_bytes()).unwrap();
        assert!(!valid_tls(&report, input.as_bytes(), TARGET));
    }
}

#[test]
fn duplicate_known_tls_keys_fail_before_defaulting_or_shape_checks() {
    for duplicate in [
        JSON.replace(r#""report-id":"#, r#""report-id":"second","report-id":"#),
        JSON.replace(
            r#""policy-domain":"#,
            r#""policy-domain":"other.test","policy-domain":"#,
        ),
        JSON.replace(
            r#""summary":{"#,
            r#""summary":{"total-failure-session-count":1,"#,
        ),
    ] {
        assert!(TlsReport::parse_json(duplicate.as_bytes()).is_err());
    }
}

#[test]
fn tls_requires_complete_matching_policies() {
    let report = TlsReport::parse_json(JSON.as_bytes()).unwrap();
    assert!(valid_tls(&report, JSON.as_bytes(), TARGET));
    assert!(!valid_tls(
        &report,
        JSON.as_bytes(),
        "postmaster@other.test"
    ));
    assert!(TlsReport::parse_json(b"{}").is_err());
    let mut mixed = report;
    mixed.policies.push(mixed.policies[0].clone());
    mixed.policies[1].policy.policy_domain = "other.test".to_owned();
    assert!(!valid_tls(&mixed, JSON.as_bytes(), TARGET));
    mixed.policies.clear();
    assert!(!valid_tls(&mixed, JSON.as_bytes(), TARGET));
}

#[test]
fn compressed_input_is_bounded_and_contains_only_one_stream() {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(XML.as_bytes()).unwrap();
    let bytes = encoder.finish().unwrap();
    let (decoded, single) = gzip(&bytes, XML.len()).unwrap();
    assert_eq!(decoded, XML.as_bytes());
    assert!(single);
    assert!(gzip(&bytes, XML.len() - 1).is_err());
    assert!(gzip(&bytes[..bytes.len() - 1], 4096).is_err());
    let (decoded, single) = gzip(&[bytes.as_slice(), &bytes].concat(), 4096).unwrap();
    assert_eq!(decoded, XML.as_bytes());
    assert!(!single);
}

#[test]
fn reject_extra_zip_files_and_preserve_normal_archive_handling() {
    use super::super::read_zip;
    for count in [1, 2] {
        let mut zip = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for i in 0..count {
            zip.start_file(format!("{i}.xml"), SimpleFileOptions::default())
                .unwrap();
            zip.write_all(XML.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let (decoded, single) = read_zip(&bytes, 4096).unwrap();
        assert_eq!(decoded, XML.as_bytes());
        assert_eq!(single, count == 1);
        assert!(read_zip(&bytes, XML.len() - 1).is_err());
        for extra in [b"Please review".as_slice(), &bytes[bytes.len() - 22..]] {
            let (decoded, single) = read_zip(&[&bytes[..], extra].concat(), 4096).unwrap();
            assert_eq!(decoded, XML.as_bytes());
            assert!(!single);
        }
    }
}
