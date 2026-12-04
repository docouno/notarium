//! One policy boundary for provider and identity-related outbound requests.
pub(crate) mod metadata;
mod policy;
mod resolver;
#[cfg(test)]
pub(crate) mod test_https;
mod transport;
pub(crate) use policy::validate_provider_base_url;
pub use policy::{CheckedEndpoint, NetworkPolicy, OutboundScope, PrivateNetworkRule, ProviderWire};
pub use transport::{OutboundRequest, OutboundResponse, OutboundTransport};
