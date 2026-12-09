use stadesk_core::{Identity, Initiator, Responder, prove_ownership, verify_ownership};

#[test]
fn product_identity_proof_and_sdk_session_use_the_same_identity() {
    let controller = Identity::from_secret_seeds(&[12; 64]);
    let host = Identity::from_secret_seeds(&[42; 64]);
    let server_fingerprint = [15; 32];
    let challenge = [29; 32];

    let (controller_pending, hello) = Initiator::start(&controller, host.id()).unwrap();
    let (host_pending, reply) = Responder::respond(&host, &hello).unwrap();
    let (mut controller_session, finish) = controller_pending.finish(&reply).unwrap();
    let mut host_session = host_pending.finish(&finish).unwrap();

    let proof = prove_ownership(&host, &server_fingerprint, &challenge).unwrap();
    verify_ownership(
        &controller_session.peer,
        &server_fingerprint,
        &challenge,
        &proof,
    )
    .unwrap();

    assert_eq!(host_session.peer, *controller.public());
    assert_eq!(
        controller_session.channel_binding,
        host_session.channel_binding
    );
    let frame = controller_session.cipher.seal(b"session check").unwrap();
    assert_eq!(
        host_session.cipher.open(&frame).unwrap().as_slice(),
        b"session check"
    );
}

#[test]
fn identity_and_viewer_pin_vector_matches_previous_core() {
    use stadesk_core::{Blake2b256Hasher, PROTOCOL_VERSION, PublicIdentity};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|value| format!("{value:02x}")).collect()
    }

    let identity = Identity::from_secret_seeds(&[42; 64]);
    let public = identity.public();
    let mut hash = Blake2b256Hasher::default();
    hash.update(public.encode());

    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(PublicIdentity::decode(public.encode()).unwrap(), *public);
    assert_eq!(
        hex(&hash.digest_and_reset()),
        "04d1771fb3acc8013db3f66dfed5f5001b1df2138a0f5c59abc6a830775f4852"
    );
    assert_eq!(
        hex(&identity.viewer_pin_store_tag(b"stadesk synthetic viewer pin")),
        "bb6574519febaef4ecc664cf5a341e975a6fda50ab5dcac869f3368a4d6a4bce"
    );
}
