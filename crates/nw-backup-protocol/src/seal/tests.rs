use super::*;
use crate::limits::Limits;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/sealed-object-v2.json"
);
/// Set to rewrite the golden fixture instead of checking it.
const WRITE_GOLDEN: &str = "NW_WRITE_SEAL_FIXTURE";

fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn unb64(text: &Value) -> Vec<u8> {
    STANDARD.decode(text.as_str().unwrap()).unwrap()
}

fn unhex32(text: &str) -> [u8; 32] {
    unhex(text).unwrap()
}

fn fill(seed: u8) -> [u8; 32] {
    std::array::from_fn(|i| seed.wrapping_add((i as u8).wrapping_mul(29)))
}

fn public_of(secret: &[u8; 32]) -> [u8; 32] {
    MontgomeryPoint::mul_base_clamped(*secret).to_bytes()
}

fn test_key(public: [u8; 32]) -> CustomerSealKey {
    CustomerSealKey {
        public,
        provenance: KeyProvenance::PortalTicket {
            ticket_id: "test".into(),
        },
    }
}

/// Hands out `values` in order, as the sealer asks for them.
fn queue(values: Vec<[u8; 32]>) -> impl FnMut(&mut [u8]) -> Result<(), SealError> {
    let mut values = values.into_iter();
    move |buf: &mut [u8]| {
        let next = values.next().ok_or(SealError::NoRandomness)?;
        buf.copy_from_slice(&next[..buf.len()]);
        Ok(())
    }
}

struct Sealed {
    bytes: Vec<u8>,
    chunks: Vec<SealedChunk>,
}

/// Seals `plain` in pieces of `pushes` (the rest in one piece), finishing
/// the object only when `finish`.
#[allow(clippy::too_many_arguments)]
fn seal(
    secret: &[u8; 32],
    object_key: &str,
    chunk_bytes: u32,
    ephemeral: [u8; 32],
    file_key: [u8; 32],
    plain: &[u8],
    pushes: &[usize],
    finish: bool,
) -> Sealed {
    let key = test_key(public_of(secret));
    let mut sealer = ObjectSealer::new(
        &key,
        object_key,
        chunk_bytes,
        &mut queue(vec![ephemeral, file_key]),
    )
    .unwrap();
    let mut bytes = sealer.header().to_vec();
    let mut chunks = Vec::new();
    let mut rest = plain;
    for size in pushes.iter().copied().chain([usize::MAX]) {
        let (piece, after) = rest.split_at(size.min(rest.len()));
        chunks.extend(sealer.push(piece).unwrap());
        rest = after;
    }
    if finish {
        chunks.push(sealer.finish().unwrap());
    }
    for chunk in &chunks {
        bytes.extend_from_slice(&chunk.bytes);
    }
    Sealed { bytes, chunks }
}

fn chunk_range(chunk_bytes: usize, index: usize, len: usize) -> std::ops::Range<usize> {
    let start = HEADER_BYTES + index * (chunk_bytes + TAG_BYTES);
    start..(start + chunk_bytes + TAG_BYTES).min(len)
}

// --- HKDF -----------------------------------------------------------------

#[test]
fn hkdf_matches_rfc_5869_test_case_1() {
    let ikm = [0x0b; 22];
    let salt: Vec<u8> = (0x00..=0x0c).collect();
    let info: Vec<u8> = (0xf0..=0xf9).collect();
    let mut okm = [0u8; 42];
    hkdf_sha256(&salt, &ikm, &info, &mut okm).unwrap();
    assert_eq!(
        hex(&okm),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
    );
    // One block, as the wrap uses it, is the first 32 bytes.
    let mut one = [0u8; 32];
    hkdf_sha256(&salt, &ikm, &info, &mut one).unwrap();
    assert_eq!(one, okm[..32]);
}

#[test]
fn hkdf_refuses_more_than_255_blocks() {
    let mut out = vec![0u8; 255 * 32 + 1];
    assert!(hkdf_sha256(b"", b"k", b"", &mut out).is_none());
}

// --- Sealing and opening ---------------------------------------------------

#[test]
fn objects_round_trip_at_every_size_and_split() {
    let secret = fill(1);
    for chunk_bytes in [1u32, 7, 64, 1000] {
        for len in [0usize, 1, 6, 7, 8, 63, 64, 65, 128, 129, 1000, 3001] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let whole = seal(
                &secret,
                "backup/o/c/x.mp4",
                chunk_bytes,
                fill(2),
                fill(3),
                &plain,
                &[],
                true,
            );
            let split = seal(
                &secret,
                "backup/o/c/x.mp4",
                chunk_bytes,
                fill(2),
                fill(3),
                &plain,
                &[1, 0, 5, 64, 3],
                true,
            );
            assert_eq!(
                whole.bytes, split.bytes,
                "how data is pushed changes nothing"
            );
            assert_eq!(
                open_object(&secret, "backup/o/c/x.mp4", &whole.bytes).unwrap(),
                plain
            );
            let expected_chunks = len / chunk_bytes as usize + 1;
            assert_eq!(
                whole.chunks.len(),
                expected_chunks,
                "len {len} chunk {chunk_bytes}"
            );
            for (i, chunk) in whole.chunks.iter().enumerate() {
                assert_eq!(chunk.index, i as u64, "indices count up, none sealed twice");
                assert_eq!(chunk.last, i + 1 == expected_chunks);
            }
        }
    }
}

#[test]
fn chunks_are_sealed_as_soon_as_they_fill() {
    let secret = fill(1);
    let key = test_key(public_of(&secret));
    let mut sealer = ObjectSealer::new(&key, "k", 4, &mut queue(vec![fill(2), fill(3)])).unwrap();
    assert!(sealer.push(&[1, 2, 3]).unwrap().is_empty());
    assert_eq!(sealer.pending_len(), 3);
    let sealed = sealer.push(&[4]).unwrap();
    assert_eq!(sealed.len(), 1);
    assert_eq!(
        (sealed[0].index, sealed[0].last, sealed[0].bytes.len()),
        (0, false, 4 + TAG_BYTES)
    );
    assert_eq!(sealer.pending_len(), 0);
    let sealed = sealer.push(&[5; 9]).unwrap();
    assert_eq!(sealed.iter().map(|c| c.index).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(sealer.next_index(), 3);
    let last = sealer.finish().unwrap();
    assert_eq!(
        (last.index, last.last, last.bytes.len()),
        (3, true, 1 + TAG_BYTES)
    );
}

#[test]
fn the_header_is_the_format_the_browser_reads() {
    let secret = fill(1);
    let sealed = seal(&secret, "k", 300, fill(2), fill(3), b"abc", &[], true);
    let header = &sealed.bytes[..HEADER_BYTES];
    assert_eq!(&header[..8], b"NWSEAL2\0");
    assert_eq!(u32::from_le_bytes(header[8..12].try_into().unwrap()), 300);
    assert_eq!(header[12..16], [0; 4]);
    assert_eq!(header[16..48], public_of(&secret));
    assert_eq!(header[48..80], public_of(&fill(2)));
    assert_eq!(sealed.bytes.len(), HEADER_BYTES + 3 + TAG_BYTES);
}

#[test]
fn each_object_gets_its_own_keys() {
    let secret = fill(1);
    let a = seal(&secret, "k", 64, fill(2), fill(3), b"same", &[], true);
    let b = seal(&secret, "k", 64, fill(4), fill(5), b"same", &[], true);
    assert_ne!(a.bytes[48..], b.bytes[48..]);
}

#[test]
fn a_sealer_refuses_bad_settings_and_bad_randomness() {
    let key = test_key(public_of(&fill(1)));
    let new = |chunk: u32, name: &str, values: Vec<[u8; 32]>| {
        ObjectSealer::new(&key, name, chunk, &mut queue(values)).map(|_| ())
    };
    assert_eq!(
        new(0, "k", vec![fill(2), fill(3)]),
        Err(SealError::ChunkSize)
    );
    assert_eq!(
        new(MAX_CHUNK_BYTES + 1, "k", vec![fill(2), fill(3)]),
        Err(SealError::ChunkSize)
    );
    assert_eq!(
        new(64, "", vec![fill(2), fill(3)]),
        Err(SealError::EmptyObjectKey)
    );
    assert_eq!(
        new(64, "k", vec![fill(2)]),
        Err(SealError::NoRandomness),
        "the source ran dry"
    );
    assert_eq!(
        new(64, "k", vec![fill(2), fill(2)]),
        Err(SealError::NoRandomness),
        "repeated"
    );
    assert_eq!(
        new(64, "k", vec![fill(2), [0; 32]]),
        Err(SealError::NoRandomness),
        "zeros"
    );
    assert!(new(MAX_CHUNK_BYTES, "k", vec![fill(2), fill(3)]).is_ok());
}

#[test]
fn sealing_to_a_low_order_point_is_refused() {
    // CustomerSealKey refuses these; the sealer checks the shared secret too.
    for point in [[0u8; 32], {
        let mut one = [0u8; 32];
        one[0] = 1;
        one
    }] {
        let key = test_key(point);
        let sealer = ObjectSealer::new(&key, "k", 64, &mut queue(vec![fill(2), fill(3)]));
        assert_eq!(sealer.unwrap_err(), SealError::LowOrder);
    }
}

#[test]
fn a_sealer_never_shows_its_keys() {
    let key = test_key(public_of(&fill(1)));
    let sealer = ObjectSealer::new(&key, "k", 64, &mut queue(vec![fill(2), fill(3)])).unwrap();
    let shown = format!("{sealer:?}");
    assert!(!shown.contains(&format!("{:?}", fill(3))), "{shown}");
    assert!(!shown.contains("file_key"), "{shown}");
}

#[test]
fn a_header_with_a_low_order_ephemeral_key_does_not_open() {
    let secret = fill(1);
    let mut sealed = seal(&secret, "k", 64, fill(2), fill(3), b"abc", &[], true).bytes;
    sealed[48..80].copy_from_slice(&[0; 32]);
    assert_eq!(open_object(&secret, "k", &sealed), Err(OpenError::WrongKey));
}

#[test]
fn header_problems_are_named() {
    let secret = fill(1);
    let sealed = seal(&secret, "k", 64, fill(2), fill(3), b"abc", &[], true).bytes;
    assert_eq!(
        open_object(&secret, "k", &sealed[..HEADER_BYTES - 1]),
        Err(OpenError::NotSealed)
    );
    let mut spare = sealed.clone();
    spare[13] = 1;
    assert_eq!(open_object(&secret, "k", &spare), Err(OpenError::BadHeader));
    let mut zero_chunk = sealed.clone();
    zero_chunk[8..12].copy_from_slice(&[0; 4]);
    assert_eq!(
        open_object(&secret, "k", &zero_chunk),
        Err(OpenError::BadHeader)
    );
    // The chunk size is not authenticated, but another one splits the chunks
    // elsewhere and they no longer open.
    let mut other_size = seal(&secret, "k", 64, fill(2), fill(3), &[1; 100], &[], true).bytes;
    other_size[8..12].copy_from_slice(&32u32.to_le_bytes());
    assert_eq!(
        open_object(&secret, "k", &other_size).unwrap_err().code(),
        "damaged"
    );
    assert_eq!(
        open_object(&secret, "k", &sealed[..HEADER_BYTES]),
        Err(OpenError::CutShort {
            opened: Vec::new(),
            chunks: 0
        }),
        "a header alone"
    );
}

#[test]
fn an_object_whose_sealer_stopped_opens_as_cut_short() {
    let secret = fill(1);
    let plain: Vec<u8> = (0..150u8).collect();
    let sealed = seal(&secret, "k", 64, fill(2), fill(3), &plain, &[], false);
    assert_eq!(sealed.chunks.len(), 2);
    match open_object(&secret, "k", &sealed.bytes) {
        Err(OpenError::CutShort { opened, chunks }) => {
            assert_eq!(chunks, 2);
            assert_eq!(opened, plain[..128]);
        }
        other => panic!("expected cut short, got {other:?}"),
    }
}

// --- The ingest's minute --------------------------------------------------

#[test]
fn a_minute_the_ingest_sealed_opens_here() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../fixtures/sealed-minute-v2.json")).unwrap();
    let secret: [u8; 32] = unb64(&fixture["private_key"]).try_into().unwrap();
    let object_key = fixture["object_key"].as_str().unwrap();
    let sealed = unb64(&fixture["sealed"]);
    assert_eq!(
        open_object(&secret, object_key, &sealed).unwrap(),
        unb64(&fixture["plain"])
    );
    assert_eq!(public_of(&secret).to_vec(), unb64(&fixture["public_key"]));
    assert_eq!(
        open_object(&secret, "backup/org/other.mp4", &sealed),
        Err(OpenError::WrongKey)
    );
    assert_eq!(
        open_object(&fill(9), object_key, &sealed),
        Err(OpenError::WrongKey)
    );
}

// --- The golden fixture ---------------------------------------------------

const CHUNK: u32 = 64;
const OBJECT_KEY: &str = "backup/org-1/cam-1/0000000000000001-0-1765843200000000.mp4";
const OTHER_KEY: &str = "backup/org-1/cam-1/0000000000000001-1-1765843260000000.mp4";
const PUSHES: [usize; 5] = [1, 70, 0, 63, 66];

fn case(
    name: &str,
    object_key: &str,
    key: &[u8; 32],
    sealed: &[u8],
    expect: &str,
    plain: Option<&[u8]>,
) -> Value {
    let mut case = json!({
        "name": name,
        "object_key": object_key,
        "private_key": b64(key),
        "sealed": b64(sealed),
        "expect": expect,
    });
    if let Some(plain) = plain {
        case["plain"] = json!(b64(plain));
    }
    case
}

fn golden() -> Value {
    let secret = fill(0x11);
    let other_secret = fill(0x99);
    let (ephemeral, file_key) = (fill(0x22), fill(0x33));
    let plain: Vec<u8> = (0..200u32).map(|i| (i * 7 + 3) as u8).collect();
    let sealed = seal(
        &secret, OBJECT_KEY, CHUNK, ephemeral, file_key, &plain, &PUSHES, true,
    );
    let bytes = &sealed.bytes;
    let chunk = CHUNK as usize;
    let at = |index: usize| chunk_range(chunk, index, bytes.len());
    assert_eq!(sealed.chunks.len(), 4);

    let exact = seal(
        &secret,
        OBJECT_KEY,
        CHUNK,
        fill(0x44),
        fill(0x55),
        &plain[..128],
        &[],
        true,
    );
    let stopped = seal(
        &secret,
        OBJECT_KEY,
        CHUNK,
        fill(0x66),
        fill(0x77),
        &plain[..150],
        &[],
        false,
    );
    let other = seal(
        &secret,
        OTHER_KEY,
        CHUNK,
        fill(0x88),
        fill(0xaa),
        &plain,
        &[],
        true,
    );

    let dropped_last = bytes[..at(3).start].to_vec();
    let dropped_middle = [&bytes[..at(1).start], &bytes[at(1).end..]].concat();
    let swapped = [
        &bytes[..at(0).start],
        &bytes[at(1)],
        &bytes[at(0)],
        &bytes[at(2).start..],
    ]
    .concat();
    let spliced = [
        &bytes[..at(1).start],
        &other.bytes[at(1)],
        &bytes[at(1).end..],
    ]
    .concat();
    let mut flipped = bytes.clone();
    flipped[at(2).start + 5] ^= 0x01;
    let truncated = bytes[..bytes.len() - 5].to_vec();
    let mut bad_magic = bytes.clone();
    bad_magic[6] = b'3';

    let bytes = bytes.as_slice();
    json!({
        "about": "NWSEAL2 objects made by nw-backup-protocol's seal module from fixed test keys. \
                  `sealed` opens to `plain` with `private_key` under `object_key`; `pushes` is how \
                  the plaintext was handed to the sealer. Each case names the result an opener \
                  must reach: ok (with `plain`), cut_short (every chunk genuine, no last chunk; \
                  `plain` is what they hold), damaged, wrong_key or not_sealed. Test values only.",
        "chunk_bytes": CHUNK,
        "object_key": OBJECT_KEY,
        "private_key": b64(&secret),
        "public_key": b64(&public_of(&secret)),
        "ephemeral_secret": b64(&ephemeral),
        "file_key": b64(&file_key),
        "pushes": PUSHES,
        "plain": b64(&plain),
        "sealed": b64(bytes),
        "cases": [
            case("complete", OBJECT_KEY, &secret, bytes, "ok", Some(plain.as_slice())),
            case("exact_chunks_empty_last", OBJECT_KEY, &secret, &exact.bytes, "ok", Some(&plain[..128])),
            case("dropped_last_chunk", OBJECT_KEY, &secret, &dropped_last, "cut_short", Some(&plain[..192])),
            case("sealer_stopped", OBJECT_KEY, &secret, &stopped.bytes, "cut_short", Some(&plain[..128])),
            case("dropped_middle_chunk", OBJECT_KEY, &secret, &dropped_middle, "damaged", None),
            case("swapped_chunks", OBJECT_KEY, &secret, &swapped, "damaged", None),
            case("chunk_from_another_object", OBJECT_KEY, &secret, &spliced, "damaged", None),
            case("flipped_bit", OBJECT_KEY, &secret, &flipped, "damaged", None),
            case("truncated_mid_chunk", OBJECT_KEY, &secret, &truncated, "damaged", None),
            case("wrong_object_key", OTHER_KEY, &secret, bytes, "wrong_key", None),
            case("wrong_secret", OBJECT_KEY, &other_secret, bytes, "wrong_key", None),
            case("bad_magic", OBJECT_KEY, &secret, &bad_magic, "not_sealed", None),
        ],
    })
}

#[test]
fn the_golden_fixture_is_reproduced_byte_for_byte() {
    let made = golden();
    if std::env::var_os(WRITE_GOLDEN).is_some() {
        let text = serde_json::to_string_pretty(&made).unwrap() + "\n";
        std::fs::write(GOLDEN, text).unwrap();
    }
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(GOLDEN).unwrap()).unwrap();
    assert_eq!(stored, made, "seal no longer makes the stored fixture (set {WRITE_GOLDEN}=1 only for a deliberate format change)");
}

#[test]
fn every_golden_case_opens_as_stated() {
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(GOLDEN).unwrap()).unwrap();
    let secret: [u8; 32] = unb64(&fixture["private_key"]).try_into().unwrap();
    assert_eq!(
        open_object(
            &secret,
            fixture["object_key"].as_str().unwrap(),
            &unb64(&fixture["sealed"])
        )
        .unwrap(),
        unb64(&fixture["plain"])
    );
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 12);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let secret: [u8; 32] = unb64(&case["private_key"]).try_into().unwrap();
        let got = open_object(
            &secret,
            case["object_key"].as_str().unwrap(),
            &unb64(&case["sealed"]),
        );
        match (case["expect"].as_str().unwrap(), got) {
            ("ok", Ok(plain)) => assert_eq!(plain, unb64(&case["plain"]), "{name}"),
            ("cut_short", Err(OpenError::CutShort { opened, .. })) => {
                assert_eq!(opened, unb64(&case["plain"]), "{name}")
            }
            (expect, got) => assert_eq!(
                got.as_ref().map_err(OpenError::code).err(),
                Some(expect),
                "{name}: {got:?}"
            ),
        }
    }
}

// --- Customer keys --------------------------------------------------------

const PUBLIC_HEX: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";

fn ticket(seal_key: Option<&str>) -> Ticket {
    Ticket {
        v: crate::ticket::TICKET_VERSION,
        id: "t-42".into(),
        org_id: "org-1".into(),
        node_id: "node-1".into(),
        node_key: "00".repeat(32),
        audience: "ingest-1".into(),
        issued_at_ms: 0,
        expires_at_ms: 1,
        cameras: vec![CameraGrant {
            camera_id: "cam-1".into(),
            retention_s: 3600,
            sound: false,
            limits: Limits::P1080_10,
            hot_s: 0,
            move_every_s: 0,
            stream: None,
            seal_key: seal_key.map(str::to_owned),
            priced: None,
            require_sealed: false,
            mode: crate::ticket::BackupMode::Continuous,
            pre_roll_s: None,
            post_roll_s: None,
            trip_name: None,
            trip_ends_at_ms: None,
        }],
    }
}

fn key_from(seal_key: Option<&str>) -> Result<CustomerSealKey, SealKeyError> {
    let ticket = ticket(seal_key);
    TicketKeys {
        ticket: &ticket,
        policy: SealKeyPolicy::portal_ticket(),
    }
    .key_for("cam-1")
}

#[test]
fn a_ticket_key_is_read_with_its_provenance_and_fingerprint() {
    let key = key_from(Some(PUBLIC_HEX)).unwrap();
    assert_eq!(*key.public(), unhex32(PUBLIC_HEX));
    assert_eq!(
        key.provenance(),
        &KeyProvenance::PortalTicket {
            ticket_id: "t-42".into()
        }
    );
    assert_eq!(key.fingerprint(), "8520f0098930a754");
    let upper = key_from(Some(PUBLIC_HEX.to_uppercase().as_str())).unwrap();
    assert_eq!(upper.public(), key.public());
    assert_eq!(upper.fingerprint(), "8520f0098930a754");
}

#[test]
fn a_missing_key_is_missing() {
    assert_eq!(key_from(None), Err(SealKeyError::Missing));
    assert_eq!(key_from(Some("")), Err(SealKeyError::Missing));
    assert_eq!(key_from(Some("  ")), Err(SealKeyError::Missing));
    let ticket = ticket(Some(PUBLIC_HEX));
    let keys = TicketKeys {
        ticket: &ticket,
        policy: SealKeyPolicy::portal_ticket(),
    };
    assert_eq!(
        keys.key_for("cam-2"),
        Err(SealKeyError::Missing),
        "no grant"
    );
}

#[test]
fn a_badly_written_key_is_malformed() {
    let mut bad_digit = PUBLIC_HEX.to_owned();
    bad_digit.replace_range(..1, "g");
    let mut plus = PUBLIC_HEX.to_owned();
    plus.replace_range(..1, "+");
    for text in [
        bad_digit.as_str(),
        plus.as_str(),
        &PUBLIC_HEX[..62],
        &format!("{PUBLIC_HEX}00"),
        "not a key",
        // At or above 2^255 - 19, or with the top bit set.
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "0900000000000000000000000000000000000000000000000000000000000080",
    ] {
        assert_eq!(key_from(Some(text)), Err(SealKeyError::Malformed), "{text}");
    }
}

#[test]
fn a_low_order_key_is_refused() {
    for text in [
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
        "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    ] {
        assert_eq!(key_from(Some(text)), Err(SealKeyError::LowOrder), "{text}");
    }
    assert!(
        key_from(Some(
            "0900000000000000000000000000000000000000000000000000000000000000"
        ))
        .is_ok(),
        "the base point is fine"
    );
}

#[test]
fn each_policy_says_what_it_accepts() {
    assert!(SealKeyPolicy::portal_ticket().accepts_portal_ticket());
    assert!(!SealKeyPolicy::refuse_all().accepts_portal_ticket());
}

#[test]
fn a_policy_can_refuse_portal_keys() {
    let ticket = ticket(Some(PUBLIC_HEX));
    let keys = TicketKeys {
        ticket: &ticket,
        policy: SealKeyPolicy::refuse_all(),
    };
    assert!(matches!(
        keys.key_for("cam-1"),
        Err(SealKeyError::NotAccepted(_))
    ));
}

/// A recorder accepts the ticket's key only when it is the one its owner
/// approved; the portal cannot put another in its place.
#[test]
fn only_the_approved_key_is_taken_from_a_ticket() {
    let from = |seal_key, approved| {
        TicketKeys {
            ticket: &ticket(seal_key),
            policy: SealKeyPolicy::approved(approved),
        }
        .key_for("cam-1")
    };
    let approved = Some(unhex32(PUBLIC_HEX));
    assert_eq!(
        from(Some(PUBLIC_HEX), approved).unwrap().public(),
        &unhex32(PUBLIC_HEX)
    );
    assert_eq!(from(Some(PUBLIC_HEX), None), Err(SealKeyError::NotApproved));
    let another = "09".to_owned() + &"00".repeat(31);
    assert_eq!(
        from(Some(&another), approved),
        Err(SealKeyError::NotApproved)
    );
    assert_eq!(from(None, approved), Err(SealKeyError::Missing));
}

#[test]
fn a_grant_from_another_ticket_is_refused() {
    let ticket_a = ticket(Some(PUBLIC_HEX));
    let mut ticket_b = ticket(Some(PUBLIC_HEX));
    ticket_b.cameras[0].seal_key = Some("09".to_owned() + &"00".repeat(31));
    let got = CustomerSealKey::from_ticket(
        &ticket_a,
        &ticket_b.cameras[0],
        &SealKeyPolicy::portal_ticket(),
    );
    assert!(matches!(got, Err(SealKeyError::NotAccepted(_))));
}

#[test]
fn a_ticket_key_seals_what_its_secret_opens() {
    let secret = fill(0x11);
    let key = key_from(Some(hex(&public_of(&secret)).as_str())).unwrap();
    let mut sealer = ObjectSealer::new(&key, "k", 16, &mut queue(vec![fill(2), fill(3)])).unwrap();
    let mut bytes = sealer.header().to_vec();
    for chunk in sealer.push(&[7; 40]).unwrap() {
        bytes.extend(chunk.bytes);
    }
    bytes.extend(sealer.finish().unwrap().bytes);
    assert_eq!(open_object(&secret, "k", &bytes).unwrap(), [7; 40]);
}
