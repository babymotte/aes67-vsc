pub mod error;

use crate::multicast_addr_pool::error::{MulticastAddressPoolError, MulticastAddressPoolResult};
use std::{collections::BTreeSet, net::Ipv4Addr, ops::ControlFlow};
use tokio::sync::{mpsc, oneshot};
use tosub::SubsystemHandle;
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

impl MulticastAddrPoolApi {
    pub async fn get(&self) -> MulticastAddressPoolResult<AddressPair> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::Get(tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(MulticastAddressPoolError::ApiChannelClosed);
        }
        rx.await
            .unwrap_or(Err(MulticastAddressPoolError::ApiChannelClosed))
    }

    pub async fn release(&self, addresses: AddressPair) -> MulticastAddressPoolResult<bool> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::Release(addresses, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(MulticastAddressPoolError::ApiChannelClosed);
        }
        rx.await
            .map_err(|_| MulticastAddressPoolError::ApiChannelClosed)
    }

    pub async fn reserve_external(&self, addr: Ipv4Addr) -> MulticastAddressPoolResult<bool> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::ReserveExternal(addr, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(MulticastAddressPoolError::ApiChannelClosed);
        }
        rx.await
            .map_err(|_| MulticastAddressPoolError::ApiChannelClosed)
    }

    pub async fn release_external(&self, addr: Ipv4Addr) -> MulticastAddressPoolResult<bool> {
        let (tx, rx) = oneshot::channel();
        let msg = MulticastAddrPoolApiMsg::ReleaseExternal(addr, tx);
        if self.api_tx.send(msg).await.is_err() {
            return Err(MulticastAddressPoolError::ApiChannelClosed);
        }
        rx.await
            .map_err(|_| MulticastAddressPoolError::ApiChannelClosed)
    }
}

enum MulticastAddrPoolApiMsg {
    Get(oneshot::Sender<MulticastAddressPoolResult<AddressPair>>),
    Release(AddressPair, oneshot::Sender<bool>),
    ReserveExternal(Ipv4Addr, oneshot::Sender<bool>),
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
    internal_assignments: BTreeSet<AddressPair>,
    external_assignments: BTreeSet<Ipv4Addr>,
    configured_primary_subnet_prefix: u8,
    configured_secondary_subnet_prefix: u8,
    dynamic_subnet_prefix: u8,
    dynamic_address: u8,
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
        Self {
            internal_assignments: BTreeSet::new(),
            external_assignments: BTreeSet::new(),
            configured_primary_subnet_prefix: primary_subnet_prefix,
            configured_secondary_subnet_prefix: secondary_subnet_prefix,
            dynamic_subnet_prefix: 0,
            dynamic_address: 0,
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
    fn get(&mut self) -> MulticastAddressPoolResult<AddressPair> {
        let mut wrapped = self.dynamic_subnet_prefix == 0 && self.dynamic_address == 0;
        loop {
            let primary = Ipv4Addr::new(
                STATIC_SUBNET_PREFIX,
                self.configured_primary_subnet_prefix,
                self.dynamic_subnet_prefix,
                self.dynamic_address,
            );
            let secondary = Ipv4Addr::new(
                STATIC_SUBNET_PREFIX,
                self.configured_secondary_subnet_prefix,
                self.dynamic_subnet_prefix,
                self.dynamic_address,
            );
            let pair = AddressPair { primary, secondary };

            if self.is_available(&pair) {
                self.internal_assignments.insert(pair);
                self.rotate();
                return Ok(pair);
            } else if self.rotate() {
                if wrapped {
                    return Err(MulticastAddressPoolError::NoFreeAddressesAvailable);
                } else {
                    wrapped = true;
                }
            }
        }
    }

    fn rotate(&mut self) -> bool {
        if self.dynamic_address < 255 {
            self.dynamic_address += 1;
        } else {
            self.dynamic_address = 0;
            if self.dynamic_subnet_prefix < 255 {
                self.dynamic_subnet_prefix += 1;
            } else {
                self.dynamic_subnet_prefix = 0;
                return true;
            }
        }
        false
    }

    fn release(&mut self, addresses: &AddressPair) -> bool {
        self.internal_assignments.remove(addresses)
    }

    fn reserve_external(&mut self, addr: Ipv4Addr) -> bool {
        self.external_assignments.insert(addr)
    }

    fn release_external(&mut self, addr: &Ipv4Addr) -> bool {
        self.external_assignments.remove(addr)
    }

    fn is_available(&self, pair: &AddressPair) -> bool {
        !self.internal_assignments.contains(pair)
            && !self.external_assignments.contains(&pair.primary)
            && !self.external_assignments.contains(&pair.secondary)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_multicast_addr_pool() {
        let mut pool = MulticastAddressPool::new(192, 193);

        for j in 0..=255 {
            for i in 0..=255 {
                let pair = pool.get().unwrap();
                assert_eq!(pair.primary, Ipv4Addr::new(239, 192, j, i));
                assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, j, i));
            }
        }

        assert_eq!(
            pool.get().unwrap_err(),
            MulticastAddressPoolError::NoFreeAddressesAvailable
        );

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
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 192, 0));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 192, 0));

        let pair = pool.get().unwrap();
        assert_eq!(pair.primary, Ipv4Addr::new(239, 192, 255, 255));
        assert_eq!(pair.secondary, Ipv4Addr::new(239, 193, 255, 255));

        assert_eq!(
            pool.get().unwrap_err(),
            MulticastAddressPoolError::NoFreeAddressesAvailable
        );
    }
}
