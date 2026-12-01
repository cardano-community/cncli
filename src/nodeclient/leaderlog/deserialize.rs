use minicbor::data::Type;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

pub(crate) fn cbor_hex<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let cbor: String = Deserialize::deserialize(d)?;
    let cbor_vec = hex::decode(cbor).map_err(D::Error::custom)?;
    let mut decoder = minicbor::Decoder::new(&cbor_vec);
    match decoder.datatype().map_err(D::Error::custom)? {
        Type::Bytes | Type::BytesIndef => {
            let mut key = Vec::new();
            for chunk in decoder.bytes_iter().map_err(D::Error::custom)? {
                key.extend_from_slice(chunk.map_err(D::Error::custom)?);
            }
            if decoder.position() != cbor_vec.len() {
                return Err(D::Error::custom("Trailing CBOR data for VRF key"));
            }
            Ok(key)
        }
        Type::Break => Err(D::Error::custom("Unexpected CBOR break")),
        Type::Unknown(byte) => Err(D::Error::custom(format!("Unknown CBOR type: {byte:#x}"))),
        _ => {
            decoder.skip().map_err(D::Error::custom)?;
            if decoder.position() != cbor_vec.len() {
                return Err(D::Error::custom("Trailing CBOR data for VRF key"));
            }
            Err(D::Error::custom("Expected CBOR byte string for VRF key"))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::cbor_hex;

    #[derive(Debug, Deserialize)]
    struct TestKey {
        #[serde(deserialize_with = "cbor_hex")]
        key: Vec<u8>,
    }

    fn decode_hex(hex_str: &str) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::from_value::<TestKey>(json!({ "key": hex_str })).map(|parsed| parsed.key)
    }

    #[test]
    fn decodes_definite_and_indefinite_byte_strings() {
        assert_eq!(decode_hex("40").unwrap(), Vec::<u8>::new());
        assert_eq!(decode_hex("4401020304").unwrap(), vec![1, 2, 3, 4]);

        let expected_32: Vec<u8> = (0u8..32).collect();
        assert_eq!(
            decode_hex(&format!("5820{}", hex::encode(&expected_32))).unwrap(),
            expected_32
        );

        let expected_64: Vec<u8> = (0u8..64).collect();
        assert_eq!(
            decode_hex(&format!("5840{}", hex::encode(&expected_64))).unwrap(),
            expected_64
        );

        assert_eq!(decode_hex("5fff").unwrap(), Vec::<u8>::new());
        assert_eq!(decode_hex("5f40420102420304ff").unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(
            decode_hex(&format!(
                "5f50{}50{}ff",
                hex::encode(&expected_32[..16]),
                hex::encode(&expected_32[16..])
            ))
            .unwrap(),
            expected_32
        );
    }

    #[test]
    fn rejects_invalid_hex_and_malformed_cbor() {
        for malformed in [
            "gg",       // invalid hex digits
            "0",        // odd hex length
            "",         // empty CBOR input
            "58",       // truncated 1-byte length header
            "5901",     // truncated 2-byte length header
            "440102",   // truncated definite byte slice
            "5f4101",   // indefinite byte string missing break
            "5f00ff",   // indefinite byte string with non-byte chunk
            "5f5fffff", // nested indefinite byte string
            "ff",       // standalone break
            "5c",       // reserved additional info for major type 2
            "18",       // truncated unsigned int
            "c6",       // tag without tagged payload
        ] {
            let err = decode_hex(malformed).expect_err(malformed);
            assert!(
                !err.to_string().contains("Expected CBOR byte string for VRF key"),
                "malformed input {malformed:?} should fail as invalid hex/CBOR, got: {err}"
            );
        }
    }

    #[test]
    fn rejects_non_byte_cbor_items_with_expected_message() {
        for non_bytes in [
            "00",     // unsigned integer
            "20",     // negative integer
            "60",     // empty text string
            "6161",   // text string "a"
            "80",     // empty array
            "a0",     // empty map
            "c24101", // tagged byte string
            "f4",     // false
            "f6",     // null
        ] {
            let err = decode_hex(non_bytes).expect_err(non_bytes);
            assert!(
                err.to_string().contains("Expected CBOR byte string for VRF key"),
                "unexpected error for {non_bytes:?}: {err}"
            );
        }
    }

    #[test]
    fn rejects_trailing_cbor_bytes() {
        for with_trailing in [
            "4000",       // empty definite bytes + trailing u8
            "41014102",   // two concatenated byte strings
            "5f4101ff00", // indefinite bytes + trailing u8
            "0000",       // non-byte item + trailing u8
        ] {
            let err = decode_hex(with_trailing).expect_err(with_trailing);
            assert!(
                err.to_string().contains("Trailing CBOR data for VRF key"),
                "unexpected error for {with_trailing:?}: {err}"
            );
        }
    }
}
