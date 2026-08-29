pub mod error;

use crate::multicast_addr_pool::error::{
    PoolError, PoolExternalError, PoolExternalResult, PoolResult,
};
use core::fmt;
use std::{collections::BTreeSet, net::Ipv4Addr, ops::ControlFlow};
use tokio::sync::{mpsc, oneshot};
use tosub::SubsystemHandle;
use tracing::{debug, warn};
use worterbuch_client::while_select;

const STATIC_SUBNET_PREFIX: u8 = 239;

#[derive(Debug, Clone)]
pub struct MulticastAddrPoolApi {
    api_tx: mpsc::Sender<MulticastAddrPoolApiMsg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AddressPair {
    pub primary: Ipv4Addr,
    pub secondary: Ipv4Addr,
}

impl fmt::Display for AddressPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} / {}", self.primary, self.secondary)
    }
}

impl MulticastAddrPoolApi {
    pub async fn get(&self) -> PoolResult<AddressPair> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::Get(tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(PoolError::ApiChannelClosed);
        }
        rx.await.unwrap_or(Err(PoolError::ApiChannelClosed))
    }

    pub async fn commit(&self, addresses: AddressPair) -> PoolResult<PoolResult<()>> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::Commit(addresses, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(PoolError::ApiChannelClosed);
        }
        rx.await.map_err(|_| PoolError::ApiChannelClosed)
    }

    pub async fn get_and_commit(&self) -> PoolResult<AddressPair> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::GetAndCommit(tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(PoolError::ApiChannelClosed);
        }
        rx.await.unwrap_or(Err(PoolError::ApiChannelClosed))
    }

    pub async fn release(&self, addresses: AddressPair) -> PoolResult<bool> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::Release(addresses, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(PoolError::ApiChannelClosed);
        }
        rx.await.map_err(|_| PoolError::ApiChannelClosed)
    }

    pub async fn reserve_external(&self, addr: Ipv4Addr) -> PoolExternalResult<bool> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::ReserveExternal(addr, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(PoolExternalError::ApiChannelClosed);
        }
        rx.await.map_err(|_| PoolExternalError::ApiChannelClosed)?
    }

    pub async fn release_external(&self, addr: Ipv4Addr) -> PoolExternalResult<bool> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::ReleaseExternal(addr, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(PoolExternalError::ApiChannelClosed);
        }
        rx.await.map_err(|_| PoolExternalError::ApiChannelClosed)
    }
}

enum MulticastAddrPoolApiMsg {
    Get(oneshot::Sender<PoolResult<AddressPair>>),
    Commit(AddressPair, oneshot::Sender<PoolResult<()>>),
    GetAndCommit(oneshot::Sender<PoolResult<AddressPair>>),
    Release(AddressPair, oneshot::Sender<bool>),
    ReserveExternal(Ipv4Addr, oneshot::Sender<PoolExternalResult<bool>>),
    ReleaseExternal(Ipv4Addr, oneshot::Sender<bool>),
}

#[derive(Debug)]
pub struct MulticastAddressPoolActor {
    subsys: SubsystemHandle,
    api_rx: mpsc::Receiver<MulticastAddrPoolApiMsg>,
    pool: MulticastAddressPool,
}

#[derive(Debug)]
pub struct MulticastAddressPool {
    external_assignments: BTreeSet<Ipv4Addr>,
    available_octets: BTreeSet<(u8, u8)>,
    configured_primary_subnet_prefix: u8,
    configured_secondary_subnet_prefix: u8,
}

impl MulticastAddressPoolActor {
    fn new(
        subsys: SubsystemHandle,
        api_rx: mpsc::Receiver<MulticastAddrPoolApiMsg>,
        primary_subnet_prefix: u8,
        secondary_subnet_prefix: u8,
    ) -> Self {
        Self {
            subsys,
            api_rx,
            pool: MulticastAddressPool::new(primary_subnet_prefix, secondary_subnet_prefix),
        }
    }
}

impl MulticastAddressPool {
    pub fn create(
        subsys: &SubsystemHandle,
        primary_subnet_prefix: u8,
        secondary_subnet_prefix: u8,
    ) -> MulticastAddrPoolApi {
        let (api_tx, api_rx) = mpsc::channel(1024);

        subsys.spawn("multicast-address-pool", move |subsys| {
            let actor = MulticastAddressPoolActor::new(
                subsys,
                api_rx,
                primary_subnet_prefix,
                secondary_subnet_prefix,
            );
            actor.run()
        });

        MulticastAddrPoolApi { api_tx }
    }

    fn new(primary_subnet_prefix: u8, secondary_subnet_prefix: u8) -> Self {
        let available_octets = (0..=255)
            .flat_map(|subnet| (0..=255).map(move |addr| (subnet, addr)))
            .collect();
        Self {
            external_assignments: BTreeSet::new(),
            configured_primary_subnet_prefix: primary_subnet_prefix,
            configured_secondary_subnet_prefix: secondary_subnet_prefix,
            available_octets,
        }
    }
}

impl MulticastAddressPoolActor {
    async fn run(mut self) -> miette::Result<()> {
        while_select! {
            biased;
            _ = self.subsys.shutdown_requested() => break,
            msg = self.api_rx.recv() => self.process_api_message(msg).await?,
        }

        Ok(())
    }

    async fn process_api_message(
        &mut self,
        msg: Option<MulticastAddrPoolApiMsg>,
    ) -> miette::Result<ControlFlow<()>> {
        match msg {
            Some(MulticastAddrPoolApiMsg::Get(tx)) => {
                let result = self.pool.get();
                let _ = tx.send(result);
            }
            Some(MulticastAddrPoolApiMsg::Commit(addresses, tx)) => {
                let result = self.pool.commit(addresses);
                let _ = tx.send(result);
            }
            Some(MulticastAddrPoolApiMsg::GetAndCommit(tx)) => {
                let result = self.pool.get_and_commit();
                let _ = tx.send(result);
            }
            Some(MulticastAddrPoolApiMsg::Release(addresses, tx)) => {
                let result = self.pool.release(&addresses);
                let _ = tx.send(result);
            }
            Some(MulticastAddrPoolApiMsg::ReserveExternal(addr, tx)) => {
                let result = self.pool.reserve_external(addr);
                let _ = tx.send(result);
            }
            Some(MulticastAddrPoolApiMsg::ReleaseExternal(addr, tx)) => {
                let result = self.pool.release_external(&addr);
                let _ = tx.send(result);
            }
            None => {
                // Channel closed, exit the actor
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

impl MulticastAddressPool {
    fn get(&mut self) -> PoolResult<AddressPair> {
        if let Some(octets) = self.available_octets.first() {
            let primary = Ipv4Addr::new(
                STATIC_SUBNET_PREFIX,
                self.configured_primary_subnet_prefix,
                octets.0,
                octets.1,
            );
            let secondary = Ipv4Addr::new(
                STATIC_SUBNET_PREFIX,
                self.configured_secondary_subnet_prefix,
                octets.0,
                octets.1,
            );

            let pair = AddressPair { primary, secondary };

            debug!("Next available address pair: {}", pair);

            return Ok(pair);
        }

        Err(PoolError::NoFreeAddressesAvailable)
    }

    fn commit(&mut self, addresses: AddressPair) -> PoolResult<()> {
        debug!("Committing address pair: {}", addresses);

        let valid = self.is_valid_address_pair(&addresses);
        if !valid {
            warn!(
                "Could not commit address pair {} because it is outside of the scope of this address pool.",
                addresses
            );
            return Err(PoolError::InvalidAddressPair(addresses));
        }

        let octets = octects_from_address_pair(&addresses);

        let committed = self.available_octets.remove(&octets);
        if !committed {
            warn!(
                "Could not commit address pair {} because it is already in use.",
                addresses
            );
            return Err(PoolError::AddressPairAlreadyInUse(addresses));
        }

        debug!("Address pair {} successfully committed.", addresses);

        Ok(())
    }

    fn get_and_commit(&mut self) -> PoolResult<AddressPair> {
        let pair = self.get()?;
        if let Err(e) = self.commit(pair) {
            panic!(
                "Failed to commit address pair that was just identified as available: {:?}; error: {:?}",
                pair, e
            );
        }
        Ok(pair)
    }

    fn release(&mut self, addresses: &AddressPair) -> bool {
        let valid = self.is_valid_address_pair(addresses);

        if !valid {
            warn!(
                "Could not release address pair {} because it is outside of the scope of this address pool.",
                addresses
            );
            return false;
        }

        let released = self
            .available_octets
            .insert(octects_from_address_pair(addresses));

        if !released {
            warn!(
                "Could not release address pair {} because it was not reserved.",
                addresses
            );
            return false;
        }

        debug!("Address pair {} successfully released.", addresses);

        true
    }

    fn reserve_external(&mut self, addr: Ipv4Addr) -> PoolExternalResult<bool> {
        let (valid_primary, valid_secondary) = self.is_valid_address(&addr);
        if !valid_primary && !valid_secondary {
            debug!(
                "Address {} is not in the scope of this address pool, no need to reserve it.",
                addr
            );
            return Err(PoolExternalError::AddressOutOfScope(addr));
        }

        let octets = octects_from_address(&addr);
        let available = self.available_octets.remove(&octets);
        if !available && !self.external_assignments.contains(&addr) {
            return Err(PoolExternalError::AddressAlreadyInUse(addr));
        }

        let reserved = self.external_assignments.insert(addr);
        if reserved {
            debug!("External address {} successfully reserved.", addr);
        } else {
            debug!(
                "External address {} was already reserved, no action taken.",
                addr
            );
        }
        Ok(reserved)
    }

    fn release_external(&mut self, addr: &Ipv4Addr) -> bool {
        let (valid_primary, valid_secondary) = self.is_valid_address(&addr);
        if !valid_primary && !valid_secondary {
            debug!(
                "Address {} is not in the scope of this address pool, no need to release it.",
                addr
            );
            return true;
        }

        let released = self.external_assignments.remove(addr);
        if released {
            let octets = octects_from_address(addr);
            self.available_octets.insert(octets);
            debug!("External address {} successfully released.", addr);
            true
        } else {
            debug!(
                "Could not release external address {} because it was not reserved.",
                addr
            );
            false
        }
    }

    fn is_valid_address_pair(&self, addresses: &AddressPair) -> bool {
        let primary_octects = addresses.primary.octets();
        let secondary_octects = addresses.secondary.octets();
        primary_octects[0] == STATIC_SUBNET_PREFIX
            && secondary_octects[0] == STATIC_SUBNET_PREFIX
            && primary_octects[1] == self.configured_primary_subnet_prefix
            && secondary_octects[1] == self.configured_secondary_subnet_prefix
            && primary_octects[2] == secondary_octects[2]
            && primary_octects[3] == secondary_octects[3]
    }

    fn is_valid_address(&self, addr: &Ipv4Addr) -> (bool, bool) {
        let octets = addr.octets();

        if octets[0] != STATIC_SUBNET_PREFIX {
            return (false, false);
        }

        if octets[1] == self.configured_primary_subnet_prefix {
            return (true, false);
        }

        if octets[1] == self.configured_secondary_subnet_prefix {
            return (false, true);
        }

        (false, false)
    }
}

fn octects_from_address(address: &Ipv4Addr) -> (u8, u8) {
    let octects = address.octets();
    (octects[2], octects[3])
}

fn octects_from_address_pair(addresses: &AddressPair) -> (u8, u8) {
    octects_from_address(&addresses.primary)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn no_address_is_given_out_more_than_once() {
        let mut pool = MulticastAddressPool::new(192, 193);

        for j in 0..=255 {
            for i in 0..=255 {
                let pair = pool.get().unwrap();
                assert_eq!(pair.primary, Ipv4Addr::new(239, 192, j, i));
                assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, j, i));
                assert_eq!(pool.commit(pair), Ok(()));
            }
        }

        assert_eq!(pool.get().unwrap_err(), PoolError::NoFreeAddressesAvailable);
    }

    #[test]
    fn released_addresses_can_be_reused() {
        let mut pool = MulticastAddressPool::new(192, 193);

        for j in 0..=255 {
            for i in 0..=255 {
                let pair = pool.get().unwrap();
                assert_eq!(pair.primary, Ipv4Addr::new(239, 192, j, i));
                assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, j, i));
                assert_eq!(pool.commit(pair), Ok(()));
            }
        }

        assert_eq!(pool.get().unwrap_err(), PoolError::NoFreeAddressesAvailable);

        assert!(pool.release(&AddressPair {
            primary: Ipv4Addr::new(239, 192, 4, 5),
            secondary: Ipv4Addr::new(239, 193, 4, 5),
        }));

        assert!(pool.release(&AddressPair {
            primary: Ipv4Addr::new(239, 192, 192, 0),
            secondary: Ipv4Addr::new(239, 193, 192, 0),
        }));

        assert!(pool.release(&AddressPair {
            primary: Ipv4Addr::new(239, 192, 255, 255),
            secondary: Ipv4Addr::new(239, 193, 255, 255),
        }));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 4, 5));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 4, 5));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 4, 5));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 4, 5));
        assert_eq!(pool.commit(pair), Ok(()));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 192, 0));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 192, 0));
        assert_eq!(pool.commit(pair), Ok(()));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 255, 255));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 255, 255));
        assert_eq!(pool.commit(pair), Ok(()));

        assert_eq!(pool.get().unwrap_err(), PoolError::NoFreeAddressesAvailable);
    }

    #[test]
    fn externally_reserved_addresses_are_not_used() {
        let mut pool = MulticastAddressPool::new(192, 193);

        pool.reserve_external(Ipv4Addr::new(239, 192, 0, 1))
            .unwrap();

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 0, 0));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 0, 0));
        assert_eq!(pool.commit(pair), Ok(()));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 0, 2));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 0, 2));
        assert_eq!(pool.commit(pair), Ok(()));
    }

    #[test]
    fn externally_released_addresses_are_used() {
        let mut pool = MulticastAddressPool::new(192, 193);

        pool.reserve_external(Ipv4Addr::new(239, 192, 0, 1))
            .unwrap();

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 0, 0));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 0, 0));
        assert_eq!(pool.commit(pair), Ok(()));

        pool.release_external(&Ipv4Addr::new(239, 192, 0, 1));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 0, 1));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 0, 1));
        assert_eq!(pool.commit(pair), Ok(()));
    }

    #[test]
    fn cannot_release_unused_address() {
        let mut pool = MulticastAddressPool::new(192, 193);

        let pair = pool.get().unwrap();
        assert_eq!(pool.commit(pair), Ok(()));
        assert!(pool.release(&pair));
        assert!(!pool.release(&pair));
    }

    #[test]
    fn cannot_release_unused_external_address() {
        let mut pool = MulticastAddressPool::new(192, 193);

        assert!(!pool.release_external(&Ipv4Addr::new(239, 192, 0, 1)));
    }

    #[test]
    fn cannot_commit_unrelated_address() {
        let mut pool = MulticastAddressPool::new(192, 193);

        let pair = AddressPair {
            primary: Ipv4Addr::new(224, 192, 0, 1),
            secondary: Ipv4Addr::new(224, 193, 0, 1),
        };
        assert_eq!(pool.commit(pair), Err(PoolError::InvalidAddressPair(pair)));
    }

    #[test]
    fn cannot_reserve_unrelated_external_address() {
        let mut pool = MulticastAddressPool::new(192, 193);

        let addr = Ipv4Addr::new(224, 192, 0, 1);
        assert_eq!(
            pool.reserve_external(addr),
            Err(PoolExternalError::AddressOutOfScope(addr))
        );
    }

    #[test]
    fn cannot_reserve_already_used_external_address() {
        let mut pool = MulticastAddressPool::new(192, 193);
        let addr = pool.get_and_commit().unwrap().primary;

        assert_eq!(
            pool.reserve_external(addr),
            Err(PoolExternalError::AddressAlreadyInUse(addr))
        );
    }

    #[test]
    fn cannot_commit_already_committed_address() {
        let mut pool = MulticastAddressPool::new(192, 193);
        let addr = pool.get_and_commit().unwrap();

        assert_eq!(
            pool.commit(addr),
            Err(PoolError::AddressPairAlreadyInUse(addr))
        );
    }

    #[test]
    fn cannot_reserve_already_reserved_external_address() {
        let mut pool = MulticastAddressPool::new(192, 193);
        let addr = Ipv4Addr::new(239, 192, 0, 1);

        assert_eq!(pool.reserve_external(addr), Ok(true));
        assert_eq!(pool.reserve_external(addr), Ok(false));
    }
}
