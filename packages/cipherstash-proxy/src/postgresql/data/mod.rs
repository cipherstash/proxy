mod from_sql;
mod to_sql;

use crate::log::{Sensitive, MAPPER};
use cipherstash_client::encryption::Plaintext;
pub use from_sql::bind_param_from_sql;
use postgres_types::Type;
use rust_decimal::{prelude::FromPrimitive, Decimal};
use tracing::{debug, warn};

pub use from_sql::literal_from_sql;
pub use from_sql::{
    bind_param_json_value, compose_json_selector_path, json_value_selector_plaintext,
    literal_json_value,
};
pub use to_sql::to_sql;
///
/// Fun fact: some clients can specify a parameter type with a parse message
/// The parameter type will overide the underlying column type.
///
/// This means, for example, that Pyscopg can send an i16 for an INT4/i32 or INT8/i64 value.
/// I assume to save some bytes.
///
/// Current flow is to parse the parameter into the Plaintext and then convert to the approprate type
///
///
pub fn to_type(plaintext: Plaintext, postgres_type: &Type) -> Plaintext {
    debug!(target: MAPPER, msg = "Convert plaintext to postgres_type", plaintext = ?Sensitive(&plaintext), ?postgres_type);

    match (plaintext, postgres_type) {
        (Plaintext::SmallInt(Some(val)), &Type::INT4) => Plaintext::Int(Some(val as i32)),
        (Plaintext::SmallInt(Some(val)), &Type::INT8) => Plaintext::BigInt(Some(val as i64)),
        (Plaintext::SmallInt(Some(val)), &Type::FLOAT8) => Plaintext::Float(Some(val as f64)),
        (Plaintext::SmallInt(Some(val)), &Type::NUMERIC) => {
            let val = Decimal::from_i16(val);
            Plaintext::Decimal(val)
        }

        (Plaintext::Int(Some(val)), &Type::INT8) => Plaintext::BigInt(Some(val as i64)),
        (Plaintext::Int(Some(val)), &Type::FLOAT8) => Plaintext::Float(Some(val as f64)),
        (Plaintext::Int(Some(val)), &Type::NUMERIC) => {
            let val = Decimal::from_i32(val);
            Plaintext::Decimal(val)
        }

        (Plaintext::BigInt(Some(val)), &Type::NUMERIC) => {
            let val = Decimal::from_i64(val);
            Plaintext::Decimal(val)
        }
        (Plaintext::Float(Some(val)), &Type::NUMERIC) => {
            let val = Decimal::from_f64(val);
            Plaintext::Decimal(val)
        }
        (plaintext, _ty) => {
            warn!(
                msg = "Invalid parameter type conversion",
                postgres_type = ?postgres_type
            );
            plaintext
        }
    }
}

#[cfg(test)]
mod tests {
    use super::to_type;
    use crate::test_helpers::{
        assert_secret_logged_only_with_log_plaintext, capture_logs, capture_trace_logs, SECRET,
    };
    use cipherstash_client::encryption::Plaintext;
    use postgres_types::Type;

    #[test]
    fn global_debug_with_default_mapper_level_hides_conversion_details() {
        crate::test_helpers::with_no_cs_vars(|| {
            temp_env::with_var("CS_LOG__LEVEL", Some("debug"), || {
                let config =
                    crate::TandemConfig::build_path("tests/config/cipherstash-proxy-test.toml")
                        .unwrap();
                let output = capture_logs(&config.log, || {
                    tracing::debug!(msg = "Global debug event");
                    to_type(Plaintext::Int(Some(42)), &Type::INT8);
                });
                assert!(output.contains("Global debug event"), "{output}");
                assert!(
                    !output.contains("Convert plaintext to postgres_type"),
                    "{output}"
                );
            });
        });
    }

    #[test]
    fn converted_plaintext_is_logged_only_with_log_plaintext() {
        let logs = capture_trace_logs(|| to_type(Plaintext::new(SECRET.to_owned()), &Type::TEXT));

        assert!(
            logs.contains("Convert plaintext to postgres_type"),
            "{logs}"
        );
        assert_secret_logged_only_with_log_plaintext(&logs);
    }
}
