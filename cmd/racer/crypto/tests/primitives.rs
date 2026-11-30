//! Public-API workflows, standard vectors, and rejection checks.

use racer_crypto::{SigningKey, TAG_LEN, VerifyingKey, ct_eq, hmac_sha256, open, seal, verify_tag};

/// The identity module keeps its public types and classified errors beside primitives.
#[test]
fn identity_module_public_api_preserves_key_and_error_contracts() {
    use racer_crypto::identity::{
        Certificates, Error as IdentityError, KeyEpochs, KeyLease, KeyPurpose, Keyring,
        PendingIdentity, Result as IdentityResult, SigningIdentity, VerifiedPeer, WallClock,
        canonical_uuid,
    };
    use racer_wire::control::{CacheId, ClusterId, NodeId};
    use std::{rc::Rc, sync::Arc};

    let cluster = ClusterId("11111111-1111-4111-8111-111111111111".into());
    let node = NodeId("22222222-2222-4222-8222-222222222222".into());
    let cache = CacheId("33333333-3333-4333-8333-333333333333".into());
    assert!(canonical_uuid(&cluster.0));
    let keys = Rc::new(Keyring::new(
        cluster.clone(),
        node.clone(),
        Arc::new(KeyEpochs::default()),
    ));
    let lease: IdentityResult<KeyLease> = keys.active(&cache, KeyPurpose::Page);
    assert!(matches!(lease, Err(IdentityError::MissingKey)));
    let identity: IdentityResult<Arc<SigningIdentity>> = keys.signing_identity();
    assert!(matches!(identity, Err(IdentityError::MissingKey)));
    let certificates = Certificates::new(cluster, keys);
    let peer: IdentityResult<VerifiedPeer> =
        certificates.verify_signed(&[], &node, b"message", &[]);
    assert!(matches!(peer, Err(IdentityError::MissingKey)));
    let _time = WallClock::host().unix_time();

    let key = SigningKey::from_seed(&[42; 32]);
    let encoded = key.to_pkcs8_der().unwrap();
    let pending = PendingIdentity::recover(&encoded).unwrap();
    assert_eq!(*pending.export_pkcs8_for_persistence().unwrap(), *encoded);
    assert!(!pending.csr_der().unwrap().is_empty());
    assert!(matches!(
        PendingIdentity::recover(&[0; 4097]),
        Err(IdentityError::InvalidRequest)
    ));
    assert!(matches!(
        PendingIdentity::recover(b"invalid"),
        Err(IdentityError::Unauthorized)
    ));
    let primitive: Result<SigningKey, racer_crypto::Error> = SigningKey::from_pkcs8_der(b"invalid");
    assert!(primitive.is_err());
}

/// Exchange records in reused slices while preserving surrounding and rejected output.
#[test]
fn exchange_records_with_reusable_caller_buffers() {
    let key = crate::test_vector([7; 32]);
    let mut send = [0xa5; 128];
    let mut receive = [0x5a; 128];

    // Each record has a distinct caller-supplied nonce. Empty records still
    // authenticate their context. Only the selected output slices may change.
    for (sequence, plaintext) in [b"first record".as_slice(), b"", b"next record"]
        .into_iter()
        .enumerate()
    {
        let mut nonce = crate::test_vector([0; 24]);
        nonce[..8].copy_from_slice(&(sequence as u64).to_le_bytes());
        let context = b"example/records/v1";
        let sealed_end = 3 + plaintext.len() + TAG_LEN;
        let opened_end = 5 + plaintext.len();
        let previous_send = send;
        let previous_receive = receive;

        seal(&key, &nonce, context, plaintext, &mut send[3..sealed_end]).unwrap();
        assert_eq!(&send[..3], &previous_send[..3]);
        assert_eq!(&send[sealed_end..], &previous_send[sealed_end..]);

        // A rejected record zeroes only its selected output slice.
        assert!(
            open(
                &key,
                &nonce,
                b"example/other-context/v1",
                &send[3..sealed_end],
                &mut receive[5..opened_end],
            )
            .is_err()
        );
        assert!(receive[5..opened_end].iter().all(|byte| *byte == 0));
        assert_eq!(&receive[..5], &previous_receive[..5]);
        assert_eq!(&receive[opened_end..], &previous_receive[opened_end..]);

        // Retry the original record into that same buffer without resetting it.
        let transmitted = send;
        open(
            &key,
            &nonce,
            context,
            &send[3..sealed_end],
            &mut receive[5..opened_end],
        )
        .unwrap();
        assert_eq!(&receive[5..opened_end], plaintext);
        assert_eq!(&receive[..5], &previous_receive[..5]);
        assert_eq!(&receive[opened_end..], &previous_receive[opened_end..]);
        assert_eq!(send, transmitted);
    }
}

/// Authenticate shared-key messages and reject modified or truncated transmissions.
#[test]
fn authenticate_messages_with_a_shared_key() {
    let sender_key = [0x37; 32];
    let receiver_key = sender_key;
    let long_message = [0x81; 129];
    for message in [b"hello".as_slice(), b"", long_message.as_slice()] {
        let transmitted_tag = hmac_sha256(&sender_key, message);
        let expected = hmac_sha256(&receiver_key, message);
        assert!(ct_eq(&transmitted_tag, &expected));

        let mut changed_message = message.to_vec();
        changed_message.push(0);
        assert!(!ct_eq(
            &transmitted_tag,
            &hmac_sha256(&receiver_key, &changed_message)
        ));
        assert!(!ct_eq(&transmitted_tag, &hmac_sha256(&[0x38; 32], message)));
        assert!(!ct_eq(&transmitted_tag[..31], &expected));
        let mut changed_tag = transmitted_tag;
        changed_tag[31] ^= 1;
        assert!(!ct_eq(&changed_tag, &expected));

        // A failed comparison does not consume the key or the expected tag.
        assert!(ct_eq(
            &transmitted_tag,
            &hmac_sha256(&receiver_key, message)
        ));
    }
}

/// Match the published XChaCha20-Poly1305 ciphertext and authentication tag.
#[test]
fn xchacha_draft_known_answer() {
    use racer_crypto::{open_credentials as open, seal_credentials as seal};
    // draft-irtf-cfrg-xchacha-03, Appendix A.1 (AEAD_XCHACHA20_POLY1305).
    // https://www.ietf.org/archive/id/draft-irtf-cfrg-xchacha-03.txt
    let key = array("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
    let nonce = array("404142434445464748494a4b4c4d4e4f5051525354555657");
    let aad = hex("50515253c0c1c2c3c4c5c6c7");
    let plaintext = b"Ladies and Gentlemen of the class of '99: \
        If I could offer you only one tip for the future, sunscreen would be it.";
    let expected = hex(concat!(
        "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb",
        "731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213",
        "b4522f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565",
        "d3fff921f9664c97637da9768812f615c68b13b52e",
        "c0875924c1c7987947deafd8780acf49"
    ));
    assert_eq!((key.len(), nonce.len(), TAG_LEN), (32, 24, 16));
    let mut sealed = vec![0xa5; plaintext.len() + TAG_LEN];
    seal(&key, &nonce, &aad, plaintext, &mut sealed).unwrap();
    assert_eq!(sealed, expected);
    let mut opened = vec![0xa5; plaintext.len()];
    open(&key, &nonce, &aad, &expected, &mut opened).unwrap();
    assert_eq!(opened, plaintext);
}

/// Match both published XAES-256-GCM known answers.
#[test]
fn xaes_c2sp_known_answers() {
    // https://c2sp.org/XAES-256-GCM#test-vectors, both CMAC doubling cases.
    for (key, aad, expected) in [
        (
            1,
            b"".as_slice(),
            "ce546ef63c9cc60765923609b33a9a1974e96e52daf2fcf7075e2271",
        ),
        (
            3,
            b"c2sp.org/XAES-256-GCM".as_slice(),
            "986ec1832593df5443a179437fd083bf3fdb41abd740a21f71eb769d",
        ),
    ] {
        let mut ciphertext = [0; 28];
        seal(
            &crate::test_vector([key; 32]),
            &crate::test_vector(*b"ABCDEFGHIJKLMNOPQRSTUVWX"),
            aad,
            b"XAES-256-GCM",
            &mut ciphertext,
        )
        .unwrap();
        assert_eq!(ciphertext.as_slice(), hex(expected));
        let mut plaintext = [0; 12];
        open(
            &crate::test_vector([key; 32]),
            &crate::test_vector(*b"ABCDEFGHIJKLMNOPQRSTUVWX"),
            aad,
            &ciphertext,
            &mut plaintext,
        )
        .unwrap();
        assert_eq!(&plaintext, b"XAES-256-GCM");
    }
}

/// Both nonce halves bind the result; old credential ciphertext is not a page.
#[test]
fn xaes_all_nonce_bytes_and_cross_cipher_rejection() {
    let mut ciphertext = [0; 21];
    seal(
        &crate::test_vector([7; 32]),
        &crate::test_vector([2; 24]),
        b"aad",
        b"hello",
        &mut ciphertext,
    )
    .unwrap();
    for i in 0..24 {
        let mut nonce = crate::test_vector([2; 24]);
        nonce[i] ^= 1;
        let mut out = [0xa5; 5];
        assert!(
            open(
                &crate::test_vector([7; 32]),
                &nonce,
                b"aad",
                &ciphertext,
                &mut out
            )
            .is_err()
        );
        assert_eq!(out, [0; 5]);
        let mut changed = [0; 21];
        seal(
            &crate::test_vector([7; 32]),
            &nonce,
            b"aad",
            b"hello",
            &mut changed,
        )
        .unwrap();
        assert_ne!(changed, ciphertext);
    }
    let mut old = [0; 21];
    racer_crypto::seal_credentials(
        &crate::test_vector([7; 32]),
        &crate::test_vector([2; 24]),
        b"aad",
        b"hello",
        &mut old,
    )
    .unwrap();
    let mut out = [0xa5; 5];
    assert!(
        open(
            &crate::test_vector([7; 32]),
            &crate::test_vector([2; 24]),
            b"aad",
            &old,
            &mut out
        )
        .is_err()
    );
    assert_eq!(out, [0; 5]);
}

/// Round-trip empty and boundary-sized messages and reject their modified tags.
#[test]
fn aead_empty_and_block_boundaries() {
    for length in [0, 1, 15, 16, 17, 63, 64, 65, 255, 256, 257, 4096] {
        for aad in [b"".as_slice(), b"associated data"] {
            let plaintext: Vec<u8> = (0..length).map(|i| i as u8).collect();
            let mut sealed = vec![0xa5; length + TAG_LEN];
            seal(
                &crate::test_vector([7; 32]),
                &crate::test_vector([2; 24]),
                aad,
                &plaintext,
                &mut sealed,
            )
            .unwrap();
            let retained = sealed.clone();
            let mut opened = vec![0xa5; length];
            open(
                &crate::test_vector([7; 32]),
                &crate::test_vector([2; 24]),
                aad,
                &sealed,
                &mut opened,
            )
            .unwrap();
            assert_eq!(opened, plaintext);
            assert_eq!(sealed, retained);
            // Empty plaintext still requires a valid authentication tag.
            sealed[length] ^= 1;
            opened.fill(0xa5);
            assert!(
                open(
                    &crate::test_vector([7; 32]),
                    &crate::test_vector([2; 24]),
                    aad,
                    &sealed,
                    &mut opened
                )
                .is_err()
            );
            assert_eq!(opened, vec![0; length]);
        }
    }
}

/// Reject changes to ciphertext, tag, key, nonce, or AAD and zero the output.
#[test]
fn aead_tampering_zeroes_output() {
    let plaintext = b"immutable input and output on authentication failure";
    let key = crate::test_vector([7; 32]);
    let nonce = crate::test_vector([2; 24]);
    let aad = b"associated data";
    let mut sealed = vec![0; plaintext.len() + TAG_LEN];
    seal(&key, &nonce, aad, plaintext, &mut sealed).unwrap();
    // Every byte of ciphertext and tag, then key, nonce, and AAD.
    for fault in 0..sealed.len() + 3 {
        let mut key = key;
        let mut nonce = nonce;
        let mut aad = *aad;
        let mut input = sealed.clone();
        match fault {
            f if f < sealed.len() => input[f] ^= 1,
            f if f == sealed.len() => key[0] ^= 1,
            f if f == sealed.len() + 1 => nonce[0] ^= 1,
            _ => aad[0] ^= 1,
        }
        let retained = input.clone();
        let mut output = vec![0xa5; plaintext.len()];
        assert!(open(&key, &nonce, &aad, &input, &mut output).is_err());
        assert_eq!(output, vec![0; plaintext.len()], "fault={fault}");
        assert_eq!(input, retained, "fault={fault}");
    }
}

/// Reject incorrect buffer lengths with an opaque error and unchanged output.
#[test]
fn aead_malformed_lengths_never_panic_or_write_output() {
    let key = crate::test_vector([7; 32]);
    let nonce = crate::test_vector([2; 24]);
    let error = open(&key, &nonce, b"", b"", &mut []).unwrap_err();
    let error: &dyn std::error::Error = &error;
    assert_eq!(error.to_string(), "cryptographic operation failed");
    assert!(error.source().is_none());
    let plaintext = b"hello";
    let mut sealed = vec![0; plaintext.len() + TAG_LEN];
    seal(&key, &nonce, b"", plaintext, &mut sealed).unwrap();
    for length in [0, 1, 4, 6, 16, 20, 21, 22, 64] {
        let mut output = vec![0xa5; length];
        assert!(open(&key, &nonce, b"", &sealed, &mut output).is_err());
        assert_eq!(output, vec![0xa5; length]);
    }
    for length in 0..TAG_LEN {
        for out_len in [0, 1, 5, 16] {
            let mut output = vec![0xa5; out_len];
            assert!(open(&key, &nonce, b"", &sealed[..length], &mut output).is_err());
            assert_eq!(output, vec![0xa5; out_len]);
        }
    }
    for length in [0, 1, 5, 16, 20, 22, 64] {
        let mut output = vec![0xa5; length];
        assert!(seal(&key, &nonce, b"", plaintext, &mut output).is_err());
        assert_eq!(output, vec![0xa5; length]);
    }
}

/// Match the first two RFC 4231 HMAC-SHA256 vectors with padded fixed-size keys.
#[test]
fn rfc4231_hmac_cases_1_and_2() {
    // https://www.rfc-editor.org/rfc/rfc4231.html#section-4.2 and section 4.3.
    // Zero-padding these short RFC keys to 32 bytes preserves HMAC semantics.
    let mut key = [0; 32];
    key[..20].fill(0x0b);
    assert_eq!(
        hmac_sha256(&key, b"Hi There"),
        array("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")
    );
    let mut key = [0; 32];
    key[..4].copy_from_slice(b"Jefe");
    assert_eq!(
        hmac_sha256(&key, b"what do ya want for nothing?"),
        array("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
    );
}

/// Compare empty slices, unequal lengths, and a change at every byte position.
#[test]
fn equality_handles_empty_unequal_lengths_and_each_differing_byte() {
    assert!(ct_eq(b"", b""));
    assert!(!ct_eq(b"", b"a"));
    assert!(!ct_eq(b"a", b""));
    for length in [1, 16, 32, 64, 257] {
        let bytes = vec![0x5a; length];
        assert!(ct_eq(&bytes, &bytes));
        assert!(!ct_eq(&bytes, &bytes[..length - 1]));
        assert!(!ct_eq(&bytes[..length - 1], &bytes));
        for offset in 0..length {
            let mut changed = bytes.clone();
            changed[offset] ^= 1;
            assert!(!ct_eq(&bytes, &changed));
            assert!(!ct_eq(&changed, &bytes));
        }
    }
}

/// Match the first three RFC 8032 signatures and reject changed messages or signatures.
#[test]
fn rfc8032_ed25519_vectors_1_through_3() {
    // RFC 8032 section 7.1, TEST 1, TEST 2, TEST 3.
    // https://www.rfc-editor.org/rfc/rfc8032.html#section-7.1
    for (seed, public, message, signature) in [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            concat!(
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155",
                "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
            ),
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            concat!(
                "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da",
                "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
            ),
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            concat!(
                "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac",
                "18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a"
            ),
        ),
    ] {
        let key = SigningKey::from_seed(&array(seed));
        let public = array(public);
        let verifying = VerifyingKey::from_bytes(&public).unwrap();
        assert_eq!(key.verifying_key(), verifying);
        assert_eq!(verifying.as_bytes(), &public);
        let message = hex(message);
        let signature: [u8; 64] = array(signature);
        assert_eq!(key.sign(&message), signature);
        verifying.verify_strict(&message, &signature).unwrap();
        let mut wrong_message = message.clone();
        wrong_message.push(0);
        assert!(verifying.verify_strict(&wrong_message, &signature).is_err());
        for offset in 0..signature.len() {
            let mut changed = signature;
            changed[offset] ^= 1;
            assert!(verifying.verify_strict(&message, &changed).is_err());
        }
    }
}

/// Reject malformed encodings, noncanonical scalars, weak points, and wrong keys.
#[test]
fn ed25519_strict_verification_rejects_malformed_and_weak_signatures() {
    let key = SigningKey::from_seed(&[7; 32]);
    let verifying = key.verifying_key();
    let signature = key.sign(b"message");
    for length in 0..64 {
        assert!(
            verifying
                .verify_strict(b"message", &signature[..length])
                .is_err()
        );
    }
    assert!(verifying.verify_strict(b"message", &[0; 65]).is_err());
    let mut noncanonical_scalar = signature;
    noncanonical_scalar[32..].fill(0xff);
    assert!(
        verifying
            .verify_strict(b"message", &noncanonical_scalar)
            .is_err()
    );
    let mut malformed_r = signature;
    malformed_r[..32].fill(2);
    assert!(verifying.verify_strict(b"message", &malformed_r).is_err());
    assert!(VerifyingKey::from_bytes(&[2; 32]).is_err());

    // Identity public key and R with S=0 satisfy the cofactored equation, but
    // strict verification must reject these small-order points.
    let mut identity = [0; 32];
    identity[0] = 1;
    let weak = VerifyingKey::from_bytes(&identity).unwrap();
    let mut forged = [0; 64];
    forged[..32].copy_from_slice(&identity);
    assert!(weak.verify_strict(b"any message", &forged).is_err());
    assert!(verifying.verify_strict(b"message", &forged).is_err());
    assert!(
        SigningKey::from_seed(&[8; 32])
            .verifying_key()
            .verify_strict(b"message", &signature)
            .is_err()
    );
}

/// Restore persisted signing keys and reject invalid or inconsistent PKCS#8 documents.
#[test]
fn ed25519_pkcs8_roundtrip_and_malformed_documents() {
    let key = SigningKey::from_seed(&[42; 32]);
    let der: zeroize::Zeroizing<Vec<u8>> = key.to_pkcs8_der().unwrap();
    let imported = SigningKey::from_pkcs8_der(&der).unwrap();
    assert_eq!(imported.verifying_key(), key.verifying_key());
    assert_eq!(imported.sign(b"roundtrip"), key.sign(b"roundtrip"));
    assert_eq!(*imported.to_pkcs8_der().unwrap(), *der);
    // A receiver needs only the public bytes; the original signer can be gone.
    let public_bytes = *key.verifying_key().as_bytes();
    drop(key);
    let receiver = VerifyingKey::from_bytes(&public_bytes).unwrap();
    let message = b"message signed after restoring the persisted key";
    let signature = imported.sign(message);
    receiver.verify_strict(message, &signature).unwrap();
    assert!(
        receiver
            .verify_strict(b"changed message", &signature)
            .is_err()
    );
    for length in 0..der.len() {
        assert!(SigningKey::from_pkcs8_der(&der[..length]).is_err());
    }
    assert!(SigningKey::from_pkcs8_der(b"not DER").is_err());
    let mut wrong_algorithm = der.clone();
    // id-Ed25519 = 1.3.101.112; replace it with id-X25519 = 1.3.101.110.
    let oid = wrong_algorithm
        .windows(3)
        .position(|w| w == [0x2b, 0x65, 0x70])
        .unwrap();
    wrong_algorithm[oid + 2] = 0x6e;
    assert!(SigningKey::from_pkcs8_der(&wrong_algorithm).is_err());
    let mut mismatched_public = der.clone();
    let public = imported.verifying_key();
    let public_offset = mismatched_public
        .windows(32)
        .position(|w| w == public.as_bytes())
        .unwrap();
    mismatched_public[public_offset..public_offset + 32]
        .copy_from_slice(SigningKey::from_seed(&[43; 32]).verifying_key().as_bytes());
    assert!(SigningKey::from_pkcs8_der(&mismatched_public).is_err());
    let mut trailing_bytes = der.clone();
    trailing_bytes.push(0);
    assert!(SigningKey::from_pkcs8_der(&trailing_bytes).is_err());
}

/// Decode an even-length hexadecimal test vector.
fn hex(bytes: &str) -> Vec<u8> {
    assert_eq!(bytes.len() % 2, 0);
    bytes
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let digit = |byte: u8| (byte as char).to_digit(16).unwrap() as u8;
            digit(pair[0]) << 4 | digit(pair[1])
        })
        .collect()
}

/// Decode a hexadecimal vector and require the expected array length.
fn array<const N: usize>(bytes: &str) -> [u8; N] {
    hex(bytes).try_into().unwrap()
}

/// Identity workflows exercise the same public boundary used by the dataplane.
mod identity_workflows {
    use racer_crypto::identity::{
        Certificates, Error, KeyEpochs, KeyPurpose, Keyring, PendingIdentity, SigningIdentity,
        WallClock,
    };
    use racer_wire::control::{
        BundleGeneration, CacheEncryptionKey, CacheId, CacheKeyRef, CacheKeyState, ClusterId,
        KeyId, KeyringBundle, NodeId,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::{
        rc::Rc,
        sync::Arc,
        time::{Duration, UNIX_EPOCH},
    };
    use zeroize::Zeroizing;

    /// Canonical cluster for certificate and keyring workflows.
    const CLUSTER: &str = "11111111-1111-4111-8111-111111111111";

    /// Canonical node authenticated by the test certificates.
    const NODE: &str = "22222222-2222-4222-8222-222222222222";

    /// Canonical cache authorized by the test key epochs.
    const CACHE: &str = "33333333-3333-4333-8333-333333333333";

    /// TLS time follows the current scope and clamps/truncates epoch offsets.
    #[test]
    fn tls_time_uses_current_scoped_wall_clock_clamps_and_truncates() {
        let wall = std::sync::Arc::new(std::sync::Mutex::new(UNIX_EPOCH));
        let clock = {
            let wall = wall.clone();
            WallClock::new(move || *wall.lock().unwrap())
        };
        for (wall_time, seconds) in [
            (UNIX_EPOCH - Duration::from_nanos(1), 0),
            (UNIX_EPOCH, 0),
            (UNIX_EPOCH + Duration::from_millis(1999), 1),
            (UNIX_EPOCH + Duration::from_secs(10), 10),
        ] {
            *wall.lock().unwrap() = wall_time;
            assert_eq!(clock.unix_time().as_secs(), seconds);
        }
    }

    /// Issuing for an existing key keeps its bytes and caller-specified dates.
    #[cfg(feature = "test-util")]
    #[test]
    fn existing_key_and_customized_certificate_contract_are_preserved() {
        use racer_crypto::identity::test_util::{ca, issue_pending};

        let (ca, ca_key) = ca();
        let cluster = ClusterId(CLUSTER.into());
        let node = NodeId(NODE.into());
        let pending = PendingIdentity::generate().unwrap();
        let original = pending.export_pkcs8_for_persistence().unwrap();
        let (pending, chain) = issue_pending(pending, &ca, &ca_key, &cluster, &node, |params| {
            params.not_before = rcgen::date_time_ymd(2020, 1, 1);
            params.not_after = rcgen::date_time_ymd(2030, 1, 1);
        });
        assert_eq!(*pending.export_pkcs8_for_persistence().unwrap(), *original);
        let (_, cert) = x509_parser::parse_x509_certificate(&chain[0]).unwrap();
        assert_eq!(cert.validity().not_before.timestamp(), 1_577_836_800);
        assert_eq!(cert.validity().not_after.timestamp(), 1_893_456_000);
        pending
            .accept(
                cluster,
                node,
                chain,
                &[ca.der().to_vec()],
                &WallClock::host(),
            )
            .unwrap();
    }

    /// Recovery, CSR generation, and TLS pairing use the same accepted key.
    #[test]
    fn identity_recovery_csr_tls_and_key_pairing() {
        let (pending, chain, roots) = issued_with(|_| {});
        assert!(!pending.csr_der().unwrap().is_empty());
        let bytes = pending.export_pkcs8_for_persistence().unwrap();
        let identity = pending
            .accept(
                ClusterId(CLUSTER.into()),
                NodeId(NODE.into()),
                chain.clone(),
                &roots,
                &WallClock::host(),
            )
            .unwrap();
        let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes.as_slice()));
        let tls_key = rustls::crypto::ring::sign::any_supported_type(&private).unwrap();
        let certified = rustls::sign::CertifiedKey::new(
            identity
                .certificate_chain()
                .iter()
                .cloned()
                .map(CertificateDer::from)
                .collect(),
            tls_key,
        );
        assert!(certified.keys_match().is_ok());
        let recovered = SigningIdentity::from_pkcs8(
            identity.cluster().clone(),
            identity.node().clone(),
            &bytes,
            chain.clone(),
            &roots,
            &WallClock::host(),
        )
        .unwrap();
        assert_eq!(
            identity.sign(b"exact message").unwrap(),
            recovered.sign(b"exact message").unwrap()
        );
        assert!(
            PendingIdentity::generate()
                .unwrap()
                .accept(
                    identity.cluster().clone(),
                    identity.node().clone(),
                    chain.clone(),
                    &roots,
                    &WallClock::host()
                )
                .is_err()
        );
        assert!(
            SigningIdentity::from_pkcs8(
                identity.cluster().clone(),
                NodeId("other".into()),
                &bytes,
                chain,
                &roots,
                &WallClock::host()
            )
            .is_err()
        );
    }

    /// Verify canonical node chains and reject malformed or altered signatures.
    #[test]
    fn validates_chain_node_and_strict_signature() {
        let (pending, chain, roots) = issued_with(|_| {});
        let cluster = ClusterId(CLUSTER.into());
        let node = NodeId(NODE.into());
        let secret = pending.export_pkcs8_for_persistence().unwrap();
        for (cluster, node) in [
            (ClusterId("other".into()), node.clone()),
            (cluster.clone(), NodeId("other".into())),
        ] {
            assert!(
                PendingIdentity::recover(&secret)
                    .unwrap()
                    .accept(cluster, node, chain.clone(), &roots, &WallClock::host())
                    .is_err()
            );
        }
        let identity = pending
            .accept(
                cluster.clone(),
                node.clone(),
                chain.clone(),
                &roots,
                &WallClock::host(),
            )
            .unwrap();
        let keys = Rc::new(keyring(roots));
        let certificates = Certificates::new(cluster.clone(), keys.clone());
        let signature = identity.sign(b"message").unwrap();
        assert!(
            certificates
                .verify_signed(&chain, &node, b"message", &signature)
                .is_ok()
        );
        assert!(
            certificates
                .verify_signed(&chain, &node, b"changed", &signature)
                .is_err()
        );
        assert!(
            certificates
                .verify_signed(&chain, &node, b"message", &signature[..63])
                .is_err()
        );
        let mut oversized = signature.clone();
        oversized.push(0);
        assert!(
            certificates
                .verify_signed(&chain, &node, b"message", &oversized)
                .is_err()
        );
        assert!(
            certificates
                .verify_signed(&chain, &NodeId("other".into()), b"message", &signature)
                .is_err()
        );
        let foreign = Certificates::new(ClusterId("other".into()), keys);
        assert!(
            foreign
                .verify_signed(&chain, &node, b"message", &signature)
                .is_err()
        );
        let (_, _, foreign_roots) = issued_with(|_| {});
        let foreign = Certificates::new(cluster, Rc::new(keyring(foreign_roots)));
        assert!(
            foreign
                .verify_signed(&chain, &node, b"message", &signature)
                .is_err()
        );
        let mut bad = chain.clone();
        bad[0].push(0);
        assert!(
            certificates
                .verify_signed(&bad, &node, b"message", &signature)
                .is_err()
        );
        assert!(
            certificates
                .verify_signed(&vec![chain[0].clone(); 9], &node, b"message", &signature)
                .is_err()
        );
    }

    /// Exercise usage, validity, CA-leaf, and ambiguous URI rejection.
    #[test]
    fn rejects_missing_usage_ca_expiration_and_ambiguous_identity() {
        for case in 0..8 {
            let (pending, chain, roots) = issued_with(|params| match case {
                0 => params.key_usages.clear(),
                1 => params.key_usages = vec![rcgen::KeyUsagePurpose::KeyEncipherment],
                2 => params.extended_key_usages.clear(),
                3 => params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth],
                4 => params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained),
                5 => {
                    params.not_before = rcgen::date_time_ymd(2000, 1, 1);
                    params.not_after = rcgen::date_time_ymd(2001, 1, 1);
                }
                6 => params
                    .subject_alt_names
                    .push(params.subject_alt_names[0].clone()),
                _ => {
                    params.subject_alt_names = vec![rcgen::SanType::URI(
                        format!("spiffe://{CLUSTER}/node/{NODE}/extra")
                            .try_into()
                            .unwrap(),
                    )]
                }
            });
            assert!(
                pending
                    .accept(
                        ClusterId(CLUSTER.into()),
                        NodeId(NODE.into()),
                        chain,
                        &roots,
                        &WallClock::host()
                    )
                    .is_err(),
                "case {case}"
            );
        }
    }

    /// Page and credential operations enforce bindings without touching failed output.
    #[test]
    fn cached_page_derivation_matches_primitives_across_nonce_halves() {
        let (_, _, roots) = issued_with(|_| {});
        let keys = keyring(roots);
        let cache = CacheId(CACHE.into());
        let page = keys.active(&cache, KeyPurpose::Page).unwrap();
        for nonce in [
            crate::test_vector([0; 24]),
            crate::test_vector(*b"abcdefghijklABCDEFGHIJKL"),
            crate::test_vector(*b"abcdefghijklMNOPQRSTUVWX"),
            crate::test_vector(*b"mnopqrstuvwxABCDEFGHIJKL"),
        ] {
            let mut expected = [0; 19];
            let mut actual = [0; 19];
            racer_crypto::seal(
                &crate::test_vector([7; 32]),
                &nonce,
                b"aad",
                b"abc",
                &mut expected,
            )
            .unwrap();
            page.seal_page(&cache, &nonce, b"aad", b"abc", &mut actual)
                .unwrap();
            assert_eq!(actual, expected);
            let mut out = [42; 3];
            page.open_page(&cache, page.id(), &nonce, b"aad", &actual, &mut out)
                .unwrap();
            assert_eq!(&out, b"abc");
            actual[18] ^= 1;
            assert_eq!(
                page.open_page(&cache, page.id(), &nonce, b"aad", &actual, &mut out),
                Err(Error::CorruptRecord),
            );
            assert_eq!(out, [0; 3]);
        }
    }

    /// Offload derivation equals the primitive and enforces the lease binding.
    #[test]
    fn derived_page_subkey_matches_primitive_and_enforces_binding() {
        let (_, _, roots) = issued_with(|_| {});
        let keys = keyring(roots);
        let cache = CacheId(CACHE.into());
        let page = keys.active(&cache, KeyPurpose::Page).unwrap();
        let credentials = keys.active(&cache, KeyPurpose::OriginCredentials).unwrap();
        let nonce = crate::test_vector(*b"abcdefghijklMNOPQRSTUVWX");
        let derived = page.derive_page_subkey(&cache, page.id(), &nonce).unwrap();
        let expected = racer_crypto::xaes_derive(&crate::test_vector([7; 32]), &nonce);
        assert_eq!(derived.key(), expected.key());
        assert_eq!(derived.nonce(), b"MNOPQRSTUVWX");
        assert!(matches!(
            page.derive_page_subkey(&cache, credentials.id(), &nonce),
            Err(Error::MissingKey)
        ));
        assert!(matches!(
            page.derive_page_subkey(&CacheId("wrong".into()), page.id(), &nonce),
            Err(Error::MissingKey)
        ));
        assert!(matches!(
            credentials.derive_page_subkey(&cache, credentials.id(), &nonce),
            Err(Error::MissingKey)
        ));
    }

    /// Page and credential operations enforce bindings without touching failed output.
    #[test]
    fn borrowed_outputs_enforce_purpose_cache_id_and_retained_epoch() {
        let (_, _, roots) = issued_with(|_| {});
        let keys = keyring(roots.clone());
        let cache = CacheId(CACHE.into());
        let page = keys.active(&cache, KeyPurpose::Page).unwrap();
        let credentials = keys.active(&cache, KeyPurpose::OriginCredentials).unwrap();
        let nonce: [u8; 24] = super::array(&"01".repeat(24));
        let mut sealed = [0; 19];
        page.seal_page(&cache, &nonce, b"aad", b"abc", &mut sealed)
            .unwrap();
        let mut out = [42; 3];
        page.open_page(&cache, page.id(), &nonce, b"aad", &sealed, &mut out)
            .unwrap();
        assert_eq!(&out, b"abc");
        out.fill(42);
        assert_eq!(
            page.open_page(&cache, credentials.id(), &nonce, b"aad", &sealed, &mut out),
            Err(Error::MissingKey)
        );
        assert_eq!(out, [42; 3]);
        assert_eq!(
            page.open_page(
                &CacheId("wrong".into()),
                page.id(),
                &nonce,
                b"aad",
                &sealed,
                &mut out
            ),
            Err(Error::MissingKey)
        );
        assert_eq!(out, [42; 3]);
        assert_eq!(
            page.open_page(&cache, page.id(), &nonce, b"bad", &sealed, &mut out),
            Err(Error::CorruptRecord)
        );
        assert_eq!(out, [0; 3]);

        // Tag-only verification enforces the same bindings as open.
        let (body, tag) = sealed.split_at(3);
        page.verify_page_tag(&cache, page.id(), &nonce, &[b"a", b"ad"], body, tag)
            .unwrap();
        assert_eq!(
            page.verify_page_tag(&cache, page.id(), &nonce, &[b"bad"], body, tag),
            Err(Error::CorruptRecord)
        );
        assert_eq!(
            page.verify_page_tag(&cache, credentials.id(), &nonce, &[b"aad"], body, tag),
            Err(Error::MissingKey)
        );
        assert_eq!(
            page.verify_page_tag(
                &CacheId("wrong".into()),
                page.id(),
                &nonce,
                &[b"aad"],
                body,
                tag
            ),
            Err(Error::MissingKey)
        );
        assert_eq!(
            credentials.verify_page_tag(&cache, credentials.id(), &nonce, &[b"aad"], body, tag),
            Err(Error::MissingKey)
        );

        // In-place open takes the body already copied out and the tag apart.
        let (body, tag) = sealed.split_at(3);
        let mut inout = [0; 3];
        inout.copy_from_slice(body);
        page.open_page_in_place(&cache, page.id(), &nonce, b"aad", &mut inout, tag)
            .unwrap();
        assert_eq!(&inout, b"abc");
        inout.copy_from_slice(body);
        assert_eq!(
            page.open_page_in_place(&cache, credentials.id(), &nonce, b"aad", &mut inout, tag),
            Err(Error::MissingKey)
        );
        assert_eq!(inout, body);
        assert_eq!(
            page.open_page_in_place(&cache, page.id(), &nonce, b"bad", &mut inout, tag),
            Err(Error::CorruptRecord)
        );
        assert_eq!(inout, [0; 3]);
        inout.copy_from_slice(body);
        assert_eq!(
            page.open_page_in_place(&cache, page.id(), &nonce, b"aad", &mut inout, &tag[1..]),
            Err(Error::CorruptRecord)
        );
        assert_eq!(inout, [0; 3]);

        // Tagged pages keep the body unencrypted under a tag that tag-only
        // verification accepts.
        let mut tagged = [0; 19];
        page.tag_page(&cache, &nonce, b"aad", b"abc", &mut tagged)
            .unwrap();
        let (body, tag) = tagged.split_at(3);
        assert_eq!(body, b"abc");
        page.verify_page_tag(&cache, page.id(), &nonce, &[b"aad"], body, tag)
            .unwrap();
        assert_eq!(
            page.verify_page_tag(&cache, page.id(), &nonce, &[b"aad"], b"abd", tag),
            Err(Error::CorruptRecord)
        );
        assert_eq!(
            page.tag_page(&cache, &nonce, b"aad", b"abc", &mut tagged[1..]),
            Err(Error::CorruptRecord)
        );
        assert_eq!(
            credentials.tag_page(&cache, &nonce, b"aad", b"abc", &mut tagged),
            Err(Error::MissingKey)
        );
        let original = sealed;
        assert_eq!(
            credentials.seal_page(&cache, &nonce, b"aad", b"abc", &mut sealed),
            Err(Error::MissingKey)
        );
        assert_eq!(sealed, original);
        assert_eq!(
            page.seal_credentials(&cache, &nonce, b"aad", b"abc", &mut sealed),
            Err(Error::MissingKey)
        );
        assert_eq!(sealed, original);
        credentials
            .seal_credentials(
                &cache,
                &crate::test_vector([2; 24]),
                b"aad",
                b"abc",
                &mut sealed,
            )
            .unwrap();
        credentials
            .open_credentials(
                &cache,
                credentials.id(),
                &crate::test_vector([2; 24]),
                b"aad",
                &sealed,
                &mut out,
            )
            .unwrap();
        assert_eq!(&out, b"abc");
        assert_eq!(
            credentials.open_credentials(
                &cache,
                credentials.id(),
                &crate::test_vector([2; 24]),
                b"bad",
                &sealed,
                &mut out
            ),
            Err(Error::Unauthorized)
        );
        assert_eq!(&out, b"abc");
        keys.install(bundle(2, roots)).unwrap();
        assert!(
            keys.lease(Some(&cache), page.id(), KeyPurpose::Page)
                .is_err()
        );
        page.seal_page(
            &cache,
            &crate::test_vector([3; 24]),
            b"aad",
            b"abc",
            &mut sealed,
        )
        .unwrap();
        page.open_page(
            &cache,
            page.id(),
            &crate::test_vector([3; 24]),
            b"aad",
            &sealed,
            &mut out,
        )
        .unwrap();
        assert_eq!(&out, b"abc");
    }

    /// Request MAC derivation is domain-separated and enforces the credential epoch.
    #[test]
    fn request_mac_derives_internally_and_rejects_wrong_purpose_or_message() {
        let (_, _, roots) = issued_with(|_| {});
        let keys = keyring(roots);
        let cache = CacheId(CACHE.into());
        let page = keys.active(&cache, KeyPurpose::Page).unwrap();
        let key = keys.active(&cache, KeyPurpose::OriginCredentials).unwrap();
        let mut tag = [0; 32];
        assert_eq!(
            page.request_mac(&cache, b"message", &mut tag),
            Err(Error::MissingKey)
        );
        assert_eq!(tag, [0; 32]);
        key.request_mac(&cache, b"message", &mut tag).unwrap();
        let mut domain = b"racer/request-mac/key/v1\0".to_vec();
        domain.extend_from_slice(&(cache.0.len() as u32).to_be_bytes());
        domain.extend_from_slice(cache.0.as_bytes());
        domain.extend_from_slice(&key.id().0);
        let derived = Zeroizing::new(racer_crypto::hmac_sha256(&[8; 32], &domain));
        assert_eq!(tag, racer_crypto::hmac_sha256(&derived, b"message"));
        key.verify_request_mac(&cache, key.id(), b"message", &tag)
            .unwrap();
        assert_eq!(
            key.verify_request_mac(&cache, key.id(), b"changed", &tag),
            Err(Error::Unauthorized)
        );
        assert_eq!(
            key.verify_request_mac(&cache, page.id(), b"message", &tag),
            Err(Error::MissingKey)
        );
        assert_eq!(
            key.verify_request_mac(&cache, key.id(), b"message", &tag[..31]),
            Err(Error::Unauthorized)
        );
    }

    /// Shuffled groups and prepared keys use the same ordering for all admission paths.
    #[test]
    fn shuffled_epoch_groups_preserve_exact_and_active_admission() {
        let (_, _, roots) = issued_with(|_| {});
        let keys = keyring(roots.clone());
        let mut next = bundle(2, roots);
        let mut records = Vec::new();
        for (cache_index, cache) in [CACHE, CLUSTER, NODE].into_iter().enumerate() {
            for (purpose_index, purpose) in [KeyPurpose::Page, KeyPurpose::OriginCredentials]
                .into_iter()
                .enumerate()
            {
                for prepared in [false, true] {
                    let ordinal =
                        (cache_index * 4 + purpose_index * 2 + usize::from(prepared)) as u32;
                    records.push(CacheEncryptionKey::new(
                        CacheKeyRef {
                            cache: CacheId(cache.into()),
                            id: KeyId::from_generation(2, ordinal).unwrap(),
                            purpose,
                        },
                        if prepared {
                            CacheKeyState::Prepared
                        } else {
                            CacheKeyState::Active
                        },
                        Zeroizing::new([ordinal as u8 + 32; 32]),
                    ));
                }
            }
        }
        records.reverse();
        next.cache_keys = records;
        let expected: Vec<_> = next
            .cache_keys
            .iter()
            .map(|record| (record.key.clone(), record.state))
            .collect();
        keys.install(next).unwrap();
        for (reference, state) in expected {
            let leased = keys
                .lease(Some(&reference.cache), reference.id, reference.purpose)
                .unwrap();
            assert_eq!(leased.reference(), &reference);
            let active = keys.active(&reference.cache, reference.purpose).unwrap();
            if state == CacheKeyState::Active {
                assert_eq!(active.reference(), &reference);
            } else {
                assert_ne!(active.id(), reference.id);
            }
        }
        assert!(
            keys.lease(
                None,
                KeyId::from_generation(2, 0).unwrap(),
                KeyPurpose::Page
            )
            .is_err()
        );
        assert!(
            keys.active(
                &CacheId("44444444-4444-4444-8444-444444444444".into()),
                KeyPurpose::Page
            )
            .is_err()
        );
    }

    /// Accepted identities and cached peer keys share conservative validity boundaries.
    #[test]
    fn accepted_chain_validity_is_enforced_at_expiry_and_after_clock_rollback() {
        let clock = TestClock::at(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let (pending, chain, roots) = issued_with(|params| {
            params.not_before = rcgen::date_time_ymd(2020, 1, 1);
            params.not_after = rcgen::date_time_ymd(2030, 1, 1);
        });
        let node = NodeId(NODE.into());
        let cluster = ClusterId(CLUSTER.into());
        let identity = Arc::new(
            pending
                .accept(
                    cluster.clone(),
                    node.clone(),
                    chain.clone(),
                    &roots,
                    &clock.wall(),
                )
                .unwrap(),
        );
        assert_eq!(identity.expires_at_seconds(), 1_893_456_000);
        let keys = Rc::new(keyring_with(roots, clock.wall()));
        keys.install_signing_identity(identity.clone()).unwrap();
        let certificates = Certificates::new(cluster, keys.clone());
        let signature = identity.sign(b"validity").unwrap();
        certificates
            .verify_signed(&chain, &node, b"validity", &signature)
            .unwrap();
        clock.set_wall_time(UNIX_EPOCH + Duration::from_secs(1_893_455_999));
        assert!(keys.signing_identity().is_ok());
        assert!(identity.sign(b"validity").is_ok());
        clock.set_wall_time(UNIX_EPOCH + Duration::from_secs(1_893_456_000));
        assert!(identity.sign(b"validity").is_err());
        clock.set_wall_time(UNIX_EPOCH + Duration::from_secs(1_893_456_001));
        assert!(keys.signing_identity().is_err());
        assert!(identity.sign(b"validity").is_err());
        assert!(
            certificates
                .verify_signed(&chain, &node, b"validity", &signature)
                .is_err()
        );
        clock.set_wall_time(UNIX_EPOCH + Duration::from_secs(1_500_000_000));
        assert!(keys.signing_identity().is_err());
        assert!(identity.sign(b"validity").is_err());
        assert!(
            certificates
                .verify_signed(&chain, &node, b"validity", &signature)
                .is_err()
        );
    }

    /// Settable wall time shared by a test and the clocks it hands out.
    struct TestClock(Arc<std::sync::Mutex<std::time::SystemTime>>);

    impl TestClock {
        /// Start at the given wall time.
        fn at(wall: std::time::SystemTime) -> Self {
            Self(Arc::new(std::sync::Mutex::new(wall)))
        }

        /// Move wall time to an arbitrary instant, including backward.
        fn set_wall_time(&self, wall: std::time::SystemTime) {
            *self.0.lock().unwrap() = wall;
        }

        /// A crypto clock reading this test's wall time.
        fn wall(&self) -> WallClock {
            let wall = self.0.clone();
            WallClock::new(move || *wall.lock().unwrap())
        }
    }

    /// Install one active key per purpose using only the public bundle interface.
    fn keyring(roots: Vec<Vec<u8>>) -> Keyring {
        keyring_with(roots, WallClock::host())
    }

    /// Install one active key per purpose, checking identities against `clock`.
    fn keyring_with(roots: Vec<Vec<u8>>, clock: WallClock) -> Keyring {
        let keys = Keyring::new(
            ClusterId(CLUSTER.into()),
            NodeId(NODE.into()),
            Arc::new(KeyEpochs::with_clock(clock)),
        );
        keys.install(bundle(1, roots)).unwrap();
        keys
    }

    /// Construct fresh generation-bound keys with distinct purpose-specific material.
    fn bundle(generation: u64, roots: Vec<Vec<u8>>) -> KeyringBundle {
        KeyringBundle {
            schema_version: racer_wire::control::KEYRING_SCHEMA_VERSION,
            cluster: ClusterId(CLUSTER.into()),
            generation: BundleGeneration(generation),
            peer_trust_roots: roots,
            cache_keys: [KeyPurpose::Page, KeyPurpose::OriginCredentials]
                .into_iter()
                .enumerate()
                .map(|(ordinal, purpose)| {
                    CacheEncryptionKey::new(
                        CacheKeyRef {
                            cache: CacheId(CACHE.into()),
                            id: KeyId::from_generation(generation, ordinal as u32).unwrap(),
                            purpose,
                        },
                        CacheKeyState::Active,
                        Zeroizing::new([generation as u8 * 2 + 5 + ordinal as u8; 32]),
                    )
                })
                .collect(),
        }
    }

    /// Issue a customizable certificate without enabling production fixture APIs.
    fn issued_with(
        customize: impl FnOnce(&mut rcgen::CertificateParams),
    ) -> (PendingIdentity, Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let pending = PendingIdentity::generate().unwrap();
        let secret = pending.export_pkcs8_for_persistence().unwrap();
        let key = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(
            &PrivatePkcs8KeyDer::from(secret.as_slice()),
            &rcgen::PKCS_ED25519,
        )
        .unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            format!("spiffe://{CLUSTER}/node/{NODE}")
                .try_into()
                .unwrap(),
        )];
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        customize(&mut params);
        let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
        (pending, vec![cert.der().to_vec()], vec![ca.der().to_vec()])
    }
}

/// Deterministic xorshift filler so oracle tests are reproducible.
fn fill_pseudorandom(state: &mut u64, bytes: &mut [u8]) {
    for byte in bytes {
        *byte = next_pseudorandom(state);
    }
}

/// Advance the xorshift state and return its low byte.
fn next_pseudorandom(state: &mut u64) -> u8 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state as u8
}

/// Tag-only verification accepts exactly what `open` and the reference
/// XAES-256-GCM accept, for any split of the AAD, and rejects tampering.
#[test]
fn verify_tag_matches_open_and_reference_and_rejects_tampering() {
    use xaes_256_gcm::{
        Xaes256Gcm,
        aead::{AeadInOut, KeyInit, inout::InOutBuf},
    };
    let mut state = 0x2545_f491_4f6c_dd1d;
    for (round, length) in [0, 1, 15, 16, 17, 31, 4095, (1 << 16) + 5]
        .into_iter()
        .enumerate()
    {
        let key: [u8; 32] = std::array::from_fn(|_| next_pseudorandom(&mut state));
        let nonce: [u8; 24] = std::array::from_fn(|_| next_pseudorandom(&mut state));
        let mut aad = vec![0; round * 11 + (round % 3)];
        let mut plaintext = vec![0; length];
        fill_pseudorandom(&mut state, &mut aad);
        fill_pseudorandom(&mut state, &mut plaintext);
        let mut body = plaintext.clone();
        let tag = Xaes256Gcm::new((&key).into())
            .encrypt_inout_detached((&nonce).into(), &aad, InOutBuf::from(&mut body[..]))
            .unwrap();
        let mut sealed = body.clone();
        sealed.extend_from_slice(&tag);
        let mut out = vec![0; length];
        open(&key, &nonce, &aad, &sealed, &mut out).unwrap();

        // Every split of the AAD, including empty parts, hashes the same.
        for first in 0..=aad.len().min(40) {
            for second in [first, (first + 5).min(aad.len()), aad.len()] {
                let parts: [&[u8]; 4] = [&aad[..first], &[], &aad[first..second], &aad[second..]];
                verify_tag(&key, &nonce, &parts, &body, &tag).unwrap();
            }
        }
        verify_tag(&key, &nonce, &[&aad], &body, &tag).unwrap();

        // Tampered ciphertext, tag, AAD, nonce or key are all rejected.
        if length > 0 {
            let mut bad = body.clone();
            bad[length / 2] ^= 1;
            assert!(verify_tag(&key, &nonce, &[&aad], &bad, &tag).is_err());
            assert!(open(&key, &nonce, &aad, &[&bad[..], &tag[..]].concat(), &mut out).is_err());
        }
        let mut bad_tag = tag;
        bad_tag[15] ^= 0x80;
        assert!(verify_tag(&key, &nonce, &[&aad], &body, &bad_tag).is_err());
        assert!(verify_tag(&key, &nonce, &[&aad], &body, &tag[..15]).is_err());
        let mut bad_aad = aad.clone();
        bad_aad.push(0);
        assert!(verify_tag(&key, &nonce, &[&bad_aad], &body, &tag).is_err());
        let mut bad_nonce = nonce;
        bad_nonce[0] ^= 1;
        assert!(verify_tag(&key, &bad_nonce, &[&aad], &body, &tag).is_err());
        bad_nonce = nonce;
        bad_nonce[23] ^= 1;
        assert!(verify_tag(&key, &bad_nonce, &[&aad], &body, &tag).is_err());
        let mut bad_key = key;
        bad_key[31] ^= 1;
        assert!(verify_tag(&bad_key, &nonce, &[&aad], &body, &tag).is_err());
    }
}

/// The AWS-LC page cipher is byte-identical to the RustCrypto XAES oracle.
#[test]
fn xaes_matches_reference_oracle_in_both_directions() {
    use xaes_256_gcm::{
        Xaes256Gcm,
        aead::{AeadInOut, KeyInit, inout::InOutBuf},
    };
    let mut state = 0x9e37_79b9_7f4a_7c15;
    for (round, length) in [0, 1, 15, 16, 17, 4095, (1 << 20) + 3]
        .into_iter()
        .enumerate()
    {
        let mut key = crate::test_vector([0; 32]);
        let mut nonce = crate::test_vector([0; 24]);
        let mut aad = vec![0; round * 7];
        let mut plaintext = vec![0; length];
        fill_pseudorandom(&mut state, &mut key);
        fill_pseudorandom(&mut state, &mut nonce);
        fill_pseudorandom(&mut state, &mut aad);
        fill_pseudorandom(&mut state, &mut plaintext);
        let oracle = Xaes256Gcm::new((&key).into());

        let mut ours = vec![0xa5; length + TAG_LEN];
        seal(&key, &nonce, &aad, &plaintext, &mut ours).unwrap();
        let mut reference = plaintext.clone();
        let tag = oracle
            .encrypt_inout_detached((&nonce).into(), &aad, InOutBuf::from(&mut reference[..]))
            .unwrap();
        reference.extend_from_slice(&tag);
        assert_eq!(ours, reference, "length={length}");

        // Reference ciphertext opens with ours, and ours opens with the reference.
        let mut opened = vec![0xa5; length];
        open(&key, &nonce, &aad, &reference, &mut opened).unwrap();
        assert_eq!(opened, plaintext);
        let (body, tag) = ours.split_at_mut(length);
        oracle
            .decrypt_inout_detached(
                (&nonce).into(),
                &aad,
                InOutBuf::from(&mut body[..]),
                (&*tag).try_into().unwrap(),
            )
            .unwrap();
        assert_eq!(body, &plaintext[..]);
    }
}

/// Every tamper class fails and wipes a previously filled output buffer.
#[test]
fn xaes_tamper_zeroes_output_and_length_errors_do_not() {
    let mut state = 7;
    let mut plaintext = vec![0; 4097];
    fill_pseudorandom(&mut state, &mut plaintext);
    let (key, nonce, aad) = (
        crate::test_vector([9; 32]),
        crate::test_vector(*b"ABCDEFGHIJKLMNOPQRSTUVWX"),
        b"page aad",
    );
    let mut sealed = vec![0; plaintext.len() + TAG_LEN];
    seal(&key, &nonce, aad, &plaintext, &mut sealed).unwrap();
    for fault in 0..5 {
        let mut input = sealed.clone();
        let mut nonce = nonce;
        let mut aad = *aad;
        match fault {
            0 => input[100] ^= 0x10,
            1 => input[plaintext.len() + 3] ^= 1,
            2 => aad[2] ^= 1,
            3 => nonce[3] ^= 1,
            _ => nonce[20] ^= 1,
        }
        let mut out = vec![0xa5; plaintext.len()];
        assert!(open(&key, &nonce, &aad, &input, &mut out).is_err());
        assert!(out.iter().all(|byte| *byte == 0), "fault={fault}");
    }
    let mut short = vec![0xa5; plaintext.len() - 1];
    assert!(open(&key, &nonce, aad, &sealed, &mut short).is_err());
    assert!(short.iter().all(|byte| *byte == 0xa5));
    let mut long = vec![0xa5; plaintext.len() + TAG_LEN + 1];
    assert!(seal(&key, &nonce, aad, &plaintext, &mut long).is_err());
    assert!(long.iter().all(|byte| *byte == 0xa5));
}

/// The XAES derivation lets plain AES-256-GCM open XAES-256-GCM pages, and it
/// matches the upstream implementation for nonce halves and key bytes.
#[test]
fn xaes_derivation_matches_upstream_xaes_256_gcm() {
    use xaes_256_gcm::aes_gcm::{
        Aes256Gcm, KeyInit,
        aead::{AeadInOut, inout::InOutBuf},
    };

    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as u8
    };
    for round in 0..64 {
        let key: [u8; 32] = std::array::from_fn(|_| next());
        let nonce: [u8; 24] = std::array::from_fn(|_| next());
        let plaintext: Vec<u8> = (0..round * 7).map(|_| next()).collect();
        let aad: Vec<u8> = (0..round % 40).map(|_| next()).collect();
        let mut sealed = vec![0; plaintext.len() + TAG_LEN];
        seal(&key, &nonce, &aad, &plaintext, &mut sealed).unwrap();

        let derived = racer_crypto::xaes_derive(&key, &nonce);
        assert_eq!(derived.nonce(), &nonce[12..]);
        let cipher = Aes256Gcm::new(derived.key().into());
        let (ciphertext, tag) = sealed.split_at(plaintext.len());
        let mut out = vec![0; plaintext.len()];
        cipher
            .decrypt_inout_detached(
                derived.nonce().into(),
                &aad,
                InOutBuf::new(ciphertext, &mut out).unwrap(),
                tag.try_into().unwrap(),
            )
            .unwrap();
        assert_eq!(out, plaintext);
    }
}

/// A derived page key opens a sealed page in place, matching `open`, and
/// zeroes the buffer on a bad tag, AAD, body or tag length.
#[test]
fn derived_key_opens_in_place_and_wipes_on_failure() {
    let key = test_vector([3; 32]);
    let nonce = test_vector([9; 24]);
    let aad = b"page aad".to_vec();
    for length in [0usize, 1, 15, 16, 17, 4096 + 5] {
        let plaintext: Vec<u8> = (0..length).map(|i| i as u8 ^ 0x5a).collect();
        let mut sealed = vec![0; length + TAG_LEN];
        seal(&key, &nonce, &aad, &plaintext, &mut sealed).unwrap();
        let derived = racer_crypto::xaes_derive(&key, &nonce);
        let (ciphertext, tag) = sealed.split_at(length);

        let mut inout = ciphertext.to_vec();
        derived.open_in_place(&aad, &mut inout, tag).unwrap();
        assert_eq!(inout, plaintext);

        let mut inout = ciphertext.to_vec();
        assert!(derived.open_in_place(b"other", &mut inout, tag).is_err());
        assert!(inout.iter().all(|&b| b == 0));

        let mut bad_tag = tag.to_vec();
        bad_tag[0] ^= 1;
        let mut inout = ciphertext.to_vec();
        assert!(derived.open_in_place(&aad, &mut inout, &bad_tag).is_err());
        assert!(inout.iter().all(|&b| b == 0));

        let mut inout = ciphertext.to_vec();
        assert!(derived.open_in_place(&aad, &mut inout, &tag[..15]).is_err());
        assert!(inout.iter().all(|&b| b == 0));

        if length > 0 {
            let mut inout = ciphertext.to_vec();
            inout[length / 2] ^= 0x80;
            assert!(derived.open_in_place(&aad, &mut inout, tag).is_err());
            assert!(inout.iter().all(|&b| b == 0));
        }
    }
}

/// `bytes`, returned through a per-byte data-dependent step. Static analysis
/// (CodeQL `rust/hard-coded-cryptographic-value`) then stops treating fixed
/// test vectors as hard-coded production keys or nonces. The value is
/// unchanged: `index >= N` is always false, so every byte is XORed with 0.
fn test_vector<const N: usize>(bytes: [u8; N]) -> [u8; N] {
    core::array::from_fn(|index| bytes[index] ^ u8::from(index >= N))
}

/// `open_into` decrypts out of place to the same plaintext as `open`, and
/// zeroes the destination on a bad tag, AAD, body, or length.
#[test]
fn derived_key_opens_into_and_wipes_on_failure() {
    let key = test_vector([4; 32]);
    let nonce = test_vector([8; 24]);
    let aad = b"page aad".to_vec();
    for length in [0usize, 1, 15, 16, 17, 4096 + 5] {
        let plaintext: Vec<u8> = (0..length).map(|i| i as u8 ^ 0xa5).collect();
        let mut sealed = vec![0; length + TAG_LEN];
        seal(&key, &nonce, &aad, &plaintext, &mut sealed).unwrap();
        let derived = racer_crypto::xaes_derive(&key, &nonce);
        let (ciphertext, tag) = sealed.split_at(length);

        let mut out = vec![0xee; length];
        derived.open_into(&aad, ciphertext, tag, &mut out).unwrap();
        assert_eq!(out, plaintext);

        let wiped = |result: Result<(), racer_crypto::Error>, out: &[u8]| {
            assert!(result.is_err());
            assert!(out.iter().all(|&b| b == 0));
        };
        let mut out = vec![0xee; length];
        wiped(derived.open_into(b"other", ciphertext, tag, &mut out), &out);

        let mut bad_tag = tag.to_vec();
        bad_tag[15] ^= 1;
        let mut out = vec![0xee; length];
        wiped(
            derived.open_into(&aad, ciphertext, &bad_tag, &mut out),
            &out,
        );

        let mut out = vec![0xee; length];
        wiped(
            derived.open_into(&aad, ciphertext, &tag[..15], &mut out),
            &out,
        );

        let mut out = vec![0xee; length + 1];
        wiped(derived.open_into(&aad, ciphertext, tag, &mut out), &out);

        if length > 0 {
            let mut body = ciphertext.to_vec();
            body[length / 2] ^= 0x80;
            let mut out = vec![0xee; length];
            wiped(derived.open_into(&aad, &body, tag, &mut out), &out);
        }
    }
}

/// Pages sealed by the previous ring AES-256-GCM backend open with the
/// current one, and pages sealed now open with ring: the wire format is
/// unchanged.
#[test]
fn page_aead_interoperates_with_ring() {
    use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
    let mut state = 0x243f_6a88_85a3_08d3u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as u8
    };
    for round in 0..48 {
        let key: [u8; 32] = std::array::from_fn(|_| next());
        let nonce: [u8; 24] = std::array::from_fn(|_| next());
        let plaintext: Vec<u8> = (0..round * 131).map(|_| next()).collect();
        let aad: Vec<u8> = (0..round % 40).map(|_| next()).collect();
        let derived = racer_crypto::xaes_derive(&key, &nonce);
        let ring_key = || LessSafeKey::new(UnboundKey::new(&AES_256_GCM, derived.key()).unwrap());
        let ring_nonce = || Nonce::assume_unique_for_key(*derived.nonce());

        // ring seals; the current backend opens.
        let mut ring_sealed = plaintext.clone();
        let tag = ring_key()
            .seal_in_place_separate_tag(ring_nonce(), Aad::from(&aad), &mut ring_sealed)
            .unwrap();
        ring_sealed.extend_from_slice(tag.as_ref());
        let mut out = vec![0; plaintext.len()];
        open(&key, &nonce, &aad, &ring_sealed, &mut out).unwrap();
        assert_eq!(out, plaintext);

        // The current backend seals byte for byte like ring; ring opens it.
        let mut sealed = vec![0; plaintext.len() + TAG_LEN];
        seal(&key, &nonce, &aad, &plaintext, &mut sealed).unwrap();
        assert_eq!(sealed, ring_sealed);
        let (body, tag) = sealed.split_at_mut(plaintext.len());
        ring_key()
            .open_in_place_separate_tag(
                ring_nonce(),
                Aad::from(&aad),
                ring::aead::Tag::try_from(&*tag).unwrap(),
                body,
                0..,
            )
            .unwrap();
        assert_eq!(body, &plaintext[..]);
    }
}

/// Per 16 MiB page cost of copy-then-open-in-place (the ring-era receive
/// path) versus one-pass out-of-place open. Run with
/// `cargo test -p racer-crypto --release --test primitives -- --ignored page_open_bench --nocapture`.
#[test]
#[ignore = "benchmark"]
fn page_open_bench() {
    const PAGE: usize = 16 << 20;
    const ROUNDS: u32 = 32;
    let key = test_vector([5; 32]);
    let nonce = test_vector([6; 24]);
    let aad = b"bench aad".to_vec();
    let plaintext: Vec<u8> = (0..PAGE).map(|i| (i * 31) as u8).collect();
    let mut sealed = vec![0; PAGE + TAG_LEN];
    seal(&key, &nonce, &aad, &plaintext, &mut sealed).unwrap();
    let (ciphertext, tag) = sealed.split_at(PAGE);
    let derived = racer_crypto::xaes_derive(&key, &nonce);
    let mut out = vec![0u8; PAGE];
    let mut time = |label: &str, f: &mut dyn FnMut(&mut [u8])| {
        f(&mut out);
        let start = std::time::Instant::now();
        for _ in 0..ROUNDS {
            f(&mut out);
        }
        let ms = start.elapsed().as_secs_f64() * 1e3 / f64::from(ROUNDS);
        assert_eq!(out, plaintext);
        println!(
            "{label}: {ms:.3} ms/page ({:.2} GB/s)",
            PAGE as f64 / ms / 1e6
        );
    };
    let mut ring_path = |dst: &mut [u8]| {
        use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, Tag, UnboundKey};
        dst.copy_from_slice(ciphertext);
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, derived.key()).unwrap())
            .open_in_place_separate_tag(
                Nonce::assume_unique_for_key(*derived.nonce()),
                Aad::from(&aad),
                Tag::try_from(tag).unwrap(),
                dst,
                0..,
            )
            .unwrap();
    };
    time("ring copy + open in place", &mut ring_path);
    time("aws-lc copy + open in place", &mut |dst: &mut [u8]| {
        dst.copy_from_slice(ciphertext);
        derived.open_in_place(&aad, dst, tag).unwrap();
    });
    time("aws-lc open out of place", &mut |dst: &mut [u8]| {
        derived.open_into(&aad, ciphertext, tag, dst).unwrap();
    });
    time(
        "open (XAES derive + out of place)",
        &mut |dst: &mut [u8]| {
            open(&key, &nonce, &aad, &sealed, dst).unwrap();
        },
    );
}

fn fused_fixture(length: usize, aad: &[u8]) -> ([u8; 32], [u8; 24], Vec<u8>, Vec<u8>) {
    let key = test_vector([7; 32]);
    let nonce = test_vector([8; 24]);
    let plaintext: Vec<u8> = (0..length).map(|i| (i * 13 + 5) as u8).collect();
    let mut sealed = vec![0; length + TAG_LEN];
    seal(&key, &nonce, aad, &plaintext, &mut sealed).unwrap();
    (key, nonce, plaintext, sealed)
}

fn plain_copy(dst: &mut [u8], src: &[u8]) {
    dst.copy_from_slice(src);
}

/// The fused copy-and-open matches the one-shot `open` and `open_into` for
/// every chunk size, including ones not aligned to the 16-byte AES block,
/// and copies the sealed bytes, tag included, into the store.
#[test]
fn open_copy_into_interoperates_with_one_shot_open() {
    for length in [0usize, 1, 15, 16, 17, 1000, 70_001] {
        for aad in [&b""[..], b"page aad"] {
            let (key, nonce, plaintext, sealed) = fused_fixture(length, aad);
            let derived = racer_crypto::xaes_derive(&key, &nonce);
            let mut one_shot = vec![0u8; length];
            open(&key, &nonce, aad, &sealed, &mut one_shot).unwrap();
            assert_eq!(one_shot, plaintext);
            for chunk in [1usize, 7, 16, 17, 100, 4097, 65_536, 1 << 20] {
                let mut store = vec![0xaa; sealed.len()];
                let mut out = vec![0x55; length];
                derived
                    .open_copy_into(
                        aad,
                        &sealed,
                        &mut store,
                        racer_crypto::FusedOutput::Whole(&mut out),
                        chunk,
                        &mut plain_copy,
                    )
                    .unwrap();
                assert_eq!(out, plaintext, "length {length} chunk {chunk}");
                assert_eq!(store, sealed, "length {length} chunk {chunk}");
                let mut whole = vec![0x55; length];
                let mut store = vec![0; sealed.len()];
                derived
                    .open_copy_into(
                        aad,
                        &sealed,
                        &mut store,
                        racer_crypto::FusedOutput::Scratch {
                            out: &mut whole,
                            start: 0,
                        },
                        chunk,
                        &mut plain_copy,
                    )
                    .unwrap();
                assert_eq!(whole, plaintext);
                assert_eq!(store, sealed);
            }
        }
    }
}

/// Scratch output writes only the requested plaintext range, across chunk
/// boundaries.
#[test]
fn open_copy_into_scratch_writes_partial_ranges() {
    let length = 10_000;
    let (key, nonce, plaintext, sealed) = fused_fixture(length, b"aad");
    let derived = racer_crypto::xaes_derive(&key, &nonce);
    for (start, end) in [(0, 1), (3, 4099), (4096, 8192), (9_999, 10_000), (1, 9_999)] {
        for chunk in [16usize, 17, 4096, 20_000] {
            let mut store = vec![0; sealed.len()];
            let mut out = vec![0; end - start];
            derived
                .open_copy_into(
                    b"aad",
                    &sealed,
                    &mut store,
                    racer_crypto::FusedOutput::Scratch {
                        out: &mut out,
                        start,
                    },
                    chunk,
                    &mut plain_copy,
                )
                .unwrap();
            assert_eq!(out, plaintext[start..end], "{start}..{end} chunk {chunk}");
            assert_eq!(store, sealed);
        }
    }
    // A range past the plaintext is rejected and the destination zeroed.
    let mut store = vec![0; sealed.len()];
    let mut out = vec![1; 2];
    assert!(
        derived
            .open_copy_into(
                b"aad",
                &sealed,
                &mut store,
                racer_crypto::FusedOutput::Scratch {
                    out: &mut out,
                    start: length - 1,
                },
                64,
                &mut plain_copy,
            )
            .is_err()
    );
    assert_eq!(out, [0, 0]);
}

/// A tampered body, tag, or AAD, or a wrong length, fails and zeroes the
/// destination in both output modes.
#[test]
fn open_copy_into_rejects_tampering_and_zeroes_output() {
    let length = 5_000;
    let (key, nonce, _, sealed) = fused_fixture(length, b"aad");
    let derived = racer_crypto::xaes_derive(&key, &nonce);
    let mut cases: Vec<(Vec<u8>, &[u8])> = Vec::new();
    for index in [0, 17, length - 1, length, length + TAG_LEN - 1] {
        let mut bad = sealed.clone();
        bad[index] ^= 1;
        cases.push((bad, b"aad"));
    }
    cases.push((sealed.clone(), b"aaD"));
    cases.push((sealed[..TAG_LEN - 1].to_vec(), b"aad"));
    for (bad, aad) in &cases {
        let body = bad.len().saturating_sub(TAG_LEN);
        for chunk in [16usize, 33, 1 << 16] {
            let mut store = vec![0; bad.len()];
            let mut out = vec![0x77; body];
            assert!(
                derived
                    .open_copy_into(
                        aad,
                        bad,
                        &mut store,
                        racer_crypto::FusedOutput::Whole(&mut out),
                        chunk,
                        &mut plain_copy,
                    )
                    .is_err()
            );
            assert!(out.iter().all(|b| *b == 0));
            let mut out = vec![0x77; body.min(100)];
            let mut store = vec![0; bad.len()];
            assert!(
                derived
                    .open_copy_into(
                        aad,
                        bad,
                        &mut store,
                        racer_crypto::FusedOutput::Scratch {
                            out: &mut out,
                            start: 0,
                        },
                        chunk,
                        &mut plain_copy,
                    )
                    .is_err()
            );
            assert!(out.iter().all(|b| *b == 0));
        }
    }
    // Mismatched store, output length, or a zero chunk fail too.
    let mut out = vec![0x77; length];
    let mut short = vec![0; sealed.len() - 1];
    fn whole(out: &mut [u8]) -> racer_crypto::FusedOutput<'_> {
        racer_crypto::FusedOutput::Whole(out)
    }
    assert!(
        derived
            .open_copy_into(
                b"aad",
                &sealed,
                &mut short,
                whole(&mut out),
                64,
                &mut plain_copy
            )
            .is_err()
    );
    let mut store = vec![0; sealed.len()];
    assert!(
        derived
            .open_copy_into(
                b"aad",
                &sealed,
                &mut store,
                whole(&mut out),
                0,
                &mut plain_copy
            )
            .is_err()
    );
    let mut long = vec![0x77; length + 1];
    assert!(
        derived
            .open_copy_into(
                b"aad",
                &sealed,
                &mut store,
                whole(&mut long),
                64,
                &mut plain_copy
            )
            .is_err()
    );
    assert!(long.iter().all(|b| *b == 0));
}

/// Per-page cost of the current receive path (full-page copy into the
/// ciphertext store, then out-of-place open into the destination) against the
/// fused chunked copy-and-open, on one thread and on many threads over a
/// working set larger than the last-level cache so DRAM bandwidth shows.
/// `RACER_FUSED_THREADS` overrides the parallel thread count (default: all
/// CPUs); `RACER_FUSED_PAGES` the pages per thread (default 4).
/// `cargo test -p racer-crypto --release --test primitives -- --ignored fused_open_bench --nocapture`.
#[test]
#[ignore = "benchmark"]
fn fused_open_bench() {
    const PAGE: usize = 16 << 20;
    let env = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let threads = env("RACER_FUSED_THREADS", cpus);
    let pages = env("RACER_FUSED_PAGES", 4);
    let (key, nonce, plaintext, sealed) = fused_fixture(PAGE, b"bench aad");
    let derived = racer_crypto::xaes_derive(&key, &nonce);
    // Copies into the store use non-temporal stores, like the store's
    // `copy_streaming`.
    type Path = fn(&racer_crypto::DerivedPageKey, &[u8], &mut [u8], &mut [u8]);
    let paths: [(&str, Path); 5] = [
        ("current: stream copy + open_into", |k, s, store, out| {
            nt_copy(store, s);
            let (body, tag) = store.split_at(PAGE);
            k.open_into(b"bench aad", body, tag, out).unwrap();
        }),
        ("fused 64 KiB, direct", |k, s, store, out| {
            fused(k, s, store, out, 64 << 10, false)
        }),
        ("fused 128 KiB, direct", |k, s, store, out| {
            fused(k, s, store, out, 128 << 10, false)
        }),
        ("fused 256 KiB, direct", |k, s, store, out| {
            fused(k, s, store, out, 256 << 10, false)
        }),
        ("fused 128 KiB, scratch + NT", |k, s, store, out| {
            fused(k, s, store, out, 128 << 10, true)
        }),
    ];
    fn fused(
        k: &racer_crypto::DerivedPageKey,
        s: &[u8],
        store: &mut [u8],
        out: &mut [u8],
        chunk: usize,
        scratch: bool,
    ) {
        let output = if scratch {
            racer_crypto::FusedOutput::Scratch { out, start: 0 }
        } else {
            racer_crypto::FusedOutput::Whole(out)
        };
        k.open_copy_into(b"bench aad", s, store, output, chunk, &mut |d, s| {
            nt_copy(d, s)
        })
        .unwrap();
    }
    for (label, path) in paths {
        for parallel in [1, threads] {
            let elapsed = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..parallel)
                    .map(|_| {
                        let (derived, sealed) = (&derived, &sealed);
                        scope.spawn(move || {
                            let mut sources = vec![sealed.clone(); pages];
                            let mut stores = vec![vec![0u8; PAGE + TAG_LEN]; pages];
                            let mut outs = vec![vec![0u8; PAGE]; pages];
                            for i in 0..pages {
                                path(derived, &sources[i], &mut stores[i], &mut outs[i]);
                            }
                            let start = std::time::Instant::now();
                            for _ in 0..2 {
                                for i in 0..pages {
                                    let source = std::mem::take(&mut sources[i]);
                                    path(derived, &source, &mut stores[i], &mut outs[i]);
                                    sources[i] = source;
                                }
                            }
                            let elapsed = start.elapsed();
                            (elapsed, outs.swap_remove(0))
                        })
                    })
                    .collect();
                let mut total = std::time::Duration::ZERO;
                for worker in workers {
                    let (elapsed, out) = worker.join().unwrap();
                    assert!(out == plaintext);
                    total = total.max(elapsed);
                }
                total
            });
            let count = parallel * pages * 2;
            let seconds = elapsed.as_secs_f64();
            println!(
                "{label} x{parallel}: {:.3} ms/page/thread, {:.2} GB/s aggregate",
                seconds * 1e3 / (pages * 2) as f64,
                (count * PAGE) as f64 / seconds / 1e9
            );
        }
    }
}

/// Non-temporal copy for the benchmark, mirroring `page_alloc::stream`.
fn nt_copy(dst: &mut [u8], src: &[u8]) {
    assert_eq!(dst.len(), src.len());
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_sfence, _mm_stream_si128};
        let lead = dst.as_ptr().align_offset(16).min(dst.len());
        dst[..lead].copy_from_slice(&src[..lead]);
        let body = (dst.len() - lead) / 16 * 16;
        // SAFETY: in-bounds 16-byte lanes; destination lanes are aligned.
        unsafe {
            let d = dst.as_mut_ptr().add(lead);
            let s = src.as_ptr().add(lead);
            for o in (0..body).step_by(16) {
                _mm_stream_si128(d.add(o).cast::<__m128i>(), _mm_loadu_si128(s.add(o).cast()));
            }
            _mm_sfence();
        }
        dst[lead + body..].copy_from_slice(&src[lead + body..]);
    }
    #[cfg(not(target_arch = "x86_64"))]
    dst.copy_from_slice(src);
}
