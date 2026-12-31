use pallas_network::miniprotocols::chainsync::HeaderContent;
use pallas_traverse::MultiEraHeader;

pub fn header_hash(header: &HeaderContent) -> Result<Vec<u8>, pallas_traverse::Error> {
    let subtag = header.byron_prefix.map(|(tag, _)| tag);
    let multi = MultiEraHeader::decode(header.variant, subtag, &header.cbor)?;
    Ok(multi.hash().to_vec())
}

pub fn extract_slot(header: &HeaderContent) -> Result<u64, pallas_traverse::Error> {
    let subtag = header.byron_prefix.map(|(tag, _)| tag);
    let multi = MultiEraHeader::decode(header.variant, subtag, &header.cbor)?;
    Ok(multi.slot())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pallas_traverse::MultiEraBlock;

    #[test]
    fn dijkstra_node12_header_hashes_and_slots() {
        let cases = [
            (
                "dijkstra-node12-empty.block",
                include_str!("../../../tests/data/dijkstra/dijkstra-node12-empty.block"),
                59u64,
                "ef1f7af884c9c9f56bd128758b4183f4f47c00b559957e1c9bb407f3e1ab53ff",
            ),
            (
                "dijkstra-node12-payment.block",
                include_str!("../../../tests/data/dijkstra/dijkstra-node12-payment.block"),
                116u64,
                "d299d0efd16fc5fa11ffb53dee6b44b5b71bc0009db84c24d9b871ca19f9aff0",
            ),
            (
                "dijkstra-node12-subtx.block",
                include_str!("../../../tests/data/dijkstra/dijkstra-node12-subtx.block"),
                189u64,
                "2cc49b62ff5b0539952b403e9e88e3bca8e9d8a94f7e0ced71186bfc031da86e",
            ),
        ];

        for (name, hex_str, expected_slot, expected_hash) in cases {
            let block_cbor = hex::decode(hex_str.trim()).expect("valid fixture hex");
            let block = MultiEraBlock::decode(&block_cbor).expect("decode node 12.0.1 block");
            let header_content = HeaderContent {
                variant: 7,
                byron_prefix: None,
                cbor: block.header().cbor().to_vec(),
            };

            assert_eq!(extract_slot(&header_content).unwrap(), expected_slot, "{name}");
            assert_eq!(
                hex::encode(header_hash(&header_content).unwrap()),
                expected_hash,
                "{name}"
            );
        }
    }
}
