#[test]
fn a_launch_token_encodes_every_byte_in_lowercase_hex() {
    let bytes = std::array::from_fn(|i| (i as u8).wrapping_mul(17));
    assert_eq!(
        super::format_token(&bytes),
        "00112233445566778899aabbccddeeff102132435465768798a9bacbdcedfe0f"
    );
}
