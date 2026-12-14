mod unit_tests;
mod rotation_load_test;

use crate::record::WalRecord;

/// A one-record batch at `offset` whose payload is the key and the value. The
/// WAL never decodes a payload, so these tests need no real Kafka batch.
pub(crate) fn single_record(offset: i64, key: Option<&[u8]>, value: &[u8]) -> WalRecord {
    let mut payload = key.unwrap_or_default().to_vec();
    payload.extend_from_slice(value);
    WalRecord::new_v2("test".to_string(), 0, payload, offset, offset, 1)
}
