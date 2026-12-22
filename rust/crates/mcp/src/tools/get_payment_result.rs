//! `get_payment_result`: the response of a paid call that answered early
//! with an approval link (see [`crate::detached`]).

use rmcp::schemars;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Params {
    /// The id the paid call answered with, next to the approval link.
    pub id: String,
}

/// Ids are pay-connect approval ids: URL-safe and at most this long.
pub const ID_LENGTH_MAX: usize = 128;

/// Whether `id` could be an approval id, before it is looked up.
pub fn is_approval_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= ID_LENGTH_MAX
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_short_and_url_safe() {
        assert!(is_approval_id(
            "vO8XDT7THJD_Td8HWzWcVbtqXX8-8xzTn0nHQK4FVPU"
        ));
        assert!(!is_approval_id(""));
        assert!(!is_approval_id(&"a".repeat(ID_LENGTH_MAX + 1)));
        assert!(!is_approval_id("../../etc"));
        assert!(!is_approval_id("id with space"));
    }
}
