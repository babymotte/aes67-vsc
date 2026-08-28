use std::net::Ipv4Addr;

#[derive(Debug, PartialEq, thiserror::Error, miette::Diagnostic)]
pub enum MulticastAddressPoolError {
    #[error("Multicast address pool API channel closed")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::api_channel_closed))]
    ApiChannelClosed,

    #[error("No free multicast addresses available")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::no_free_addresses_available))]
    NoFreeAddressesAvailable,

    #[error("Address already in use: {0}")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::address_already_in_use))]
    AddressAlreadyInUse(Ipv4Addr),
}

pub type MulticastAddressPoolResult<T> = Result<T, MulticastAddressPoolError>;
