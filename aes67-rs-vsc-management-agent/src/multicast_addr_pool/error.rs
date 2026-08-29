use crate::multicast_addr_pool::AddressPair;
use std::net::Ipv4Addr;

#[derive(Debug, PartialEq, thiserror::Error, miette::Diagnostic)]
pub enum PoolError {
    #[error("Multicast address pool API channel closed")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::api_channel_closed))]
    ApiChannelClosed,

    #[error("No free multicast addresses available")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::no_free_addresses_available))]
    NoFreeAddressesAvailable,

    #[error("Address pair already in use: {0}")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::address_pair_already_in_use))]
    AddressPairAlreadyInUse(AddressPair),

    #[error("Address pair not valid in this pool: {0}")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::invalid_address_pair))]
    InvalidAddressPair(AddressPair),
}

pub type PoolResult<T> = Result<T, PoolError>;

#[derive(Debug, PartialEq, thiserror::Error, miette::Diagnostic)]
pub enum PoolExternalError {
    #[error("Multicast address pool API channel closed")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::api_channel_closed))]
    ApiChannelClosed,

    #[error("Address already in use: {0}")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::address_already_in_use))]
    AddressAlreadyInUse(Ipv4Addr),

    #[error("Address out of scope: {0}")]
    #[diagnostic(code(aes67_vsc::multicast_address_pool::address_out_of_scope))]
    AddressOutOfScope(Ipv4Addr),
}

pub type PoolExternalResult<T> = Result<T, PoolExternalError>;
