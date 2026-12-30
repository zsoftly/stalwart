/*
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::*;
use registry::schema::structs::UserAccount;
use serde_json::json;

fn entry() -> serde_json::Value {
    json!({
        "accountId": Id::from(42u32),
        "accountAddress": "operator@example.test",
        "accountCreatedAt": "2026-01-02T03:04:05Z",
        "listId": Id::from(72u32),
        "listGeneration": "00000000000000000000000000000001",
        "listAddress": "events@example.test",
    })
}

fn grant() -> ListSender {
    parse(json!([entry()]).to_string().as_bytes())
        .unwrap()
        .pop()
        .unwrap()
}

fn records() -> (Account, Domain, MailingList) {
    let user = UserAccount {
        name: "operator".into(),
        domain_id: Id::from(9u32),
        created_at: "2026-01-02T03:04:05Z".parse().unwrap(),
        ..Default::default()
    };
    let domain = Domain {
        name: "example.test".into(),
        enable: true,
        ..Default::default()
    };
    let list = MailingList {
        name: "events".into(),
        domain_id: user.domain_id,
        recipients: serde_json::from_str(r#"{"operator@example.test":true}"#).unwrap(),
        ..Default::default()
    };
    (Account::User(user), domain, list)
}

#[test]
fn provisioning_json_is_excluded_from_http_text_logging_and_caching() {
    use crate::api::ToJmapHttpResponse;
    use http_proto::HttpResponseBody;
    use jmap_proto::{
        method::get::GetResponse, object::registry::Registry, request::method::MethodName,
        response::Response,
    };
    use registry::{jmap::JmapValue, schema::prelude::Property};
    for (property, sensitive) in [(Property::Generation, true), (Property::Name, false)] {
        let mut result = jmap_tools::Map::with_capacity(1);
        result.insert_unchecked(property, JmapValue::Str("synthetic".into()));
        let mut response = Response::new(0, Default::default(), 1);
        response.push_response(
            "test".into(),
            MethodName::parse("x:MailingList/get").unwrap(),
            GetResponse::<Registry> {
                account_id: Some(Id::from(42u32)),
                state: None,
                list: vec![JmapValue::Object(result)],
                not_found: vec![],
            },
        );
        let wire = response.to_json().unwrap();
        let response = response.into_http_response();
        if sensitive {
            let HttpResponseBody::Binary(bytes) = response.body() else {
                panic!("provisioning response is visible to text logging");
            };
            assert_eq!(bytes.as_ref(), wire.as_bytes());
            assert!(
                response.headers().unwrap()["cache-control"]
                    .to_str()
                    .unwrap()
                    .contains("no-store")
            );
        } else {
            assert!(matches!(response.body(), HttpResponseBody::Text(_)));
        }
    }
}

#[test]
fn membership_is_direct_and_enabled() {
    let (account, domain, mut list) = records();
    assert!(grant().matches(&account, &domain, &list, 1));
    for recipients in [
        r#"{}"#,
        r#"{"operator@example.test":false}"#,
        r#"{"group@example.test":true}"#,
        r#"{"alias@example.test":true}"#,
    ] {
        list.recipients = serde_json::from_str(recipients).unwrap();
        assert!(!grant().matches(&account, &domain, &list, 1));
    }
}

#[test]
fn rejoining_or_recreating_the_same_list_cannot_restore_an_old_grant() {
    use registry::pickle::pickle_sender_list;
    let (account, domain, mut list) = records();
    let pending = grant();
    for description in [None, Some("x".repeat(9000))] {
        list.description = description;
        let bytes = pickle_sender_list(&list, 1);
        let old_reader = MailingList::unpickle(&mut PickledStream::new(&bytes).unwrap()).unwrap();
        assert_eq!(old_reader, list);
        assert!(unpickle_sender_list(&old_reader.to_pickled_vec()).is_none());
        let (before, generation) = unpickle_sender_list(&bytes).unwrap();
        assert!(pending.matches(&account, &domain, &before, generation));
        let mut removed = before.clone();
        removed.recipients = Default::default();
        assert!(!pending.matches(&account, &domain, &removed, 2));
        let rejoined = pickle_sender_list(&before, 3);
        let (after, generation) = unpickle_sender_list(&rejoined).unwrap();
        assert_eq!(before, after);
        assert!(!pending.matches(&account, &domain, &after, generation));
        assert!(unpickle_sender_list(&pickle_sender_list(&before, 0)).is_none());
        assert!(unpickle_sender_list(&bytes[..bytes.len() - 1]).is_none());
    }
}

#[test]
fn account_reuse_and_list_renames_revoke_the_grant() {
    let (account, mut domain, mut list) = records();
    let mut changed = account.clone();
    let Account::User(user) = &mut changed else {
        unreachable!()
    };
    user.created_at = "2026-02-02T03:04:05Z".parse().unwrap();
    assert!(!grant().matches(&changed, &domain, &list, 1));
    assert!(!grant().matches(&Account::Group(Default::default()), &domain, &list, 1));
    domain.enable = false;
    assert!(!grant().matches(&account, &domain, &list, 1));
    domain.enable = true;
    list.name = "new".into();
    assert!(!grant().matches(&account, &domain, &list, 1));
    list.name = "events".into();
    list.domain_id = Id::from(10u32);
    assert!(!grant().matches(&account, &domain, &list, 1));
}

#[test]
fn malformed_grants_invalidate_the_whole_file() {
    assert!(parse(b"[]").unwrap().is_empty());
    assert!(parse(b"{").is_none());
    assert!(parse(&vec![b' '; MAX_BYTES as usize + 1]).is_none());
    assert!(parse(json!([entry(), entry()]).to_string().as_bytes()).is_none());
    for (key, value) in [
        ("accountId", json!(-1)),
        (
            "accountId",
            json!(Id::from(store::write::MAX_ACCOUNT_ID + 1)),
        ),
        ("accountCreatedAt", json!("bad")),
        ("listId", json!(Id::from(u32::MAX))),
        ("listGeneration", json!("0")),
        ("listGeneration", json!("00000000000000000000000000000000")),
        ("listGeneration", json!("0000000000000000000000000000000g")),
        ("accountAddress", json!("*@example.test")),
        ("accountAddress", json!("operator+temp@example.test")),
        ("listAddress", json!("events@other.test")),
        ("listAddress", json!("operator@example.test")),
        ("listAddress", json!("events@example.test\n")),
        ("allMembers", json!(true)),
    ] {
        let mut bad = entry();
        bad[key] = value;
        assert!(parse(json!([bad]).to_string().as_bytes()).is_none());
    }
}

#[cfg(unix)]
#[test]
fn projection_must_be_read_only_owned_and_confined() {
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    };

    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("list-sender-{}", rand::random::<u64>()));
    let root = base.join("mount");
    let data = root.join("..version");
    let projected = root.join("grants.json");
    let file = data.join("grants.json");
    fs::create_dir(&base).unwrap();
    fs::create_dir(&root).unwrap();
    fs::create_dir(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
    let owner = fs::metadata(&data).unwrap().uid();
    symlink("..version", root.join("..data")).unwrap();
    symlink("..data/grants.json", &projected).unwrap();
    assert!(read_projection(&projected, owner).is_none());
    fs::write(&file, json!([entry()]).to_string()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_projection(&projected, owner).is_none());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o440)).unwrap();
    assert!(read_projection(&projected, owner ^ 1).is_none());
    assert!(
        read_projection(&projected, owner)
            .unwrap()
            .contains(&grant())
    );
    fs::set_permissions(&data, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(read_projection(&projected, owner).is_none());
    fs::rename(&file, base.join("outside.json")).unwrap();
    fs::remove_file(&projected).unwrap();
    symlink("../outside.json", &projected).unwrap();
    assert!(read_projection(&projected, owner).is_none());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stale_identity_ids_do_not_authorize_removed_grants_or_inherited_accounts() {
    let old = grant();
    let requested = Some(old.identity_id());
    assert!(old.requested(42, 42, None));
    assert!(old.requested(42, 42, requested));
    assert!(!old.requested(43, 42, requested));
    assert!(!old.requested(43, 43, requested));
    assert!(!old.requested(42, 42, Some(72)));
    let mut replacement = entry();
    replacement["listId"] = json!(Id::from(73u32));
    for file in [json!([]), json!([replacement])] {
        let grants = parse(file.to_string().as_bytes()).unwrap();
        assert!(
            !grants
                .iter()
                .any(|grant| grant.requested(42, 42, requested))
        );
    }
}

#[test]
fn projected_state_changes_on_grants_removal_and_stored_identity_updates() {
    let stored = State::Exact(19);
    let projected_state = state(stored.clone(), &[grant()]);
    assert!(projected(&projected_state));
    assert_eq!(
        State::parse(&projected_state.to_string()),
        Some(projected_state.clone())
    );
    assert_eq!(state(stored.clone(), &[]), stored);
    assert_ne!(state(stored.clone(), &[]), projected_state);
    assert_ne!(state(State::Exact(20), &[grant()]), projected_state);
    let mut other = grant();
    other.list_address = "renamed@example.test".into();
    assert_ne!(state(stored, &[other]), projected_state);
    assert!(!projected(&State::new_intermediate(1, 19, 2)));
}

#[test]
fn personal_envelope_cannot_impersonate_a_list_without_a_grant() {
    let personal = "operator@example.test";
    let addresses = [
        personal.into(),
        "alias@example.test".into(),
        "shared@example.test".into(),
    ];
    for from in [
        "From: Operator <operator@example.test>",
        "From: Alias <alias@example.test>",
        "From: Shared <shared@example.test>\r\nSender: operator@example.test",
    ] {
        assert!(ordinary_sender(
            &addresses,
            personal,
            format!("{from}\r\n\r\nx").as_bytes()
        ));
    }
    for from in [
        "From: events@example.test",
        "From: Events <events@example.test>",
        "From: \"events@example.test\" <operator@example.test>",
        "From: Events: operator@example.test;",
        "From: operator@example.test, events@example.test",
        "From: operator@example.test\r\nFrom: events@example.test",
        "From: operator@example.test\r\nSender: events@example.test",
        "From: operator@example.test\r\nResent-From: events@example.test",
    ] {
        assert!(!ordinary_sender(
            &addresses,
            personal,
            format!("{from}\r\n\r\nx").as_bytes()
        ));
    }
    assert!(!ordinary_sender(
        &addresses,
        "events@example.test",
        b"From: operator@example.test\r\n\r\nx"
    ));
}

#[test]
fn delegated_envelope_must_use_the_same_account_and_immediate_sender() {
    let sender = grant();
    let message = b"From: events@example.test\r\n\r\nbody";
    let mut envelope = email::submission::Address {
        email: sender.list_address.clone(),
        parameters: None,
    };
    assert!(sender.permits_submission("operator@example.test", &envelope, message));
    assert!(!sender.permits_submission("other@example.test", &envelope, message));
    envelope.email = "other@example.test".into();
    assert!(!sender.permits_submission("operator@example.test", &envelope, message));
    envelope.email = sender.list_address.clone();
    let mut parameters = utils::map::vec_map::VecMap::with_capacity(1);
    parameters.append("HOLDFOR", Some("3600".into()));
    envelope.parameters = Some(parameters);
    assert!(!sender.permits_submission("operator@example.test", &envelope, message));
}

#[test]
fn validates_unambiguous_sender_headers() {
    let sender = grant();
    for headers in [
        "From: events@example.test",
        "From: Events <events@example.test>\r\nSender: events@example.test",
        "From: \"Events\" <events@example.test>\r\nReply-To: events@example.test",
    ] {
        assert!(sender.matches_headers(format!("{headers}\r\n\r\nbody").as_bytes()));
    }
    for headers in [
        "Subject: no author",
        "From: other@example.test",
        "From: events@example.test, other@example.test",
        "From: events@example.test\r\nFrom: events@example.test",
        "From: events@example.test\r\nSender: other@example.test",
        "From: events@example.test\r\nResent-From: other@example.test",
        "From: events@example.test\r\nReply-To: other@example.test",
        "From: events@example.test\r\n  <other@example.test>",
        "From: operator@example.test <events@example.test>",
        "From : events@example.test",
        "From: events@example.test\rSender: other@example.test",
    ] {
        assert!(!sender.matches_headers(format!("{headers}\r\n\r\nbody").as_bytes()));
    }
}
