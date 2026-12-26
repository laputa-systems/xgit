use super::parse::{
    parse_buffer_signed_by_header, parse_signature, parse_signed_buffer, remove_signature,
    PayloadType, SignatureCheck,
};
use super::ssh::parse_ssh_output;
use super::TrustLevel;

const ARMOR: &[u8] = b"-----BEGIN SSH SIGNATURE-----\nAAAA\n-----END SSH SIGNATURE-----\n";

#[test]
fn signed_tag_splits_payload_and_signature_at_first_armor_line() {
    let mut tag = b"object 1\ntype commit\ntag v1\ntagger A <a@b> 1 +0000\n\nmsg\n".to_vec();
    let payload = tag.clone();
    tag.extend_from_slice(ARMOR);
    let (found_payload, signature) = parse_signature(&tag).unwrap();
    assert_eq!(found_payload, payload);
    assert_eq!(signature, ARMOR);
    assert_eq!(parse_signed_buffer(&tag), payload.len());
    assert!(parse_signature(&payload).is_none());
}

#[test]
fn signed_commit_splits_payload_and_gpgsig_for_its_hash() {
    let commit = b"tree 1\nauthor A <a@b> 1 +0000\ncommitter C <c@d> 2 +0100\ngpgsig -----BEGIN SSH SIGNATURE-----\n AAAA\n -----END SSH SIGNATURE-----\n\nsigned\n";
    let (payload, signature) = parse_buffer_signed_by_header(commit, crate::oid::HashKind::Sha1).unwrap();
    assert_eq!(
        payload,
        b"tree 1\nauthor A <a@b> 1 +0000\ncommitter C <c@d> 2 +0100\n\nsigned\n"
    );
    assert_eq!(signature, ARMOR);
    assert!(parse_buffer_signed_by_header(commit, crate::oid::HashKind::Sha256).is_none());
    assert!(parse_buffer_signed_by_header(b"tree 1\n\nunsigned\n", crate::oid::HashKind::Sha1).is_none());
}

#[test]
fn remove_signature_drops_gpgsig_headers_and_keeps_their_continuations() {
    let mut commit = b"tree 1\nauthor A <a@b> 1 +0000\ncommitter C <c@d> 2 +0100\ngpgsig -----BEGIN PGP SIGNATURE-----\n AAAA\n -----END PGP SIGNATURE-----\n\nsubject\n\nbody\n".to_vec();
    assert!(remove_signature(&mut commit));
    assert_eq!(
        commit,
        b"tree 1\nauthor A <a@b> 1 +0000\ncommitter C <c@d> 2 +0100\n\nsubject\n\nbody\n"
    );
    let mut plain = b"tree 1\n\nbody\n".to_vec();
    assert!(!remove_signature(&mut plain));
    assert_eq!(plain, b"tree 1\n\nbody\n");
}

#[test]
fn payload_timestamp_comes_from_the_tagger_or_committer_line() {
    let mut sigc = SignatureCheck {
        payload: Some(b"object 1\ntype commit\ntag v1\ntagger A <a@b> 123456 +0000\n\nmsg\n".to_vec()),
        payload_type: PayloadType::Tag,
        ..SignatureCheck::default()
    };
    assert!(!super::parse::parse_payload_metadata(&mut sigc));
    assert_eq!(sigc.payload_timestamp, 123456);
    let mut no_date = SignatureCheck {
        payload: Some(b"tagger A <a@b>\n\nmsg\n".to_vec()),
        payload_type: PayloadType::Tag,
        ..SignatureCheck::default()
    };
    assert!(!super::parse::parse_payload_metadata(&mut no_date));
    assert_eq!(no_date.payload_timestamp, 0);
    let mut broken = SignatureCheck {
        payload: Some(b"tagger no-brackets\n\nmsg\n".to_vec()),
        payload_type: PayloadType::Tag,
        ..SignatureCheck::default()
    };
    assert!(super::parse::parse_payload_metadata(&mut broken));
}

#[test]
fn trust_levels_parse_from_config_ignoring_case() {
    assert_eq!(TrustLevel::from_config(b"undefined"), Some(TrustLevel::Undefined));
    assert_eq!(TrustLevel::from_config(b"NEVER"), Some(TrustLevel::Never));
    assert_eq!(TrustLevel::from_config(b"Marginal"), Some(TrustLevel::Marginal));
    assert_eq!(TrustLevel::from_config(b"fully"), Some(TrustLevel::Fully));
    assert_eq!(TrustLevel::from_config(b"ULTIMATE"), Some(TrustLevel::Ultimate));
    assert_eq!(TrustLevel::from_config(b"bogus"), None);
    assert!(TrustLevel::Fully < TrustLevel::Ultimate);
}

#[test]
fn ssh_output_with_known_principal_is_good_and_fully_trusted() {
    let mut sigc = SignatureCheck {
        output: Some(
            b"Good \"git\" signature for principal with number 1 with ED25519 key SHA256:abc\n"
                .to_vec(),
        ),
        ..SignatureCheck::default()
    };
    parse_ssh_output(&mut sigc);
    assert_eq!(sigc.result, b'G');
    assert_eq!(sigc.trust_level, TrustLevel::Fully);
    assert_eq!(sigc.signer.as_deref(), Some(b"principal with number 1".as_slice()));
    assert_eq!(sigc.fingerprint.as_deref(), Some(b"SHA256:abc".as_slice()));
    assert_eq!(sigc.key, sigc.fingerprint);
}

#[test]
fn ssh_output_with_unknown_key_is_good_but_undefined() {
    let mut sigc = SignatureCheck {
        output: Some(b"Good \"git\" signature with RSA key SHA256:def\n".to_vec()),
        ..SignatureCheck::default()
    };
    parse_ssh_output(&mut sigc);
    assert_eq!(sigc.result, b'G');
    assert_eq!(sigc.trust_level, TrustLevel::Undefined);
    assert_eq!(sigc.signer, None);
    assert_eq!(sigc.key.as_deref(), Some(b"SHA256:def".as_slice()));
}

#[test]
fn ssh_output_without_the_expected_shape_is_bad() {
    let mut sigc = SignatureCheck {
        output: Some(b"Signature verification failed\n".to_vec()),
        ..SignatureCheck::default()
    };
    parse_ssh_output(&mut sigc);
    assert_eq!(sigc.result, b'B');
    assert_eq!(sigc.trust_level, TrustLevel::Never);
    assert_eq!(sigc.fingerprint, None);

    let mut no_with = SignatureCheck {
        output: Some(b"Good \"git\" signature for principal\n".to_vec()),
        ..SignatureCheck::default()
    };
    parse_ssh_output(&mut no_with);
    assert_eq!(no_with.result, b'B');
    assert_eq!(no_with.trust_level, TrustLevel::Never);
}
