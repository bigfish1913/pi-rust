//! Helpers that keep credentials out of `Debug` output. Used by the option
//! structs whose `Debug` impls mask `api_key` and sensitive headers.

use std::collections::BTreeMap;
use std::fmt;

/// Debug view of a header map that masks values of sensitive headers.
pub(crate) struct RedactedHeaders<'a>(pub(crate) &'a BTreeMap<String, String>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, value)| {
                // Custom gateways can put credentials under arbitrary names.
                // Only show values for known diagnostic headers.
                let value = if ["accept", "content-type", "x-tenant"]
                    .iter()
                    .any(|public| name.eq_ignore_ascii_case(public))
                {
                    value.as_str()
                } else {
                    "<redacted>"
                };
                (name, value)
            }))
            .finish()
    }
}
