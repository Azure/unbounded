use super::*;

fn frame() -> MessageHead {
    MessageHead {
        start: StartLine::Request {
            method: "POST".into(),
            target: REQUEST_TARGET.into(),
        },
        headers: vec![
            Header::new("host", b""),
            Header::new("content-length", b"0"),
        ],
    }
}

fn reply() -> MessageHead {
    MessageHead {
        start: StartLine::Response { status: 200 },
        headers: vec![Header::new("content-length", b"0")],
    }
}

fn fields(head: &MessageHead) -> Vec<(String, Vec<u8>)> {
    head.headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect()
}

fn copy(head: &MessageHead) -> MessageHead {
    let codec = Codec::new(MAX_ENVELOPE_HEAD);
    codec
        .decode_head(&codec.encode_head(head).unwrap())
        .unwrap()
        .unwrap()
        .0
}

fn set(head: &mut MessageHead, name: &str, value: &[u8]) {
    head.headers
        .iter_mut()
        .find(|h| h.name == name)
        .unwrap()
        .value = value.to_vec();
}

/// Both ends given the same `id` derive the same keys; direction 0 is the client.
fn fixture(signatures: Rc<Signatures>, peer: &Signatures, id: [u8; 32], direction: u8) -> Session {
    let keys = keys(&id, &id).unwrap();
    let head = session_head(peer, signatures.node(), "ready", &[1; 32], &[2; 32], true).unwrap();
    Session::new(
        signatures.clone(),
        Peer::new(peer.node().clone()),
        Proof::from_head(&head).unwrap(),
        id,
        &keys,
        direction == 0,
    )
    .unwrap()
}

fn pair(n: &[Rc<Signatures>]) -> (Session, Session) {
    let id = random(&racer_io::Rng::os()).unwrap();
    (
        fixture(n[0].clone(), &n[1], id, 0),
        fixture(n[1].clone(), &n[0], id, 1),
    )
}

#[test]
fn handshake_accepts_header_case_but_rejects_unknown_fields() {
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    for response in [false, true] {
        let phase = if response { "challenge" } else { "hello" };
        let mut head =
            session_head(&n[0], n[1].node(), phase, &[1; 32], &[2; 32], response).unwrap();
        for field in &mut head.headers {
            field.name = field.name.to_ascii_uppercase();
        }
        let (peer, a, b) =
            verify_session(&n[1], &head, Some(n[0].node()), phase, response).unwrap();
        assert_eq!(peer.node(), n[0].node());
        assert_eq!(a, [1; 32]);
        assert_eq!(b, [2; 32]);

        head.headers
            .retain(|h| !is_auth_field(&h.name) || h.name.eq_ignore_ascii_case("racer-receiver"));
        push(&mut head, "x-unknown", "value");
        let signed = n[0].sign_handshake(head).unwrap();
        assert!(matches!(
            verify_session(&n[1], &signed, Some(n[0].node()), phase, response),
            Err(Error::Unauthorized)
        ));
    }
}

#[test]
fn session_mac_round_trip_strips_auth_fields_and_chains_bound_macs() {
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    for round in 1..=3 {
        let request = client.authenticate(frame()).unwrap();
        assert_eq!(
            request.unique("racer-sequence").unwrap(),
            Some(round.to_string().as_bytes())
        );
        let admitted = server.admit(copy(&request)).unwrap();
        assert_eq!(fields(&admitted), fields(&frame()));
        assert_eq!(server.state.received, client.state.sent);
        let response = server.authenticate(reply()).unwrap();
        assert_eq!(fields(&client.admit(response).unwrap()), fields(&reply()));
        assert_eq!((client.state.tx, client.state.rx), (round, round));
        assert_eq!((server.state.tx, server.state.rx), (round, round));
    }
    // A caller may not supply authentication fields itself.
    let mut forged = frame();
    push(&mut forged, "racer-mac", binary(&[0; 32]));
    assert_eq!(client.authenticate(forged).err(), Some(Error::Unauthorized));
    assert_eq!(client.state.tx, 3);
}

#[test]
fn session_mac_rejects_tampered_heads_without_advancing() {
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    let mut request = frame();
    push(&mut request, "racer-kind", "request");
    let valid = client.authenticate(request).unwrap();
    let mac = valid.unique("racer-mac").unwrap().unwrap().to_vec();
    type Mutation = Box<dyn Fn(&mut MessageHead)>;
    let tampered: Vec<Mutation> = vec![
        Box::new(|h| set(h, "racer-kind", b"requesu")),
        Box::new(|h| set(h, "content-length", b"1")),
        Box::new(|h| h.headers[0].name = "Host".into()),
        Box::new(|h| h.headers.swap(0, 1)),
        Box::new(|h| push(h, "x-extra", "1")),
        Box::new(|h| h.headers.retain(|f| f.name != "racer-kind")),
        Box::new(|h| {
            h.start = StartLine::Request {
                method: "POST".into(),
                target: "/racer/peer/v1/other".into(),
            }
        }),
        // Sequence fields are covered by the MAC.
        Box::new(|h| set(h, "racer-sequence", b"2")),
        // Missing, duplicated, truncated, extended and noncanonical MACs.
        Box::new(|h| h.headers.retain(|f| f.name != "racer-mac")),
        Box::new(|h| push(h, "racer-mac", binary(&[0; 32]))),
        {
            let mac = mac.clone();
            Box::new(move |h| {
                let bytes = decode_binary(&mac).unwrap();
                set(h, "racer-mac", binary(&bytes[..31]).as_bytes())
            })
        },
        {
            let mac = mac.clone();
            Box::new(move |h| {
                let mut bytes = decode_binary(&mac).unwrap();
                bytes.push(0);
                set(h, "racer-mac", binary(&bytes).as_bytes())
            })
        },
        {
            let mac = mac.clone();
            Box::new(move |h| {
                let mut bytes = decode_binary(&mac).unwrap();
                bytes[31] ^= 1;
                set(h, "racer-mac", binary(&bytes).as_bytes())
            })
        },
        Box::new(|h| set(h, "racer-mac", b"not base64")),
    ];
    for (index, mutate) in tampered.iter().enumerate() {
        let mut bad = copy(&valid);
        mutate(&mut bad);
        assert!(server.admit(bad).is_err(), "mutation {index} admitted");
        assert_eq!(server.state.rx, 0, "mutation {index} advanced");
        assert_eq!(server.state.received, [0; 32]);
    }
    server.admit(valid).unwrap();
}

#[test]
fn session_mac_rejects_replay_reorder_and_skipped_sequences() {
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    let first = client.authenticate(frame()).unwrap();
    let second = client.authenticate(frame()).unwrap();
    assert!(matches!(server.admit(copy(&second)), Err(Error::Replay)));
    server.admit(copy(&first)).unwrap();
    assert!(matches!(server.admit(copy(&first)), Err(Error::Replay)));
    assert_eq!(server.state.rx, 1);
    server.admit(second).unwrap();
    // A forged high sequence fails the MAC; a sender at the ceiling stops.
    let mut forged = client.authenticate(frame()).unwrap();
    set(&mut forged, "racer-sequence", b"18446744073709551615");
    assert_eq!(server.admit(forged).err(), Some(Error::Unauthorized));
    client.state.tx = u64::MAX;
    assert!(matches!(client.authenticate(frame()), Err(Error::Replay)));
    let mut sender = fixture(n[0].clone(), &n[1], server.state.id, 0);
    sender.state.tx = u64::MAX - 1;
    server.state.rx = u64::MAX;
    assert!(matches!(
        server.admit(sender.authenticate(frame()).unwrap()),
        Err(Error::Replay)
    ));
}

#[test]
fn session_mac_rejects_wrong_direction_and_other_sessions() {
    let n = crate::tests::network(3, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    // A head reflected back to its sender uses the other direction's key.
    let request = client.authenticate(frame()).unwrap();
    let mut twin = fixture(n[0].clone(), &n[1], client.state.id, 0);
    assert_eq!(twin.admit(copy(&request)).err(), Some(Error::Unauthorized));
    // Two ends that both think they are the client cannot talk.
    let mut confused = fixture(n[1].clone(), &n[0], client.state.id, 0);
    assert_eq!(
        confused.admit(copy(&request)).err(),
        Some(Error::Unauthorized)
    );
    // Another session, even between the same nodes, has different keys.
    let (_, mut other) = pair(&n);
    assert_eq!(other.admit(copy(&request)).err(), Some(Error::Unauthorized));
    assert_eq!(
        (twin.state.rx, confused.state.rx, other.state.rx),
        (0, 0, 0)
    );
    server.admit(request).unwrap();
    // Only the session peer may be named as a proof's producer.
    assert_eq!(
        server.attribute(n[0].node()).map(|p| p.node().clone()),
        Some(n[0].node().clone())
    );
    assert!(server.attribute(n[2].node()).is_none());
    assert!(server.attribute(n[1].node()).is_none());
}

#[test]
fn session_mac_binds_each_response_to_its_request() {
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    let first = client.authenticate(frame()).unwrap();
    server.admit(first).unwrap();
    let answer = server.authenticate(reply()).unwrap();
    // Same keys, same sequence, different request MAC: rejected.
    let mut lagging = fixture(n[0].clone(), &n[1], client.state.id, 0);
    lagging.state.tx = 1;
    lagging.state.sent = [9; 32];
    assert_eq!(
        lagging.admit(copy(&answer)).err(),
        Some(Error::Unauthorized)
    );
    assert_eq!(lagging.state.rx, 0);
    client.admit(answer).unwrap();
    // A response that covers an older request is rejected after a newer one.
    let second = client.authenticate(frame()).unwrap();
    let stale = {
        let mut stale_server = fixture(n[1].clone(), &n[0], client.state.id, 1);
        stale_server.state.tx = 1;
        stale_server.state.received = [7; 32];
        stale_server.authenticate(reply()).unwrap()
    };
    server.admit(second).unwrap();
    assert_eq!(client.admit(stale).err(), Some(Error::Unauthorized));
    client.admit(server.authenticate(reply()).unwrap()).unwrap();
}

#[test]
fn transcript_and_keys_change_with_every_input() {
    let nodes = [
        crate::tests::node(0),
        crate::tests::node(1),
        crate::tests::node(2),
    ];
    let (a, b) = ([1; 32], [2; 32]);
    let base = transcript(&nodes[0], &nodes[1], &a, &b);
    let mut changed = [1; 32];
    changed[31] = 0;
    let variants = [
        transcript(&nodes[2], &nodes[1], &a, &b),
        transcript(&nodes[0], &nodes[2], &a, &b),
        transcript(&nodes[1], &nodes[0], &a, &b),
        transcript(&nodes[0], &nodes[1], &changed, &b),
        transcript(&nodes[0], &nodes[1], &a, &changed),
        transcript(&nodes[0], &nodes[1], &b, &a),
    ];
    for (index, variant) in variants.iter().enumerate() {
        assert_ne!(*variant, base, "transcript variant {index}");
    }
    let secret = [5; 32];
    let derived = keys(&secret, &base).unwrap();
    assert_eq!(derived, keys(&secret, &base).unwrap());
    assert_ne!(derived.0, derived.1, "directions share a key");
    for (index, variant) in variants.iter().enumerate() {
        let other = keys(&secret, variant).unwrap();
        assert!(
            other.0 != derived.0 && other.1 != derived.1,
            "keys unchanged for transcript variant {index}"
        );
    }
    let other = keys(&[6; 32], &base).unwrap();
    assert!(other.0 != derived.0 && other.1 != derived.1);
}

#[test]
fn x25519_challenges_agree_and_reject_low_order_keys() {
    let rng = racer_io::Rng::os();
    let (client, a) = ephemeral(&rng).unwrap();
    let (server, b) = ephemeral(&rng).unwrap();
    assert_ne!(a, b);
    assert_eq!(agree(&client, &b).unwrap(), agree(&server, &a).unwrap());
    let (third, _) = ephemeral(&rng).unwrap();
    assert_ne!(agree(&third, &a).unwrap(), agree(&server, &a).unwrap());
    let mut one = [0; 32];
    one[0] = 1;
    for low in [[0; 32], one] {
        assert_eq!(agree(&client, &low).err(), Some(Error::Unauthorized));
    }
}

#[test]
fn expired_sessions_fail_closed() {
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    let request = client.authenticate(frame()).unwrap();
    server.state.expires = server.state.signatures.ctx().clock.now();
    assert!(matches!(
        server.admit(request),
        Err(Error::DeadlineExceeded)
    ));
    client.state.expires = client.state.signatures.ctx().clock.now();
    assert!(matches!(
        client.authenticate(frame()),
        Err(Error::DeadlineExceeded)
    ));
    assert!(client.check().is_err());
}

#[test]
fn trust_rotation_reverifies_the_peer_handshake_once() {
    use racer_wire::control::{BundleGeneration, KeyringBundle};
    let n = crate::tests::network(2, &racer_io::WorkerCtx::host());
    let (mut client, mut server) = pair(&n);
    server.admit(client.authenticate(frame()).unwrap()).unwrap();
    let install = |generation, roots: Vec<Vec<u8>>| {
        n[1].keys
            .install(KeyringBundle {
                schema_version: racer_wire::control::KEYRING_SCHEMA_VERSION,
                cluster: n[1].keys.cluster().clone(),
                generation: BundleGeneration(generation),
                peer_trust_roots: roots,
                cache_keys: vec![],
            })
            .unwrap()
    };
    // Rotation that keeps the peer's root keeps the session.
    let roots = (*n[1].trust_roots().unwrap()).clone();
    install(2, roots);
    server.admit(client.authenticate(frame()).unwrap()).unwrap();
    assert!(server.check().is_ok());
    // Retiring the peer's root ends the session in both directions.
    let (other, _) = racer_crypto::identity::test_util::ca();
    install(3, vec![other.der().to_vec()]);
    assert_eq!(server.check(), Err(Error::Unauthorized));
    assert_eq!(
        server.admit(client.authenticate(frame()).unwrap()).err(),
        Some(Error::Unauthorized)
    );
    assert_eq!(
        server.authenticate(reply()).err(),
        Some(Error::Unauthorized)
    );
    assert_eq!(server.state.rx, 2);
}
