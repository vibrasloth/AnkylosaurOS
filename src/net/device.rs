//! smoltcp `Device` on top of a NIC (`drivers::nic`).
//!
//! TX is zero-copy (smoltcp writes straight into the NIC's DMA buffer). RX copies the frame
//! out so the descriptor can go straight back to the NIC.

use crate::drivers::nic::{MTU, Nic};
use alloc::vec::Vec;
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::time::Instant;

pub struct NicPhy<'a> {
    pub nic: &'a mut Nic,
}

pub struct RxToken(Vec<u8>);

pub struct TxToken<'a>(&'a mut Nic);

impl phy::Device for NicPhy<'_> {
    type RxToken<'a>
        = RxToken
    where
        Self: 'a;
    type TxToken<'a>
        = TxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _now: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.nic.receive(|data| data.to_vec())?;
        Some((RxToken(frame), TxToken(self.nic)))
    }

    fn transmit(&mut self, _now: Instant) -> Option<Self::TxToken<'_>> {
        self.nic.tx_ready().then(|| TxToken(&mut *self.nic))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = MTU;
        caps
    }
}

impl phy::RxToken for RxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        // `transmit` only hands out a token when a descriptor is free, so this can only fail
        // for an oversized frame; then build it in scratch memory and drop it (counted).
        let mut f = Some(f);
        match self.0.transmit_with(len, |buf| (f.take().unwrap())(buf)) {
            Some(r) => r,
            None => (f.take().unwrap())(&mut alloc::vec![0u8; len]),
        }
    }
}
