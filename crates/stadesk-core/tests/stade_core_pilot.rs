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
