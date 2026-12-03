mod common;
mod connection_resilience;
mod copy_from_stdin;
mod decrypt;
mod diagnostics;
mod disable_mapping;
mod empty_result;
mod encryption_sanity;
mod eql_regression;
mod extended_protocol_error_messages;
mod inbound_ciphertext;
mod insert;
mod legacy_v2_column;
mod map_concat;
mod map_literals;
mod map_match_index;
mod map_nulls;
mod map_ope_index_order;
mod map_ope_index_where;
mod map_ore_index_order;
mod map_ore_index_where;
mod map_params;
mod map_unique_index;
mod migrate;
mod multitenant;
mod ore_order_helpers;
mod passthrough;
mod pipeline;
/// A Bind pipelined after a Sync binds the statement PostgreSQL kept.
mod pipelined_statement_replacement;
/// Connection pooler compatibility matrix; see `mise run test:poolers`.
#[cfg(all(test, feature = "pooler-tests"))]
mod pooler;
/// Guards against plaintext written on a stale route.
mod postgres_rejects_plaintext;
/// Database-backed transaction-aware schema middleware regressions.
mod schema_change;
mod select;
mod set_keyset_error;
mod simple_protocol;
mod support;
mod update;

#[macro_export]
macro_rules! value_for_type {
    (String, $i:expr) => {
        ((b'A' + ($i - 1) as u8) as char).to_string()
    };

    (NaiveDate, $i:expr) => {
        NaiveDate::parse_from_str(&format!("2023-01-{}", $i), "%Y-%m-%d").unwrap()
    };

    (Value, $i:expr) => {
        serde_json::json!({"n": $i, "s": format!("{}", $i) })
    };

    (bool, $i:expr) => {
        $i % 2 == 0
    };

    ($type:ident, $i:expr) => {
        $i as $type
    };
}
