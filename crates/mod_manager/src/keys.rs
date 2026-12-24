use crate::error::{Error, Result};
use serde_json::Value;

pub fn transaction_key(raw: &str) -> Result<String> {
    if raw.len() != 32
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::invalid("Invalid owned transaction identifier."));
    }
    Ok(raw.into())
}

pub fn transaction_digest(value: &Value) -> String {
    crate::encoding::digest(value, true, false)
}
