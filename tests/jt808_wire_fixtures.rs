use gbserver::jt1078::frame::split_jt808;

#[test]
fn jt808_2013_fixtures_parse_and_reject_corruption() {
    let heartbeat = include_bytes!("../mock/fixtures/jt808/heartbeat.bin");
    let escaped = include_bytes!("../mock/fixtures/jt808/escaped.bin");
    let (used, frames, bad) = split_jt808(heartbeat);
    assert_eq!((used, bad, frames.len()), (heartbeat.len(), 0, 1));
    assert_eq!((frames[0].msg_id, frames[0].serial), (0x0002, 7));
    assert!(frames[0].body.is_empty());
    let (used, frames, bad) = split_jt808(escaped);
    assert_eq!((used, bad, frames.len()), (escaped.len(), 0, 1));
    assert_eq!(frames[0].body, [0x7e, 0x7d]);
    for bytes in [
        include_bytes!("../mock/fixtures/jt808/bad-length.bin").as_slice(),
        include_bytes!("../mock/fixtures/jt808/bad-checksum.bin").as_slice(),
    ] {
        let (used, frames, bad) = split_jt808(bytes);
        assert_eq!((used, frames.len(), bad), (bytes.len(), 0, 1));
    }
    let combined = [
        include_bytes!("../mock/fixtures/jt808/bad-length.bin").as_slice(),
        heartbeat.as_slice(),
    ]
    .concat();
    let (used, frames, bad) = split_jt808(&combined);
    assert_eq!((used, frames.len(), bad), (combined.len(), 1, 1));
    assert_eq!(frames[0].msg_id, 0x0002);
}

#[test]
fn jt808_2019_heartbeat_fixture_documents_current_unsupported_header() {
    // Independently specified from JT/T 808-2019 table 2: bit 14, version 1,
    // ten BCD phone bytes, sequence 0x007e, zero body, XOR then escaping.
    let wire = include_bytes!("../mock/fixtures/jt808/heartbeat-2019.bin");
    assert_eq!(wire.first(), Some(&0x7e));
    assert_eq!(wire.last(), Some(&0x7e));
    let mut raw = Vec::new();
    let mut i = 1;
    while i < wire.len() - 1 {
        match wire[i] {
            0x7d => {
                i += 1;
                assert!(i < wire.len() - 1);
                raw.push(match wire[i] {
                    1 => 0x7d,
                    2 => 0x7e,
                    value => panic!("invalid escape {value}"),
                });
            }
            0x7e => panic!("unexpected frame delimiter"),
            value => raw.push(value),
        }
        i += 1;
    }
    assert_eq!(raw.len(), 18);
    assert_eq!(raw.iter().fold(0u8, |sum, byte| sum ^ byte), 0);
    assert_eq!(&raw[0..5], &[0x00, 0x02, 0x40, 0x00, 0x01]);
    assert_eq!(&raw[5..15], &[0, 0, 0, 0, 1, 0x38, 0, 0, 0, 0]);
    assert_eq!(&raw[15..17], &[0, 0x7e]);

    // Update this baseline when the version-aware parser is implemented.
    let (used, frames, bad) = split_jt808(wire);
    assert_eq!((used, frames.len(), bad), (wire.len(), 0, 1));
    let legacy = include_bytes!("../mock/fixtures/jt808/heartbeat.bin");
    let combined = [wire.as_slice(), legacy.as_slice()].concat();
    let (used, frames, bad) = split_jt808(&combined);
    assert_eq!((used, frames.len(), bad), (combined.len(), 1, 1));
    assert_eq!((frames[0].msg_id, frames[0].serial), (0x0002, 7));
}

#[test]
fn jt808_version_flag_cannot_be_decoded_using_legacy_header() {
    let legacy = include_bytes!("../mock/fixtures/jt808/heartbeat.bin");
    let mut forged = legacy.to_vec();
    forged[3] |= 0x40;
    let checksum = forged.len() - 2;
    forged[checksum] ^= 0x40;
    let (used, frames, bad) = split_jt808(&forged);
    assert_eq!((used, frames.len(), bad), (forged.len(), 0, 1));
}

#[test]
fn jt808_encrypted_body_is_not_treated_as_plaintext() {
    let legacy = include_bytes!("../mock/fixtures/jt808/heartbeat.bin");
    let mut forged = legacy.to_vec();
    forged[3] |= 0x04;
    let checksum = forged.len() - 2;
    forged[checksum] ^= 0x04;
    let (used, frames, bad) = split_jt808(&forged);
    assert_eq!((used, frames.len(), bad), (forged.len(), 0, 1));
}
